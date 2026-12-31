use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Map, Value};

use crate::models::{expand_user, path_to_posix};
use crate::workspace::resolve_non_strict;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgenticOsMeta {
    pub session_id: String,
    pub agent_id: String,
    pub cwd: String,
    pub stdout_log: String,
    pub stderr_log: String,
    pub audit_ids: Vec<i64>,
}

#[derive(Debug, Clone)]
pub struct AgenticOsIndex {
    pub db_path: PathBuf,
    sessions: HashMap<PathBuf, AgenticOsMeta>,
}

impl AgenticOsIndex {
    fn open_read_only(db_path: &Path) -> rusqlite::Result<Connection> {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA query_only=1;")?;
        Ok(conn)
    }

    pub fn open(db_path: &Path) -> rusqlite::Result<Self> {
        let conn = Self::open_read_only(db_path)?;
        let mut stmt = conn.prepare(
            "SELECT id, agent_id, cwd, stdout_log, stderr_log FROM sessions",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut sessions = HashMap::new();
        for (session_id, agent_id, cwd, stdout_raw, stderr_raw) in rows {
            let stdout = expand_user(Path::new(&stdout_raw));
            let stderr = expand_user(Path::new(&stderr_raw));
            let audit_ids = Self::audit_ids_for_session(&conn, &session_id);
            let meta = AgenticOsMeta {
                session_id,
                agent_id,
                cwd,
                stdout_log: path_to_posix(&stdout),
                stderr_log: path_to_posix(&stderr),
                audit_ids,
            };
            sessions.insert(resolve_non_strict(&stdout), meta.clone());
            sessions.insert(resolve_non_strict(&stderr), meta);
        }

        Ok(Self {
            db_path: db_path.to_path_buf(),
            sessions,
        })
    }

    fn audit_ids_for_session(conn: &Connection, session_id: &str) -> Vec<i64> {
        let mut stmt = match conn.prepare(
            "SELECT id FROM audit_events WHERE domain = 'session' AND entity_id = ? ORDER BY id",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let ids = match stmt.query_map(params![session_id], |row| row.get::<_, i64>(0)) {
            Ok(iter) => iter.filter_map(Result::ok).collect(),
            Err(_) => Vec::new(),
        };
        ids
    }

    pub fn lookup_log_path(&self, path: &Path) -> Option<&AgenticOsMeta> {
        let resolved = resolve_non_strict(&expand_user(path));
        self.sessions.get(&resolved)
    }

    pub fn registered_log_paths_for_date(&self, date: &str) -> rusqlite::Result<HashSet<PathBuf>> {
        let conn = Self::open_read_only(&self.db_path)?;
        let mut stmt = conn.prepare(
            "SELECT stdout_log, stderr_log, started_at, updated_at FROM sessions",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut paths = HashSet::new();
        for (stdout_raw, stderr_raw, started_at, updated_at) in rows {
            if !session_touches_date(date, &started_at, &updated_at) {
                continue;
            }
            paths.insert(resolve_non_strict(&expand_user(Path::new(&stdout_raw))));
            paths.insert(resolve_non_strict(&expand_user(Path::new(&stderr_raw))));
        }
        Ok(paths)
    }

    pub fn enrich_evidence_record(
        &self,
        record: &Map<String, Value>,
        source_path: &Path,
    ) -> Map<String, Value> {
        let Some(meta) = self.lookup_log_path(source_path) else {
            return record.clone();
        };
        let mut enriched = record.clone();
        enriched.insert(
            "agentic_os_session_id".to_string(),
            Value::String(meta.session_id.clone()),
        );
        enriched.insert(
            "agentic_os_agent_id".to_string(),
            Value::String(meta.agent_id.clone()),
        );
        if !meta.audit_ids.is_empty() {
            enriched.insert("agentic_os_audit_ids".to_string(), json!(meta.audit_ids));
        }
        enriched
    }
}

fn session_touches_date(date: &str, started_at: &str, updated_at: &str) -> bool {
    started_at.contains(date) || updated_at.contains(date)
}
