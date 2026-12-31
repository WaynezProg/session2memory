use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use s2m_core::models::{PipelineAdapter, SessionMessage, SessionRecord};
use serde_json::Value;

use crate::base::{
    file_session_touches_date, for_each_jsonl, jsonl_candidate_paths, make_message, parent_name,
    parse_datetime_opt, path_stem, skipped_file_reason, truthy_string, value_to_string,
};

pub struct QwenAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl QwenAdapter {
    pub const TOOL: &'static str = "qwen";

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
        let mut session_id = path_stem(path);
        let mut cwd: Option<PathBuf> = None;
        let mut started_at = None;
        let mut updated_at = None;
        let mut messages: Vec<SessionMessage> = Vec::new();

        let mut noop: Option<&mut fn(&str)> = None;
        for_each_jsonl(path, noop.take(), |line_number, event| {
            if let Some(sid) = truthy_string(event.get("sessionId")) {
                session_id = sid;
            }
            let event_time = event
                .get("timestamp")
                .filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
                .map(value_to_string)
                .and_then(|s| parse_datetime_opt(Some(&s)));
            if started_at.is_none() {
                started_at = event_time;
            }
            if event_time.is_some() {
                updated_at = event_time;
            }
            if let Some(cwd_value) = truthy_string(event.get("cwd")) {
                cwd = Some(PathBuf::from(cwd_value));
            }
            let Some(message) = event.get("message").and_then(Value::as_object) else {
                return Ok(());
            };
            let mut texts = Vec::new();
            if let Some(parts) = message.get("parts").and_then(Value::as_array) {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        texts.push(text);
                    }
                }
            }
            if !texts.is_empty() {
                let raw_role = truthy_string(message.get("role"))
                    .or_else(|| truthy_string(event.get("type")))
                    .unwrap_or_else(|| "unknown".to_string());
                let role = if raw_role == "model" {
                    "assistant".to_string()
                } else {
                    raw_role
                };
                messages.push(make_message(
                    Self::TOOL,
                    &session_id,
                    path,
                    line_number,
                    &role,
                    &texts.join("\n"),
                    event_time,
                    cwd.as_deref(),
                    None,
                ));
            }
            Ok(())
        })?;

        let tool_workspace_id = path.parent().map(parent_name);
        Ok(SessionRecord {
            tool: Self::TOOL.to_string(),
            session_id,
            source_path: path.to_path_buf(),
            started_at,
            updated_at,
            cwd,
            repo_root: None,
            tool_workspace_id,
            messages,
            home_id: None,
            agent: None,
            content_digest: None,
            record_count: 0,
        })
    }
}

impl PipelineAdapter for QwenAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, date: &str) -> Result<Vec<PathBuf>> {
        let primary = vec![
            "project*/chats/*.jsonl".to_string(),
            "projects/*/chats/*.jsonl".to_string(),
        ];
        let modified = vec!["**/*.jsonl".to_string()];
        Ok(jsonl_candidate_paths(
            &self.root,
            date,
            &primary,
            &modified,
            None::<fn(&Path) -> bool>,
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
