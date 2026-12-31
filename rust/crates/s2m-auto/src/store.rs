//! Persistent SQLite state for the unattended pipeline: session summaries, distilled
//! memory, topics, events, runs, file actions, and embedding vectors.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use regex::Regex;
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OpenFlags, OptionalExtension};
use s2m_core::models::{path_to_posix, truncate_chars};
use s2m_index::s2mi::{build_search_index, search_index_path, MmapSearchIndex};
use s2m_index::s2mv::{build_vector_index, VectorIndexBuildInfo};
use s2m_index::stats::{
    install_and_rebuild_stats, read_fast_counts, read_rev, PENDING_V2_INDEX_SQL, SEARCH_REV_KEY,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::scope::{Reader, Scope};
use crate::secrets::scrub_secrets_default;
use crate::time::{duration_from_days, now_iso, parse_timestamp_utc};

pub const MEMORY_KINDS: &[&str] = &[
    "decision",
    "constraint",
    "pitfall",
    "fact",
    "preference",
    "procedure",
];
pub const ACTIVE: &str = "active";
pub const MAX_TOPIC_NAME_CHARS: usize = 30;
pub const MAX_TOPIC_DESCRIPTION_CHARS: usize = 120;
const BY_HAND_KEY: &str = "curate_by_hand";

/// Exact SQLite schema matching `src/session2memory/auto/store.py`.
pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS auto_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE IF NOT EXISTS auto_sessions (
    source_key TEXT PRIMARY KEY,
    tool TEXT NOT NULL,
    session_id TEXT NOT NULL,
    agent TEXT,
    scope TEXT NOT NULL,
    project TEXT,
    title TEXT,
    summary TEXT,
    summary_origin TEXT,
    digest TEXT,
    digest_version INTEGER NOT NULL DEFAULT 0,
    curated_version INTEGER NOT NULL DEFAULT 0,
    last_activity TEXT,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auto_sessions_project ON auto_sessions (project);

CREATE TABLE IF NOT EXISTS auto_memories (
    memory_id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    scope TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    text_norm TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_confirmed_at TEXT NOT NULL,
    supersedes_id TEXT,
    evidence_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auto_memories_project ON auto_memories (project, status);

CREATE TABLE IF NOT EXISTS auto_topics (
    topic_id TEXT PRIMARY KEY,
    scope TEXT NOT NULL,
    name TEXT NOT NULL,
    name_norm TEXT NOT NULL,
    description TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (scope, name_norm)
);

CREATE TABLE IF NOT EXISTS auto_memory_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id TEXT NOT NULL,
    op TEXT NOT NULL,
    detail_json TEXT NOT NULL,
    run_id TEXT,
    at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS auto_runs (
    run_id TEXT PRIMARY KEY,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    report_json TEXT
);

CREATE TABLE IF NOT EXISTS auto_files (
    path TEXT PRIMARY KEY,
    action TEXT NOT NULL,
    target TEXT NOT NULL,
    source_bytes INTEGER NOT NULL,
    source_mtime_ns INTEGER NOT NULL,
    target_bytes INTEGER NOT NULL,
    content_sha256 TEXT NOT NULL,
    done_at TEXT NOT NULL,
    purged_at TEXT
);

CREATE TABLE IF NOT EXISTS auto_vectors (
    ref TEXT NOT NULL,
    model TEXT NOT NULL,
    text_digest TEXT NOT NULL,
    vector BLOB NOT NULL,
    PRIMARY KEY (ref, model)
);
"#;

/// Performance indexes for large stores (47k+ sessions). Created idempotently
/// by `AutoStore::new` and `AutoStore::optimize` without changing table schemas.
pub const PERF_INDEXES: &str = r#"
CREATE INDEX IF NOT EXISTS idx_auto_sessions_activity ON auto_sessions (last_activity DESC, source_key);
CREATE INDEX IF NOT EXISTS idx_auto_sessions_project_stats ON auto_sessions (project, last_activity, digest_version, curated_version);
CREATE INDEX IF NOT EXISTS idx_auto_sessions_has_summary ON auto_sessions (source_key) WHERE summary IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_auto_sessions_pending ON auto_sessions (last_activity DESC, source_key) WHERE digest_version > curated_version;
CREATE INDEX IF NOT EXISTS idx_auto_memories_scope_status ON auto_memories (scope, status, last_confirmed_at DESC, memory_id);
"#;

pub const PERF_INDEX_NAMES: &[&str] = &[
    "idx_auto_sessions_activity",
    "idx_auto_sessions_project_stats",
    "idx_auto_sessions_has_summary",
    "idx_auto_sessions_pending",
    "idx_auto_memories_scope_status",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptimizeReport {
    pub indexes_ensured: usize,
    pub db_bytes_before: u64,
    pub db_bytes_after: u64,
    pub elapsed_ms: f64,
    pub stats_triggers_installed: bool,
    pub search_index_docs: usize,
    pub search_index_bytes: u64,
    pub vector_indexes: Vec<VectorIndexBuildInfo>,
    pub sidecar_bytes: u64,
}

static WS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());
static WORD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[a-z0-9][a-z0-9_.\-]+").ok());
static CJK_RUN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[\u{2e80}-\u{9fff}\u{f900}-\u{faff}]+").ok());

/// Collapse internal whitespace to single spaces, trim, and lowercase.
pub fn normalize(text: &str) -> String {
    let trimmed = text.trim().to_lowercase();
    match WS_RE.as_ref() {
        Some(re) => re.replace_all(&trimmed, " ").into_owned(),
        None => trimmed.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

/// Latin words of >= 2 characters, and overlapping character pairs (bigrams) of CJK runs.
/// Single-character CJK runs emit the single character. Deduplicated preserving order.
pub fn search_tokens(query: &str) -> Vec<String> {
    let lowered = query.to_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(word_re) = WORD_RE.as_ref() {
        for m in word_re.find_iter(&lowered) {
            let tok = m.as_str().to_string();
            if seen.insert(tok.clone()) {
                out.push(tok);
            }
        }
    }

    if let Some(cjk_re) = CJK_RUN_RE.as_ref() {
        for m in cjk_re.find_iter(&lowered) {
            let chars: Vec<char> = m.as_str().chars().collect();
            if chars.len() == 1 {
                let tok = chars[0].to_string();
                if seen.insert(tok.clone()) {
                    out.push(tok);
                }
            } else {
                for pair in chars.windows(2) {
                    let mut tok = String::with_capacity(8);
                    tok.push(pair[0]);
                    tok.push(pair[1]);
                    if seen.insert(tok.clone()) {
                        out.push(tok);
                    }
                }
            }
        }
    }

    out
}

/// Stable memory ID: `"m_" + sha256(project \0 kind \0 normalize(text))[:10]`.
pub fn memory_id_for(project: &str, kind: &str, text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(project.as_bytes());
    hasher.update(b"\0");
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(normalize(text).as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("m_{}", truncate_chars(&digest, 10))
}

/// Normalize a topic name: single line, trimmed, bounded to `MAX_TOPIC_NAME_CHARS`.
pub fn topic_name(value: &str) -> String {
    let joined = value.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&joined, MAX_TOPIC_NAME_CHARS)
        .trim()
        .to_string()
}

/// Whether a search row kind represents distilled memory (`memory:<kind>`).
pub fn is_memory(kind: &str) -> bool {
    kind.starts_with("memory")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub source_key: String,
    pub tool: String,
    pub session_id: String,
    pub agent: Option<String>,
    pub scope: String,
    pub project: Option<String>,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub summary_origin: Option<String>,
    pub digest: Option<String>,
    pub digest_version: i64,
    pub curated_version: i64,
    pub last_activity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicRow {
    pub topic_id: String,
    pub scope: String,
    pub name: String,
    pub description: Option<String>,
    pub active: i64,
    pub last_confirmed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRow {
    pub memory_id: String,
    pub project: String,
    pub scope: String,
    pub kind: String,
    pub text: String,
    pub status: String,
    pub created_at: String,
    pub last_confirmed_at: String,
    pub supersedes_id: Option<String>,
    pub evidence: Vec<String>,
    pub topic_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub kind: String,
    pub reference: String,
    pub project: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileActionRow {
    pub target: String,
    pub source_bytes: i64,
    pub source_mtime_ns: i64,
    pub purged_at: Option<String>,
    pub content_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertSessionInput<'a> {
    pub source_key: &'a str,
    pub tool: &'a str,
    pub session_id: &'a str,
    pub agent: Option<&'a str>,
    pub scope: Scope,
    pub project: Option<&'a str>,
    pub title: Option<&'a str>,
    pub digest: Option<&'a str>,
    pub version_no: i64,
    pub last_activity: Option<&'a str>,
    pub native_summary: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddMemoryInput<'a> {
    pub project: &'a str,
    pub scope: Scope,
    pub kind: &'a str,
    pub text: &'a str,
    pub evidence: &'a [String],
    pub run_id: Option<&'a str>,
    pub supersedes_id: Option<&'a str>,
    pub now: Option<DateTime<Utc>>,
    pub topic_id: Option<&'a str>,
}

pub(crate) fn readable_scopes(reader: Reader) -> &'static [&'static str] {
    match reader {
        Scope::Coding => &["coding", "openclaw"],
        Scope::Openclaw => &["openclaw"],
    }
}

pub(crate) const SESSION_COLUMNS: &str =
    "source_key, tool, session_id, agent, scope, project, title, summary, summary_origin, \
     digest, digest_version, curated_version, last_activity";

pub(crate) fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        source_key: row.get(0)?,
        tool: row.get(1)?,
        session_id: row.get(2)?,
        agent: row.get(3)?,
        scope: row.get(4)?,
        project: row.get(5)?,
        title: row.get(6)?,
        summary: row.get(7)?,
        summary_origin: row.get(8)?,
        digest: row.get(9)?,
        digest_version: row.get(10)?,
        curated_version: row.get(11)?,
        last_activity: row.get(12)?,
    })
}

pub(crate) fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRow> {
    let evidence_json: String = row.get(9)?;
    let evidence = serde_json::from_str::<Vec<String>>(&evidence_json).unwrap_or_default();
    let topic_id: Option<String> = row.get(10)?;
    Ok(MemoryRow {
        memory_id: row.get(0)?,
        project: row.get(1)?,
        scope: row.get(2)?,
        kind: row.get(3)?,
        text: row.get(4)?,
        status: row.get(5)?,
        created_at: row.get(6)?,
        last_confirmed_at: row.get(7)?,
        supersedes_id: row.get(8)?,
        evidence,
        topic_id,
    })
}

#[derive(Debug, Clone)]
struct CachedSearchRow {
    order: i64,
    recency_utc: Option<DateTime<Utc>>,
    recency_raw: String,
    hit: SearchHit,
    haystack: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    project: Option<String>,
    reader: Reader,
    data_version: i64,
    total_changes: i64,
}

pub struct AutoStore {
    conn: Connection,
    db_path: Option<PathBuf>,
    has_topics: bool,
    has_fast_count_indexes: Cell<bool>,
    rows_cache: RefCell<Option<(CacheKey, Vec<CachedSearchRow>)>>,
    search_index_cache: RefCell<Option<(i64, MmapSearchIndex)>>,
}

impl AutoStore {
    /// Initialize `AutoStore` on an existing read-write connection, creating schema & indexes.
    pub fn new(conn: Connection) -> Result<Self> {
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        let _ = conn.pragma_update(None, "recursive_triggers", true);
        conn.execute_batch(SCHEMA)
            .context("apply auto store schema")?;
        let has_topic_col = Self::check_topic_column(&conn)?;
        if !has_topic_col {
            conn.execute("ALTER TABLE auto_memories ADD COLUMN topic_id TEXT", [])
                .context("add topic_id column to auto_memories")?;
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_auto_memories_topic ON auto_memories (topic_id, status)",
            [],
        )
        .context("create topic index on auto_memories")?;
        conn.execute_batch(PERF_INDEXES)
            .context("apply auto store performance indexes")?;
        let has_fast = Self::check_fast_count_indexes(&conn);
        Ok(Self {
            conn,
            db_path: None,
            has_topics: true,
            has_fast_count_indexes: Cell::new(has_fast),
            rows_cache: RefCell::new(None),
            search_index_cache: RefCell::new(None),
        })
    }

    /// Open (creating parent directory and file if needed) with WAL mode and busy_timeout.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create db directory {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open auto store {}", path.display()))?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let mut store = Self::new(conn)?;
        store.db_path = Some(path.to_path_buf());
        Ok(store)
    }

    /// Open an existing database strictly read-only. Returns `Ok(None)` if the file does
    /// not exist. Never creates or modifies the file or parent directories.
    pub fn open_read_only(path: &Path) -> Result<Option<Self>> {
        if !path.is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("open auto store read-only {}", path.display()))?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        let _ = conn.pragma_update(None, "query_only", true);
        // Cap SQLite page cache to 4 MB on read-only handles to keep peak RSS low.
        let _ = conn.pragma_update(None, "cache_size", -4096);
        let _ = conn.pragma_update(None, "temp_store", "MEMORY");
        let has_topics = Self::check_topic_column(&conn).unwrap_or(false);
        let has_fast = Self::check_fast_count_indexes(&conn);
        Ok(Some(Self {
            conn,
            db_path: Some(path.to_path_buf()),
            has_topics,
            has_fast_count_indexes: Cell::new(has_fast),
            rows_cache: RefCell::new(None),
            search_index_cache: RefCell::new(None),
        }))
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    pub fn store_dir(&self) -> Option<&Path> {
        self.db_path.as_deref().and_then(Path::parent)
    }

    /// Supply a pre-loaded `MmapSearchIndex` (used by persistent `auto serve` daemons).
    pub fn set_search_index_cache(&self, index: Option<MmapSearchIndex>) {
        *self.search_index_cache.borrow_mut() = index.map(|idx| (idx.search_rev(), idx));
    }

    /// Release idle SQLite page cache memory (used by persistent `auto serve` daemons).
    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    /// Borrow/load a fresh `MmapSearchIndex` if `auto_stats` `search_rev` matches.
    fn with_fresh_search_index<R>(&self, f: impl FnOnce(&MmapSearchIndex) -> R) -> Option<R> {
        let dir = self.store_dir()?;
        let rev = read_rev(&self.conn, SEARCH_REV_KEY).ok().flatten()?;
        {
            let borrowed = self.search_index_cache.borrow();
            if let Some((cached_rev, ref idx)) = *borrowed {
                if cached_rev == rev {
                    return Some(f(idx));
                }
            }
        }
        let path = search_index_path(dir);
        let loaded = MmapSearchIndex::open_if_fresh(&path, rev)?;
        let out = f(&loaded);
        *self.search_index_cache.borrow_mut() = Some((rev, loaded));
        Some(out)
    }

    fn check_fast_count_indexes(conn: &Connection) -> bool {
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' \
                 AND name IN ('idx_auto_sessions_has_summary', 'idx_auto_sessions_pending')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        count == 2
    }

    fn main_db_file_size(&self) -> u64 {
        let path_opt: Option<String> = self
            .conn
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name='main'",
                [],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten();
        match path_opt {
            Some(p) if !p.is_empty() => {
                let main_len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                let wal_len = std::fs::metadata(format!("{p}-wal"))
                    .map(|m| m.len())
                    .unwrap_or(0);
                main_len.saturating_add(wal_len)
            }
            _ => 0,
        }
    }

    /// Ensure all performance indexes exist, install/rebuild trigger-maintained `auto_stats`,
    /// run `ANALYZE` and `PRAGMA optimize`, and optionally build `.s2mi`/`.s2mv` sidecars.
    pub fn optimize_with_options(&self, build_sidecars: bool) -> Result<OptimizeReport> {
        let started = Instant::now();
        let db_bytes_before = self.main_db_file_size();
        self.conn
            .execute_batch(PERF_INDEXES)
            .context("ensure performance indexes")?;
        self.conn
            .execute_batch(PENDING_V2_INDEX_SQL)
            .context("ensure pending_v2 index")?;
        let snap = install_and_rebuild_stats(&self.conn).context("install/rebuild auto_stats")?;
        self.conn.execute_batch("ANALYZE;").context("run ANALYZE")?;
        self.conn
            .execute_batch("PRAGMA optimize;")
            .context("run PRAGMA optimize")?;
        let has_fast = Self::check_fast_count_indexes(&self.conn);
        self.has_fast_count_indexes.set(has_fast);

        let mut search_index_docs = 0usize;
        let mut search_index_bytes = 0u64;
        let mut vector_indexes: Vec<VectorIndexBuildInfo> = Vec::new();
        let mut sidecar_bytes = 0u64;

        if build_sidecars {
            if let Some(dir) = self.store_dir() {
                let s2mi_info = build_search_index(&self.conn, dir, snap.search_rev)
                    .context("build search.s2mi")?;
                search_index_docs = s2mi_info.docs;
                search_index_bytes = s2mi_info.bytes;
                sidecar_bytes = sidecar_bytes.saturating_add(s2mi_info.bytes);

                let models: Vec<String> = {
                    let mut stmt = self
                        .conn
                        .prepare("SELECT DISTINCT model FROM auto_vectors ORDER BY model")?;
                    let rows = stmt.query_map([], |r| r.get(0))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                for model in models {
                    let info = build_vector_index(&self.conn, dir, &model, snap.vectors_rev)
                        .with_context(|| format!("build vectors s2mv for model {model}"))?;
                    sidecar_bytes = sidecar_bytes.saturating_add(info.bytes);
                    vector_indexes.push(info);
                }
                // Clear cached mmap so next search picks up the freshly built file.
                *self.search_index_cache.borrow_mut() = None;
            }
        }

        let db_bytes_after = self.main_db_file_size();
        let indexes_ensured: i64 = self
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name IN (\
                 'idx_auto_sessions_activity',\
                 'idx_auto_sessions_project_stats',\
                 'idx_auto_sessions_has_summary',\
                 'idx_auto_sessions_pending',\
                 'idx_auto_memories_scope_status')",
                [],
                |row| row.get(0),
            )?;
        Ok(OptimizeReport {
            indexes_ensured: indexes_ensured as usize,
            db_bytes_before,
            db_bytes_after,
            elapsed_ms: (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
            stats_triggers_installed: true,
            search_index_docs,
            search_index_bytes,
            vector_indexes,
            sidecar_bytes,
        })
    }

    /// Ensure all performance indexes, `auto_stats` triggers, and mmap sidecars.
    pub fn optimize(&self) -> Result<OptimizeReport> {
        self.optimize_with_options(true)
    }

    pub fn has_fast_count_indexes(&self) -> bool {
        self.has_fast_count_indexes.get()
    }

    fn check_topic_column(conn: &Connection) -> Result<bool> {
        let mut stmt = conn.prepare("PRAGMA table_info(auto_memories)")?;
        let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
        for col in cols {
            if col? == "topic_id" {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn into_connection(self) -> Connection {
        self.conn
    }

    pub fn has_topics(&self) -> bool {
        self.has_topics
    }

    pub(crate) fn memory_columns(&self) -> &'static str {
        if self.has_topics {
            "memory_id, project, scope, kind, text, status, created_at, last_confirmed_at, \
             supersedes_id, evidence_json, topic_id"
        } else {
            "memory_id, project, scope, kind, text, status, created_at, last_confirmed_at, \
             supersedes_id, evidence_json, NULL"
        }
    }

    fn invalidate_cache(&self) {
        *self.rows_cache.borrow_mut() = None;
    }

    // ---- meta ---------------------------------------------------------------

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let value = self
            .conn
            .query_row(
                "SELECT value FROM auto_meta WHERE key=?",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(value)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO auto_meta (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn curate_by_hand(&self) -> Result<BTreeSet<String>> {
        let Some(raw) = self.get_meta(BY_HAND_KEY)? else {
            return Ok(BTreeSet::new());
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Ok(BTreeSet::new());
        };
        let Some(arr) = parsed.as_array() else {
            return Ok(BTreeSet::new());
        };
        Ok(arr
            .iter()
            .map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect())
    }

    pub fn set_curate_by_hand(&self, keys: &BTreeSet<String>) -> Result<()> {
        let sorted: Vec<&String> = keys.iter().collect();
        let json = serde_json::to_string(&sorted)?;
        self.set_meta(BY_HAND_KEY, &json)
    }

    // ---- sessions -----------------------------------------------------------

    pub fn upsert_session(&self, input: &UpsertSessionInput<'_>) -> Result<()> {
        let title = input.title.map(scrub_secrets_default);
        let native_summary = input.native_summary.map(scrub_secrets_default);
        let summary_origin = native_summary.as_ref().map(|_| "native");
        let digest = input.digest.map(scrub_secrets_default);
        let updated_at = now_iso(None);
        self.conn.execute(
            "INSERT INTO auto_sessions (source_key, tool, session_id, agent, scope, project, \
             title, summary, summary_origin, digest, digest_version, last_activity, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(source_key) DO UPDATE SET agent=excluded.agent, \
             scope=CASE WHEN auto_sessions.scope='coding' THEN 'coding' ELSE excluded.scope END, \
             project=excluded.project, title=COALESCE(excluded.title, auto_sessions.title), \
             summary=COALESCE(excluded.summary, auto_sessions.summary), \
             summary_origin=CASE WHEN excluded.summary_origin IS NOT NULL \
             THEN excluded.summary_origin \
             WHEN auto_sessions.summary_origin='native' \
             AND excluded.digest_version > auto_sessions.digest_version THEN 'stale' \
             ELSE auto_sessions.summary_origin END, \
             digest=excluded.digest, digest_version=excluded.digest_version, \
             last_activity=excluded.last_activity, updated_at=excluded.updated_at",
            params![
                input.source_key,
                input.tool,
                input.session_id,
                input.agent,
                input.scope.as_str(),
                input.project,
                title,
                native_summary,
                summary_origin,
                digest,
                input.version_no,
                input.last_activity,
                updated_at,
            ],
        )?;
        self.invalidate_cache();
        Ok(())
    }

    pub fn apply_native_summary(
        &self,
        source_key: &str,
        title: Option<&str>,
        summary: &str,
    ) -> Result<bool> {
        let scrubbed_summary = scrub_secrets_default(summary);
        let scrubbed_title = title.map(scrub_secrets_default);
        let changed = self.conn.execute(
            "UPDATE auto_sessions SET summary=?, summary_origin='native', \
             title=COALESCE(?, title), updated_at=? \
             WHERE source_key=? AND (summary IS NOT ? OR summary_origin IS NOT 'native')",
            params![
                scrubbed_summary,
                scrubbed_title,
                now_iso(None),
                source_key,
                scrubbed_summary,
            ],
        )?;
        if changed > 0 {
            self.invalidate_cache();
        }
        Ok(changed > 0)
    }

    pub fn sessions_without_project(&self, tool: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT source_key, session_id FROM auto_sessions WHERE tool=? AND project IS NULL",
        )?;
        let rows = stmt.query_map(params![tool], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn fill_session_project(
        &self,
        source_key: &str,
        project: &str,
        scope: Scope,
    ) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE auto_sessions SET project=?, \
             scope=CASE WHEN scope='coding' THEN 'coding' ELSE ? END, updated_at=? \
             WHERE source_key=? AND project IS NULL",
            params![project, scope.as_str(), now_iso(None), source_key],
        )?;
        if changed > 0 {
            self.invalidate_cache();
        }
        Ok(changed > 0)
    }

    pub fn widen_session_to_coding(&self, source_key: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE auto_sessions SET scope='coding', updated_at=? \
             WHERE source_key=? AND scope!='coding'",
            params![now_iso(None), source_key],
        )?;
        let pattern = format!("%{source_key}%");
        let memory_ids: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT memory_id, evidence_json FROM auto_memories \
                 WHERE scope!='coding' AND evidence_json LIKE ?",
            )?;
            let rows = stmt.query_map(params![pattern], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (memory_id, evidence_json) in memory_ids {
            let evidence: Vec<String> = serde_json::from_str(&evidence_json).unwrap_or_default();
            if evidence.iter().any(|e| e == source_key) {
                self.conn.execute(
                    "UPDATE auto_memories SET scope='coding', updated_at=? WHERE memory_id=?",
                    params![now_iso(None), memory_id],
                )?;
                self.record_event(
                    &memory_id,
                    "widen",
                    &serde_json::json!({"evidence": [source_key]}),
                    None,
                )?;
            }
        }
        self.invalidate_cache();
        Ok(changed > 0)
    }

    pub fn pending_sessions(&self) -> Result<Vec<SessionRow>> {
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM auto_sessions \
             WHERE digest IS NOT NULL AND digest != '' AND project IS NOT NULL \
             AND digest_version > curated_version ORDER BY last_activity DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_session)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn get_session(&self, source_key: &str) -> Result<Option<SessionRow>> {
        let sql = format!("SELECT {SESSION_COLUMNS} FROM auto_sessions WHERE source_key=?");
        self.conn
            .query_row(&sql, params![source_key], row_to_session)
            .optional()
            .map_err(Into::into)
    }

    pub fn sessions(
        &self,
        project: Option<&str>,
        reader: Reader,
        limit: Option<usize>,
        summary_only: bool,
    ) -> Result<Vec<SessionRow>> {
        let scopes = readable_scopes(reader);
        let marks = vec!["?"; scopes.len()].join(",");
        let mut sql = format!(
            "SELECT {SESSION_COLUMNS} FROM auto_sessions WHERE scope IN ({marks})"
        );
        let mut args: Vec<SqlValue> = scopes.iter().map(|s| SqlValue::Text((*s).into())).collect();
        if let Some(proj) = project {
            sql.push_str(" AND project=?");
            args.push(SqlValue::Text(proj.to_string()));
        }
        if summary_only {
            sql.push_str(" AND summary IS NOT NULL AND summary != ''");
        }
        sql.push_str(" ORDER BY last_activity DESC");
        if let Some(lim) = limit {
            sql.push_str(" LIMIT ?");
            args.push(SqlValue::Integer(lim as i64));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), row_to_session)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn mark_curated(
        &self,
        source_key: &str,
        version_no: i64,
        title: Option<&str>,
        summary: Option<&str>,
    ) -> Result<()> {
        let scrubbed_title = title.map(scrub_secrets_default);
        let scrubbed_summary = summary.map(scrub_secrets_default);
        self.conn.execute(
            "UPDATE auto_sessions SET curated_version=?, \
             title=COALESCE(title, ?), \
             summary=CASE WHEN summary_origin='native' THEN summary ELSE COALESCE(?, summary) END, \
             summary_origin=CASE WHEN summary_origin='native' THEN 'native' \
             WHEN ? IS NOT NULL THEN 'llm' ELSE summary_origin END, updated_at=? \
             WHERE source_key=?",
            params![
                version_no,
                scrubbed_title,
                scrubbed_summary,
                summary,
                now_iso(None),
                source_key,
            ],
        )?;
        self.invalidate_cache();
        Ok(())
    }

    // ---- memories -----------------------------------------------------------

    pub fn memories(
        &self,
        project: Option<&str>,
        status: Option<&str>,
        reader: Reader,
        limit: usize,
        topic_ids: Option<&[String]>,
    ) -> Result<Vec<MemoryRow>> {
        let scopes = readable_scopes(reader);
        let marks = vec!["?"; scopes.len()].join(",");
        let mut sql = format!(
            "SELECT {} FROM auto_memories WHERE scope IN ({marks})",
            self.memory_columns()
        );
        let mut args: Vec<SqlValue> = scopes.iter().map(|s| SqlValue::Text((*s).into())).collect();
        if let Some(proj) = project {
            sql.push_str(" AND project=?");
            args.push(SqlValue::Text(proj.to_string()));
        }
        if let Some(tids) = topic_ids {
            if tids.is_empty() || !self.has_topics {
                return Ok(Vec::new());
            }
            let tmarks = vec!["?"; tids.len()].join(",");
            sql.push_str(&format!(" AND topic_id IN ({tmarks})"));
            for tid in tids {
                args.push(SqlValue::Text(tid.clone()));
            }
        }
        if let Some(st) = status {
            sql.push_str(" AND status=?");
            args.push(SqlValue::Text(st.to_string()));
        }
        sql.push_str(" ORDER BY last_confirmed_at DESC, memory_id LIMIT ?");
        args.push(SqlValue::Integer(limit as i64));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), row_to_memory)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn memory_projects(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT project FROM auto_memories WHERE status=? \
             GROUP BY project ORDER BY MAX(updated_at) DESC, project",
        )?;
        let rows = stmt.query_map(params![ACTIVE], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn get_memory(&self, memory_id: &str) -> Result<Option<MemoryRow>> {
        let sql = format!(
            "SELECT {} FROM auto_memories WHERE memory_id=?",
            self.memory_columns()
        );
        self.conn
            .query_row(&sql, params![memory_id], row_to_memory)
            .optional()
            .map_err(Into::into)
    }

    pub fn record_event(
        &self,
        memory_id: &str,
        op: &str,
        detail: &serde_json::Value,
        run_id: Option<&str>,
    ) -> Result<()> {
        let detail_json = serde_json::to_string(detail)?;
        self.conn.execute(
            "INSERT INTO auto_memory_events (memory_id, op, detail_json, run_id, at) \
             VALUES (?, ?, ?, ?, ?)",
            params![memory_id, op, detail_json, run_id, now_iso(None)],
        )?;
        Ok(())
    }

    /// Insert a memory or confirm an identical existing one. Returns `(memory_id, created)`.
    pub fn add_memory(&self, input: &AddMemoryInput<'_>) -> Result<(String, bool)> {
        let text = scrub_secrets_default(input.text.trim());
        let text_norm = normalize(&text);
        let mut memory_id = memory_id_for(input.project, input.kind, &text);
        let stamp = now_iso(input.now);
        let mut existing = self.get_memory(&memory_id)?;
        if existing.is_none() {
            if let Some(tid) = input.topic_id {
                let same: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT memory_id FROM auto_memories \
                         WHERE topic_id=? AND kind=? AND text_norm=? AND status=? \
                         ORDER BY created_at LIMIT 1",
                        params![tid, input.kind, text_norm, ACTIVE],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(found_id) = same {
                    memory_id = found_id;
                    existing = self.get_memory(&memory_id)?;
                }
            }
        }
        if let Some(old) = existing {
            let mut merged: BTreeSet<String> = old.evidence.into_iter().collect();
            for item in input.evidence {
                merged.insert(item.clone());
            }
            let merged_vec: Vec<String> = merged.into_iter().collect();
            let widened = if old.scope == "coding" || input.scope == Scope::Coding {
                "coding"
            } else {
                "openclaw"
            };
            self.conn.execute(
                "UPDATE auto_memories SET status=?, scope=?, last_confirmed_at=?, updated_at=?, \
                 evidence_json=?, topic_id=COALESCE(topic_id, ?) WHERE memory_id=?",
                params![
                    ACTIVE,
                    widened,
                    stamp,
                    stamp,
                    serde_json::to_string(&merged_vec)?,
                    input.topic_id,
                    memory_id,
                ],
            )?;
            self.record_event(
                &memory_id,
                "confirm",
                &serde_json::json!({"evidence": input.evidence}),
                input.run_id,
            )?;
            self.invalidate_cache();
            return Ok((memory_id, false));
        }

        let sorted_ev: BTreeSet<&String> = input.evidence.iter().collect();
        let ev_vec: Vec<&String> = sorted_ev.into_iter().collect();
        self.conn.execute(
            "INSERT INTO auto_memories (memory_id, project, scope, kind, text, text_norm, status, \
             created_at, updated_at, last_confirmed_at, supersedes_id, evidence_json, topic_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                memory_id,
                input.project,
                input.scope.as_str(),
                input.kind,
                text,
                text_norm,
                ACTIVE,
                stamp,
                stamp,
                stamp,
                input.supersedes_id,
                serde_json::to_string(&ev_vec)?,
                input.topic_id,
            ],
        )?;
        self.record_event(
            &memory_id,
            "add",
            &serde_json::json!({"evidence": input.evidence, "supersedes": input.supersedes_id}),
            input.run_id,
        )?;
        self.invalidate_cache();
        Ok((memory_id, true))
    }

    pub fn set_memory_status(
        &self,
        memory_id: &str,
        status: &str,
        reason: &str,
        run_id: Option<&str>,
        evidence: &[String],
    ) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE auto_memories SET status=?, updated_at=? WHERE memory_id=? AND status!=?",
            params![status, now_iso(None), memory_id, status],
        )?;
        if changed > 0 {
            self.record_event(
                memory_id,
                status,
                &serde_json::json!({"reason": reason, "evidence": evidence}),
                run_id,
            )?;
            self.invalidate_cache();
        }
        Ok(changed > 0)
    }

    pub fn restore_memory(
        &self,
        memory_id: &str,
        reason: &str,
        now: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let stamp = now_iso(now);
        let changed = self.conn.execute(
            "UPDATE auto_memories SET status=?, last_confirmed_at=?, updated_at=? \
             WHERE memory_id=? AND status IN ('retired', 'stale')",
            params![ACTIVE, stamp, stamp, memory_id],
        )?;
        if changed > 0 {
            self.record_event(
                memory_id,
                "restore",
                &serde_json::json!({"reason": reason}),
                None,
            )?;
            self.invalidate_cache();
        }
        Ok(changed > 0)
    }

    pub fn confirm_memory(
        &self,
        memory_id: &str,
        evidence: &[String],
        run_id: Option<&str>,
        now: Option<DateTime<Utc>>,
        scope: Option<Scope>,
    ) -> Result<bool> {
        let Some(existing) = self.get_memory(memory_id)? else {
            return Ok(false);
        };
        if existing.status != ACTIVE {
            return Ok(false);
        }
        let mut merged: BTreeSet<String> = existing.evidence.into_iter().collect();
        for item in evidence {
            merged.insert(item.clone());
        }
        let merged_vec: Vec<String> = merged.into_iter().collect();
        let stamp = now_iso(now);
        let widened = if existing.scope == "coding" || scope == Some(Scope::Coding) {
            "coding".to_string()
        } else {
            existing.scope
        };
        self.conn.execute(
            "UPDATE auto_memories SET last_confirmed_at=?, updated_at=?, evidence_json=?, scope=? \
             WHERE memory_id=?",
            params![
                stamp,
                stamp,
                serde_json::to_string(&merged_vec)?,
                widened,
                memory_id,
            ],
        )?;
        self.record_event(
            memory_id,
            "confirm",
            &serde_json::json!({"evidence": evidence}),
            run_id,
        )?;
        self.invalidate_cache();
        Ok(true)
    }

    pub fn mark_stale(
        &self,
        older_than_days: i64,
        run_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<usize> {
        let cutoff = now_iso(Some(now - duration_from_days(older_than_days as f64)));
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT memory_id FROM auto_memories WHERE status=? AND last_confirmed_at < ?",
            )?;
            let rows = stmt.query_map(params![ACTIVE, cutoff], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let reason = format!("not confirmed for {older_than_days} days");
        for id in &ids {
            self.set_memory_status(id, "stale", &reason, run_id, &[])?;
        }
        Ok(ids.len())
    }

    // ---- topics -------------------------------------------------------------

    pub fn get_topic(&self, topic_id: &str) -> Result<Option<TopicRow>> {
        if !self.has_topics {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT topic_id, scope, name, description FROM auto_topics WHERE topic_id=?",
                params![topic_id],
                |row| {
                    Ok(TopicRow {
                        topic_id: row.get(0)?,
                        scope: row.get(1)?,
                        name: row.get(2)?,
                        description: row.get(3)?,
                        active: 0,
                        last_confirmed_at: None,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn topic_named(&self, name: &str, scope: Scope) -> Result<Option<TopicRow>> {
        if !self.has_topics {
            return Ok(None);
        }
        let norm = normalize(&topic_name(name));
        self.conn
            .query_row(
                "SELECT topic_id, scope, name, description FROM auto_topics \
                 WHERE scope=? AND name_norm=?",
                params![scope.as_str(), norm],
                |row| {
                    Ok(TopicRow {
                        topic_id: row.get(0)?,
                        scope: row.get(1)?,
                        name: row.get(2)?,
                        description: row.get(3)?,
                        active: 0,
                        last_confirmed_at: None,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn ensure_topic(
        &self,
        name: &str,
        scope: Scope,
        description: Option<&str>,
    ) -> Result<String> {
        let name = topic_name(name);
        if name.is_empty() {
            return Err(anyhow!("a topic needs a name"));
        }
        let desc = description
            .map(|d| {
                let joined = d.split_whitespace().collect::<Vec<_>>().join(" ");
                truncate_chars(&joined, MAX_TOPIC_DESCRIPTION_CHARS).to_string()
            })
            .filter(|s| !s.is_empty());
        let stamp = now_iso(None);
        if let Some(found) = self.topic_named(&name, scope)? {
            if let Some(ref d) = desc {
                if found.description.as_deref().unwrap_or("").is_empty() {
                    self.conn.execute(
                        "UPDATE auto_topics SET description=?, updated_at=? WHERE topic_id=?",
                        params![d, stamp, found.topic_id],
                    )?;
                }
            }
            return Ok(found.topic_id);
        }
        let norm = normalize(&name);
        let mut hasher = Sha256::new();
        hasher.update(scope.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(norm.as_bytes());
        hasher.update(b"\0");
        hasher.update(stamp.as_bytes());
        let digest = hex::encode(hasher.finalize());
        let topic_id = format!("t_{}", truncate_chars(&digest, 10));
        self.conn.execute(
            "INSERT INTO auto_topics (topic_id, scope, name, name_norm, description, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![topic_id, scope.as_str(), name, norm, desc, stamp, stamp],
        )?;
        Ok(topic_id)
    }

    pub fn topics(&self, reader: Reader, scope: Option<&str>) -> Result<Vec<TopicRow>> {
        if !self.has_topics {
            return Ok(Vec::new());
        }
        let readable = readable_scopes(reader);
        let filter_scopes: Vec<&str> = match scope {
            Some(s) => vec![s],
            None => readable.to_vec(),
        };
        let r_marks = vec!["?"; readable.len()].join(",");
        let f_marks = vec!["?"; filter_scopes.len()].join(",");
        let sql = format!(
            "SELECT t.topic_id, t.scope, t.name, t.description, count(m.memory_id), \
             max(m.last_confirmed_at) FROM auto_topics t \
             LEFT JOIN auto_memories m ON m.topic_id=t.topic_id AND m.status=? \
             AND m.scope IN ({r_marks}) \
             WHERE t.scope IN ({f_marks}) GROUP BY t.topic_id \
             ORDER BY max(m.last_confirmed_at) DESC, t.name"
        );
        let mut args: Vec<SqlValue> = vec![SqlValue::Text(ACTIVE.into())];
        for s in readable {
            args.push(SqlValue::Text((*s).into()));
        }
        for s in &filter_scopes {
            args.push(SqlValue::Text((*s).into()));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), |row| {
            Ok(TopicRow {
                topic_id: row.get(0)?,
                scope: row.get(1)?,
                name: row.get(2)?,
                description: row.get(3)?,
                active: row.get(4)?,
                last_confirmed_at: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn update_topic(
        &self,
        topic_id: &str,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<()> {
        let Some(found) = self.get_topic(topic_id)? else {
            return Err(anyhow!("no topic {topic_id}"));
        };
        let new_name = match name {
            Some(n) => topic_name(n),
            None => found.name.clone(),
        };
        if new_name.is_empty() {
            return Err(anyhow!("a topic needs a name"));
        }
        let scope = if found.scope == "coding" {
            Scope::Coding
        } else {
            Scope::Openclaw
        };
        if let Some(other) = self.topic_named(&new_name, scope)? {
            if other.topic_id != topic_id {
                return Err(anyhow!(
                    "there is already a topic named {}; merge them instead",
                    other.name
                ));
            }
        }
        let new_desc = match description {
            Some(d) => {
                let joined = d.split_whitespace().collect::<Vec<_>>().join(" ");
                let clipped = truncate_chars(&joined, MAX_TOPIC_DESCRIPTION_CHARS).to_string();
                if clipped.is_empty() {
                    None
                } else {
                    Some(clipped)
                }
            }
            None => found.description,
        };
        self.conn.execute(
            "UPDATE auto_topics SET name=?, name_norm=?, description=?, updated_at=? \
             WHERE topic_id=?",
            params![new_name, normalize(&new_name), new_desc, now_iso(None), topic_id],
        )?;
        Ok(())
    }

    pub fn set_memory_topic(
        &self,
        memory_id: &str,
        topic_id: Option<&str>,
        reason: &str,
        run_id: Option<&str>,
    ) -> Result<bool> {
        let Some(existing) = self.get_memory(memory_id)? else {
            return Ok(false);
        };
        if existing.topic_id.as_deref() == topic_id {
            return Ok(false);
        }
        self.conn.execute(
            "UPDATE auto_memories SET topic_id=?, updated_at=? WHERE memory_id=?",
            params![topic_id, now_iso(None), memory_id],
        )?;
        self.record_event(
            memory_id,
            "retopic",
            &serde_json::json!({"from": existing.topic_id, "to": topic_id, "reason": reason}),
            run_id,
        )?;
        self.invalidate_cache();
        Ok(true)
    }

    pub fn merge_topic(&self, source_id: &str, target_id: &str, reason: &str) -> Result<usize> {
        let source = self.get_topic(source_id)?;
        let target = self.get_topic(target_id)?;
        let (Some(source), Some(target)) = (source, target) else {
            return Err(anyhow!("merging needs two different topics"));
        };
        if source_id == target_id {
            return Err(anyhow!("merging needs two different topics"));
        }
        if source.scope != target.scope {
            return Err(anyhow!(
                "a coding topic and an OpenClaw agent cannot be merged"
            ));
        }
        let ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT memory_id FROM auto_memories WHERE topic_id=?")?;
            let rows = stmt.query_map(params![source_id], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for id in &ids {
            self.set_memory_topic(id, Some(target_id), reason, None)?;
        }
        self.conn
            .execute("DELETE FROM auto_topics WHERE topic_id=?", params![source_id])?;
        Ok(ids.len())
    }

    pub fn drop_empty_topic(&self, topic_id: &str) -> Result<bool> {
        let used: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM auto_memories WHERE topic_id=? LIMIT 1",
                params![topic_id],
                |row| row.get(0),
            )
            .optional()?;
        if used.is_some() {
            return Ok(false);
        }
        let changed = self
            .conn
            .execute("DELETE FROM auto_topics WHERE topic_id=?", params![topic_id])?;
        Ok(changed > 0)
    }

    pub fn workspace_topics(&self, project: &str, reader: Reader) -> Result<Vec<String>> {
        if !self.has_topics {
            return Ok(Vec::new());
        }
        let here: HashSet<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT source_key FROM auto_sessions WHERE project=?")?;
            let rows = stmt.query_map(params![project], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<HashSet<_>>>()?
        };
        let scopes = readable_scopes(reader);
        let marks = vec!["?"; scopes.len()].join(",");
        let sql = format!(
            "SELECT topic_id, project, evidence_json FROM auto_memories \
             WHERE status=? AND topic_id IS NOT NULL AND scope IN ({marks}) \
             ORDER BY last_confirmed_at DESC"
        );
        let mut args: Vec<SqlValue> = vec![SqlValue::Text(ACTIVE.into())];
        for s in scopes {
            args.push(SqlValue::Text((*s).into()));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        for row in rows {
            let (tid, row_project, evidence_json) = row?;
            if seen.contains(&tid) {
                continue;
            }
            let matches_project = row_project == project;
            let matches_evidence = if !matches_project && !here.is_empty() {
                let ev: Vec<String> = serde_json::from_str(&evidence_json).unwrap_or_default();
                ev.iter().any(|k| here.contains(k))
            } else {
                false
            };
            if matches_project || matches_evidence {
                seen.insert(tid.clone());
                found.push(tid);
            }
        }
        Ok(found)
    }

    pub fn agent_of(&self, project: &str, evidence: &[String]) -> Result<(String, String)> {
        let folder = Path::new(project);
        let folder_name = folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let owner_key = format!("openclaw/{folder_name}");
        let owner: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM auto_sessions WHERE agent=? LIMIT 1",
                params![owner_key],
                |row| row.get(0),
            )
            .optional()?;
        if owner.is_some() {
            let parent_name = folder
                .parent()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Ok((folder_name, parent_name));
        }

        let mut names: Vec<String> = Vec::new();
        for key in evidence {
            let session = self.get_session(key)?;
            let agent = session.and_then(|s| s.agent);
            if let Some(a) = agent {
                if let Some(rest) = a.strip_prefix("openclaw/") {
                    names.push(rest.to_string());
                    continue;
                }
            }
            if let Some(rest) = key.strip_prefix("openclaw-native:") {
                if let Some((first, _)) = rest.split_once('/') {
                    names.push(first.to_string());
                }
            }
        }
        if names.is_empty() {
            return Ok((folder_name, String::new()));
        }
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for n in &names {
            *counts.entry(n.as_str()).or_insert(0) += 1;
        }
        // Pick highest count, breaking ties by first occurrence (matching Python max(names, key=names.count)).
        let mut best = names[0].as_str();
        let mut best_count = counts[best];
        for n in &names {
            let c = counts[n.as_str()];
            if c > best_count {
                best = n.as_str();
                best_count = c;
            }
        }
        Ok((best.to_string(), String::new()))
    }

    pub fn agent_topic(&self, project: &str, evidence: &[String]) -> Result<Option<String>> {
        let (agent, team) = self.agent_of(project, evidence)?;
        if agent.is_empty() {
            return Ok(None);
        }
        let desc = if team.is_empty() {
            None
        } else {
            Some(team.as_str())
        };
        Ok(Some(self.ensure_topic(&agent, Scope::Openclaw, desc)?))
    }

    pub fn hand_to_agent(
        &self,
        memory_id: &str,
        topic_id: Option<&str>,
        reason: &str,
        run_id: Option<&str>,
    ) -> Result<bool> {
        let Some(existing) = self.get_memory(memory_id)? else {
            return Ok(false);
        };
        if existing.scope == "openclaw" {
            return Ok(false);
        }
        self.conn.execute(
            "UPDATE auto_memories SET scope='openclaw', updated_at=? WHERE memory_id=?",
            params![now_iso(None), memory_id],
        )?;
        self.record_event(
            memory_id,
            "narrow",
            &serde_json::json!({"reason": reason}),
            run_id,
        )?;
        self.invalidate_cache();
        if let Some(tid) = topic_id {
            if existing.status == ACTIVE {
                self.set_memory_topic(memory_id, Some(tid), reason, run_id)?;
            }
        }
        Ok(true)
    }

    pub fn unfiled_memories(&self, limit: usize) -> Result<Vec<MemoryRow>> {
        let sql = format!(
            "SELECT {} FROM auto_memories WHERE status=? AND topic_id IS NULL \
             ORDER BY project, created_at LIMIT ?",
            self.memory_columns()
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![ACTIVE, limit as i64], row_to_memory)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn events(&self, memory_id: &str) -> Result<Vec<(String, serde_json::Value, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT op, detail_json, at FROM auto_memory_events WHERE memory_id=? ORDER BY id",
        )?;
        let rows = stmt.query_map(params![memory_id], |row| {
            let op: String = row.get(0)?;
            let detail_json: String = row.get(1)?;
            let at: String = row.get(2)?;
            let detail = serde_json::from_str(&detail_json).unwrap_or(serde_json::Value::Null);
            Ok((op, detail, at))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    // ---- search -------------------------------------------------------------

    fn cached_search_rows(&self, project: Option<&str>, reader: Reader) -> Result<Vec<CachedSearchRow>> {
        let data_version: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))?;
        let total_changes: i64 = self
            .conn
            .query_row("SELECT total_changes()", [], |row| row.get(0))?;
        let key = CacheKey {
            project: project.map(str::to_string),
            reader,
            data_version,
            total_changes,
        };
        if let Some((ref cached_key, ref rows)) = *self.rows_cache.borrow() {
            if cached_key == &key {
                return Ok(rows.clone());
            }
        }
        let rows = self.read_search_rows(project, reader)?;
        *self.rows_cache.borrow_mut() = Some((key, rows.clone()));
        Ok(rows)
    }

    fn read_search_rows(&self, project: Option<&str>, reader: Reader) -> Result<Vec<CachedSearchRow>> {
        let scopes = readable_scopes(reader);
        let marks = vec!["?"; scopes.len()].join(",");
        let mut memory_sql = format!(
            "SELECT 'memory:' || kind, memory_id, project, text, last_confirmed_at, 0 \
             FROM auto_memories WHERE status=? AND scope IN ({marks})"
        );
        let mut session_sql = format!(
            "SELECT 'session', source_key, project, \
             COALESCE(title, '') || '｜' || summary, COALESCE(last_activity, ''), 1 \
             FROM auto_sessions WHERE summary IS NOT NULL AND scope IN ({marks})"
        );
        let mut mem_args: Vec<SqlValue> = vec![SqlValue::Text(ACTIVE.into())];
        let mut ses_args: Vec<SqlValue> = Vec::new();
        for s in scopes {
            mem_args.push(SqlValue::Text((*s).into()));
            ses_args.push(SqlValue::Text((*s).into()));
        }
        if let Some(proj) = project {
            memory_sql.push_str(" AND project=?");
            session_sql.push_str(" AND project=?");
            mem_args.push(SqlValue::Text(proj.to_string()));
            ses_args.push(SqlValue::Text(proj.to_string()));
        }

        let mut out = Vec::new();
        for (sql, args) in [(memory_sql, mem_args), (session_sql, ses_args)] {
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args), |row| {
                let kind: String = row.get(0)?;
                let reference: String = row.get(1)?;
                let row_project: Option<String> = row.get(2)?;
                let text: String = row.get(3)?;
                let recency: String = row.get(4)?;
                let order: i64 = row.get(5)?;
                let recency_utc = parse_timestamp_utc(&recency);
                Ok(CachedSearchRow {
                    order,
                    recency_utc,
                    recency_raw: recency,
                    haystack: text.to_lowercase(),
                    hit: SearchHit {
                        kind,
                        reference,
                        project: row_project.filter(|p| !p.is_empty()),
                        text,
                    },
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn search_rows(&self, project: Option<&str>, reader: Reader) -> Result<Vec<SearchHit>> {
        let rows = self.cached_search_rows(project, reader)?;
        Ok(rows.into_iter().map(|r| r.hit).collect())
    }

    /// Fast zero-alloc ASCII case-insensitive substring check.
    /// Safe on UTF-8 strings containing multi-byte CJK because UTF-8 continuation/lead bytes
    /// are always >= 0x80 and never collide with ASCII bytes (< 0x80).
    #[inline]
    fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
        let Some(&first) = needle_lower.first() else {
            return true;
        };
        let nlen = needle_lower.len();
        let bytes = haystack.as_bytes();
        if bytes.len() < nlen {
            return false;
        }
        let first_upper = first.to_ascii_uppercase();
        let limit = bytes.len() - nlen;
        let mut i = 0;
        while i <= limit {
            let b = bytes[i];
            if (b == first || b == first_upper) && bytes[i..i + nlen].eq_ignore_ascii_case(needle_lower) {
                return true;
            }
            i += 1;
        }
        false
    }

    #[inline]
    fn token_matches(text: &str, token: &str, is_ascii: bool) -> bool {
        if is_ascii {
            Self::contains_ascii_ci(text, token.as_bytes())
        } else {
            // CJK tokens from `search_tokens` have no case folding; direct UTF-8 byte match is exact.
            text.contains(token)
        }
    }

    /// Ranked keyword search over active memories and session summaries.
    /// Streams directly from SQLite when the rows cache is cold, matching tokens on
    /// borrowed column slices with zero allocations for non-matching rows.
    /// Half of `limit` is reserved for matching memories when fewer made it by score.
    pub fn search(
        &self,
        query: &str,
        project: Option<&str>,
        reader: Reader,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let tokens = search_tokens(query);
        if tokens.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        // Fast path: mmap inverted index (`search.s2mi`) when `search_rev` matches.
        if let Some(hits) = self.with_fresh_search_index(|idx| {
            idx.search_candidates(query, project, reader == Scope::Openclaw, limit)
                .into_iter()
                .map(|h| SearchHit {
                    kind: h.kind,
                    reference: h.reference,
                    project: h.project,
                    text: h.text,
                })
                .collect::<Vec<_>>()
        }) {
            return Ok(hits);
        }

        let tok_meta: Vec<(&str, bool)> = tokens
            .iter()
            .map(|t| (t.as_str(), t.is_ascii()))
            .collect();
        let num_tokens = tok_meta.len();
        let mut freq = vec![0usize; num_tokens];
        let mut total_rows = 0usize;

        struct Candidate {
            mask: u64,
            extra_hits: Option<Vec<usize>>,
            order: i64,
            recency_raw: String,
            recency_utc: Option<DateTime<Utc>>,
            hit: SearchHit,
        }

        let mut candidates: Vec<Candidate> = Vec::new();

        let data_version: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))?;
        let total_changes: i64 = self
            .conn
            .query_row("SELECT total_changes()", [], |row| row.get(0))?;
        let key = CacheKey {
            project: project.map(str::to_string),
            reader,
            data_version,
            total_changes,
        };

        let cache_hit = {
            let borrowed = self.rows_cache.borrow();
            borrowed.as_ref().is_some_and(|(ck, _)| ck == &key)
        };

        if cache_hit {
            let borrowed = self.rows_cache.borrow();
            if let Some((_, ref cached_rows)) = *borrowed {
                total_rows = cached_rows.len();
                for row in cached_rows {
                    let mut mask = 0u64;
                    let mut extra: Option<Vec<usize>> = None;
                    let mut matched = 0usize;
                    for (idx, &(tok, is_ascii)) in tok_meta.iter().enumerate() {
                        let is_hit = if is_ascii {
                            row.haystack.contains(tok)
                        } else {
                            row.hit.text.contains(tok)
                        };
                        if is_hit {
                            freq[idx] += 1;
                            matched += 1;
                            if idx < 64 {
                                mask |= 1u64 << idx;
                            } else {
                                extra.get_or_insert_with(Vec::new).push(idx);
                            }
                        }
                    }
                    if matched > 0 {
                        candidates.push(Candidate {
                            mask,
                            extra_hits: extra,
                            order: row.order,
                            recency_raw: row.recency_raw.clone(),
                            recency_utc: row.recency_utc,
                            hit: row.hit.clone(),
                        });
                    }
                }
            }
        } else {
            let scopes = readable_scopes(reader);
            let marks = vec!["?"; scopes.len()].join(",");

            // Pass 1: active memories (usually small).
            {
                let mut memory_sql = format!(
                    "SELECT kind, memory_id, project, text, last_confirmed_at \
                     FROM auto_memories WHERE status=? AND scope IN ({marks})"
                );
                let mut mem_args: Vec<SqlValue> = vec![SqlValue::Text(ACTIVE.into())];
                for s in scopes {
                    mem_args.push(SqlValue::Text((*s).into()));
                }
                if let Some(proj) = project {
                    memory_sql.push_str(" AND project=?");
                    mem_args.push(SqlValue::Text(proj.to_string()));
                }
                let mut stmt = self.conn.prepare(&memory_sql)?;
                let mut rows = stmt.query(params_from_iter(mem_args))?;
                while let Some(row) = rows.next()? {
                    total_rows += 1;
                    let text_ref = row.get_ref(3)?.as_str()?;
                    let mut mask = 0u64;
                    let mut extra: Option<Vec<usize>> = None;
                    let mut matched = 0usize;
                    for (idx, &(tok, is_ascii)) in tok_meta.iter().enumerate() {
                        if Self::token_matches(text_ref, tok, is_ascii) {
                            freq[idx] += 1;
                            matched += 1;
                            if idx < 64 {
                                mask |= 1u64 << idx;
                            } else {
                                extra.get_or_insert_with(Vec::new).push(idx);
                            }
                        }
                    }
                    if matched > 0 {
                        let kind_raw = row.get_ref(0)?.as_str()?;
                        let reference = row.get_ref(1)?.as_str()?.to_string();
                        let row_project = row.get_ref(2)?.as_str_or_null()?.filter(|p| !p.is_empty()).map(str::to_string);
                        let recency_raw = row.get_ref(4)?.as_str_or_null()?.unwrap_or("").to_string();
                        candidates.push(Candidate {
                            mask,
                            extra_hits: extra,
                            order: 0,
                            recency_raw,
                            recency_utc: None,
                            hit: SearchHit {
                                kind: format!("memory:{kind_raw}"),
                                reference,
                                project: row_project,
                                text: text_ref.to_string(),
                            },
                        });
                    }
                }
            }

            // Pass 2: summarised sessions — select title & summary separately so SQLite
            // never concatenates strings for non-matching rows. Because `｜` (U+FF5C) is
            // neither in `_WORD` nor `_CJK_RUN`, no search token can straddle it.
            {
                let mut session_sql = format!(
                    "SELECT source_key, project, COALESCE(title, ''), summary, COALESCE(last_activity, '') \
                     FROM auto_sessions WHERE summary IS NOT NULL AND scope IN ({marks})"
                );
                let mut ses_args: Vec<SqlValue> = Vec::new();
                for s in scopes {
                    ses_args.push(SqlValue::Text((*s).into()));
                }
                if let Some(proj) = project {
                    session_sql.push_str(" AND project=?");
                    ses_args.push(SqlValue::Text(proj.to_string()));
                }
                let mut stmt = self.conn.prepare(&session_sql)?;
                let mut rows = stmt.query(params_from_iter(ses_args))?;
                while let Some(row) = rows.next()? {
                    total_rows += 1;
                    let title_ref = row.get_ref(2)?.as_str()?;
                    let summary_ref = row.get_ref(3)?.as_str()?;
                    let mut mask = 0u64;
                    let mut extra: Option<Vec<usize>> = None;
                    let mut matched = 0usize;
                    for (idx, &(tok, is_ascii)) in tok_meta.iter().enumerate() {
                        if Self::token_matches(summary_ref, tok, is_ascii)
                            || (!title_ref.is_empty() && Self::token_matches(title_ref, tok, is_ascii))
                        {
                            freq[idx] += 1;
                            matched += 1;
                            if idx < 64 {
                                mask |= 1u64 << idx;
                            } else {
                                extra.get_or_insert_with(Vec::new).push(idx);
                            }
                        }
                    }
                    if matched > 0 {
                        let reference = row.get_ref(0)?.as_str()?.to_string();
                        let row_project = row.get_ref(1)?.as_str_or_null()?.filter(|p| !p.is_empty()).map(str::to_string);
                        let recency_raw = row.get_ref(4)?.as_str_or_null()?.unwrap_or("").to_string();
                        let mut text = String::with_capacity(title_ref.len() + 3 + summary_ref.len());
                        text.push_str(title_ref);
                        text.push('｜');
                        text.push_str(summary_ref);
                        candidates.push(Candidate {
                            mask,
                            extra_hits: extra,
                            order: 1,
                            recency_raw,
                            recency_utc: None,
                            hit: SearchHit {
                                kind: "session".to_string(),
                                reference,
                                project: row_project,
                                text,
                            },
                        });
                    }
                }
            }
        }

        let known_count = freq.iter().filter(|&&f| f > 0).count();
        if known_count == 0 {
            return Ok(Vec::new());
        }
        let total_f = total_rows as f64;
        let weights: Vec<f64> = freq
            .iter()
            .map(|&f| if f > 0 { (1.0 + total_f / (f as f64)).ln() } else { 0.0 })
            .collect();
        let needed = std::cmp::min(2, known_count);

        struct ScoredHit {
            score_rounded: i64,
            order: i64,
            recency_utc: Option<DateTime<Utc>>,
            recency_raw: String,
            hit: SearchHit,
        }

        let mut scored: Vec<ScoredHit> = Vec::with_capacity(candidates.len());
        for cand in candidates {
            let mut matched = cand.mask.count_ones() as usize;
            if let Some(ref extra) = cand.extra_hits {
                matched += extra.len();
            }
            if matched < needed {
                continue;
            }
            let mut score = 0.0;
            let mut m = cand.mask;
            while m != 0 {
                let idx = m.trailing_zeros() as usize;
                score += weights[idx];
                m &= m - 1;
            }
            if let Some(ref extra) = cand.extra_hits {
                for &idx in extra {
                    score += weights[idx];
                }
            }
            let recency_utc = cand
                .recency_utc
                .or_else(|| parse_timestamp_utc(&cand.recency_raw));
            scored.push(ScoredHit {
                score_rounded: (score * 1_000_000.0).round() as i64,
                order: cand.order,
                recency_utc,
                recency_raw: cand.recency_raw,
                hit: cand.hit,
            });
        }

        // Stable sort matching Python: rarer score rounded to 6 decimals, order (memory before session), newest UTC moment first.
        scored.sort_by(|a, b| {
            b.score_rounded
                .cmp(&a.score_rounded)
                .then_with(|| a.order.cmp(&b.order))
                .then_with(|| match (a.recency_utc, b.recency_utc) {
                    (Some(ta), Some(tb)) => tb.cmp(&ta),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => b.recency_raw.cmp(&a.recency_raw),
                })
        });

        let mut hits: Vec<SearchHit> = Vec::new();
        let mut seen_texts: HashSet<String> = HashSet::new();
        for entry in scored {
            let hit = entry.hit;
            if !is_memory(&hit.kind) && !seen_texts.insert(hit.text.clone()) {
                continue;
            }
            hits.push(hit);
        }

        let top_len = std::cmp::min(limit, hits.len());
        let top: Vec<SearchHit> = hits[..top_len].to_vec();
        let mem_in_top = top.iter().filter(|h| is_memory(&h.kind)).count();
        let wanted = (limit / 2).saturating_sub(mem_in_top);
        let extra: Vec<SearchHit> = hits[top_len..]
            .iter()
            .filter(|h| is_memory(&h.kind))
            .take(wanted)
            .cloned()
            .collect();
        if extra.is_empty() {
            return Ok(top);
        }
        let sessions: Vec<&SearchHit> = top.iter().filter(|h| !is_memory(&h.kind)).collect();
        let drop_from = sessions.len().saturating_sub(extra.len());
        let dropped: HashSet<String> = sessions[drop_from..]
            .iter()
            .map(|h| h.reference.clone())
            .collect();
        let mut out: Vec<SearchHit> = top
            .into_iter()
            .filter(|h| !dropped.contains(&h.reference))
            .collect();
        out.extend(extra);
        Ok(out)
    }

    // ---- vectors ------------------------------------------------------------

    pub fn vector_digests(&self, model: &str) -> Result<HashMap<String, String>> {
        let mut stmt = match self
            .conn
            .prepare("SELECT ref, text_digest FROM auto_vectors WHERE model=?")
        {
            Ok(s) => s,
            Err(_) => return Ok(HashMap::new()), // pre-vectors DB opened read-only
        };
        let rows = stmt.query_map(params![model], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()
            .map_err(Into::into)
    }

    pub fn put_vectors(&mut self, model: &str, items: &[(String, String, Vec<u8>)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO auto_vectors (ref, model, text_digest, vector) VALUES (?, ?, ?, ?) \
                 ON CONFLICT(ref, model) DO UPDATE SET \
                 text_digest=excluded.text_digest, vector=excluded.vector",
            )?;
            for (reference, digest, vector) in items {
                stmt.execute(params![reference, model, digest, vector])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn drop_vectors(&mut self, model: &str, keep: &HashSet<String>) -> Result<usize> {
        let stale: Vec<String> = self
            .vector_digests(model)?
            .into_keys()
            .filter(|r| !keep.contains(r))
            .collect();
        let tx = self.conn.transaction()?;
        {
            let mut stmt =
                tx.prepare("DELETE FROM auto_vectors WHERE model=? AND ref=?")?;
            for reference in &stale {
                stmt.execute(params![model, reference])?;
            }
        }
        let other = tx.execute("DELETE FROM auto_vectors WHERE model != ?", params![model])?;
        tx.commit()?;
        Ok(stale.len() + other)
    }

    pub fn has_vectors(&self, model: &str, project: Option<&str>, reader: Reader) -> Result<bool> {
        let scopes = readable_scopes(reader);
        let marks = vec!["?"; scopes.len()].join(",");
        let in_project = if project.is_some() {
            " AND project=?"
        } else {
            ""
        };
        let sql = format!(
            "SELECT 1 FROM auto_vectors v WHERE v.model=? AND (\
             EXISTS (SELECT 1 FROM auto_memories m WHERE m.memory_id=v.ref \
             AND m.status=? AND m.scope IN ({marks}){in_project}) \
             OR EXISTS (SELECT 1 FROM auto_sessions s WHERE s.source_key=v.ref \
             AND s.summary IS NOT NULL AND s.scope IN ({marks}){in_project})\
             ) LIMIT 1"
        );
        let mut args: Vec<SqlValue> = vec![
            SqlValue::Text(model.to_string()),
            SqlValue::Text(ACTIVE.into()),
        ];
        for s in scopes {
            args.push(SqlValue::Text((*s).into()));
        }
        if let Some(proj) = project {
            args.push(SqlValue::Text(proj.to_string()));
        }
        for s in scopes {
            args.push(SqlValue::Text((*s).into()));
        }
        if let Some(proj) = project {
            args.push(SqlValue::Text(proj.to_string()));
        }
        let found: Option<i64> = match self
            .conn
            .query_row(&sql, params_from_iter(args), |row| row.get(0))
            .optional()
        {
            Ok(v) => v,
            Err(_) => return Ok(false),
        };
        Ok(found.is_some())
    }

    pub fn vectors(&self, model: &str, refs: &HashSet<String>) -> Result<HashMap<String, Vec<u8>>> {
        let mut out = HashMap::new();
        self.visit_vectors(model, |reference, blob| {
            if refs.contains(reference) {
                out.insert(reference.to_string(), blob.to_vec());
            }
        })?;
        Ok(out)
    }

    /// Stream `(ref, blob)` slices directly from SQLite without cloning unreferenced rows.
    /// Critical for low-RAM `auto search` across thousands of 1024-dim vectors.
    pub fn visit_vectors(
        &self,
        model: &str,
        mut visitor: impl FnMut(&str, &[u8]),
    ) -> Result<()> {
        let mut stmt = match self
            .conn
            .prepare("SELECT ref, vector FROM auto_vectors WHERE model=?")
        {
            Ok(s) => s,
            Err(_) => return Ok(()),
        };
        let mut rows = stmt.query(params![model])?;
        while let Some(row) = rows.next()? {
            let reference = row.get_ref(0)?.as_str()?;
            let blob = row.get_ref(1)?.as_blob()?;
            visitor(reference, blob);
        }
        Ok(())
    }

    // ---- runs and file actions ----------------------------------------------

    pub fn start_run(&self, run_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO auto_runs (run_id, started_at) VALUES (?, ?)",
            params![run_id, now_iso(None)],
        )?;
        Ok(())
    }

    pub fn finish_run(&self, run_id: &str, report: &serde_json::Value) -> Result<()> {
        let report_json = serde_json::to_string(report)?;
        self.conn.execute(
            "UPDATE auto_runs SET finished_at=?, report_json=? WHERE run_id=?",
            params![now_iso(None), report_json, run_id],
        )?;
        Ok(())
    }

    pub fn last_run(&self) -> Result<Option<(String, Option<String>, serde_json::Value)>> {
        let row = self
            .conn
            .query_row(
                "SELECT run_id, finished_at, report_json FROM auto_runs \
                 ORDER BY started_at DESC LIMIT 1",
                [],
                |row| {
                    let run_id: String = row.get(0)?;
                    let finished_at: Option<String> = row.get(1)?;
                    let report_json: Option<String> = row.get(2)?;
                    let report = report_json
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_else(|| serde_json::json!({}));
                    Ok((run_id, finished_at, report))
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn file_action(&self, path: &Path) -> Result<Option<FileActionRow>> {
        let key = path_to_posix(path);
        self.conn
            .query_row(
                "SELECT target, source_bytes, source_mtime_ns, purged_at, content_sha256 \
                 FROM auto_files WHERE path=?",
                params![key],
                |row| {
                    let purged: Option<String> = row.get(3)?;
                    Ok(FileActionRow {
                        target: row.get(0)?,
                        source_bytes: row.get(1)?,
                        source_mtime_ns: row.get(2)?,
                        purged_at: purged.filter(|s| !s.is_empty()),
                        content_sha256: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_file_action(
        &self,
        path: &Path,
        action: &str,
        target: &Path,
        source_bytes: i64,
        source_mtime_ns: i64,
        target_bytes: i64,
        content_sha256: &str,
        now: Option<DateTime<Utc>>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO auto_files (path, action, target, source_bytes, \
             source_mtime_ns, target_bytes, content_sha256, done_at, purged_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL)",
            params![
                path_to_posix(path),
                action,
                path_to_posix(target),
                source_bytes,
                source_mtime_ns,
                target_bytes,
                content_sha256,
                now_iso(now),
            ],
        )?;
        Ok(())
    }

    pub fn file_actions(
        &self,
        action: &str,
        unpurged_before: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        let (sql, args): (&str, Vec<SqlValue>) = match unpurged_before {
            Some(cutoff) => (
                "SELECT path, done_at FROM auto_files WHERE action=? \
                 AND purged_at IS NULL AND done_at < ? ORDER BY path",
                vec![
                    SqlValue::Text(action.to_string()),
                    SqlValue::Text(cutoff.to_string()),
                ],
            ),
            None => (
                "SELECT path, done_at FROM auto_files WHERE action=? ORDER BY path",
                vec![SqlValue::Text(action.to_string())],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params_from_iter(args), |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn mark_purged(&self, path: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE auto_files SET purged_at=? WHERE path=?",
            params![now_iso(None), path],
        )?;
        Ok(())
    }

    pub fn counts(&self) -> Result<BTreeMap<String, i64>> {
        if let Some(fast) = read_fast_counts(&self.conn)? {
            return Ok(fast);
        }
        let mut result = BTreeMap::new();
        if self.has_fast_count_indexes.get() {
            // Use covering/partial indexes so SQLite never scans multi-KB summary/digest pages.
            let sessions: i64 =
                self.conn
                    .query_row("SELECT count(*) FROM auto_sessions", [], |row| row.get(0))?;
            let sessions_with_summary: i64 = self.conn.query_row(
                "SELECT count(*) FROM auto_sessions WHERE summary IS NOT NULL",
                [],
                |row| row.get(0),
            )?;
            let sessions_pending: i64 = self.conn.query_row(
                "SELECT count(*) FROM auto_sessions \
                 WHERE digest_version > curated_version \
                 AND digest IS NOT NULL AND digest != '' AND project IS NOT NULL",
                [],
                |row| row.get(0),
            )?;
            result.insert("sessions".to_string(), sessions);
            result.insert("sessions_with_summary".to_string(), sessions_with_summary);
            result.insert("sessions_pending".to_string(), sessions_pending);
        } else {
            for (label, sql) in [
                ("sessions", "SELECT count(*) FROM auto_sessions"),
                (
                    "sessions_with_summary",
                    "SELECT count(*) FROM auto_sessions WHERE summary IS NOT NULL",
                ),
                (
                    "sessions_pending",
                    "SELECT count(*) FROM auto_sessions WHERE digest_version > curated_version \
                     AND digest IS NOT NULL AND digest != '' AND project IS NOT NULL",
                ),
            ] {
                let count: i64 = self.conn.query_row(sql, [], |row| row.get(0))?;
                result.insert(label.to_string(), count);
            }
        }
        for (label, sql) in [
            (
                "memories_active",
                "SELECT count(*) FROM auto_memories WHERE status='active'",
            ),
            (
                "memories_superseded",
                "SELECT count(*) FROM auto_memories WHERE status='superseded'",
            ),
            (
                "memories_retired",
                "SELECT count(*) FROM auto_memories WHERE status='retired'",
            ),
            (
                "memories_stale",
                "SELECT count(*) FROM auto_memories WHERE status='stale'",
            ),
        ] {
            let count: i64 = self.conn.query_row(sql, [], |row| row.get(0))?;
            result.insert(label.to_string(), count);
        }
        Ok(result)
    }
}
