//! Incremental scan: register recently active sessions and build compact digests.
//!
//! Decoupled from `s2m-adapters` and `s2m-state` via `ScanProvider` and `ScanRegistry`
//! traits so `s2m-auto` compiles and tests independently while `s2m-cli` wires concrete
//! adapters and `SourceRegistry`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use anyhow::Result;
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use regex::Regex;
use s2m_core::filtering::is_noise;
use s2m_core::models::{path_to_posix, truncate_chars, Role, SessionRecord, SourceHome};
use serde::{Deserialize, Serialize};

use crate::scope::{plugin_session_owner, resolve_non_strict, within, Scope};
use crate::secrets::scrub_secrets_default;
use crate::store::{AutoStore, UpsertSessionInput};
use crate::time::{format_iso_seconds, parse_timestamp_utc};

pub const DEFAULT_MAX_FILE_BYTES: u64 = 300_000_000;
pub const DIGEST_CHARS: usize = 3000;
pub const REQUEST_CHARS: usize = 400;
pub const REPLY_CHARS: usize = 500;
pub const SCAN_BAD_FILES_KEY: &str = "scan_bad_files";
pub const MAX_BAD_FILES: usize = 500;
pub const MAX_ERROR_PATHS: usize = 20;

fn is_zero(n: &usize) -> bool {
    *n == 0
}
const MIN_REQUEST_WEIGHT: usize = 9;
const REQUEST_TAGS: &[&str] = &["user_query", "pasted_content"];
const INJECTED_TAGS: &[&str] = &["heartbeat", "skill", "rules"];
const CONTINUATION_PREFIX: &str = "This session is being continued from a previous conversation";

static REQUEST_HEADING_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^#{1,3} My request:[ \t]*$").ok());
static OPEN_TAG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^<([A-Za-z_][\w:\-]*)(?:\s[^>]*)?>").ok());
static HEADER_KV_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([a-z_]+): (.*)$").ok());
static CODEX_SLUG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T[\d-]+-[A-Za-z0-9]{4}-").ok());

/// Where each agent keeps its sessions. `None` disables a source.
#[derive(Debug, Clone, Default)]
pub struct ScanSources {
    pub codex_homes: Vec<SourceHome>,
    pub claude_root: Option<PathBuf>,
    pub grok_root: Option<PathBuf>,
    pub muse_root: Option<PathBuf>,
    pub antigravity_root: Option<PathBuf>,
    pub cursor_root: Option<PathBuf>,
    pub cursor_cli_root: Option<PathBuf>,
    pub openclaw_agents_root: Option<PathBuf>,
    pub codex_memory_root: Option<PathBuf>,
    pub openclaw_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanReport {
    pub files_seen: usize,
    pub files_skipped_large: usize,
    pub read_errors: usize,
    pub sessions_new: usize,
    pub sessions_updated: usize,
    pub sessions_unchanged: usize,
    pub native_summaries_adopted: usize,
    pub projects_filled: usize,
    pub by_tool: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub quarantined_errors: usize,
    #[serde(skip)]
    pub new_bad_files: Vec<(String, i64)>,
    #[serde(skip)]
    pub recovered_bad_files: Vec<String>,
}

impl ScanReport {
    /// Record a read/parse error for quarantine tracking and diagnostics (capped at `MAX_ERROR_PATHS`).
    pub fn record_read_error(&mut self, path: &Path, mtime_ns: i64, reason: &str) {
        self.read_errors += 1;
        let p = path_to_posix(path);
        self.new_bad_files.push((p.clone(), mtime_ns));
        if self.error_paths.len() < MAX_ERROR_PATHS {
            let short_reason = truncate_chars(reason, 120);
            if short_reason.is_empty() {
                self.error_paths.push(p);
            } else {
                self.error_paths.push(format!("{p}: {short_reason}"));
            }
        }
    }

    /// Record a previously quarantined bad file skipped because its `mtime_ns` is unchanged.
    pub fn record_quarantined(&mut self) {
        self.quarantined_errors += 1;
    }

    /// Record a previously quarantined path whose `mtime_ns` changed and parsed successfully.
    pub fn record_recovered(&mut self, path: &Path) {
        self.recovered_bad_files.push(path_to_posix(path));
    }
}

/// Load persisted bad-file quarantine map `{path: mtime_ns}` from `auto_meta`.
pub fn load_bad_files(store: &AutoStore) -> HashMap<String, i64> {
    let Ok(Some(raw)) = store.get_meta(SCAN_BAD_FILES_KEY) else {
        return HashMap::new();
    };
    serde_json::from_str::<HashMap<String, i64>>(&raw).unwrap_or_default()
}

/// Merge new failures and recoveries into the quarantine map, capping at `MAX_BAD_FILES`
/// newest entries by `mtime_ns`.
pub fn merge_bad_files(
    existing: &HashMap<String, i64>,
    new_bad: &[(String, i64)],
    recovered: &[String],
) -> HashMap<String, i64> {
    let mut merged = existing.clone();
    for path in recovered {
        merged.remove(path);
    }
    for (path, mtime_ns) in new_bad {
        merged.insert(path.clone(), *mtime_ns);
    }
    if merged.len() > MAX_BAD_FILES {
        let mut entries: Vec<(String, i64)> = merged.into_iter().collect();
        entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        entries.truncate(MAX_BAD_FILES);
        merged = entries.into_iter().collect();
    }
    merged
}

/// Persist the bad-file quarantine map deterministically to `auto_meta`.
pub fn save_bad_files(store: &AutoStore, bad_files: &HashMap<String, i64>) -> Result<()> {
    let sorted: BTreeMap<&String, &i64> = bad_files.iter().collect();
    let json = serde_json::to_string(&sorted)?;
    store.set_meta(SCAN_BAD_FILES_KEY, &json)
}

/// Outcome of observing a `SessionRecord` in the source registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanObservation {
    pub reason: String,
    pub has_new_content: bool,
    pub version_no: i64,
}

/// Registry sink consumed by `scan` (implemented by `s2m_state::SourceRegistry` in `s2m-cli`).
pub trait ScanRegistry {
    fn register_home(&mut self, home: &SourceHome) -> Result<()>;
    fn observe(&mut self, record: &SessionRecord, workspace_id: Option<&str>)
        -> Result<ScanObservation>;
}

/// Optional adapter provider used by `scan_with_provider`.
pub trait ScanProvider: Sync {
    /// Discover and read sessions modified at or after `since`.
    fn collect_records(
        &self,
        sources: &ScanSources,
        since: DateTime<Utc>,
        max_bytes: u64,
        report: &mut ScanReport,
    ) -> Vec<SessionRecord>;

    /// Discover and read sessions while skipping unchanged quarantined files in `bad_files`.
    /// Default delegates to `collect_records` for backward compatibility.
    fn collect_records_with_quarantine(
        &self,
        sources: &ScanSources,
        since: DateTime<Utc>,
        max_bytes: u64,
        _bad_files: &HashMap<String, i64>,
        report: &mut ScanReport,
    ) -> Vec<SessionRecord> {
        self.collect_records(sources, since, max_bytes, report)
    }

    /// Look up the current workspace for an Antigravity conversation ID (optional).
    fn antigravity_workspace(&self, _root: &Path, _session_id: &str) -> Option<PathBuf> {
        None
    }
}

/// Parsed Codex rollout summary (`key: value` header, then prose).
#[derive(Debug, Clone)]
pub struct RolloutSummary {
    pub path: PathBuf,
    pub thread_id: String,
    pub cwd: String,
    pub updated_at: Option<DateTime<Utc>>,
    pub title: String,
    pub body: String,
}

pub fn read_rollout_summary(path: &Path) -> Option<RolloutSummary> {
    let text = fs::read_to_string(path).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let header_re = HEADER_KV_RE.as_ref()?;
    let mut header = HashMap::new();
    let mut body_start = lines.len();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = header_re.captures(line) {
            header.insert(caps[1].to_string(), caps[2].trim().to_string());
        } else {
            body_start = idx;
            break;
        }
    }
    let body_lines: Vec<&str> = lines[body_start..]
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let thread_id = header.get("thread_id")?.clone();
    if body_lines.is_empty() {
        return None;
    }
    let heading = body_lines.iter().take(3).find(|l| l.starts_with('#'));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let slug = match CODEX_SLUG_RE.as_ref() {
        Some(re) => re.replace(&stem, "").replace('_', " "),
        None => stem.replace('_', " "),
    };
    let title = match heading {
        Some(h) => h.trim_start_matches(['#', ' ']).trim().to_string(),
        None if !slug.is_empty() => slug,
        None => body_lines[0].to_string(),
    };
    let updated_at = header.get("updated_at").and_then(|s| parse_timestamp_utc(s));
    Some(RolloutSummary {
        path: path.to_path_buf(),
        thread_id,
        cwd: header.get("cwd").cloned().unwrap_or_default(),
        updated_at,
        title,
        body: lines[body_start..].join("\n").trim().to_string(),
    })
}

fn summaries_by_thread(memory_root: Option<&Path>) -> HashMap<String, RolloutSummary> {
    let Some(root) = memory_root else {
        return HashMap::new();
    };
    let dir = root.join("rollout_summaries");
    let Ok(entries) = fs::read_dir(dir) else {
        return HashMap::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
        .collect();
    paths.sort();

    // Parse summaries in parallel safely with rayon, insert deterministically in sorted order.
    let parsed: Vec<RolloutSummary> = paths
        .par_iter()
        .filter_map(|p| read_rollout_summary(p))
        .collect();
    let mut out = HashMap::new();
    for s in parsed {
        out.insert(s.thread_id.clone(), s);
    }
    out
}

/// Scrub secrets first, flatten whitespace, then truncate to `limit` Unicode chars.
pub fn clip(text: &str, limit: usize) -> String {
    let scrubbed = scrub_secrets_default(text);
    let flattened = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    if flattened.chars().count() <= limit {
        return flattened;
    }
    let keep = limit.saturating_sub(1);
    format!("{}…", truncate_chars(&flattened, keep))
}

fn is_injected_tag(name: &str) -> bool {
    name.contains('_') || name.contains('-') || INJECTED_TAGS.contains(&name)
}

pub fn continuation_summary(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    if trimmed.starts_with(CONTINUATION_PREFIX) {
        Some(trimmed)
    } else {
        None
    }
}

pub fn request_weight(text: &str) -> usize {
    let mut weight = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        let code = ch as u32;
        if (0x2e80..=0x9fff).contains(&code) || (0xf900..=0xfaff).contains(&code) {
            weight += 2;
        } else {
            weight += 1;
        }
    }
    weight
}

pub fn is_substantive(text: &str) -> bool {
    request_weight(text) >= MIN_REQUEST_WEIGHT
}

fn extract_tag_inner<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open_prefix = format!("<{tag}");
    let close_prefix = format!("</{tag}");
    let mut search = 0usize;
    while let Some(rel) = text[search..].find(&open_prefix) {
        let start = search + rel;
        let after_name = start + open_prefix.len();
        let next = text[after_name..].chars().next()?;
        if next != '>' && !next.is_whitespace() {
            search = after_name;
            continue;
        }
        let gt_rel = text[after_name..].find('>')?;
        let inner_start = after_name + gt_rel + 1;
        // Find matching closing tag </tag...>
        let mut csearch = inner_start;
        while let Some(crel) = text[csearch..].find(&close_prefix) {
            let cstart = csearch + crel;
            let cafter = cstart + close_prefix.len();
            let cnext = text[cafter..].chars().next();
            if let Some(ch) = cnext {
                if ch != '>' && !ch.is_whitespace() {
                    csearch = cafter;
                    continue;
                }
            }
            let inner = text[inner_start..cstart].trim();
            if !inner.is_empty() {
                return Some(inner);
            }
            break;
        }
        search = inner_start;
    }
    None
}

fn strip_trailing_injected_tag(text: &str) -> Option<&str> {
    let trimmed = text.trim_end();
    if !trimmed.ends_with('>') {
        return None;
    }
    let close_lt = trimmed.rfind("</")?;
    let close_inner = &trimmed[close_lt + 2..trimmed.len() - 1];
    let tag_name = close_inner.split_whitespace().next()?;
    if REQUEST_TAGS.contains(&tag_name) || !is_injected_tag(tag_name) {
        return None;
    }
    // Find the matching opening tag before `close_lt`.
    let open_prefix = format!("<{tag_name}");
    let mut pos = close_lt;
    while let Some(found) = trimmed[..pos].rfind(&open_prefix) {
        let after = found + open_prefix.len();
        let valid_boundary = trimmed[after..]
            .chars()
            .next()
            .is_some_and(|ch| ch == '>' || ch.is_whitespace());
        if valid_boundary && !trimmed[..found].ends_with('/') {
            // Ensure this is not itself a closing tag `</tag`.
            if found == 0 || trimmed.as_bytes()[found - 1] != b'/' {
                return Some(trimmed[..found].trim_end());
            }
        }
        pos = found;
    }
    None
}

/// Extract the part of a user message the user actually wrote, skipping harness wrappers.
pub fn user_request(text: &str) -> Option<String> {
    let mut remaining = text.trim();
    if let Some(re) = REQUEST_HEADING_RE.as_ref() {
        if let Some(m) = re.find(remaining) {
            let after = remaining[m.end()..].trim();
            if !after.is_empty() {
                remaining = after;
            }
        }
    }
    for tag in REQUEST_TAGS {
        if let Some(inner) = extract_tag_inner(remaining, tag) {
            remaining = inner;
            break;
        }
    }
    if let Some(open_re) = OPEN_TAG_RE.as_ref() {
        while let Some(caps) = open_re.captures(remaining) {
            let Some(full) = caps.get(0) else {
                break;
            };
            let Some(name_match) = caps.get(1) else {
                break;
            };
            let name = name_match.as_str();
            if !is_injected_tag(name) {
                break;
            }
            let close_prefix = format!("</{name}");
            let after_open = full.end();
            let mut found_end = None;
            let mut csearch = after_open;
            while let Some(crel) = remaining[csearch..].find(&close_prefix) {
                let cstart = csearch + crel;
                let cafter = cstart + close_prefix.len();
                let valid = remaining[cafter..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch == '>' || ch.is_whitespace());
                if valid {
                    if let Some(gt) = remaining[cafter..].find('>') {
                        found_end = Some(cafter + gt + 1);
                        break;
                    }
                }
                csearch = cafter;
            }
            match found_end {
                Some(end) => remaining = remaining[end..].trim_start(),
                None => break,
            }
        }
    }
    while let Some(stripped) = strip_trailing_injected_tag(remaining) {
        remaining = stripped;
    }
    if remaining.is_empty() {
        None
    } else {
        Some(remaining.to_string())
    }
}

/// Scope for a session record: `Openclaw` for OpenClaw agent sessions or cwds under OpenClaw roots.
pub fn scope_for(record: &SessionRecord, openclaw_roots: &[PathBuf]) -> Scope {
    if record
        .agent
        .as_deref()
        .is_some_and(|a| a.starts_with("openclaw/"))
    {
        return Scope::Openclaw;
    }
    if let Some(ref cwd) = record.cwd {
        if within(cwd, openclaw_roots) {
            return Scope::Openclaw;
        }
    }
    Scope::Coding
}

/// Build the compact digest of user requests and closing assistant replies.
pub fn build_digest(record: &SessionRecord, max_chars: usize) -> String {
    let mut turns: Vec<(String, String)> = Vec::new();
    let mut carried: Option<String> = None;
    let mut request: Option<String> = None;
    let mut reply = String::new();
    let mut after_ack = false;

    for message in &record.messages {
        if is_noise(message) {
            continue;
        }
        match message.role {
            Role::User => {
                if let Some(summary) = continuation_summary(&message.text) {
                    carried = Some(summary.to_string());
                    continue;
                }
                let Some(text) = user_request(&message.text) else {
                    continue;
                };
                if !is_substantive(&text) {
                    after_ack = true;
                    continue;
                }
                if let Some(prev_req) = request.take() {
                    turns.push((prev_req, std::mem::take(&mut reply)));
                }
                request = Some(text);
                reply.clear();
                after_ack = false;
            }
            Role::Assistant
                if !message.text.trim().is_empty()
                    && request.is_some()
                    && !(after_ack && !reply.is_empty()) =>
            {
                reply = message.text.clone();
            }
            _ => {}
        }
    }
    if let Some(last_req) = request {
        turns.push((last_req, reply));
    }
    if turns.is_empty() {
        return String::new();
    }

    let render = |turn: &(String, String)| -> String {
        let reply_text = clip(&turn.1, REPLY_CHARS);
        let answer = if turn.1.trim().is_empty() {
            String::new()
        } else {
            format!("\nA: {reply_text}")
        };
        format!("U: {}{answer}", clip(&turn.0, REQUEST_CHARS))
    };

    let head = render(&turns[0]);
    let mut blocks = vec![head];
    if let Some(ref c) = carried {
        blocks.insert(0, format!("(接續摘要) {}", clip(c, 600)));
    }
    let used: usize = blocks.iter().map(|b| b.chars().count() + 1).sum();
    let room = max_chars.saturating_sub(used);

    let note_max_len = format!("(中間略過 {} 輪)", turns.len()).chars().count() + 1;
    let mut tail: Vec<String> = Vec::new();
    for reserve in [0usize, note_max_len] {
        let mut budget = room.saturating_sub(reserve);
        let mut chosen = Vec::new();
        for turn in turns[1..].iter().rev() {
            let block = render(turn);
            let cost = block.chars().count() + 1;
            if cost > budget {
                break;
            }
            chosen.push(block);
            budget -= cost;
        }
        let complete = chosen.len() == turns.len() - 1;
        tail = chosen;
        if complete {
            break;
        }
    }

    let omitted = turns.len() - 1 - tail.len();
    if omitted > 0 {
        blocks.push(format!("(中間略過 {omitted} 輪)"));
    }
    tail.reverse();
    blocks.extend(tail);
    blocks.join("\n")
}

fn store_changed_epoch(path: &Path) -> Option<f64> {
    let mut latest = fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    let mut wal_name = path.file_name()?.to_os_string();
    wal_name.push("-wal");
    if let Ok(wal_meta) = fs::metadata(path.with_file_name(wal_name)) {
        if let Ok(wal_mod) = wal_meta.modified() {
            if let Ok(dur) = wal_mod.duration_since(UNIX_EPOCH) {
                latest = latest.max(dur.as_secs_f64());
            }
        }
    }
    Some(latest)
}

/// Process a batch of already-read `SessionRecord`s deterministically (digests computed
/// in parallel with `rayon`, database mutations applied in sorted `source_key` order).
pub fn scan_records(
    registry: &mut dyn ScanRegistry,
    store: &AutoStore,
    sources: &ScanSources,
    mut records: Vec<SessionRecord>,
    mut report: ScanReport,
) -> Result<ScanReport> {
    for home in &sources.codex_homes {
        registry.register_home(home)?;
    }
    let native = summaries_by_thread(sources.codex_memory_root.as_deref());

    // Sort deterministically by source_key then source_path so parallel digest work produces
    // identical counts and DB state across runs.
    records.sort_by(|a, b| {
        a.source_key()
            .cmp(&b.source_key())
            .then_with(|| a.source_path.cmp(&b.source_path))
    });

    struct PreparedRecord {
        record: SessionRecord,
        project: Option<String>,
        scope: Scope,
        digest: String,
        mtime: Option<f64>,
    }

    // Precompute workspace resolution, scope, and digest in parallel.
    let prepared: Vec<PreparedRecord> = records
        .into_par_iter()
        .filter(|r| r.content_digest.is_some())
        .map(|record| {
            let workspace = record.cwd.as_ref().map(|cwd| {
                plugin_session_owner(cwd, &sources.openclaw_roots).unwrap_or_else(|| cwd.clone())
            });
            let project = workspace
                .as_deref()
                .map(|w| path_to_posix(&resolve_non_strict(w)));
            let scope = scope_for(&record, &sources.openclaw_roots);
            let mtime = if record.tool == "cursor" {
                store_changed_epoch(&record.source_path)
            } else {
                fs::metadata(&record.source_path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
            };
            let digest = build_digest(&record, DIGEST_CHARS);
            PreparedRecord {
                record,
                project,
                scope,
                digest,
                mtime,
            }
        })
        .collect();

    for PreparedRecord {
        record,
        project,
        scope,
        digest,
        mtime,
    } in prepared
    {
        let key = record.source_key();
        let obs = registry.observe(&record, project.as_deref())?;
        let known = store.get_session(&key)?;
        if obs.reason == "first-seen" {
            report.sessions_new += 1;
        } else if obs.has_new_content {
            report.sessions_updated += 1;
        } else if let Some(ref existing) = known {
            report.sessions_unchanged += 1;
            if existing.project.is_none() {
                if let Some(ref proj) = project {
                    store.fill_session_project(&key, proj, scope)?;
                }
            }
            if scope == Scope::Coding {
                store.widen_session_to_coding(&key)?;
            }
            continue;
        }
        *report.by_tool.entry(record.tool.clone()).or_insert(0) += 1;

        let shared_store = record
            .source_path
            .extension()
            .is_some_and(|e| e == "sqlite" || e == "db")
            && record.tool != "cursor";
        let file_time = if shared_store { None } else { mtime };

        let last_activity = if let Some(updated) = record.updated_at {
            Some(format_iso_seconds(updated.with_timezone(&Utc)))
        } else if let Some(ft) = file_time {
            DateTime::<Utc>::from_timestamp(ft as i64, 0).map(format_iso_seconds)
        } else {
            record
                .started_at
                .map(|started| format_iso_seconds(started.with_timezone(&Utc)))
        };

        let mut codex_summary = if record.tool == "codex" {
            native.get(&record.session_id)
        } else {
            None
        };
        if let Some(cs) = codex_summary {
            let fresh = cs.updated_at.is_some()
                && mtime.is_some()
                && cs.updated_at.map(|u| u.timestamp() as f64).unwrap_or(0.0)
                    >= mtime.unwrap_or(0.0) - 600.0;
            if !fresh {
                codex_summary = None;
            }
        }
        let native_summary_text = codex_summary.map(|cs| clip(&cs.body, 1500));
        let title = codex_summary.map(|cs| cs.title.as_str());

        store.upsert_session(&UpsertSessionInput {
            source_key: &key,
            tool: &record.tool,
            session_id: &record.session_id,
            agent: record.agent.as_deref(),
            scope,
            project: project.as_deref(),
            title,
            digest: Some(&digest),
            version_no: obs.version_no,
            last_activity: last_activity.as_deref(),
            native_summary: native_summary_text.as_deref(),
        })?;
        if scope == Scope::Coding {
            store.widen_session_to_coding(&key)?;
        }
    }

    // Adopt Codex native summaries written after the session last changed.
    let mut thread_ids: Vec<&String> = native.keys().collect();
    thread_ids.sort();
    for thread_id in thread_ids {
        let Some(summary) = native.get(thread_id) else {
            continue;
        };
        let Some(updated_at) = summary.updated_at else {
            continue;
        };
        let key = format!("codex:{thread_id}");
        let Some(known) = store.get_session(&key)? else {
            continue;
        };
        if let Some(ref la) = known.last_activity {
            if let Some(la_dt) = parse_timestamp_utc(la) {
                if updated_at < la_dt {
                    continue;
                }
            }
        }
        let clipped_body = clip(&summary.body, 1500);
        if store.apply_native_summary(&key, Some(&summary.title), &clipped_body)? {
            report.native_summaries_adopted += 1;
        }
    }

    Ok(report)
}

/// Full scan using a `ScanProvider` (collects records, fills Antigravity workspaces, adopts summaries).
pub fn scan_with_provider(
    registry: &mut dyn ScanRegistry,
    store: &AutoStore,
    sources: &ScanSources,
    provider: &dyn ScanProvider,
    since: DateTime<Utc>,
    max_bytes: u64,
) -> Result<ScanReport> {
    let empty = HashMap::new();
    scan_with_provider_quarantined(registry, store, sources, provider, since, max_bytes, &empty)
}

/// Full scan with bad-file quarantine support (`bad_files` maps `{path: mtime_ns}`).
pub fn scan_with_provider_quarantined(
    registry: &mut dyn ScanRegistry,
    store: &AutoStore,
    sources: &ScanSources,
    provider: &dyn ScanProvider,
    since: DateTime<Utc>,
    max_bytes: u64,
    bad_files: &HashMap<String, i64>,
) -> Result<ScanReport> {
    let mut report = ScanReport::default();
    let records =
        provider.collect_records_with_quarantine(sources, since, max_bytes, bad_files, &mut report);
    let mut report = scan_records(registry, store, sources, records, report)?;

    if let Some(ref ag_root) = sources.antigravity_root {
        for (key, session_id) in store.sessions_without_project("antigravity")? {
            let Some(folder) = provider.antigravity_workspace(ag_root, &session_id) else {
                continue;
            };
            let filled = if within(&folder, &sources.openclaw_roots) {
                Scope::Openclaw
            } else {
                Scope::Coding
            };
            let resolved = path_to_posix(&resolve_non_strict(&folder));
            if store.fill_session_project(&key, &resolved, filled)? {
                report.projects_filled += 1;
            }
        }
    }

    Ok(report)
}
