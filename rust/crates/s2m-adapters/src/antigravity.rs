use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use regex::Regex;
use rusqlite::Connection;
use s2m_core::models::{PipelineAdapter, SessionMessage, SessionRecord};
use s2m_core::workspace::resolve_non_strict;
use serde_json::Value;

use crate::base::{
    file_session_touches_date, for_each_jsonl, glob_files, make_message, open_sqlite_readonly,
    parse_datetime_opt, percent_decode, skipped_file_reason, value_to_string, ContentDigest,
};

pub const TRANSCRIPT: &str = "transcript_full.jsonl";
pub const TRANSCRIPT_GLOB: &str = "brain/*/.system_generated/logs/transcript_full.jsonl";
pub const SUMMARIES_DB: &str = "conversation_summaries.db";
pub const HOME_ID: &str = "antigravity@cli";

fn request_re() -> &'static Option<Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?s)\A\s*<USER_REQUEST>\s*(.*)\s*</USER_REQUEST>\s*(?:<(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>.*)?\s*\z",
        )
        .ok()
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationInfo {
    pub workspace: Option<PathBuf>,
    pub title: Option<String>,
    pub modified: Option<DateTime<FixedOffset>>,
}

/// Reads Antigravity CLI conversations, read-only.
pub struct AntigravityAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl AntigravityAdapter {
    pub const TOOL: &'static str = "antigravity";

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
        let session_id = conversation_id(path);
        let info = conversation_info(&data_root(path), &session_id);
        let cwd = info.workspace.clone();
        let mut digest = ContentDigest::new();
        let mut messages: Vec<SessionMessage> = Vec::new();
        let mut first: Option<DateTime<FixedOffset>> = None;
        let mut last: Option<DateTime<FixedOffset>> = None;

        let mut add = |line: &str| digest.add(line);
        for_each_jsonl(path, Some(&mut add), |line_number, row| {
            let moment = parse_time_value(row.get("created_at"));
            if moment.is_some() {
                if first.is_none() {
                    first = moment;
                }
                last = moment;
            }
            let role = match row.get("type").and_then(Value::as_str) {
                Some("USER_INPUT") => "user",
                Some("PLANNER_RESPONSE") => "assistant",
                _ => return Ok(()),
            };
            let Some(content) = row.get("content").and_then(Value::as_str) else {
                return Ok(());
            };
            let text = if role == "user" {
                extract_request(content)
            } else {
                content.trim().to_string()
            };
            if text.is_empty() {
                return Ok(());
            }
            let locator = match row.get("step_index") {
                Some(Value::Null) | None => format!("step:{line_number}"),
                Some(v) => format!("step:{}", value_to_string(v)),
            };
            messages.push(make_message(
                Self::TOOL,
                &session_id,
                path,
                line_number,
                role,
                &text,
                moment,
                cwd.as_deref(),
                Some(locator),
            ));
            Ok(())
        })?;

        Ok(SessionRecord {
            tool: Self::TOOL.to_string(),
            session_id,
            source_path: path.to_path_buf(),
            started_at: first,
            updated_at: info.modified.or(last).or(first),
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

impl PipelineAdapter for AntigravityAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, _date: &str) -> Result<Vec<PathBuf>> {
        Ok(glob_files(&self.root, &[TRANSCRIPT_GLOB]))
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

/// `brain/<id>/.system_generated/logs/transcript_full.jsonl` -> `<id>`.
pub fn conversation_id(transcript: &Path) -> String {
    transcript
        .ancestors()
        .nth(3)
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `brain/<id>/.system_generated/logs/transcript_full.jsonl` -> data root.
pub fn data_root(transcript: &Path) -> PathBuf {
    transcript
        .ancestors()
        .nth(5)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

pub fn transcript_path(root: &Path, session_id: &str) -> PathBuf {
    root.join("brain")
        .join(session_id)
        .join(".system_generated")
        .join("logs")
        .join(TRANSCRIPT)
}

fn connect_summaries(root: &Path) -> Option<Connection> {
    let database = root.join(SUMMARIES_DB);
    if !database.is_file() {
        return None;
    }
    open_sqlite_readonly(&database).ok()
}

fn extract_workspace(raw: Option<&str>) -> Option<PathBuf> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let arr = parsed.as_array()?;
    for item in arr {
        let uri = value_to_string(item);
        if let Some(rest) = uri.strip_prefix("file://") {
            // Strip optional authority (only handle empty authority `file:///path`).
            let path_part = if rest.starts_with('/') {
                rest
            } else if let Some(idx) = rest.find('/') {
                &rest[idx..]
            } else {
                continue;
            };
            // Drop query/fragment if any.
            let path_part = path_part
                .split(['?', '#'])
                .next()
                .unwrap_or(path_part);
            if !path_part.is_empty() {
                return Some(PathBuf::from(percent_decode(path_part)));
            }
        }
    }
    None
}

/// Workspace, title, and last modification time of a conversation from `conversation_summaries.db`.
pub fn conversation_info(root: &Path, session_id: &str) -> ConversationInfo {
    let Some(conn) = connect_summaries(root) else {
        return ConversationInfo::default();
    };
    let row: std::result::Result<(Option<String>, Option<String>, Option<String>), _> = conn
        .query_row(
            "SELECT workspace_uris, title, last_modified_time FROM conversation_summaries \
             WHERE conversation_id=?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        );
    let Ok((uris, title_opt, modified_opt)) = row else {
        return ConversationInfo::default();
    };
    let title = title_opt
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let modified = modified_opt.as_deref().and_then(parse_antigravity_time);
    ConversationInfo {
        workspace: extract_workspace(uris.as_deref()),
        title,
        modified,
    }
}

/// Conversation IDs started in `workspace`, most recently changed first.
pub fn conversations_of(root: &Path, workspace: &Path, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let wanted = resolve_non_strict(workspace);
    let Some(conn) = connect_summaries(root) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, workspace_uris FROM conversation_summaries \
         ORDER BY last_modified_time DESC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    }) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for row in rows.flatten() {
        let (identifier, uris) = row;
        if let Some(folder) = extract_workspace(uris.as_deref()) {
            if resolve_non_strict(&folder) == wanted {
                found.push(identifier);
                if found.len() >= limit {
                    break;
                }
            }
        }
    }
    found
}

fn extract_request(content: &str) -> String {
    if let Some(re) = request_re() {
        if let Some(caps) = re.captures(content) {
            if let Some(inner) = caps.get(1) {
                return inner.as_str().trim().to_string();
            }
        }
    }
    content.trim().to_string()
}

fn parse_time_value(value: Option<&Value>) -> Option<DateTime<FixedOffset>> {
    parse_antigravity_time(value?.as_str()?)
}

fn parse_antigravity_time(raw: &str) -> Option<DateTime<FixedOffset>> {
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.replacen(' ', "T", 1);
    parse_datetime_opt(Some(&normalized))
}
