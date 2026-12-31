//! Manual cross-agent handoff packet builder (rule-based, no LLM, read-only).
//!
//! Mirrors Python's `src/session2memory/handoff.py`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::{params, Connection, OpenFlags};
use s2m_core::extraction::extract_candidates;
use s2m_core::filtering::is_noise;
use s2m_core::models::{path_to_posix, Role, SessionMessage, SessionRecord};
use s2m_core::secrets::scrub_secrets_default;
use s2m_core::workspace::resolve_workspace;
use serde_json::Value;

use crate::sources::message_locator;
use crate::timestamps::{format_fixed_seconds, truncate_with_ellipsis};

pub const DEFAULT_MAX_CHARS: usize = 4000;
pub const MIN_MAX_CHARS: usize = 600;
pub const ESSENTIAL: i32 = 80;
pub const MIN_ITEM_CHARS: usize = 24;
pub const MIN_REQUEST_WEIGHT: usize = 9;
pub const REQUEST_TAGS: &[&str] = &["user_query", "pasted_content"];
pub const INJECTED_TAGS: &[&str] = &["heartbeat", "skill", "rules"];
pub const CONTINUATION_PREFIXES: &[&str] = &[
    "This session is being continued from a previous conversation",
];

static REQUEST_HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^#{1,3} My request:[ \t]*$").expect("valid heading regex"));

static OPEN_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^<([A-Za-z_][\w:\-]*)(?:\s[^>]*)?>").expect("valid tag regex"));

pub fn kind_label(kind: &str) -> &str {
    match kind {
        "decision" => "決定",
        "constraint" => "限制",
        "pitfall" => "坑",
        "completed" => "完成",
        "verification" => "驗證",
        other => other,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeSummary {
    pub title: Option<String>,
    pub summary: Option<String>,
    pub last_turn: Option<String>,
    pub origin: Option<String>,
}

impl NativeSummary {
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.summary.is_none() && self.last_turn.is_none()
    }
}

pub type SummaryReader = Box<dyn Fn(&SessionRecord) -> NativeSummary + Send + Sync>;

struct Line {
    priority: i32,
    prefix: String,
    text: String,
    suffix: String,
}

impl Line {
    fn render(&self) -> String {
        format!("{}{}{}", self.prefix, self.text, self.suffix)
    }
}

/// Extract the part of a user message the user actually wrote, or `None` if all wrapper.
pub fn user_request(text: &str) -> Option<String> {
    let mut remaining = text.trim().to_string();
    if let Some(m) = REQUEST_HEADING_RE.find(&remaining) {
        let after = remaining[m.end()..].trim();
        if !after.is_empty() {
            remaining = after.to_string();
        }
    }
    for &tag in REQUEST_TAGS {
        if let Some(inner) = extract_tag_inner(&remaining, tag) {
            let trimmed = inner.trim();
            if !trimmed.is_empty() {
                remaining = trimmed.to_string();
                break;
            }
        }
    }
    // Strip leading injected <tag>...</tag> blocks.
    while let Some(caps) = OPEN_TAG_RE.captures(&remaining) {
        let Some(name_match) = caps.get(1) else {
            break;
        };
        let name = name_match.as_str();
        if !is_injected_tag(name) {
            break;
        }
        let open_end = caps.get(0).map_or(0, |m| m.end());
        let Some(close_end) = find_closing_tag_end(&remaining, name, open_end) else {
            break;
        };
        remaining = remaining[close_end..].trim_start().to_string();
    }
    // Strip trailing injected <tag>...</tag> blocks.
    while let Some((start, tag_name)) = find_trailing_block(&remaining) {
        if REQUEST_TAGS.contains(&tag_name.as_str()) || !is_injected_tag(&tag_name) {
            break;
        }
        remaining = remaining[..start].trim_end().to_string();
    }
    let final_str = remaining.trim();
    if final_str.is_empty() {
        None
    } else {
        Some(final_str.to_string())
    }
}

fn is_injected_tag(name: &str) -> bool {
    name.contains('_') || name.contains('-') || INJECTED_TAGS.contains(&name)
}

fn extract_tag_inner(text: &str, tag: &str) -> Option<String> {
    let open_pat = format!(r"<{}(?:\s[^>]*)?>", regex::escape(tag));
    let open_re = Regex::new(&open_pat).ok()?;
    let m = open_re.find(text)?;
    let close_pat = format!(r"</{}(?:\s[^>]*)?>", regex::escape(tag));
    let close_re = Regex::new(&close_pat).ok()?;
    let cm = close_re.find_at(text, m.end())?;
    Some(text[m.end()..cm.start()].to_string())
}

fn find_closing_tag_end(text: &str, tag: &str, from: usize) -> Option<usize> {
    let close_pat = format!(r"</{}(?:\s[^>]*)?>", regex::escape(tag));
    let close_re = Regex::new(&close_pat).ok()?;
    let m = close_re.find_at(text, from)?;
    Some(m.end())
}

fn find_trailing_block(text: &str) -> Option<(usize, String)> {
    let trimmed = text.trim_end();
    if !trimmed.ends_with('>') {
        return None;
    }
    let close_start = trimmed.rfind("</")?;
    let after_slash = &trimmed[close_start + 2..trimmed.len() - 1];
    let tag_name: String = after_slash
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'))
        .collect();
    if tag_name.is_empty() {
        return None;
    }
    let open_prefix = format!("<{tag_name}");
    let mut search_end = close_start;
    while let Some(pos) = trimmed[..search_end].rfind(&open_prefix) {
        let after_name = trimmed[pos + open_prefix.len()..].chars().next();
        if matches!(after_name, Some('>' | ' ' | '\t' | '\n' | '\r')) {
            if let Some(gt_rel) = trimmed[pos + open_prefix.len()..].find('>') {
                let open_end = pos + open_prefix.len() + gt_rel + 1;
                if open_end <= close_start {
                    // Ensure no nested open tag with same name between open_end and close_start
                    let inner = &trimmed[open_end..close_start];
                    let nested = inner.contains(&format!("<{tag_name}>"))
                        || inner.contains(&format!("<{tag_name} "));
                    if !nested {
                        return Some((pos, tag_name));
                    }
                }
            }
        }
        search_end = pos;
    }
    None
}

/// Rough amount of content: CJK counts as 2, other non-whitespace chars as 1.
pub fn request_weight(text: &str) -> usize {
    let mut weight = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if ('\u{2e80}'..='\u{9fff}').contains(&ch) || ('\u{f900}'..='\u{faff}').contains(&ch) {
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

pub fn continuation_summary(text: &str) -> Option<String> {
    let stripped = text.trim();
    if CONTINUATION_PREFIXES
        .iter()
        .any(|prefix| stripped.starts_with(prefix))
    {
        Some(stripped.to_string())
    } else {
        None
    }
}

/// Scrub secrets, collapse whitespace, and truncate to `limit` Unicode chars with `…`.
pub fn clip(text: &str, limit: usize) -> String {
    let scrubbed = scrub_secrets_default(text);
    let flattened = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    if flattened.chars().count() <= limit {
        return flattened;
    }
    if limit <= 1 {
        return "…".to_string();
    }
    truncate_with_ellipsis(&flattened, limit, "…")
}

fn reference(record: &SessionRecord, message: &SessionMessage) -> String {
    format!("{}#{}", record.source_key(), message_locator(message))
}

/// Render a handoff packet, never longer than `max_chars` Unicode characters.
pub fn build_packet(
    record: &SessionRecord,
    native: Option<&NativeSummary>,
    max_chars: usize,
    recent_requests: usize,
) -> anyhow::Result<String> {
    if max_chars < MIN_MAX_CHARS {
        anyhow::bail!("max_chars must be at least {MIN_MAX_CHARS}");
    }
    let default_native = NativeSummary::default();
    let native = native.unwrap_or(&default_native);

    let mut requests: Vec<(&SessionMessage, String)> = Vec::new();
    let mut replies: Vec<&SessionMessage> = Vec::new();
    let mut carried_over: Option<String> = None;

    for message in &record.messages {
        if is_noise(message) {
            continue;
        }
        if message.role == Role::User {
            if let Some(carried) = continuation_summary(&message.text) {
                carried_over = Some(carried);
                continue;
            }
            if let Some(req) = user_request(&message.text) {
                requests.push((message, req));
            }
        } else if message.role == Role::Assistant && !message.text.trim().is_empty() {
            replies.push(message);
        }
    }

    let updated = record.updated_at.or(record.started_at);
    let cwd_str = record
        .cwd
        .as_deref()
        .map(path_to_posix)
        .unwrap_or_else(|| "(unknown)".to_string());
    let mut from_line = format!("from: {} session {}", record.tool, record.session_id);
    if let Some(agent) = record.agent.as_deref() {
        if !agent.is_empty() && agent != record.tool {
            from_line.push_str(&format!(" (agent {agent})"));
        }
    }
    if let Some(dt) = updated {
        from_line.push_str(&format!(", last activity {}", format_fixed_seconds(dt)));
    }

    let header = vec![
        "# Handoff".to_string(),
        format!("workspace: {cwd_str}"),
        from_line,
        "note: 規則產生，未經模型摘要。需要原文時用 evidence 參照回查，不要整段重讀 Session。"
            .to_string(),
    ];

    let mut body: Vec<Line> = Vec::new();
    if let Some(ref title) = native.title {
        body.push(Line {
            priority: 70,
            prefix: "標題: ".to_string(),
            text: clip(title, 80),
            suffix: String::new(),
        });
    }
    if let Some(ref summary) = native.summary {
        let origin = native
            .origin
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|o| format!("（{o}）"))
            .unwrap_or_default();
        body.push(Line {
            priority: 60,
            prefix: format!("原生摘要{origin}: "),
            text: clip(summary, max_chars * 3 / 10),
            suffix: String::new(),
        });
    } else if let Some(ref carried) = carried_over {
        body.push(Line {
            priority: 60,
            prefix: "原生摘要（接續摘要）: ".to_string(),
            text: clip(carried, max_chars * 3 / 10),
            suffix: String::new(),
        });
    }
    if let Some(ref last_turn) = native.last_turn {
        body.push(Line {
            priority: 55,
            prefix: "上一輪摘要: ".to_string(),
            text: clip(last_turn, 240),
            suffix: String::new(),
        });
    }

    let substantive: Vec<&(&SessionMessage, String)> = {
        let filtered: Vec<_> = requests.iter().filter(|(_, t)| is_substantive(t)).collect();
        if filtered.is_empty() {
            requests.iter().take(1).collect()
        } else {
            filtered
        }
    };
    if let Some((first, text)) = substantive.first() {
        body.push(Line {
            priority: 100,
            prefix: "目標: ".to_string(),
            text: clip(text, max_chars * 15 / 100),
            suffix: format!(" [{}]", reference(record, first)),
        });
    }
    if substantive.len() > 1 && recent_requests > 0 {
        let tail_all = &substantive[1..];
        let start = tail_all.len().saturating_sub(recent_requests);
        let tail = &tail_all[start..];
        for (pos, (msg, text)) in tail.iter().enumerate() {
            let priority = if pos == tail.len() - 1 {
                ESSENTIAL
            } else {
                40 + pos as i32
            };
            body.push(Line {
                priority,
                prefix: "最近的要求: ".to_string(),
                text: clip(text, max_chars * 8 / 100),
                suffix: format!(" [{}]", reference(record, msg)),
            });
        }
    }
    if let Some(last) = replies.last() {
        body.push(Line {
            priority: 85,
            prefix: "最後的回覆: ".to_string(),
            text: clip(&last.text, max_chars * 25 / 100),
            suffix: format!(" [{}]", reference(record, last)),
        });
    }

    let by_index: BTreeMap<i64, &SessionMessage> =
        record.messages.iter().map(|m| (m.index, m)).collect();
    let extracted = extract_candidates(record, &resolve_workspace(record));
    let ext_start = extracted.len().saturating_sub(8);
    for candidate in &extracted[ext_start..] {
        let suffix = by_index
            .get(&candidate.evidence.message_start)
            .map(|src| format!(" [{}]", reference(record, src)))
            .unwrap_or_default();
        let label = kind_label(candidate.kind.as_str());
        body.push(Line {
            priority: 30,
            prefix: format!("{label}: "),
            text: clip(&candidate.text, 200),
            suffix,
        });
    }
    if requests.is_empty() && replies.is_empty() && native.is_empty() && carried_over.is_none() {
        body.push(Line {
            priority: 100,
            prefix: String::new(),
            text: "（這個 Session 沒有可用的對話內容）".to_string(),
            suffix: String::new(),
        });
    }

    let render = |body: &[Line]| -> String {
        let mut lines = header.clone();
        for l in body {
            lines.push(l.render());
        }
        lines.join("\n")
    };

    while render(&body).chars().count() > max_chars && body.iter().any(|l| l.priority < ESSENTIAL) {
        if let Some((idx, _)) = body.iter().enumerate().min_by_key(|(_, l)| l.priority) {
            body.remove(idx);
        } else {
            break;
        }
    }
    loop {
        let len = render(&body).chars().count();
        if len <= max_chars {
            break;
        }
        let overflow = len - max_chars;
        let longest_idx = body
            .iter()
            .enumerate()
            .max_by_key(|(_, l)| l.text.chars().count())
            .map(|(i, _)| i);
        let Some(idx) = longest_idx else {
            break;
        };
        let cur_chars = body[idx].text.chars().count();
        if cur_chars <= MIN_ITEM_CHARS {
            break;
        }
        let target_len = cur_chars.saturating_sub(overflow).max(MIN_ITEM_CHARS);
        body[idx].text = clip(&body[idx].text, target_len);
    }
    while render(&body).chars().count() > max_chars && body.len() > 1 {
        if let Some((idx, _)) = body.iter().enumerate().min_by_key(|(_, l)| l.priority) {
            body.remove(idx);
        } else {
            break;
        }
    }

    let packet = scrub_secrets_default(&render(&body));
    if packet.chars().count() <= max_chars {
        Ok(packet)
    } else {
        Ok(truncate_with_ellipsis(&packet, max_chars, "…"))
    }
}

// ---- native summaries ------------------------------------------------------------------

fn clean(val: Option<&Value>) -> Option<String> {
    let s = val?.as_str()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

pub fn grok_summary(record: &SessionRecord) -> NativeSummary {
    let Some(parent) = record.source_path.parent() else {
        return NativeSummary::default();
    };
    let Ok(raw) = fs::read_to_string(parent.join("summary.json")) else {
        return NativeSummary::default();
    };
    let Ok(loaded) = serde_json::from_str::<Value>(&raw) else {
        return NativeSummary::default();
    };
    let Some(obj) = loaded.as_object() else {
        return NativeSummary::default();
    };
    let title = clean(obj.get("generated_title"));
    let summary = clean(obj.get("session_summary"));
    let last_turn = clean(obj.get("last_turn_summary"));
    let effective_title = title.clone().or_else(|| summary.clone());
    let effective_summary = if summary == title { None } else { summary };
    NativeSummary {
        title: effective_title,
        summary: effective_summary,
        last_turn,
        origin: Some("grok summary.json".to_string()),
    }
}

/// Find the highest-numbered `state_*.sqlite` directly under `directory`.
/// Numeric suffixes (`state_5.sqlite`) rank above non-numeric suffixes, tie-broken by mtime.
pub fn latest_codex_state_db(directory: &Path) -> Option<std::path::PathBuf> {
    let entries = fs::read_dir(directory).ok()?;
    let mut matches: Vec<(Option<u64>, i64, std::path::PathBuf)> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if let Some(rest) = name.strip_prefix("state_").and_then(|s| s.strip_suffix(".sqlite")) {
            let num: Option<u64> = if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                rest.parse().ok()
            } else {
                None
            };
            let (_, mtime_ns) = crate::timestamps::file_size_and_mtime_ns(&p);
            matches.push((num, mtime_ns, p));
        }
    }
    matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| b.2.cmp(&a.2)));
    matches.into_iter().next().map(|(_, _, p)| p)
}

pub fn codex_summary(record: &SessionRecord) -> NativeSummary {
    for directory in record.source_path.ancestors().skip(1).take(6) {
        let Some(db) = latest_codex_state_db(directory) else {
            continue;
        };
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let Ok(conn) = Connection::open_with_flags(&db, flags) else {
            return NativeSummary::default();
        };
        let _ = conn.execute_batch("PRAGMA query_only=1;");
        let columns: Vec<String> = {
            let Ok(mut stmt) = conn.prepare("PRAGMA table_info(threads)") else {
                return NativeSummary::default();
            };
            let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
                return NativeSummary::default();
            };
            rows.flatten().collect()
        };
        let wanted: Vec<&str> = ["name", "title", "first_user_message"]
            .into_iter()
            .filter(|c| columns.iter().any(|col| col == c))
            .collect();
        if wanted.is_empty() {
            return NativeSummary::default();
        }
        let sql = format!("SELECT {} FROM threads WHERE id=?", wanted.join(", "));
        let row_vals: Option<Vec<Option<String>>> = conn
            .query_row(&sql, params![record.session_id], |row| {
                let mut out = Vec::with_capacity(wanted.len());
                for i in 0..wanted.len() {
                    out.push(row.get::<_, Option<String>>(i)?);
                }
                Ok(out)
            })
            .ok();
        let Some(vals) = row_vals else {
            return NativeSummary::default();
        };
        let mut map: HashMap<&str, String> = HashMap::new();
        for (col, val) in wanted.into_iter().zip(vals) {
            if let Some(s) = val {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    map.insert(col, trimmed.to_string());
                }
            }
        }
        let mut title = map.remove("title");
        let first = map.remove("first_user_message");
        if let (Some(ref t), Some(ref f)) = (&title, &first) {
            if f.starts_with(t.as_str()) {
                title = None;
            }
        }
        return NativeSummary {
            title: map.remove("name").or(title),
            summary: None,
            last_turn: None,
            origin: Some("codex threads".to_string()),
        };
    }
    NativeSummary::default()
}

pub fn claude_summary(record: &SessionRecord) -> NativeSummary {
    let Ok(content) = fs::read_to_string(&record.source_path) else {
        return NativeSummary::default();
    };
    let mut title: Option<String> = None;
    let mut summary: Option<String> = None;
    for line in content.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(event) = val.as_object() else {
            continue;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("custom-title") => {
                if let Some(t) = clean(event.get("customTitle")) {
                    title = Some(t);
                }
            }
            Some("ai-title") => {
                if title.is_none() {
                    title = clean(event.get("aiTitle"));
                }
            }
            Some("user") if event.get("isCompactSummary") == Some(&Value::Bool(true)) => {
                if let Some(msg) = event.get("message").and_then(Value::as_object) {
                    if let Some(c) = msg.get("content") {
                        let text = extract_content_text(c);
                        if !text.is_empty() {
                            summary = Some(text);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    NativeSummary {
        title,
        summary,
        last_turn: None,
        origin: Some("claude compact summary".to_string()),
    }
}

pub fn muse_summary(record: &SessionRecord) -> NativeSummary {
    let Ok(content) = fs::read_to_string(&record.source_path) else {
        return NativeSummary::default();
    };
    let mut name: Option<String> = None;
    for line in content.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(event) = val.as_object() else {
            continue;
        };
        if event.get("payload_type").and_then(Value::as_str) == Some("session.name.changed") {
            if let Some(payload) = event.get("payload").and_then(Value::as_object) {
                if let Some(n) = clean(payload.get("new_name")) {
                    name = Some(n);
                }
            }
        }
    }
    NativeSummary {
        title: name,
        summary: None,
        last_turn: None,
        origin: Some("muse session name".to_string()),
    }
}

fn extract_content_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.trim().to_string(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(t) = item
                    .as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(Value::as_str)
                {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// Read the native summary for `record`, checking optional caller-supplied readers first
/// (e.g. `antigravity`, `cursor` wired from `s2m-adapters`).
pub fn native_summary(
    record: &SessionRecord,
    extra_readers: Option<&HashMap<String, SummaryReader>>,
) -> NativeSummary {
    if let Some(reader) = extra_readers.and_then(|m| m.get(&record.tool)) {
        return reader(record);
    }
    match record.tool.as_str() {
        "grok" => grok_summary(record),
        "codex" => codex_summary(record),
        "claude" | "claude-desktop" => claude_summary(record),
        "muse" => muse_summary(record),
        _ => NativeSummary::default(),
    }
}

pub fn find_message<'a>(record: &'a SessionRecord, locator: &str) -> Option<&'a SessionMessage> {
    record
        .messages
        .iter()
        .find(|m| message_locator(m) == locator)
}

/// Parse `<tool>:<session id>#<locator>` into `(tool, session_id, locator)`.
pub fn parse_reference(reference: &str) -> anyhow::Result<(String, String, String)> {
    let cleaned = reference.trim().trim_start_matches('[').trim_end_matches(']');
    let Some((key, locator)) = cleaned.split_once('#') else {
        anyhow::bail!("reference must look like <tool>:<session id>#<locator>");
    };
    let Some((tool, session_id)) = key.split_once(':') else {
        anyhow::bail!("reference must look like <tool>:<session id>#<locator>");
    };
    if tool.is_empty() || session_id.is_empty() || locator.is_empty() {
        anyhow::bail!("reference must look like <tool>:<session id>#<locator>");
    }
    Ok((tool.to_string(), session_id.to_string(), locator.to_string()))
}
