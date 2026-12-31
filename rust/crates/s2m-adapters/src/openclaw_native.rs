use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, FixedOffset};
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use s2m_core::models::{path_to_posix, PipelineAdapter, SessionMessage, SessionRecord};
use serde_json::Value;

use crate::base::{
    datetime_from_millis, decode_zstd_bytes_bounded, glob_files, make_message,
    open_sqlite_readonly, parse_datetime_opt, skipped_file_reason, text_from_content,
    timestamps_touch_date, truthy_string, value_to_string, ContentDigest,
};

pub const DATABASE_NAME: &str = "openclaw-agent.sqlite";

/// Reads OpenClaw's per-agent session store (`openclaw-agent.sqlite`), read-only.
///
/// Decodes `event_zstd` BLOB rows natively via `zstd` (no external binary).
pub struct OpenClawNativeAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl OpenClawNativeAdapter {
    pub const TOOL: &'static str = "openclaw-native";

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            skipped: Mutex::new(Vec::new()),
        }
    }

    pub fn skipped(&self) -> Vec<String> {
        self.skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Return `(agent_name, db_path)` pairs discovered under `self.root`.
    pub fn databases(&self) -> Vec<(String, PathBuf)> {
        if self.root.is_file() {
            return vec![(agent_for(&self.root), self.root.clone())];
        }
        let pattern = format!("*/agent/{DATABASE_NAME}");
        glob_files(&self.root, &[&pattern])
            .into_iter()
            .map(|path| {
                let agent = path
                    .parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (agent, path)
            })
            .collect()
    }
}

impl PipelineAdapter for OpenClawNativeAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, _date: &str) -> Result<Vec<PathBuf>> {
        Ok(self.databases().into_iter().map(|(_, p)| p).collect())
    }

    fn read_session(&self, path: &Path, session_id: &str) -> Result<Option<SessionRecord>> {
        let (agent, native_id) = match session_id.split_once('/') {
            Some((a, n)) => (a, n),
            None => (session_id, ""),
        };
        let conn = open_sqlite_readonly(path)?;
        let windows = session_windows(&conn, Some(native_id))?;
        let Some((_, started_at, updated_at)) = windows.into_iter().next() else {
            return Ok(None);
        };
        let record = read_session_from_db(
            &conn,
            Self::TOOL,
            path,
            agent,
            native_id,
            started_at,
            updated_at,
        )?;
        Ok(Some(record))
    }

    fn iter_sessions(&self, date: &str) -> Result<Vec<SessionRecord>> {
        let mut skipped = Vec::new();
        let mut records = Vec::new();
        for (agent, path) in self.databases() {
            let conn = match open_sqlite_readonly(&path) {
                Ok(c) => c,
                Err(err) => {
                    skipped.push(skipped_file_reason(Self::TOOL, &path, &err));
                    continue;
                }
            };
            let windows = match session_windows(&conn, None) {
                Ok(w) => w,
                Err(err) => {
                    skipped.push(skipped_file_reason(Self::TOOL, &path, &err));
                    continue;
                }
            };
            for (native_id, started_at, updated_at) in windows {
                if !timestamps_touch_date(date, &[started_at, updated_at]) {
                    continue;
                }
                match read_session_from_db(
                    &conn,
                    Self::TOOL,
                    &path,
                    &agent,
                    &native_id,
                    started_at,
                    updated_at,
                ) {
                    Ok(record) => records.push(record),
                    Err(err) => {
                        skipped.push(skipped_file_reason(Self::TOOL, &path, &err));
                        break;
                    }
                }
            }
        }
        *self.skipped.lock().unwrap_or_else(|e| e.into_inner()) = skipped;
        Ok(records)
    }
}

fn agent_for(database: &Path) -> String {
    let parent = database.parent();
    if parent.and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("agent") {
        parent
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        database
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

fn from_millis_ref(val: ValueRef<'_>) -> Option<DateTime<FixedOffset>> {
    let millis = match val {
        ValueRef::Integer(i) if i > 0 => i,
        ValueRef::Real(f) if f.is_finite() && f > 0.0 => f as i64,
        _ => return None,
    };
    datetime_from_millis(millis)
}

type SessionWindow = (String, Option<DateTime<FixedOffset>>, Option<DateTime<FixedOffset>>);
type PendingEvent = (i64, String, String, Option<DateTime<FixedOffset>>, String);

fn session_windows(
    conn: &Connection,
    filter_session_id: Option<&str>,
) -> Result<Vec<SessionWindow>> {
    let mut columns = HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(session_windows)")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        for col in rows {
            columns.insert(col?);
        }
    }
    let started_col = if columns.contains("created_at") {
        "created_at"
    } else {
        "NULL"
    };
    let updated_col = if columns.contains("transcript_updated_at") {
        "transcript_updated_at"
    } else {
        started_col
    };

    let sql = match filter_session_id {
        None => format!(
            "SELECT session_id, {started_col}, {updated_col} FROM session_windows ORDER BY session_id"
        ),
        Some(_) => format!(
            "SELECT session_id, {started_col}, {updated_col} FROM session_windows WHERE session_id=?1"
        ),
    };
    let mut stmt = conn.prepare(&sql)?;
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
        let sid = match r.get_ref(0)? {
            ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
            ValueRef::Integer(i) => i.to_string(),
            ValueRef::Real(f) => f.to_string(),
            ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
            ValueRef::Null => "None".to_string(),
        };
        let started = from_millis_ref(r.get_ref(1)?);
        let updated = from_millis_ref(r.get_ref(2)?).or(started);
        Ok((sid, started, updated))
    };

    let mut out = Vec::new();
    if let Some(target) = filter_session_id {
        let rows = stmt.query_map([target], map_row)?;
        for row in rows {
            out.push(row?);
        }
    } else {
        let rows = stmt.query_map([], map_row)?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

fn read_session_from_db(
    conn: &Connection,
    tool: &str,
    path: &Path,
    agent: &str,
    native_id: &str,
    started_at: Option<DateTime<FixedOffset>>,
    updated_at: Option<DateTime<FixedOffset>>,
) -> Result<SessionRecord> {
    let session_id = format!("{agent}/{native_id}");
    let mut stmt = conn.prepare(
        "SELECT e.seq, e.event_json, e.event_zstd, e.event_utf8_bytes, i.event_id \
         FROM transcript_events e \
         LEFT JOIN transcript_event_identities i \
         ON i.session_id = e.session_id AND i.seq = e.seq \
         WHERE e.session_id = ?1 ORDER BY e.seq",
    )?;

    let mut raw_rows: Vec<(i64, String, Option<String>)> = Vec::new();
    let mut rows = stmt.query([native_id])?;
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let event_json: Option<String> = row.get(1)?;
        let event_zstd: Option<Vec<u8>> = row.get(2)?;
        let event_utf8_bytes: Option<i64> = row.get(3)?;
        let event_id: Option<String> = row.get(4)?;

        let raw_text = if let Some(blob) = event_zstd {
            if blob.is_empty() {
                event_json.unwrap_or_else(|| "None".to_string())
            } else {
                let expected = event_utf8_bytes
                    .ok_or_else(|| anyhow!("event_zstd row without event_utf8_bytes"))?;
                let expected_usize = usize::try_from(expected).map_err(|_| {
                    anyhow!("event_zstd row seq={seq} has invalid event_utf8_bytes: {expected}")
                })?;
                let decoded = decode_zstd_bytes_bounded(&blob, expected_usize).with_context(|| {
                    format!("{}: failed to decode event_zstd seq={seq}", path_to_posix(path))
                })?;
                String::from_utf8(decoded)
                    .with_context(|| format!("event_zstd row seq={seq} is not valid UTF-8"))?
            }
        } else {
            event_json.unwrap_or_else(|| "None".to_string())
        };

        raw_rows.push((seq, raw_text, event_id));
    }

    let mut digest = ContentDigest::new();
    let mut cwd: Option<PathBuf> = None;
    let mut pending: Vec<PendingEvent> = Vec::new();

    for (seq, raw, event_id) in raw_rows {
        digest.add(&format!("{seq}\t{raw}"));
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|err| anyhow!("{}: seq={seq}: malformed JSON: {err}", path_to_posix(path)))?;
        let Some(event) = parsed.as_object() else {
            continue;
        };
        let event_type = event.get("type").and_then(Value::as_str);
        if event_type == Some("session") {
            if let Some(cwd_val) = truthy_string(event.get("cwd")) {
                cwd = Some(PathBuf::from(cwd_val));
            }
        }
        let Some(message) = event.get("message").and_then(Value::as_object) else {
            continue;
        };
        if event_type != Some("message") {
            continue;
        }
        let role = truthy_string(message.get("role")).unwrap_or_else(|| "unknown".to_string());
        let text = text_from_content(message.get("content"));
        if !matches!(role.as_str(), "user" | "assistant" | "system") || text.is_empty() {
            continue;
        }
        let timestamp = event
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| parse_datetime_opt(Some(s)));
        let identity = event_id
            .filter(|s| !s.is_empty())
            .or_else(|| event.get("id").filter(|v| !matches!(v, Value::Null | Value::Bool(false))).map(value_to_string))
            .unwrap_or_else(|| seq.to_string());
        pending.push((seq, role, text, timestamp, format!("event:{identity}")));
    }

    let messages: Vec<SessionMessage> = pending
        .into_iter()
        .map(|(seq, role, text, timestamp, locator)| {
            make_message(
                tool,
                &session_id,
                path,
                seq,
                &role,
                &text,
                timestamp,
                cwd.as_deref(),
                Some(locator),
            )
        })
        .collect();

    Ok(SessionRecord {
        tool: tool.to_string(),
        session_id,
        source_path: path.to_path_buf(),
        started_at,
        updated_at,
        cwd,
        repo_root: None,
        tool_workspace_id: None,
        messages,
        home_id: Some(format!("openclaw@{agent}")),
        agent: Some(format!("openclaw/{agent}")),
        content_digest: Some(digest.value()),
        record_count: digest.record_count,
    })
}
