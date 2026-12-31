use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use s2m_core::models::{PipelineAdapter, SessionMessage, SessionRecord};
use serde_json::{Map, Value};

use crate::base::{
    datetime_from_millis, make_message, open_sqlite_readonly, timestamps_touch_date, truthy_string,
};

/// Reads OpenCode SQLite databases (both `session_v2`/`session_message` and legacy
/// `session`/`message`/`part` schemas).
pub struct OpenCodeAdapter {
    pub path: PathBuf,
}

impl OpenCodeAdapter {
    pub const TOOL: &'static str = "opencode";

    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn read_sessions(&self, date_filter: Option<&str>, target_session: Option<&str>) -> Result<Vec<SessionRecord>> {
        if !self.path.is_file() {
            return Ok(Vec::new());
        }
        let conn = open_sqlite_readonly(&self.path)?;
        let tables = table_names(&conn)?;
        let has_v2 = tables.contains("session_v2") && tables.contains("session_message");
        let has_legacy = tables.contains("session") && tables.contains("message") && tables.contains("part");

        let mut sources: Vec<(&str, bool)> = Vec::new();
        if has_v2 {
            sources.push(("session_v2", true));
        }
        if tables.contains("session") {
            sources.push(("session", false));
        }

        let mut seen = HashSet::new();
        let mut records = Vec::new();

        for (table, from_v2) in sources {
            let cols = table_columns(&conn, table)?;
            let workspace_expr = if cols.contains("workspace_id") {
                "workspace_id"
            } else {
                "NULL"
            };
            let query = format!(
                "SELECT id, directory, time_created, time_updated, {workspace_expr} \
                 FROM {table} ORDER BY time_created, id"
            );
            let mut stmt = conn.prepare(&query)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let session_id = value_ref_to_string(row.get_ref(0)?);
                if let Some(target) = target_session {
                    if session_id != target {
                        continue;
                    }
                }
                if !seen.insert(session_id.clone()) {
                    continue;
                }
                let directory = value_ref_to_string(row.get_ref(1)?);
                let time_created = value_ref_to_i64(row.get_ref(2)?);
                let time_updated = value_ref_to_i64(row.get_ref(3)?);
                let workspace_id: Option<String> = match row.get_ref(4)? {
                    ValueRef::Null => None,
                    other => Some(value_ref_to_string(other)),
                };
                let started_at = time_created.and_then(datetime_from_millis);
                let updated_at = time_updated.and_then(datetime_from_millis);
                if let Some(date) = date_filter {
                    if !timestamps_touch_date(date, &[started_at, updated_at]) {
                        continue;
                    }
                }
                let cwd = PathBuf::from(directory);
                let mut messages = Vec::new();
                if from_v2 {
                    messages = read_v2_messages(&conn, &self.path, &session_id, &cwd)?;
                }
                if messages.is_empty() && has_legacy {
                    messages = read_legacy_messages(&conn, &self.path, &session_id, &cwd)?;
                }
                records.push(SessionRecord {
                    tool: Self::TOOL.to_string(),
                    session_id,
                    source_path: self.path.clone(),
                    started_at,
                    updated_at,
                    cwd: Some(cwd),
                    repo_root: None,
                    tool_workspace_id: workspace_id,
                    messages,
                    home_id: None,
                    agent: None,
                    content_digest: None,
                    record_count: 0,
                });
            }
        }
        Ok(records)
    }
}

impl PipelineAdapter for OpenCodeAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, _date: &str) -> Result<Vec<PathBuf>> {
        if self.path.is_file() {
            Ok(vec![self.path.clone()])
        } else {
            Ok(Vec::new())
        }
    }

    fn read_session(&self, path: &Path, session_id: &str) -> Result<Option<SessionRecord>> {
        let adapter = OpenCodeAdapter::new(path);
        Ok(adapter
            .read_sessions(None, Some(session_id))?
            .into_iter()
            .next())
    }

    fn iter_sessions(&self, date: &str) -> Result<Vec<SessionRecord>> {
        self.read_sessions(Some(date), None)
    }
}

fn read_v2_messages(
    conn: &Connection,
    source_path: &Path,
    session_id: &str,
    cwd: &Path,
) -> Result<Vec<SessionMessage>> {
    let mut messages = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT type, seq, time_created, data FROM session_message \
         WHERE session_id = ?1 ORDER BY seq",
    )?;
    let mut rows = stmt.query([session_id])?;
    while let Some(row) = rows.next()? {
        let role = value_ref_to_string(row.get_ref(0)?);
        if !matches!(role.as_str(), "user" | "assistant") {
            continue;
        }
        let seq = value_ref_to_i64(row.get_ref(1)?).unwrap_or(0);
        let time_created = value_ref_to_i64(row.get_ref(2)?);
        let data = value_ref_to_string(row.get_ref(3)?);
        let Ok(payload) = json_object(&data) else {
            continue;
        };
        for text in v2_texts(&role, &payload) {
            messages.push(make_message(
                OpenCodeAdapter::TOOL,
                session_id,
                source_path,
                seq,
                &role,
                &text,
                time_created.and_then(datetime_from_millis),
                Some(cwd),
                None,
            ));
        }
    }
    Ok(messages)
}

fn read_legacy_messages(
    conn: &Connection,
    source_path: &Path,
    session_id: &str,
    cwd: &Path,
) -> Result<Vec<SessionMessage>> {
    let mut messages = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT m.data, p.data, p.time_created \
         FROM message m \
         JOIN part p ON p.message_id = m.id AND p.session_id = m.session_id \
         WHERE m.session_id = ?1 \
         ORDER BY m.time_created, m.id, p.id",
    )?;
    let mut rows = stmt.query([session_id])?;
    let mut index: i64 = 0;
    while let Some(row) = rows.next()? {
        index += 1;
        let message_data = value_ref_to_string(row.get_ref(0)?);
        let part_data = value_ref_to_string(row.get_ref(1)?);
        let part_time_created = value_ref_to_i64(row.get_ref(2)?);
        let (Ok(message_json), Ok(part_json)) = (json_object(&message_data), json_object(&part_data))
        else {
            continue;
        };
        if part_json.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let Some(text) = part_json.get("text").and_then(Value::as_str) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let role =
            truthy_string(message_json.get("role")).unwrap_or_else(|| "unknown".to_string());
        messages.push(make_message(
            OpenCodeAdapter::TOOL,
            session_id,
            source_path,
            index,
            &role,
            text,
            part_time_created.and_then(datetime_from_millis),
            Some(cwd),
            None,
        ));
    }
    Ok(messages)
}

fn v2_texts(role: &str, payload: &Map<String, Value>) -> Vec<String> {
    if role == "user" {
        return match payload.get("text").and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => vec![text.to_string()],
            _ => Vec::new(),
        };
    }
    let mut texts = Vec::new();
    if let Some(content) = payload.get("content").and_then(Value::as_array) {
        for item in content {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            if let Some(text) = obj.get("text").and_then(Value::as_str) {
                if !text.trim().is_empty() {
                    texts.push(text.to_string());
                }
            }
        }
    }
    texts
}

fn table_names(conn: &Connection) -> Result<HashSet<String>> {
    let mut names = HashSet::new();
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for name in rows {
        names.insert(name?);
    }
    Ok(names)
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut cols = HashSet::new();
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for col in rows {
        cols.insert(col?);
    }
    Ok(cols)
}

fn json_object(value: &str) -> Result<Map<String, Value>> {
    let loaded: Value = serde_json::from_str(value)?;
    match loaded {
        Value::Object(map) => Ok(map),
        _ => Ok(Map::new()),
    }
}

fn value_ref_to_i64(val: ValueRef<'_>) -> Option<i64> {
    match val {
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(f) if f.is_finite() => Some(f as i64),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_ref_to_string(val: ValueRef<'_>) -> String {
    match val {
        ValueRef::Null => "None".to_string(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}
