use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use s2m_core::models::{PipelineAdapter, SessionMessage, SessionRecord};
use serde_json::{Map, Value};

use crate::base::{
    datetime_from_micros, file_session_touches_date, for_each_jsonl, jsonl_candidate_paths,
    make_message, parent_name, parse_datetime_opt, relative_components, skipped_file_reason,
    split_date, truthy_string, ContentDigest,
};

pub const SESSION_FILE: &str = "session.jsonl";
pub const HOME_ID: &str = "muse@main";

type PendingMessage = (i64, String, String, Option<DateTime<FixedOffset>>, String);

pub struct MuseAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl MuseAdapter {
    pub const TOOL: &'static str = "muse";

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

    pub fn read_file(&self, path: &Path) -> Result<SessionRecord> {
        let mut session_id = parent_name(path);
        let mut cwd: Option<PathBuf> = None;
        let mut started_at: Option<DateTime<FixedOffset>> = None;
        let mut updated_at: Option<DateTime<FixedOffset>> = None;
        let mut digest = ContentDigest::new();
        let mut pending: Vec<PendingMessage> = Vec::new();
        let mut index: i64 = 0;

        let mut add = |line: &str| digest.add(line);
        for_each_jsonl(path, Some(&mut add), |_line_number, line| {
            for record in unwrap_frame(line) {
                index += 1;
                let recorded_at = parse_muse_time(record.get("recorded_at"));
                if started_at.is_none() {
                    started_at = recorded_at;
                }
                if recorded_at.is_some() {
                    updated_at = recorded_at;
                }
                if let Some(stream) = record.get("stream").and_then(Value::as_object) {
                    if stream.get("kind").and_then(Value::as_str) == Some("session") {
                        if let Some(sid) = truthy_string(stream.get("id")) {
                            session_id = sid;
                        }
                    }
                }
                let Some(payload) = record.get("payload").and_then(Value::as_object) else {
                    continue;
                };
                if cwd.is_none() {
                    cwd = extract_workspace(payload);
                }
                let Some((role, text)) = extract_turn(payload) else {
                    continue;
                };
                let Some(record_id) = record.get("id").and_then(Value::as_str) else {
                    continue;
                };
                pending.push((
                    index,
                    role.to_string(),
                    text.to_string(),
                    recorded_at,
                    format!("rec:{record_id}"),
                ));
            }
            Ok(())
        })?;

        let messages: Vec<SessionMessage> = pending
            .into_iter()
            .map(|(line_number, role, text, timestamp, locator)| {
                make_message(
                    Self::TOOL,
                    &session_id,
                    path,
                    line_number,
                    &role,
                    &text,
                    timestamp,
                    cwd.as_deref(),
                    Some(locator),
                )
            })
            .collect();

        Ok(SessionRecord {
            tool: Self::TOOL.to_string(),
            session_id,
            source_path: path.to_path_buf(),
            started_at,
            updated_at,
            cwd,
            repo_root: None,
            tool_workspace_id: None,
            messages,
            home_id: Some(HOME_ID.to_string()),
            agent: Some(Self::TOOL.to_string()),
            content_digest: Some(digest.value()),
            record_count: digest.record_count,
        })
    }
}

impl PipelineAdapter for MuseAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, date: &str) -> Result<Vec<PathBuf>> {
        let (year, month, day) = split_date(date)?;
        let primary = vec![format!("{year}/{month}/{day}/*/{SESSION_FILE}")];
        let modified = vec![format!("*/*/*/*/{SESSION_FILE}")];
        let root = self.root.clone();
        Ok(jsonl_candidate_paths(
            &self.root,
            date,
            &primary,
            &modified,
            Some(move |candidate: &Path| in_hidden_directory(candidate, &root)),
        ))
    }

    fn read_session(&self, path: &Path, session_id: &str) -> Result<Option<SessionRecord>> {
        let record = self.read_file(path)?;
        if record.session_id == session_id {
            Ok(Some(record))
        } else {
            Ok(None)
        }
    }

    fn iter_sessions(&self, date: &str) -> Result<Vec<SessionRecord>> {
        let mut skipped = Vec::new();
        let mut records = Vec::new();
        for path in self.discover_sessions(date)? {
            match self.read_file(&path) {
                Ok(record) => {
                    if file_session_touches_date(&record, date) {
                        records.push(record);
                    }
                }
                Err(err) => {
                    skipped.push(skipped_file_reason(Self::TOOL, &path, &err));
                }
            }
        }
        *self.skipped.lock().unwrap_or_else(|e| e.into_inner()) = skipped;
        Ok(records)
    }
}

fn in_hidden_directory(path: &Path, root: &Path) -> bool {
    let Some(parts) = relative_components(root, path) else {
        return false;
    };
    if parts.len() <= 1 {
        return false;
    }
    parts[..parts.len() - 1]
        .iter()
        .any(|part| part.starts_with('.'))
}

fn unwrap_frame(line: Map<String, Value>) -> Vec<Map<String, Value>> {
    if !line.contains_key("retained_frame") {
        return vec![line];
    }
    let Some(children) = line.get("children").and_then(Value::as_array) else {
        return vec![line];
    };
    let mut unwrapped = Vec::new();
    for child in children {
        let Some(record_json) = child.get("record_json").and_then(Value::as_str) else {
            continue;
        };
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(record_json) {
            unwrapped.push(map);
        }
    }
    unwrapped
}

fn extract_workspace(payload: &Map<String, Value>) -> Option<PathBuf> {
    let holders = [
        payload.get("record").and_then(Value::as_object),
        payload.get("event").and_then(Value::as_object),
        Some(payload),
    ];
    for holder in holders.into_iter().flatten() {
        for key in ["workspace_root", "cwd"] {
            if let Some(s) = holder.get(key).and_then(Value::as_str) {
                if !s.is_empty() {
                    return Some(PathBuf::from(s));
                }
            }
        }
    }
    None
}

fn extract_turn(payload: &Map<String, Value>) -> Option<(&'static str, &str)> {
    let event = payload.get("event").and_then(Value::as_object)?;
    let kind = event.get("kind").and_then(Value::as_str)?;
    if payload.get("kind").and_then(Value::as_str) == Some("run") && kind == "started" {
        let prompt = event.get("prompt").and_then(Value::as_str)?;
        if !prompt.trim().is_empty() {
            return Some(("user", prompt));
        }
    }
    if kind == "assistant_message_committed" {
        let text = event.get("text").and_then(Value::as_str)?;
        if !text.trim().is_empty() {
            return Some(("assistant", text));
        }
    }
    None
}

fn parse_muse_time(value: Option<&Value>) -> Option<DateTime<FixedOffset>> {
    let val = value?;
    match val {
        Value::Bool(_) => None,
        Value::Number(n) => {
            let micros = if let Some(i) = n.as_i64() {
                i
            } else {
                let f = n.as_f64()?;
                if !f.is_finite() {
                    return None;
                }
                f as i64
            };
            datetime_from_micros(micros)
        }
        Value::String(s) => parse_datetime_opt(Some(s)),
        _ => None,
    }
}
