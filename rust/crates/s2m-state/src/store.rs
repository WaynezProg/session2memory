//! Persistent SQLite `StateStore` with exact schema parity to Python `state/store.py`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use s2m_core::agent_metadata::{sanitize_agent_metadata, AGENT_METADATA_KEYS};
use s2m_core::agentic_os_index::AgenticOsIndex;
use s2m_core::ids::{
    candidate_id_for, evidence_id_for, memory_entry_id_for, review_id_for,
};
use s2m_core::models::{
    path_to_posix, AgentMetadata, EvidencePointer, ExtractionSource, MemoryCandidate, MemoryKind,
    WorkspaceIdentity,
};
use s2m_core::review_normalize::normalize_review_text;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::migrate::migrate_legacy_output;
use crate::sources::SourceRegistry;
use crate::timestamps::{json_dumps_pretty_sorted, now_utc_iso, unlink_missing_ok};

/// Exact verbatim schema from `src/session2memory/state/schema.sql`.
pub const SCHEMA_SQL: &str = include_str!("schema.sql");

#[derive(Debug, Error)]
pub enum StateStoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredCandidate {
    pub candidate: MemoryCandidate,
    pub candidate_id: String,
    pub evidence_id: String,
    pub review_id: String,
    pub review_status: String,
    pub review_note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFileRow {
    pub id: i64,
    pub tool: String,
    pub path: String,
    pub digest: String,
    pub mtime_ns: i64,
    pub last_imported_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntryRow {
    pub memory_entry_id: String,
    pub workspace_id: String,
    pub candidate_id: Option<String>,
    pub kind: String,
    pub text: String,
    pub evidence_id: String,
    pub review_ref: String,
    pub tool: Option<String>,
    pub session_id: Option<String>,
    pub message_start: Option<i64>,
    pub message_end: Option<i64>,
    pub agent_metadata_json: Option<String>,
    pub status: String,
    pub supersedes_id: Option<String>,
    pub promoted_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncTargetRow {
    pub workspace_id: String,
    pub target: String,
    pub dest_path: String,
    pub content_hash: String,
    pub last_synced_at: String,
}

pub struct StateStore {
    conn: Connection,
    output_dir: Option<PathBuf>,
}

impl StateStore {
    pub fn from_connection(conn: Connection, output_dir: Option<PathBuf>) -> Self {
        Self { conn, output_dir }
    }

    /// Open (creating parent directories and applying schema) a read-write `StateStore`.
    pub fn open(db_path: &Path, output_dir: Option<&Path>) -> Result<Self, StateStoreError> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        let store = Self {
            conn,
            output_dir: output_dir.map(Path::to_path_buf),
        };
        store.apply_schema()?;
        if let Some(out) = output_dir {
            migrate_legacy_output(&store, out)?;
        }
        Ok(store)
    }

    /// Safely open an existing database read-only without creating the DB file or parent dirs.
    /// Returns `Ok(None)` if `db_path` does not exist.
    pub fn open_read_only(db_path: &Path) -> Result<Option<Self>, StateStoreError> {
        if !db_path.is_file() {
            return Ok(None);
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let _ = conn.execute_batch("PRAGMA query_only=1;");
        Ok(Some(Self {
            conn,
            output_dir: None,
        }))
    }

    pub fn close(self) -> Result<(), StateStoreError> {
        self.conn
            .close()
            .map_err(|(_, err)| StateStoreError::Sqlite(err))
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn output_dir(&self) -> Option<&Path> {
        self.output_dir.as_deref()
    }

    pub fn sources(&self) -> SourceRegistry<'_> {
        SourceRegistry::new(&self.conn)
    }

    pub fn upsert_workspace(&self, workspace: &WorkspaceIdentity) -> Result<(), StateStoreError> {
        self.conn.execute(
            "INSERT INTO workspaces (
                workspace_id, canonical_path, repo_root, opened_cwd, tool_workspace_id
            ) VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(workspace_id) DO UPDATE SET
                canonical_path=excluded.canonical_path,
                repo_root=excluded.repo_root,
                opened_cwd=excluded.opened_cwd,
                tool_workspace_id=excluded.tool_workspace_id",
            params![
                workspace.workspace_id,
                path_to_posix(&workspace.canonical_path),
                workspace.repo_root.as_deref().map(path_to_posix),
                workspace.opened_cwd.as_deref().map(path_to_posix),
                workspace.tool_workspace_id,
            ],
        )?;
        Ok(())
    }

    /// Return `true` when digest or `mtime_ns` changed (needs re-import).
    pub fn upsert_source_file(
        &self,
        tool: &str,
        path: &str,
        digest: &str,
        mtime_ns: i64,
    ) -> Result<bool, StateStoreError> {
        let existing = self.get_source_file(tool, path)?;
        let now = now_utc_iso();
        match existing {
            None => {
                self.conn.execute(
                    "INSERT INTO source_files (tool, path, digest, mtime_ns, last_imported_at)
                     VALUES (?, ?, ?, ?, ?)",
                    params![tool, path, digest, mtime_ns, now],
                )?;
                Ok(true)
            }
            Some(row) if row.digest == digest && row.mtime_ns == mtime_ns => Ok(false),
            Some(_) => {
                self.conn.execute(
                    "UPDATE source_files
                     SET digest=?, mtime_ns=?, last_imported_at=?
                     WHERE tool=? AND path=?",
                    params![digest, mtime_ns, now, tool, path],
                )?;
                Ok(true)
            }
        }
    }

    pub fn get_source_file(
        &self,
        tool: &str,
        path: &str,
    ) -> Result<Option<SourceFileRow>, StateStoreError> {
        self.conn
            .query_row(
                "SELECT id, tool, path, digest, mtime_ns, last_imported_at
                 FROM source_files WHERE tool=? AND path=?",
                params![tool, path],
                |row| {
                    Ok(SourceFileRow {
                        id: row.get(0)?,
                        tool: row.get(1)?,
                        path: row.get(2)?,
                        digest: row.get(3)?,
                        mtime_ns: row.get(4)?,
                        last_imported_at: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(StateStoreError::from)
    }

    pub fn upsert_candidate(
        &self,
        import_date: &str,
        candidate: &MemoryCandidate,
    ) -> Result<StoredCandidate, StateStoreError> {
        let normalized = normalize_review_text(&candidate.text);
        let agent_metadata_json = agent_metadata_to_json(candidate.agent_metadata.as_ref());
        let evidence_id = evidence_id_for(
            &candidate.evidence.tool,
            &candidate.evidence.session_id,
            candidate.evidence.message_start,
            candidate.evidence.message_end,
            &candidate.evidence.digest,
        );
        let candidate_id = candidate_id_for(
            &candidate.workspace_id,
            candidate.kind.as_str(),
            &normalized,
            &candidate.evidence.digest,
        );
        let review_id = review_id_for(&candidate_id);

        let existing: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT review_status, review_note FROM candidates WHERE candidate_id=?",
                params![candidate_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (review_status, review_note) =
            existing.unwrap_or_else(|| ("pending".to_string(), String::new()));

        self.conn.execute(
            "INSERT INTO candidates (
                candidate_id, import_date, workspace_id, kind, text, text_normalized,
                extraction, confidence, evidence_quote, durable, evidence_id, review_id,
                review_status, review_note, tool, session_id, source_path,
                message_start, message_end, message_digest, workspace_path, agent_metadata_json
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(candidate_id) DO UPDATE SET
                import_date=excluded.import_date,
                text=excluded.text,
                text_normalized=excluded.text_normalized,
                extraction=excluded.extraction,
                confidence=excluded.confidence,
                evidence_quote=excluded.evidence_quote,
                durable=excluded.durable,
                agent_metadata_json=excluded.agent_metadata_json",
            params![
                candidate_id,
                import_date,
                candidate.workspace_id,
                candidate.kind.as_str(),
                candidate.text,
                normalized,
                candidate.extraction.as_str(),
                candidate.confidence,
                candidate.evidence_quote,
                i64::from(candidate.durable),
                evidence_id,
                review_id,
                review_status,
                review_note,
                candidate.evidence.tool,
                candidate.evidence.session_id,
                path_to_posix(&candidate.evidence.source_path),
                candidate.evidence.message_start,
                candidate.evidence.message_end,
                candidate.evidence.digest,
                candidate.evidence.workspace_path.as_deref().map(path_to_posix),
                agent_metadata_json,
            ],
        )?;

        Ok(StoredCandidate {
            candidate: candidate.clone(),
            candidate_id,
            evidence_id,
            review_id,
            review_status,
            review_note,
        })
    }

    pub fn list_candidates_for_date(
        &self,
        import_date: &str,
    ) -> Result<Vec<StoredCandidate>, StateStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT candidate_id, workspace_id, kind, text, extraction, confidence, evidence_quote,
                    durable, evidence_id, review_id, review_status, review_note, tool, session_id,
                    source_path, message_start, message_end, message_digest, workspace_path,
                    agent_metadata_json
             FROM candidates WHERE import_date=? ORDER BY evidence_id",
        )?;
        let rows = stmt
            .query_map(params![import_date], row_to_stored)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_candidates_in_range(
        &self,
        date_from: &str,
        date_to: &str,
    ) -> Result<Vec<(String, StoredCandidate)>, StateStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT import_date, candidate_id, workspace_id, kind, text, extraction, confidence,
                    evidence_quote, durable, evidence_id, review_id, review_status, review_note,
                    tool, session_id, source_path, message_start, message_end, message_digest,
                    workspace_path, agent_metadata_json
             FROM candidates
             WHERE import_date >= ? AND import_date <= ?
             ORDER BY import_date, evidence_id, candidate_id",
        )?;
        let rows = stmt
            .query_map(params![date_from, date_to], |row| {
                let import_date: String = row.get(0)?;
                let stored = row_to_stored_offset(row, 1)?;
                Ok((import_date, stored))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn update_review_status(
        &self,
        review_id: &str,
        status: &str,
        note: Option<&str>,
    ) -> Result<(), StateStoreError> {
        match note {
            None => {
                self.conn.execute(
                    "UPDATE candidates SET review_status=? WHERE review_id=?",
                    params![status, review_id],
                )?;
            }
            Some(n) => {
                self.conn.execute(
                    "UPDATE candidates SET review_status=?, review_note=? WHERE review_id=?",
                    params![status, n, review_id],
                )?;
            }
        }
        Ok(())
    }

    pub fn get_candidate_by_review_id(
        &self,
        review_id: &str,
    ) -> Result<Option<StoredCandidate>, StateStoreError> {
        self.conn
            .query_row(
                "SELECT candidate_id, workspace_id, kind, text, extraction, confidence, evidence_quote,
                        durable, evidence_id, review_id, review_status, review_note, tool, session_id,
                        source_path, message_start, message_end, message_digest, workspace_path,
                        agent_metadata_json
                 FROM candidates WHERE review_id=?",
                params![review_id],
                row_to_stored,
            )
            .optional()
            .map_err(StateStoreError::from)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_memory_entry(
        &self,
        workspace_id: &str,
        candidate_id: Option<&str>,
        kind: &str,
        text: &str,
        evidence_id: &str,
        review_ref: &str,
        tool: &str,
        session_id: &str,
        message_start: Option<i64>,
        message_end: Option<i64>,
        agent_metadata: Option<&AgentMetadata>,
        supersedes_id: Option<&str>,
    ) -> Result<String, StateStoreError> {
        let memory_entry_id = memory_entry_id_for(workspace_id, evidence_id, review_ref);
        let promoted_at = now_utc_iso();
        self.conn.execute(
            "INSERT INTO memory_entries (
                memory_entry_id, workspace_id, candidate_id, kind, text,
                evidence_id, review_ref, tool, session_id, message_start, message_end,
                agent_metadata_json, status, supersedes_id, promoted_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?)
            ON CONFLICT(memory_entry_id) DO NOTHING",
            params![
                memory_entry_id,
                workspace_id,
                candidate_id,
                kind,
                text,
                evidence_id,
                review_ref,
                tool,
                session_id,
                message_start,
                message_end,
                agent_metadata_to_json(agent_metadata),
                supersedes_id,
                promoted_at,
            ],
        )?;
        Ok(memory_entry_id)
    }

    pub fn list_active_memory_entries(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<MemoryEntryRow>, StateStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT memory_entry_id, workspace_id, candidate_id, kind, text, evidence_id,
                    review_ref, tool, session_id, message_start, message_end,
                    agent_metadata_json, status, supersedes_id, promoted_at
             FROM memory_entries
             WHERE workspace_id=? AND status='active'
             ORDER BY promoted_at",
        )?;
        let rows = stmt
            .query_map(params![workspace_id], row_to_memory_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_memory_status(
        &self,
        memory_entry_id: &str,
        status: &str,
    ) -> Result<bool, StateStoreError> {
        let count = self.conn.execute(
            "UPDATE memory_entries SET status=? WHERE memory_entry_id=?",
            params![status, memory_entry_id],
        )?;
        Ok(count > 0)
    }

    pub fn get_memory_entry(
        &self,
        memory_entry_id: &str,
    ) -> Result<Option<MemoryEntryRow>, StateStoreError> {
        self.conn
            .query_row(
                "SELECT memory_entry_id, workspace_id, candidate_id, kind, text, evidence_id,
                        review_ref, tool, session_id, message_start, message_end,
                        agent_metadata_json, status, supersedes_id, promoted_at
                 FROM memory_entries WHERE memory_entry_id=?",
                params![memory_entry_id],
                row_to_memory_entry,
            )
            .optional()
            .map_err(StateStoreError::from)
    }

    pub fn set_memory_supersedes(
        &self,
        memory_entry_id: &str,
        supersedes_id: &str,
    ) -> Result<bool, StateStoreError> {
        let count = self.conn.execute(
            "UPDATE memory_entries SET supersedes_id=? WHERE memory_entry_id=?",
            params![supersedes_id, memory_entry_id],
        )?;
        Ok(count > 0)
    }

    pub fn list_sync_targets(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<SyncTargetRow>, StateStoreError> {
        if let Some(ws) = workspace_id {
            let mut stmt = self.conn.prepare(
                "SELECT workspace_id, target, dest_path, content_hash, last_synced_at
                 FROM sync_targets WHERE workspace_id=? ORDER BY target, dest_path",
            )?;
            let rows = stmt
                .query_map(params![ws], row_to_sync_target)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT workspace_id, target, dest_path, content_hash, last_synced_at
                 FROM sync_targets ORDER BY workspace_id, target, dest_path",
            )?;
            let rows = stmt
                .query_map([], row_to_sync_target)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        }
    }

    pub fn get_sync_hash(
        &self,
        workspace_id: &str,
        target: &str,
        dest_path: &str,
    ) -> Result<Option<String>, StateStoreError> {
        self.conn
            .query_row(
                "SELECT content_hash FROM sync_targets
                 WHERE workspace_id=? AND target=? AND dest_path=?",
                params![workspace_id, target, dest_path],
                |row| row.get(0),
            )
            .optional()
            .map_err(StateStoreError::from)
    }

    pub fn record_sync_hash(
        &self,
        workspace_id: &str,
        target: &str,
        dest_path: &str,
        content_hash: &str,
    ) -> Result<(), StateStoreError> {
        let now = now_utc_iso();
        self.conn.execute(
            "INSERT INTO sync_targets (workspace_id, target, dest_path, content_hash, last_synced_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(workspace_id, target, dest_path) DO UPDATE SET
                 content_hash=excluded.content_hash,
                 last_synced_at=excluded.last_synced_at",
            params![workspace_id, target, dest_path, content_hash, now],
        )?;
        Ok(())
    }

    pub fn workspaces(&self) -> Result<BTreeMap<String, WorkspaceIdentity>, StateStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT workspace_id, canonical_path, repo_root, opened_cwd, tool_workspace_id
             FROM workspaces",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                let canonical_raw: Option<String> = row.get(1)?;
                let repo_raw: Option<String> = row.get(2)?;
                let cwd_raw: Option<String> = row.get(3)?;
                let tool_ws: Option<String> = row.get(4)?;
                Ok((
                    id.clone(),
                    WorkspaceIdentity {
                        workspace_id: id,
                        canonical_path: PathBuf::from(canonical_raw.unwrap_or_default()),
                        repo_root: repo_raw.filter(|s| !s.is_empty()).map(PathBuf::from),
                        opened_cwd: cwd_raw.filter(|s| !s.is_empty()).map(PathBuf::from),
                        tool_workspace_id: tool_ws.filter(|s| !s.is_empty()),
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn export_output(
        &self,
        output_dir: &Path,
        import_date: &str,
        scanned_tools: &[String],
        source_roots: &BTreeMap<String, PathBuf>,
        skipped: &[String],
        session_count: usize,
        message_count: usize,
        filtered_count: usize,
        agentic_os_index: Option<&AgenticOsIndex>,
    ) -> Result<(), StateStoreError> {
        let stored = self.list_candidates_for_date(import_date)?;
        let workspaces = self.workspaces()?;
        crate::writer::write_output(crate::writer::WriteOutputParams {
            output_dir,
            date: import_date,
            candidates: None,
            stored_candidates: Some(&stored),
            workspaces: &workspaces,
            scanned_tools,
            source_roots,
            skipped,
            session_count,
            message_count,
            filtered_count,
            dry_run: false,
            agentic_os_index,
            redact_exports: true,
        })
        .map_err(|e| StateStoreError::Other(e.to_string()))
    }

    pub fn export_memory_entries(&self, output_dir: &Path) -> Result<Vec<String>, StateStoreError> {
        let active_rows = {
            let mut stmt = self.conn.prepare(
                "SELECT memory_entry_id, workspace_id, candidate_id, kind, text, evidence_id,
                        review_ref, tool, session_id, message_start, message_end,
                        agent_metadata_json, status, supersedes_id, promoted_at
                 FROM memory_entries
                 WHERE status='active'
                 ORDER BY workspace_id, promoted_at, memory_entry_id",
            )?;
            let iter = stmt.query_map([], row_to_memory_entry)?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let managed_workspace_ids: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT workspace_id FROM memory_entries ORDER BY workspace_id",
            )?;
            let iter = stmt.query_map([], |row| row.get::<_, String>(0))?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut grouped: BTreeMap<String, Vec<&MemoryEntryRow>> = BTreeMap::new();
        for row in &active_rows {
            grouped
                .entry(row.workspace_id.clone())
                .or_default()
                .push(row);
        }

        let memories_dir = output_dir.join("memories");
        fs::create_dir_all(&memories_dir)?;
        for workspace_id in &managed_workspace_ids {
            let memory_path = memories_dir.join(format!("{workspace_id}.md"));
            let rows_for_ws = grouped.get(workspace_id).map(Vec::as_slice).unwrap_or(&[]);
            if rows_for_ws.is_empty() {
                unlink_missing_ok(&memory_path);
                continue;
            }
            fs::write(
                memory_path,
                render_memory_markdown(workspace_id, rows_for_ws),
            )?;
        }
        self.update_manifest_memory_files(output_dir, active_rows.len())?;
        Ok(managed_workspace_ids)
    }

    fn update_manifest_memory_files(
        &self,
        output_dir: &Path,
        active_count: usize,
    ) -> Result<(), StateStoreError> {
        let manifest_path = output_dir.join("manifest.json");
        if !manifest_path.is_file() {
            return Ok(());
        }
        let raw = fs::read_to_string(&manifest_path)?;
        let loaded: Value = serde_json::from_str(&raw)?;
        let Some(mut obj) = loaded.as_object().cloned() else {
            return Ok(());
        };
        let mut combined: BTreeSet<String> = BTreeSet::new();
        if let Some(arr) = obj.get("output_files").and_then(Value::as_array) {
            for item in arr {
                let s = match item {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if !s.starts_with("memories/") {
                    combined.insert(s);
                }
            }
        }
        let memories_dir = output_dir.join("memories");
        if memories_dir.is_dir() {
            for entry in fs::read_dir(&memories_dir)?.filter_map(Result::ok) {
                let path = entry.path();
                if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
                    if let Ok(rel) = path.strip_prefix(output_dir) {
                        combined.insert(path_to_posix(rel));
                    }
                }
            }
        }
        obj.insert(
            "output_files".to_string(),
            Value::Array(combined.into_iter().map(Value::String).collect()),
        );
        if let Some(Value::Object(counts)) = obj.get_mut("counts") {
            counts.insert("durable_memories".to_string(), Value::from(active_count as i64));
        }
        fs::write(
            manifest_path,
            json_dumps_pretty_sorted(&Value::Object(obj)),
        )?;
        Ok(())
    }

    pub fn is_empty(&self) -> Result<bool, StateStoreError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM candidates", [], |row| row.get(0))?;
        Ok(count == 0)
    }

    fn apply_schema(&self) -> Result<(), StateStoreError> {
        self.conn.execute_batch(SCHEMA_SQL)?;
        self.drop_legacy_evidence_unique_index()?;
        self.ensure_columns("candidates", &[("agent_metadata_json", "TEXT")])?;
        self.ensure_columns(
            "memory_entries",
            &[
                ("tool", "TEXT"),
                ("session_id", "TEXT"),
                ("message_start", "INTEGER"),
                ("message_end", "INTEGER"),
                ("agent_metadata_json", "TEXT"),
            ],
        )?;
        Ok(())
    }

    fn drop_legacy_evidence_unique_index(&self) -> Result<(), StateStoreError> {
        let indexes: Vec<(String, i64)> = {
            let mut stmt = self.conn.prepare("PRAGMA index_list(candidates)")?;
            let iter = stmt.query_map([], |row| Ok((row.get(1)?, row.get(2)?)))?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut has_legacy = false;
        for (name, unique) in indexes {
            if unique == 0 {
                continue;
            }
            let safe_name = name.replace('"', "\"\"");
            let cols: Vec<String> = {
                let mut stmt = self
                    .conn
                    .prepare(&format!("PRAGMA index_info(\"{safe_name}\")"))?;
                let iter = stmt.query_map([], |row| row.get::<_, String>(2))?;
                iter.collect::<rusqlite::Result<Vec<_>>>()?
            };
            if cols.len() == 1 && cols[0] == "evidence_id" {
                has_legacy = true;
                break;
            }
        }
        if !has_legacy {
            return Ok(());
        }
        let columns: Vec<String> = {
            let mut stmt = self.conn.prepare("PRAGMA table_info(candidates)")?;
            let iter = stmt.query_map([], |row| row.get::<_, String>(1))?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let col_list = columns.join(", ");
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch("ALTER TABLE candidates RENAME TO _candidates_legacy;")?;
        tx.execute_batch(SCHEMA_SQL)?;
        tx.execute_batch(&format!(
            "INSERT INTO candidates ({col_list}) SELECT {col_list} FROM _candidates_legacy;
             DROP TABLE _candidates_legacy;"
        ))?;
        tx.commit()?;
        Ok(())
    }

    fn ensure_columns(&self, table: &str, columns: &[(&str, &str)]) -> Result<(), StateStoreError> {
        let existing: HashSet<String> = {
            let mut stmt = self.conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let iter = stmt.query_map([], |row| row.get::<_, String>(1))?;
            iter.collect::<rusqlite::Result<HashSet<_>>>()?
        };
        for (name, col_type) in columns {
            if !existing.contains(*name) {
                self.conn
                    .execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {col_type};"))?;
            }
        }
        Ok(())
    }
}

fn row_to_stored(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredCandidate> {
    row_to_stored_offset(row, 0)
}

fn row_to_stored_offset(row: &rusqlite::Row<'_>, off: usize) -> rusqlite::Result<StoredCandidate> {
    let candidate_id: String = row.get(off)?;
    let workspace_id: String = row.get(off + 1)?;
    let kind_raw: String = row.get(off + 2)?;
    let text: String = row.get(off + 3)?;
    let extraction_raw: String = row.get(off + 4)?;
    let confidence: Option<f64> = row.get(off + 5)?;
    let evidence_quote: Option<String> = row.get(off + 6)?;
    let durable: i64 = row.get(off + 7)?;
    let evidence_id: String = row.get(off + 8)?;
    let review_id: String = row.get(off + 9)?;
    let review_status: String = row.get(off + 10)?;
    let review_note: String = row.get(off + 11)?;
    let tool: String = row.get(off + 12)?;
    let session_id: String = row.get(off + 13)?;
    let source_path: String = row.get(off + 14)?;
    let message_start: i64 = row.get(off + 15)?;
    let message_end: i64 = row.get(off + 16)?;
    let message_digest: String = row.get(off + 17)?;
    let workspace_path: Option<String> = row.get(off + 18)?;
    let agent_metadata_json: Option<String> = row.get(off + 19)?;

    let evidence = EvidencePointer {
        tool,
        session_id,
        source_path: PathBuf::from(source_path),
        message_start,
        message_end,
        workspace_path: workspace_path.filter(|s| !s.is_empty()).map(PathBuf::from),
        digest: message_digest,
    };
    let kind = MemoryKind::from_str(&kind_raw).unwrap_or(MemoryKind::Daily);
    let extraction = ExtractionSource::from_str(&extraction_raw).unwrap_or(ExtractionSource::Marker);
    let mut candidate = MemoryCandidate::new(kind, text, workspace_id, evidence, durable != 0);
    candidate.extraction = extraction;
    candidate.confidence = confidence;
    candidate.evidence_quote = evidence_quote.filter(|s| !s.is_empty());
    candidate.agent_metadata = agent_metadata_from_json(agent_metadata_json.as_deref());

    Ok(StoredCandidate {
        candidate,
        candidate_id,
        evidence_id,
        review_id,
        review_status,
        review_note,
    })
}

fn row_to_memory_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryEntryRow> {
    Ok(MemoryEntryRow {
        memory_entry_id: row.get(0)?,
        workspace_id: row.get(1)?,
        candidate_id: row.get(2)?,
        kind: row.get(3)?,
        text: row.get(4)?,
        evidence_id: row.get(5)?,
        review_ref: row.get(6)?,
        tool: row.get(7)?,
        session_id: row.get(8)?,
        message_start: row.get(9)?,
        message_end: row.get(10)?,
        agent_metadata_json: row.get(11)?,
        status: row.get(12)?,
        supersedes_id: row.get(13)?,
        promoted_at: row.get(14)?,
    })
}

fn row_to_sync_target(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncTargetRow> {
    Ok(SyncTargetRow {
        workspace_id: row.get(0)?,
        target: row.get(1)?,
        dest_path: row.get(2)?,
        content_hash: row.get(3)?,
        last_synced_at: row.get(4)?,
    })
}

fn render_memory_markdown(workspace_id: &str, rows: &[&MemoryEntryRow]) -> String {
    let mut lines = vec![
        "---".to_string(),
        "hks_type: workspace_memory".to_string(),
        "source_domain: coding_session".to_string(),
        format!("workspace_id: {workspace_id}"),
        "generator: session2memory".to_string(),
        "schema_version: 1".to_string(),
        "---".to_string(),
        format!("# {workspace_id}"),
        String::new(),
    ];
    for row in rows {
        lines.push(memory_entry_line(row));
    }
    let mut out = lines.join("\n");
    out = out.trim_end().to_string();
    out.push('\n');
    out
}

fn memory_entry_line(row: &MemoryEntryRow) -> String {
    let mut metadata = vec![
        ("workspace_id".to_string(), row.workspace_id.clone()),
        ("memory_kind".to_string(), row.kind.clone()),
        (
            "tool".to_string(),
            row.tool
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_string(),
        ),
        (
            "session_id".to_string(),
            row.session_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_string(),
        ),
        ("evidence_id".to_string(), row.evidence_id.clone()),
        ("lines".to_string(), line_range(row)),
        ("review".to_string(), row.review_ref.clone()),
        ("memory_id".to_string(), row.memory_entry_id.clone()),
    ];
    if let Some(agent_meta) = agent_metadata_from_json(row.agent_metadata_json.as_deref()) {
        for &key in AGENT_METADATA_KEYS {
            if let Some(val) = agent_meta.get(key) {
                metadata.push((key.to_string(), val.clone()));
            }
        }
    }
    if let Some(supersedes) = row.supersedes_id.as_deref().filter(|s| !s.is_empty()) {
        metadata.push(("supersedes".to_string(), supersedes.to_string()));
    }
    let meta = metadata
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ");
    format!("- [{}] {} {{{meta}}}", row.kind, row.text)
}

fn line_range(row: &MemoryEntryRow) -> String {
    match row.message_start {
        None => "unknown-unknown".to_string(),
        Some(start) => {
            let end = row.message_end.unwrap_or(start);
            format!("{start}-{end}")
        }
    }
}

pub(crate) fn agent_metadata_to_json(agent_metadata: Option<&AgentMetadata>) -> Option<String> {
    let meta = agent_metadata?;
    if meta.is_empty() {
        return None;
    }
    let mut map = Map::new();
    for (k, v) in meta {
        map.insert(k.clone(), Value::String(v.clone()));
    }
    serde_json::to_string(&map).ok()
}

pub(crate) fn agent_metadata_from_json(raw: Option<&str>) -> Option<AgentMetadata> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let loaded: Value = serde_json::from_str(raw).ok()?;
    let obj = loaded.as_object()?;
    sanitize_agent_metadata(obj)
}
