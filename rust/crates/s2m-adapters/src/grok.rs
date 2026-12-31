use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use s2m_core::models::{PipelineAdapter, SessionMessage, SessionRecord};
use serde_json::{Map, Value};

use crate::base::{
    file_session_touches_date, for_each_jsonl, glob_files, make_message, parent_name,
    parse_datetime_opt, percent_decode, skipped_file_reason, text_from_content, truthy_string,
    ContentDigest,
};

pub const CHAT_HISTORY: &str = "chat_history.jsonl";
pub const HOME_ID: &str = "grok@main";

pub struct GrokAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl GrokAdapter {
    pub const TOOL: &'static str = "grok";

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
        let session_dir = path.parent().unwrap_or_else(|| Path::new(""));
        let session_id = session_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let summary = read_summary(&session_dir.join("summary.json"));
        let info = summary.get("info").and_then(Value::as_object);
        let mut cwd_value = info.and_then(|map| truthy_string(map.get("cwd")));
        let encoded_parent = parent_name(session_dir);
        if cwd_value.is_none() {
            let decoded = percent_decode(&encoded_parent);
            if decoded.starts_with('/') {
                cwd_value = Some(decoded);
            }
        }
        let cwd = cwd_value.map(PathBuf::from);
        let started_at = parse_time_field(summary.get("created_at"));
        let updated_at = parse_time_field(summary.get("last_active_at"))
            .or_else(|| parse_time_field(summary.get("updated_at")));

        let mut digest = ContentDigest::new();
        let mut messages: Vec<SessionMessage> = Vec::new();
        let mut position: i64 = -1;
        let mut add = |line: &str| digest.add(line);
        for_each_jsonl(path, Some(&mut add), |line_number, event| {
            position += 1;
            let Some(kind) = event.get("type").and_then(Value::as_str) else {
                return Ok(());
            };
            if !matches!(kind, "user" | "assistant" | "system") {
                return Ok(());
            }
            let text = text_from_content(event.get("content"));
            if text.is_empty() {
                return Ok(());
            }
            messages.push(make_message(
                Self::TOOL,
                &session_id,
                path,
                line_number,
                kind,
                &text,
                None,
                cwd.as_deref(),
                Some(format!("msg:{position}")),
            ));
            Ok(())
        })?;

        let tool_workspace_id = session_dir
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned());

        Ok(SessionRecord {
            tool: Self::TOOL.to_string(),
            session_id,
            source_path: path.to_path_buf(),
            started_at,
            updated_at: updated_at.or(started_at),
            cwd,
            repo_root: None,
            tool_workspace_id,
            messages,
            home_id: Some(HOME_ID.to_string()),
            agent: Some(Self::TOOL.to_string()),
            content_digest: Some(digest.value()),
            record_count: digest.record_count,
        })
    }
}

impl PipelineAdapter for GrokAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, _date: &str) -> Result<Vec<PathBuf>> {
        let pattern = format!("*/*/{CHAT_HISTORY}");
        Ok(glob_files(&self.root, &[&pattern]))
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

fn read_summary(path: &Path) -> Map<String, Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn parse_time_field(value: Option<&Value>) -> Option<DateTime<FixedOffset>> {
    parse_datetime_opt(value.and_then(Value::as_str))
}
