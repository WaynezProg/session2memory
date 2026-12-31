//! Bridge implementations connecting `s2m-adapters`, `s2m-state`, and `s2m-auto`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use s2m_adapters::{
    conversation_info, AntigravityAdapter, ClaudeAdapter, CodexAdapter, CursorAdapter,
    CursorCliAdapter, GrokAdapter, MuseAdapter, OpenClawNativeAdapter, PipelineAdapter,
};
use s2m_auto::scan::{ScanObservation, ScanProvider, ScanRegistry, ScanReport, ScanSources};
use s2m_auto::scope::{forced_reader_lookup, openclaw_roots, plugin_session_owner, Reader};
use s2m_auto::{AutoStore, FileCopySink};
use s2m_core::models::{path_to_posix, truncate_chars, SessionRecord, SourceHome};
use s2m_core::workspace::resolve_non_strict;
use s2m_state::session_start::{Candidate, HookConfig};
use s2m_state::{StateStore, SCHEMA_SQL};
use walkdir::WalkDir;

/// Initialize the `s2m-state` tables inside `s2m-auto`'s shared SQLite database.
pub fn init_state_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA_SQL)?;
    Ok(())
}

/// Lazy `StateStore` wrapper shared by `ScanRegistry` and `FileCopySink` so the DB is
/// only opened AFTER `run_auto` has acquired `.lock` and initialized the schema.
pub struct LazyStateStore {
    db_path: PathBuf,
    output_dir: PathBuf,
    inner: std::cell::RefCell<Option<StateStore>>,
}

impl LazyStateStore {
    pub fn new(db_path: PathBuf, output_dir: PathBuf) -> Self {
        Self {
            db_path,
            output_dir,
            inner: std::cell::RefCell::new(None),
        }
    }

    fn with_store<T>(&self, f: impl FnOnce(&StateStore) -> Result<T>) -> Result<T> {
        let mut slot = self.inner.borrow_mut();
        if slot.is_none() {
            *slot = Some(StateStore::open(&self.db_path, Some(&self.output_dir))?);
        }
        match slot.as_ref() {
            Some(store) => f(store),
            None => anyhow::bail!("state store unavailable"),
        }
    }
}

/// Adapts `LazyStateStore`'s `SourceRegistry` to `s2m_auto::scan::ScanRegistry`.
pub struct StateScanRegistry<'a> {
    store: &'a LazyStateStore,
}

impl<'a> StateScanRegistry<'a> {
    pub fn new(store: &'a LazyStateStore) -> Self {
        Self { store }
    }
}

impl ScanRegistry for StateScanRegistry<'_> {
    fn register_home(&mut self, home: &SourceHome) -> Result<()> {
        self.store.with_store(|s| {
            s.sources().register_home(home)?;
            Ok(())
        })
    }

    fn observe(
        &mut self,
        record: &SessionRecord,
        workspace_id: Option<&str>,
    ) -> Result<ScanObservation> {
        self.store.with_store(|s| {
            let obs = s.sources().observe(record, workspace_id)?;
            Ok(ScanObservation {
                reason: obs.reason.as_str().to_string(),
                has_new_content: obs.has_new_content(),
                version_no: obs.version_no,
            })
        })
    }
}

/// Read-only in-memory `ScanRegistry` used during `auto run --dry-run`.
///
/// Seeds existing `sources`, `source_versions`, and `source_locations` read-only from
/// `session2memory.db` (when present) without ever creating directories or writing to disk.
pub struct DryRunScanRegistry {
    latest_version: std::collections::HashMap<String, i64>,
    digest_version: std::collections::HashMap<(String, String), i64>,
    seen_locations: HashSet<(String, String, String)>,
    latest_locations: HashSet<(String, String, i64)>,
}

impl DryRunScanRegistry {
    pub fn from_db_read_only(db_path: &Path) -> Self {
        let mut reg = Self {
            latest_version: std::collections::HashMap::new(),
            digest_version: std::collections::HashMap::new(),
            seen_locations: HashSet::new(),
            latest_locations: HashSet::new(),
        };
        if !db_path.is_file() {
            return reg;
        }
        let Ok(conn) = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return reg;
        };
        let _ = conn.execute_batch("PRAGMA query_only=1;");
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));

        if let Ok(mut stmt) = conn.prepare("SELECT source_key, version_no FROM sources") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                for (k, v) in rows.filter_map(Result::ok) {
                    reg.latest_version.insert(k, v);
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT source_key, content_digest, version_no FROM source_versions",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            }) {
                for (k, d, v) in rows.filter_map(Result::ok) {
                    reg.digest_version.insert((k, d), v);
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT source_key, path, content_digest, version_no FROM source_locations",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            }) {
                for (k, p, d, v) in rows.filter_map(Result::ok) {
                    reg.seen_locations.insert((k.clone(), p.clone(), d));
                    reg.latest_locations.insert((k, p, v));
                }
            }
        }
        reg
    }
}

impl ScanRegistry for DryRunScanRegistry {
    fn register_home(&mut self, _home: &SourceHome) -> Result<()> {
        Ok(())
    }

    fn observe(
        &mut self,
        record: &SessionRecord,
        _workspace_id: Option<&str>,
    ) -> Result<ScanObservation> {
        let content_digest = record
            .content_digest
            .as_deref()
            .filter(|d| !d.is_empty())
            .ok_or_else(|| anyhow::anyhow!("observe() requires content_digest"))?;
        let key = record.source_key();
        let source_posix = path_to_posix(&record.source_path);
        let Some(&latest) = self.latest_version.get(&key) else {
            self.latest_version.insert(key.clone(), 1);
            self.digest_version
                .insert((key.clone(), content_digest.to_string()), 1);
            self.seen_locations
                .insert((key.clone(), source_posix.clone(), content_digest.to_string()));
            self.latest_locations.insert((key, source_posix, 1));
            return Ok(ScanObservation {
                reason: "first-seen".to_string(),
                has_new_content: true,
                version_no: 1,
            });
        };

        if let Some(&known_version) = self
            .digest_version
            .get(&(key.clone(), content_digest.to_string()))
        {
            let seen_here = self.seen_locations.contains(&(
                key.clone(),
                source_posix.clone(),
                content_digest.to_string(),
            ));
            let held_latest =
                self.latest_locations
                    .contains(&(key.clone(), source_posix.clone(), latest));
            if !seen_here && held_latest && known_version != latest {
                let vno = latest + 1;
                self.latest_version.insert(key.clone(), vno);
                self.digest_version
                    .insert((key.clone(), content_digest.to_string()), vno);
                self.seen_locations
                    .insert((key.clone(), source_posix.clone(), content_digest.to_string()));
                self.latest_locations.insert((key, source_posix, vno));
                return Ok(ScanObservation {
                    reason: "rewrite".to_string(),
                    has_new_content: true,
                    version_no: vno,
                });
            }
            return Ok(ScanObservation {
                reason: if seen_here { "unchanged" } else { "alias" }.to_string(),
                has_new_content: false,
                version_no: known_version,
            });
        }

        let vno = latest + 1;
        self.latest_version.insert(key.clone(), vno);
        self.digest_version
            .insert((key.clone(), content_digest.to_string()), vno);
        self.seen_locations
            .insert((key.clone(), source_posix.clone(), content_digest.to_string()));
        self.latest_locations.insert((key, source_posix, vno));
        Ok(ScanObservation {
            reason: "append".to_string(),
            has_new_content: true,
            version_no: vno,
        })
    }
}

/// Adapts `LazyStateStore`'s `SourceRegistry` to `s2m_auto::files::FileCopySink`.
pub struct StateFileCopySink<'a> {
    store: &'a LazyStateStore,
}

impl<'a> StateFileCopySink<'a> {
    pub fn new(store: &'a LazyStateStore) -> Self {
        Self { store }
    }
}

impl FileCopySink for StateFileCopySink<'_> {
    fn add_copy(&mut self, original: &Path, copy: &Path, original_gone: bool) -> Result<()> {
        self.store.with_store(|s| {
            s.sources().add_copy(original, copy, original_gone)?;
            Ok(())
        })
    }
}

/// Concrete `ScanProvider` backed by `s2m-adapters`.
pub struct AdapterScanProvider;

fn file_mtime_secs(path: &Path) -> Option<f64> {
    path.metadata()
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

fn file_mtime_ns(path: &Path) -> i64 {
    let Ok(meta) = path.metadata() else {
        return 0;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec())
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
            .unwrap_or(0)
    }
}

fn read_with_quarantine<F>(
    path: &Path,
    bad_files: &std::collections::HashMap<String, i64>,
    report: &mut ScanReport,
    read_fn: F,
) -> Option<SessionRecord>
where
    F: FnOnce(&Path) -> Result<SessionRecord>,
{
    let posix = path_to_posix(path);
    let mtime_ns = file_mtime_ns(path);
    if bad_files.get(&posix) == Some(&mtime_ns) {
        report.record_quarantined();
        return None;
    }
    match read_fn(path) {
        Ok(rec) => {
            if bad_files.contains_key(&posix) {
                report.record_recovered(path);
            }
            Some(rec)
        }
        Err(err) => {
            report.record_read_error(path, mtime_ns, &err.to_string());
            None
        }
    }
}

fn dir_store_changed(store_db: &Path) -> f64 {
    let mut best = file_mtime_secs(store_db).unwrap_or(0.0);
    if let Some(parent) = store_db.parent() {
        for suffix in ["store.db-wal", "store.db-shm"] {
            if let Some(t) = file_mtime_secs(&parent.join(suffix)) {
                if t > best {
                    best = t;
                }
            }
        }
    }
    best
}

fn is_codex_rollout(name: &str) -> bool {
    name.starts_with("rollout-")
        && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst") || name.ends_with(".jsonl.zstd"))
}

fn recent_files(
    paths: Vec<PathBuf>,
    cutoff: f64,
    max_bytes: u64,
    report: &mut ScanReport,
    changed: fn(&Path) -> f64,
) -> Vec<PathBuf> {
    let mut keep = Vec::new();
    for path in paths {
        let Ok(meta) = path.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if changed(&path) < cutoff {
            continue;
        }
        report.files_seen += 1;
        if meta.len() > max_bytes {
            report.files_skipped_large += 1;
            continue;
        }
        keep.push(path);
    }
    keep
}

fn default_changed(path: &Path) -> f64 {
    file_mtime_secs(path).unwrap_or(0.0)
}

fn walk_matching(root: &Path, pred: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if pred(path) {
            out.push(path.to_path_buf());
        }
    }
    out
}

fn cursor_chat_sessions(root: Option<&Path>) -> HashSet<String> {
    let Some(root) = root.filter(|r| r.is_dir()) else {
        return HashSet::new();
    };
    walk_matching(root, |p| {
        p.file_name().and_then(|n| n.to_str()) == Some("store.db")
    })
    .into_iter()
    .filter_map(|p| p.parent()?.file_name().map(|n| n.to_string_lossy().into_owned()))
    .collect()
}

impl ScanProvider for AdapterScanProvider {
    fn collect_records(
        &self,
        sources: &ScanSources,
        since: DateTime<Utc>,
        max_bytes: u64,
        report: &mut ScanReport,
    ) -> Vec<SessionRecord> {
        let empty = std::collections::HashMap::new();
        self.collect_records_with_quarantine(sources, since, max_bytes, &empty, report)
    }

    fn collect_records_with_quarantine(
        &self,
        sources: &ScanSources,
        since: DateTime<Utc>,
        max_bytes: u64,
        bad_files: &std::collections::HashMap<String, i64>,
        report: &mut ScanReport,
    ) -> Vec<SessionRecord> {
        let cutoff = since.timestamp() as f64;
        let mut records = Vec::new();

        for home in &sources.codex_homes {
            if !home.root.is_dir() {
                continue;
            }
            let adapter = CodexAdapter::with_homes(&home.root, vec![home.clone()]);
            let paths = walk_matching(&home.root, |p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_codex_rollout)
            });
            for path in recent_files(paths, cutoff, max_bytes, report, default_changed) {
                if let Some(rec) =
                    read_with_quarantine(&path, bad_files, report, |p| adapter.read_file(p, Some(home)))
                {
                    records.push(rec);
                }
            }
        }

        if let Some(ref root) = sources.claude_root.as_ref().filter(|r| r.is_dir()) {
            let adapter = ClaudeAdapter::new(root);
            let paths = walk_matching(root, |p| {
                if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    return false;
                }
                p.strip_prefix(root)
                    .ok()
                    .is_some_and(|r| r.components().count() == 2)
            });
            for path in recent_files(paths, cutoff, max_bytes, report, default_changed) {
                if let Some(rec) =
                    read_with_quarantine(&path, bad_files, report, |p| adapter.read_file(p))
                {
                    records.push(rec);
                }
            }
        }

        if let Some(ref root) = sources.grok_root.as_ref().filter(|r| r.is_dir()) {
            let adapter = GrokAdapter::new(root);
            let paths = walk_matching(root, |p| {
                p.file_name().and_then(|n| n.to_str()) == Some("chat_history.jsonl")
            });
            for path in recent_files(paths, cutoff, max_bytes, report, default_changed) {
                if let Some(rec) =
                    read_with_quarantine(&path, bad_files, report, |p| adapter.read_file(p))
                {
                    records.push(rec);
                }
            }
        }

        if let Some(ref root) = sources.muse_root.as_ref().filter(|r| r.is_dir()) {
            let adapter = MuseAdapter::new(root);
            let paths = walk_matching(root, |p| {
                if p.file_name().and_then(|n| n.to_str()) != Some("session.jsonl") {
                    return false;
                }
                let Ok(rel) = p.strip_prefix(root) else {
                    return false;
                };
                let parts: Vec<_> = rel.components().collect();
                parts.len() == 5
                    && !parts
                        .iter()
                        .take(4)
                        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
            });
            for path in recent_files(paths, cutoff, max_bytes, report, default_changed) {
                if let Some(rec) =
                    read_with_quarantine(&path, bad_files, report, |p| adapter.read_file(p))
                {
                    records.push(rec);
                }
            }
        }

        if let Some(ref root) = sources.antigravity_root.as_ref().filter(|r| r.is_dir()) {
            let adapter = AntigravityAdapter::new(root);
            let paths = walk_matching(root, |p| {
                p.file_name().and_then(|n| n.to_str()) == Some("transcript_full.jsonl")
            });
            for path in recent_files(paths, cutoff, max_bytes, report, default_changed) {
                if let Some(rec) =
                    read_with_quarantine(&path, bad_files, report, |p| adapter.read_file(p))
                {
                    records.push(rec);
                }
            }
        }

        if let Some(ref root) = sources.cursor_root.as_ref().filter(|r| r.is_dir()) {
            let adapter = CursorAdapter::new(root);
            let paths = walk_matching(root, |p| {
                p.file_name().and_then(|n| n.to_str()) == Some("store.db")
            });
            for path in recent_files(paths, cutoff, max_bytes, report, dir_store_changed) {
                if let Some(rec) =
                    read_with_quarantine(&path, bad_files, report, |p| adapter.read_file(p))
                {
                    records.push(rec);
                }
            }
        }

        if let Some(ref root) = sources.cursor_cli_root.as_ref().filter(|r| r.is_dir()) {
            let adapter = CursorCliAdapter::new(root);
            let in_chat_store = cursor_chat_sessions(sources.cursor_root.as_deref());
            let paths = walk_matching(root, |p| {
                if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    return false;
                }
                if !p.components().any(|c| c.as_os_str() == "agent-transcripts") {
                    return false;
                }
                let stem = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                !in_chat_store.contains(&stem)
            });
            for path in recent_files(paths, cutoff, max_bytes, report, default_changed) {
                if let Some(rec) =
                    read_with_quarantine(&path, bad_files, report, |p| adapter.read_file(p))
                {
                    records.push(rec);
                }
            }
        }

        if let Some(ref root) = sources.openclaw_agents_root.as_ref().filter(|r| r.is_dir()) {
            let native = OpenClawNativeAdapter::new(root);
            let cutoff_ms = (cutoff * 1000.0) as i64;
            for (agent, db_path) in native.databases() {
                let db_posix = path_to_posix(&db_path);
                let db_mtime = file_mtime_ns(&db_path);
                if bad_files.get(&db_posix) == Some(&db_mtime) {
                    report.record_quarantined();
                    continue;
                }
                let conn = match Connection::open_with_flags(
                    &db_path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    Ok(c) => c,
                    Err(err) => {
                        report.record_read_error(&db_path, db_mtime, &err.to_string());
                        continue;
                    }
                };
                let _ = conn.execute_batch("PRAGMA query_only=1;");
                let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
                let rows: Vec<String> = match conn.prepare(
                    "SELECT session_id FROM session_windows \
                     WHERE COALESCE(transcript_updated_at, created_at) >= ?",
                ) {
                    Ok(mut stmt) => match stmt.query_map([cutoff_ms], |r| r.get::<_, String>(0)) {
                        Ok(iter) => iter.filter_map(Result::ok).collect(),
                        Err(err) => {
                            report.record_read_error(&db_path, db_mtime, &err.to_string());
                            continue;
                        }
                    },
                    Err(err) => {
                        report.record_read_error(&db_path, db_mtime, &err.to_string());
                        continue;
                    }
                };
                if bad_files.contains_key(&db_posix) {
                    report.record_recovered(&db_path);
                }
                for native_id in rows {
                    let key_path = PathBuf::from(format!("{}#{agent}/{native_id}", db_path.display()));
                    let key_posix = path_to_posix(&key_path);
                    if bad_files.get(&key_posix) == Some(&db_mtime) {
                        report.record_quarantined();
                        continue;
                    }
                    report.files_seen += 1;
                    match native.read_session(&db_path, &format!("{agent}/{native_id}")) {
                        Ok(Some(rec)) => {
                            if bad_files.contains_key(&key_posix) {
                                report.record_recovered(&key_path);
                            }
                            records.push(rec);
                        }
                        Ok(None) => {
                            if bad_files.contains_key(&key_posix) {
                                report.record_recovered(&key_path);
                            }
                        }
                        Err(err) => {
                            report.record_read_error(&key_path, db_mtime, &err.to_string());
                        }
                    }
                }
            }
        }

        records
    }

    fn antigravity_workspace(&self, root: &Path, session_id: &str) -> Option<PathBuf> {
        conversation_info(root, session_id).workspace
    }
}

/// Callback for `session-start-hook`: resolve OpenClaw agent workspace if the caller is restricted.
pub fn resolve_openclaw_workspace(
    env: &BTreeMap<String, String>,
    cwd: &Path,
    openclaw_state_dir: &Path,
) -> Option<PathBuf> {
    let forced = forced_reader_lookup(|k| env.get(k).map(String::as_str), cwd, openclaw_state_dir)?;
    if forced != Reader::Openclaw {
        return None;
    }
    let roots = openclaw_roots(openclaw_state_dir);
    Some(plugin_session_owner(cwd, &roots).unwrap_or_else(|| resolve_non_strict(cwd)))
}

/// Callback for `session-start-hook`: render distilled project memory from `AutoStore` read-only.
/// Matches `src/session2memory/session_start.py::render_project_memory`.
pub fn render_project_memory(
    config: &HookConfig,
    workspace: &Path,
    budget: usize,
    is_openclaw: bool,
) -> Option<String> {
    fn kind_label(k: &str) -> &str {
        match k {
            "decision" => "決定",
            "fact" => "事實",
            "pitfall" => "坑",
            "procedure" => "做法",
            "preference" => "偏好",
            other => other,
        }
    }

    let db_path = config.auto_db.as_deref()?;
    let opened = AutoStore::open_read_only(db_path).ok()??;
    let project = path_to_posix(&resolve_non_strict(workspace));
    let reader = if is_openclaw {
        Reader::Openclaw
    } else {
        Reader::Coding
    };
    let topic_ids = opened.workspace_topics(&project, reader).unwrap_or_default();
    let per_topic: Vec<Vec<s2m_auto::MemoryRow>> = topic_ids
        .iter()
        .map(|tid| {
            let filter = [tid.clone()];
            opened
                .memories(
                    None,
                    Some("active"),
                    reader,
                    config.project_memory_items,
                    Some(&filter),
                )
                .unwrap_or_default()
        })
        .collect();
    let mut filed = Vec::new();
    for index in 0..config.project_memory_items {
        for rows in &per_topic {
            if let Some(row) = rows.get(index) {
                filed.push(row.clone());
            }
        }
    }
    let unfiled: Vec<s2m_auto::MemoryRow> = opened
        .memories(
            Some(&project),
            Some("active"),
            reader,
            config.project_memory_items,
            None,
        )
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.topic_id.is_none())
        .collect();
    let all_topics = opened.topics(reader, None).unwrap_or_default();
    let names: std::collections::HashMap<String, String> = all_topics
        .iter()
        .map(|t| (t.topic_id.clone(), t.name.clone()))
        .collect();

    let mut memories = Vec::new();
    let has_filed = !filed.is_empty();
    memories.extend(filed);
    memories.extend(unfiled);
    memories.truncate(config.project_memory_items);

    if memories.is_empty() {
        if is_openclaw {
            return None;
        }
        let active_topics: Vec<_> = all_topics
            .into_iter()
            .filter(|t| t.scope == "coding" && t.active > 0)
            .collect();
        if active_topics.is_empty() {
            return None;
        }
        let mut lines = vec![
            "## 過去 Session 整理的記憶主題（用 `session2memory auto topics <名稱>` 讀取，或 `auto search <關鍵字>` 搜尋）"
                .to_string(),
        ];
        for topic in active_topics {
            let about = match topic.description.as_deref() {
                Some(d) if !d.is_empty() => format!("：{d}"),
                _ => String::new(),
            };
            let line = format!("- {}（{} 筆）{about}", topic.name, topic.active);
            let candidate_len = lines.iter().map(|l| l.chars().count() + 1).sum::<usize>()
                + line.chars().count();
            if candidate_len > budget {
                break;
            }
            lines.push(line);
        }
        return (lines.len() > 1).then(|| lines.join("\n"));
    }

    let heading = if has_filed {
        let shown: Vec<&str> = topic_ids
            .iter()
            .filter_map(|id| names.get(id).map(String::as_str))
            .take(6)
            .collect();
        format!(
            "## 相關主題的記憶（{}；由過去的 Session 整理；其他主題用 `session2memory auto topics` 列出，或用 `session2memory auto search <關鍵字>` 搜尋）",
            shown.join("、")
        )
    } else {
        "## 這個專案的記憶（由過去的 Session 整理；需要更多用 `session2memory auto search <關鍵字>`）"
            .to_string()
    };
    let mut lines = vec![heading];
    for row in memories {
        let base_tag = kind_label(&row.kind);
        let tag = if has_filed {
            if let Some(name) = row.topic_id.as_ref().and_then(|id| names.get(id)) {
                format!("{base_tag}｜{name}")
            } else {
                base_tag.to_string()
            }
        } else {
            base_tag.to_string()
        };
        let snippet = truncate_chars(&row.text, 200);
        let line = format!("- [{tag}] {snippet}");
        let next_len = lines.iter().map(|l| l.chars().count() + 1).sum::<usize>()
            + line.chars().count();
        if next_len > budget {
            break;
        }
        lines.push(line);
    }
    (lines.len() > 1).then(|| lines.join("\n"))
}

/// Direct 2-level discovery for Cursor chat stores (`<root>/<ws_hash>/<sid>/store.db`),
/// avoiding unbounded `WalkDir` traversal and filtering by `mtime >= min_recency`.
pub fn discover_cursor_recent(root: &Path, min_recency: f64) -> Vec<(PathBuf, f64, u64)> {
    let mut recent = Vec::new();
    let Ok(ws_entries) = std::fs::read_dir(root) else {
        return recent;
    };
    for ws_entry in ws_entries.flatten() {
        let ws_path = ws_entry.path();
        if !ws_path.is_dir() {
            continue;
        }
        let Ok(sid_entries) = std::fs::read_dir(&ws_path) else {
            continue;
        };
        for sid_entry in sid_entries.flatten() {
            let store_db = sid_entry.path().join("store.db");
            let Ok(meta) = store_db.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let recency = dir_store_changed(&store_db);
            if recency < min_recency {
                continue;
            }
            recent.push((store_db, recency, meta.len()));
        }
    }
    recent.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    recent
}

/// Direct discovery for Cursor CLI transcripts (`<root>/<project>/agent-transcripts/*.jsonl`
/// and `<root>/<project>/agent-transcripts/<sid>/*.jsonl`), avoiding `WalkDir` into unrelated
/// folders (`terminals/`, `mcps/`, etc.) and filtering by `mtime >= min_recency`.
pub fn discover_cursor_cli_recent(root: &Path, min_recency: f64) -> Vec<(PathBuf, f64, u64)> {
    let mut recent = Vec::new();
    let Ok(project_entries) = std::fs::read_dir(root) else {
        return recent;
    };
    for proj_entry in project_entries.flatten() {
        let transcripts_dir = proj_entry.path().join("agent-transcripts");
        let Ok(entries) = std::fs::read_dir(&transcripts_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_file() {
                if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    if let Ok(meta) = path.metadata() {
                        if let Some(recency) = file_mtime_secs(&path) {
                            if recency >= min_recency {
                                recent.push((path, recency, meta.len()));
                            }
                        }
                    }
                }
            } else if ft.is_dir() {
                let Ok(nested) = std::fs::read_dir(&path) else {
                    continue;
                };
                for sub in nested.flatten() {
                    let sub_path = sub.path();
                    if sub_path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                        continue;
                    }
                    let Ok(meta) = sub_path.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    if let Some(recency) = file_mtime_secs(&sub_path) {
                        if recency >= min_recency {
                            recent.push((sub_path, recency, meta.len()));
                        }
                    }
                }
            }
        }
    }
    recent.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    recent
}

fn parse_ascii_digits_u32(s: &str, expected_len: usize) -> Option<u32> {
    if s.len() != expected_len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

/// Depth-pruned discovery for Muse sessions (`<root>/YYYY/MM/DD/<sid>/session.jsonl`).
/// Skips dotfiles in the first 4 components and prunes date directories strictly older than
/// `(min_recency - 48h)` to safely cover timezone offsets and year boundaries.
pub fn discover_muse_recent(root: &Path, min_recency: f64) -> Vec<(PathBuf, f64, u64)> {
    use chrono::Datelike;

    let cutoff_date = if min_recency > 0.0 {
        DateTime::<Utc>::from_timestamp(min_recency as i64, 0)
            .map(|dt| (dt - chrono::Duration::hours(48)).date_naive())
    } else {
        None
    };

    let mut recent = Vec::new();
    let Ok(year_entries) = std::fs::read_dir(root) else {
        return recent;
    };
    for y_entry in year_entries.flatten() {
        let y_name = y_entry.file_name();
        let y_str = y_name.to_string_lossy();
        if y_str.starts_with('.') {
            continue;
        }
        let y_path = y_entry.path();
        if !y_path.is_dir() {
            continue;
        }
        let parsed_year = parse_ascii_digits_u32(&y_str, 4).map(|y| y as i32);
        if let (Some(y), Some(cutoff)) = (parsed_year, cutoff_date) {
            if y < cutoff.year() {
                continue;
            }
        }
        let Ok(month_entries) = std::fs::read_dir(&y_path) else {
            continue;
        };
        for m_entry in month_entries.flatten() {
            let m_name = m_entry.file_name();
            let m_str = m_name.to_string_lossy();
            if m_str.starts_with('.') {
                continue;
            }
            let m_path = m_entry.path();
            if !m_path.is_dir() {
                continue;
            }
            let parsed_month = parse_ascii_digits_u32(&m_str, 2);
            if let (Some(y), Some(m), Some(cutoff)) = (parsed_year, parsed_month, cutoff_date) {
                if (y, m) < (cutoff.year(), cutoff.month()) {
                    continue;
                }
            }
            let Ok(day_entries) = std::fs::read_dir(&m_path) else {
                continue;
            };
            for d_entry in day_entries.flatten() {
                let d_name = d_entry.file_name();
                let d_str = d_name.to_string_lossy();
                if d_str.starts_with('.') {
                    continue;
                }
                let d_path = d_entry.path();
                if !d_path.is_dir() {
                    continue;
                }
                let parsed_day = parse_ascii_digits_u32(&d_str, 2);
                if let (Some(y), Some(m), Some(d), Some(cutoff)) =
                    (parsed_year, parsed_month, parsed_day, cutoff_date)
                {
                    if let Some(dir_date) = chrono::NaiveDate::from_ymd_opt(y, m, d) {
                        if dir_date < cutoff {
                            continue;
                        }
                    }
                }
                let Ok(sid_entries) = std::fs::read_dir(&d_path) else {
                    continue;
                };
                for s_entry in sid_entries.flatten() {
                    let s_name = s_entry.file_name();
                    if s_name.to_string_lossy().starts_with('.') {
                        continue;
                    }
                    let session_file = s_entry.path().join("session.jsonl");
                    let Ok(meta) = session_file.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    if let Some(recency) = file_mtime_secs(&session_file) {
                        if recency >= min_recency {
                            recent.push((session_file, recency, meta.len()));
                        }
                    }
                }
            }
        }
    }
    recent.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    recent
}

/// Callback for `session-start-hook`: find extra recent candidates matching Python's
/// `antigravity` indexed lookup plus `OPENING_FINDERS` (`cursor`, `cursor-cli`, `muse`),
/// running all four concurrently via `std::thread::scope` with depth-pruned `read_dir`
/// and `mtime >= min_recency` filtering BEFORE opening or parsing any file.
/// (`claude`, `codex`, and `grok` are already scanned in `s2m_state::session_start::previous_sessions`.)
pub fn find_extra_hook_candidates(
    session_roots: &BTreeMap<String, PathBuf>,
    workspace: &Path,
    min_recency: f64,
) -> Vec<Candidate> {
    let target_ws = resolve_non_strict(workspace);
    let matches_ws = |record: &SessionRecord| -> bool {
        let Some(cwd) = record.cwd.as_ref() else {
            return false;
        };
        resolve_non_strict(cwd) == target_ws
    };
    let max_bytes = s2m_state::session_start::MAX_PARSE_BYTES;

    let (ag_res, cur_res, cli_res, muse_res) = std::thread::scope(|scope| {
        let ag_handle = scope.spawn(|| {
            let mut local = Vec::new();
            if let Some(root) = session_roots.get("antigravity").filter(|r| r.exists()) {
                for session_id in s2m_adapters::conversations_of(root, workspace, 8) {
                    let path = s2m_adapters::transcript_path(root, &session_id);
                    let Ok(meta) = path.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let recency = file_mtime_secs(&path).unwrap_or(0.0);
                    if recency < min_recency {
                        continue;
                    }
                    local.push(Candidate {
                        tool: "antigravity".to_string(),
                        session_id,
                        path,
                        recency,
                        size: meta.len(),
                        record: None,
                    });
                }
            }
            local
        });

        let cur_handle = scope.spawn(|| {
            let mut local = Vec::new();
            if let Some(root) = session_roots.get("cursor").filter(|r| r.is_dir()) {
                let adapter = CursorAdapter::new(root);
                let mut matched = 0usize;
                for (path, recency, size) in discover_cursor_recent(root, min_recency)
                    .into_iter()
                    .filter(|(_, _, sz)| *sz <= max_bytes)
                    .take(s2m_state::session_start::MAX_OPENED_SESSIONS)
                {
                    if matched >= 4 {
                        break;
                    }
                    if let Ok(record) = adapter.read_file(&path) {
                        if matches_ws(&record) {
                            local.push(Candidate {
                                tool: record.tool.clone(),
                                session_id: record.session_id.clone(),
                                path,
                                recency,
                                size,
                                record: Some(record),
                            });
                            matched += 1;
                        }
                    }
                }
            }
            local
        });

        let cli_handle = scope.spawn(|| {
            let mut local = Vec::new();
            if let Some(root) = session_roots.get("cursor-cli").filter(|r| r.is_dir()) {
                let adapter = CursorCliAdapter::new(root);
                let mut matched = 0usize;
                for (path, recency, size) in discover_cursor_cli_recent(root, min_recency)
                    .into_iter()
                    .filter(|(_, _, sz)| *sz <= max_bytes)
                    .take(s2m_state::session_start::MAX_OPENED_SESSIONS)
                {
                    if matched >= 4 {
                        break;
                    }
                    if let Ok(record) = adapter.read_file(&path) {
                        if matches_ws(&record) {
                            local.push(Candidate {
                                tool: record.tool.clone(),
                                session_id: record.session_id.clone(),
                                path,
                                recency,
                                size,
                                record: Some(record),
                            });
                            matched += 1;
                        }
                    }
                }
            }
            local
        });

        let mut muse_local = Vec::new();
        if let Some(root) = session_roots.get("muse").filter(|r| r.is_dir()) {
            let adapter = MuseAdapter::new(root);
            let mut matched = 0usize;
            for (path, recency, size) in discover_muse_recent(root, min_recency)
                .into_iter()
                .filter(|(_, _, sz)| *sz <= max_bytes)
                .take(s2m_state::session_start::MAX_OPENED_SESSIONS)
            {
                if matched >= 4 {
                    break;
                }
                if let Ok(record) = adapter.read_file(&path) {
                    if matches_ws(&record) {
                        muse_local.push(Candidate {
                            tool: record.tool.clone(),
                            session_id: record.session_id.clone(),
                            path,
                            recency,
                            size,
                            record: Some(record),
                        });
                        matched += 1;
                    }
                }
            }
        }

        (
            ag_handle.join().unwrap_or_default(),
            cur_handle.join().unwrap_or_default(),
            cli_handle.join().unwrap_or_default(),
            muse_local,
        )
    });

    // Deterministic assembly order: antigravity, cursor, cursor-cli, muse.
    let mut out = Vec::with_capacity(ag_res.len() + cur_res.len() + cli_res.len() + muse_res.len());
    out.extend(ag_res);
    out.extend(cur_res);
    out.extend(cli_res);
    out.extend(muse_res);
    out
}
