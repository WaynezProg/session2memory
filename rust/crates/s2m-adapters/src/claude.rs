use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, FixedOffset};
use s2m_core::models::{path_to_posix, PipelineAdapter, SessionMessage, SessionRecord};
use serde_json::Value;

use crate::base::{
    datetime_from_millis, file_session_touches_date, for_each_jsonl, glob_files,
    jsonl_candidate_paths, make_message, parent_name, parse_datetime_opt, path_stem,
    skipped_file_reason, truthy_string, value_to_string, ContentDigest,
};

pub const REQUEST_RECORD_PREFIX: &str = "api-request";

fn is_subagent_path(path: &Path) -> bool {
    path_to_posix(path).contains("/subagents/")
}

fn read_claude_jsonl(path: &Path, tool: &str) -> Result<SessionRecord> {
    let mut session_id = path_stem(path);
    let mut cwd: Option<PathBuf> = None;
    let mut started_at: Option<DateTime<FixedOffset>> = None;
    let mut updated_at: Option<DateTime<FixedOffset>> = None;
    let mut messages: Vec<SessionMessage> = Vec::new();
    let mut digest = ContentDigest::new();

    let mut add = |line: &str| digest.add(line);
    for_each_jsonl(path, Some(&mut add), |line_number, event| {
        if let Some(sid) =
            truthy_string(event.get("sessionId")).or_else(|| truthy_string(event.get("session_id")))
        {
            session_id = sid;
        }
        let ts_val = event
            .get("timestamp")
            .filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
            .or_else(|| event.get("_audit_timestamp"));
        let event_time = ts_val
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
        let event_type = truthy_string(event.get("type")).unwrap_or_default();
        if event_type.starts_with(REQUEST_RECORD_PREFIX) {
            return Ok(());
        }
        let mut texts = Vec::new();
        match message.get("content") {
            Some(Value::String(s)) => texts.push(s.as_str()),
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        texts.push(text);
                    }
                }
            }
            _ => {}
        }
        if !texts.is_empty() {
            let role = truthy_string(message.get("role"))
                .or_else(|| {
                    if event_type.is_empty() {
                        None
                    } else {
                        Some(event_type.clone())
                    }
                })
                .unwrap_or_else(|| "unknown".to_string());
            let locator = event
                .get("uuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|uuid| format!("uuid:{uuid}"));
            messages.push(make_message(
                tool,
                &session_id,
                path,
                line_number,
                &role,
                &texts.join("\n"),
                event_time,
                cwd.as_deref(),
                locator,
            ));
        }
        Ok(())
    })?;

    Ok(SessionRecord {
        tool: tool.to_string(),
        session_id,
        source_path: path.to_path_buf(),
        started_at,
        updated_at,
        cwd,
        repo_root: None,
        tool_workspace_id: Some(parent_name(path)),
        messages,
        home_id: Some(format!("{tool}@main")),
        agent: Some(tool.to_string()),
        content_digest: Some(digest.value()),
        record_count: digest.record_count,
    })
}

fn parse_epoch_ms(value: Option<&Value>) -> Option<DateTime<FixedOffset>> {
    let val = value?;
    if val.is_boolean() {
        return None;
    }
    let millis = if let Some(i) = val.as_i64() {
        i
    } else {
        let f = val.as_f64()?;
        if !f.is_finite() {
            return None;
        }
        f as i64
    };
    datetime_from_millis(millis)
}

pub struct ClaudeAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl ClaudeAdapter {
    pub const TOOL: &'static str = "claude";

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
        read_claude_jsonl(path, Self::TOOL)
    }
}

impl PipelineAdapter for ClaudeAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, date: &str) -> Result<Vec<PathBuf>> {
        let patterns = vec!["**/*.jsonl".to_string()];
        Ok(jsonl_candidate_paths(
            &self.root,
            date,
            &patterns,
            &patterns,
            Some(is_subagent_path),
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

pub struct ClaudeDesktopAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl ClaudeDesktopAdapter {
    pub const TOOL: &'static str = "claude-desktop";
    const DESKTOP_PATTERN: &'static str = "local-agent-mode-sessions/**/.claude/projects/**/*.jsonl";
    const METADATA_PATTERN: &'static str = "claude-code-sessions/**/*.json";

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
        read_claude_jsonl(path, Self::TOOL)
    }

    pub fn read_metadata_file(&self, path: &Path) -> Result<SessionRecord> {
        let raw_text = fs::read_to_string(path)
            .with_context(|| format!("{}: failed to read metadata file", path_to_posix(path)))?;
        let loaded: Value = serde_json::from_str(&raw_text)
            .map_err(|err| anyhow!("{}: malformed JSON: {err}", path_to_posix(path)))?;
        let raw = loaded
            .as_object()
            .ok_or_else(|| anyhow!("{}: expected JSON object", path_to_posix(path)))?;

        let session_id =
            truthy_string(raw.get("sessionId")).unwrap_or_else(|| path_stem(path));
        let started_at = parse_epoch_ms(raw.get("createdAt"));
        let updated_at = parse_epoch_ms(raw.get("lastActivityAt"));
        let cwd = truthy_string(raw.get("cwd"))
            .or_else(|| truthy_string(raw.get("originCwd")))
            .map(PathBuf::from);
        let title = truthy_string(raw.get("title"))
            .unwrap_or_default()
            .trim()
            .to_string();

        let mut messages = Vec::new();
        if !title.is_empty() {
            messages.push(make_message(
                Self::TOOL,
                &session_id,
                path,
                1,
                "assistant",
                &format!("Done: {title}"),
                updated_at.or(started_at),
                cwd.as_deref(),
                None,
            ));
        }

        Ok(SessionRecord {
            tool: Self::TOOL.to_string(),
            session_id,
            source_path: path.to_path_buf(),
            started_at,
            updated_at,
            cwd,
            repo_root: None,
            tool_workspace_id: Some(parent_name(path)),
            messages,
            home_id: None,
            agent: None,
            content_digest: None,
            record_count: 0,
        })
    }
}

impl PipelineAdapter for ClaudeDesktopAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, date: &str) -> Result<Vec<PathBuf>> {
        let patterns = vec![Self::DESKTOP_PATTERN.to_string()];
        let mut paths = jsonl_candidate_paths(
            &self.root,
            date,
            &patterns,
            &patterns,
            Some(is_subagent_path),
        );
        paths.extend(glob_files(&self.root, &[Self::METADATA_PATTERN]));
        Ok(paths)
    }

    fn read_session(&self, path: &Path, session_id: &str) -> Result<Option<SessionRecord>> {
        let record = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            self.read_metadata_file(path)?
        } else {
            self.read_file(path)?
        };
        if record.session_id == session_id {
            Ok(Some(record))
        } else {
            Ok(None)
        }
    }

    fn iter_sessions(&self, date: &str) -> Result<Vec<SessionRecord>> {
        let mut skipped = Vec::new();
        let mut records = Vec::new();

        let patterns = vec![Self::DESKTOP_PATTERN.to_string()];
        for path in jsonl_candidate_paths(
            &self.root,
            date,
            &patterns,
            &patterns,
            Some(is_subagent_path),
        ) {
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

        for path in glob_files(&self.root, &[Self::METADATA_PATTERN]) {
            match self.read_metadata_file(&path) {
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
