use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, FixedOffset};
use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use s2m_core::models::{expand_user, path_to_posix, PipelineAdapter, SessionMessage, SessionRecord};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::base::{
    datetime_from_millis, file_modified_at_utc, file_session_touches_date, for_each_jsonl,
    glob_files, jsonl_candidate_paths, make_message, open_sqlite_readonly, parent_name, path_stem,
    relative_components, skipped_file_reason, truthy_string, ContentDigest,
};

pub const STORE_GLOB: &str = "*/*/store.db";
pub const TRANSCRIPT_GLOBS: &[&str] = &["*/*/*.jsonl", "*/agent-transcripts/*/*.jsonl"];
pub const HOME_ID: &str = "cursor@main";
pub const CLI_HOME_ID: &str = "cursor-cli@main";

fn user_query_re() -> &'static Option<Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<user_query>\s*(.*?)\s*</user_query>").ok())
}

fn workspace_path_re() -> &'static Option<Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^Workspace Path:\s*(.+?)\s*$").ok())
}

fn slug_non_alnum_re() -> &'static Option<Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^a-zA-Z0-9]+").ok())
}

/// Reads Cursor chat stores: `<root>/<workspace hash>/<session id>/store.db`.
pub struct CursorAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl CursorAdapter {
    pub const TOOL: &'static str = "cursor";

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
        let conn = open_sqlite_readonly(path)?;
        let meta = read_cursor_meta(&conn)?;
        let session_id =
            truthy_string(meta.get("agentId")).unwrap_or_else(|| parent_name(path));
        let started_at = parse_millis_value(meta.get("createdAt"));
        let updated_at = file_modified_at_utc(path);
        let mut cwd: Option<PathBuf> = None;
        let mut messages: Vec<SessionMessage> = Vec::new();
        let mut digest = ContentDigest::new();

        let mut stmt = conn
            .prepare("SELECT rowid, id, data FROM blobs ORDER BY rowid")
            .with_context(|| format!("{}: failed to query blobs table", path_to_posix(path)))?;
        let mut rows = stmt
            .query([])
            .with_context(|| format!("{}: failed to iterate blobs table", path_to_posix(path)))?;

        while let Some(row) = rows
            .next()
            .with_context(|| format!("{}: failed to read blob row", path_to_posix(path)))?
        {
            let rowid: i64 = row.get(0)?;
            let blob_id: String = value_ref_to_string(row.get_ref(1)?);
            let data_bytes: Vec<u8> = value_ref_to_bytes(row.get_ref(2)?);

            let mut hasher = Sha256::new();
            hasher.update(&data_bytes);
            let blob_hash = hex::encode(hasher.finalize());
            digest.add(&format!("{blob_id}:{blob_hash}"));

            let blob = json_object_from_blob(&data_bytes)?;
            let role =
                truthy_string(blob.get("role")).unwrap_or_else(|| "unknown".to_string());
            if role == "system" {
                continue;
            }
            let raw_texts = cursor_texts_from_content(blob.get("content"), false);
            if cwd.is_none() {
                cwd = first_workspace_path(&raw_texts);
            }
            let text = raw_texts
                .iter()
                .map(|t| cursor_clean_text(t))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if text.trim().is_empty() {
                continue;
            }
            messages.push(make_message(
                Self::TOOL,
                &session_id,
                path,
                rowid,
                &role,
                &text,
                None,
                cwd.as_deref(),
                Some(format!("blob:{blob_id}")),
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
            tool_workspace_id: None,
            messages,
            home_id: Some(HOME_ID.to_string()),
            agent: Some(Self::TOOL.to_string()),
            content_digest: Some(digest.value()),
            record_count: digest.record_count,
        })
    }
}

impl PipelineAdapter for CursorAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, _date: &str) -> Result<Vec<PathBuf>> {
        Ok(glob_files(&self.root, &[STORE_GLOB]))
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

/// Reads Cursor agent transcripts (JSONL).
pub struct CursorCliAdapter {
    pub root: PathBuf,
    skipped: Mutex<Vec<String>>,
}

impl CursorCliAdapter {
    pub const TOOL: &'static str = "cursor-cli";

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
        let session_id = path_stem(path);
        let mut cwd = cwd_from_cursor_project_path(&self.root, path);
        let updated_at = file_modified_at_utc(path);
        let mut messages: Vec<SessionMessage> = Vec::new();
        let mut digest = ContentDigest::new();
        let mut position: i64 = -1;

        let mut add = |line: &str| digest.add(line);
        for_each_jsonl(path, Some(&mut add), |line_number, event| {
            position += 1;
            let role =
                truthy_string(event.get("role")).unwrap_or_else(|| "unknown".to_string());
            let Some(message) = event.get("message").and_then(Value::as_object) else {
                return Ok(());
            };
            let raw_texts = cursor_texts_from_content(message.get("content"), false);
            if cwd.is_none() {
                cwd = first_workspace_path(&raw_texts);
            }
            let text = raw_texts
                .iter()
                .map(|t| cursor_clean_text(t))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if text.trim().is_empty() {
                return Ok(());
            }
            messages.push(make_message(
                Self::TOOL,
                &session_id,
                path,
                line_number,
                &role,
                &text,
                None,
                cwd.as_deref(),
                Some(format!("msg:{position}")),
            ));
            Ok(())
        })?;

        Ok(SessionRecord {
            tool: Self::TOOL.to_string(),
            session_id,
            source_path: path.to_path_buf(),
            started_at: None,
            updated_at,
            cwd,
            repo_root: None,
            tool_workspace_id: None,
            messages,
            home_id: Some(CLI_HOME_ID.to_string()),
            agent: Some(Self::TOOL.to_string()),
            content_digest: Some(digest.value()),
            record_count: digest.record_count,
        })
    }
}

impl PipelineAdapter for CursorCliAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, date: &str) -> Result<Vec<PathBuf>> {
        let modified: Vec<String> = TRANSCRIPT_GLOBS.iter().map(|s| (*s).to_string()).collect();
        Ok(jsonl_candidate_paths(
            &self.root,
            date,
            &[],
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

/// Extract text strings from Cursor message content, skipping `redacted-reasoning` blocks.
pub fn cursor_texts_from_content(value: Option<&Value>, clean: bool) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::String(s) => {
            let text = if clean {
                cursor_clean_text(s)
            } else {
                s.trim().to_string()
            };
            if text.is_empty() {
                Vec::new()
            } else {
                vec![text]
            }
        }
        Value::Array(items) => {
            let mut texts = Vec::new();
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                if obj.get("type").and_then(Value::as_str) == Some("redacted-reasoning") {
                    continue;
                }
                if let Some(block_text) = obj.get("text").and_then(Value::as_str) {
                    if !block_text.trim().is_empty() {
                        texts.push(if clean {
                            cursor_clean_text(block_text)
                        } else {
                            block_text.trim().to_string()
                        });
                    }
                }
            }
            texts
        }
        _ => Vec::new(),
    }
}

/// Extract the contents inside `<user_query>...</user_query>` if present, else trim.
pub fn cursor_clean_text(value: &str) -> String {
    if let Some(re) = user_query_re() {
        if let Some(caps) = re.captures(value) {
            if let Some(inner) = caps.get(1) {
                return inner.as_str().trim().to_string();
            }
        }
    }
    value.trim().to_string()
}

/// The name Cursor gave the chat in `store.db`, if any.
pub fn session_title(path: &Path) -> Option<String> {
    let conn = open_sqlite_readonly(path).ok()?;
    let meta = read_cursor_meta(&conn).ok()?;
    meta.get("name")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn first_workspace_path(values: &[String]) -> Option<PathBuf> {
    let re = workspace_path_re().as_ref()?;
    for value in values {
        if let Some(caps) = re.captures(value) {
            if let Some(path_match) = caps.get(1) {
                let raw = PathBuf::from(path_match.as_str());
                return Some(expand_user(&raw));
            }
        }
    }
    None
}

fn read_cursor_meta(conn: &Connection) -> Result<Map<String, Value>> {
    let mut stmt = conn.prepare("SELECT value FROM meta ORDER BY key LIMIT 1")?;
    let mut rows = stmt.query([])?;
    let Some(row) = rows.next()? else {
        return Ok(Map::new());
    };
    let mut raw = match row.get_ref(0)? {
        ValueRef::Blob(b) => std::str::from_utf8(b)
            .context("cursor meta blob is not valid UTF-8")?
            .to_string(),
        ValueRef::Text(t) => std::str::from_utf8(t)
            .context("cursor meta text is not valid UTF-8")?
            .to_string(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Null => String::new(),
    };
    raw = raw.trim().to_string();
    if !raw.is_empty() && raw.len() % 2 == 0 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        let decoded = hex::decode(&raw).context("cursor meta hex decode failed")?;
        raw = String::from_utf8(decoded).context("cursor meta decoded hex is not valid UTF-8")?;
    }
    if raw.is_empty() {
        return Ok(Map::new());
    }
    let loaded: Value = serde_json::from_str(&raw).context("cursor meta is not valid JSON")?;
    match loaded {
        Value::Object(map) => Ok(map),
        _ => Ok(Map::new()),
    }
}

fn json_object_from_blob(raw: &[u8]) -> Result<Map<String, Value>> {
    if !raw.starts_with(b"{") {
        return Ok(Map::new());
    }
    let text = std::str::from_utf8(raw).context("cursor blob is not valid UTF-8")?;
    let loaded: Value = serde_json::from_str(text).map_err(|err| anyhow!("malformed JSON: {err}"))?;
    match loaded {
        Value::Object(map) => Ok(map),
        _ => Ok(Map::new()),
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

fn value_ref_to_bytes(val: ValueRef<'_>) -> Vec<u8> {
    match val {
        ValueRef::Null => b"None".to_vec(),
        ValueRef::Integer(i) => i.to_string().into_bytes(),
        ValueRef::Real(f) => f.to_string().into_bytes(),
        ValueRef::Text(t) => t.to_vec(),
        ValueRef::Blob(b) => b.to_vec(),
    }
}

fn parse_millis_value(value: Option<&Value>) -> Option<DateTime<FixedOffset>> {
    let val = value?;
    let millis = match val {
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => return None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else {
                let f = n.as_f64()?;
                if !f.is_finite() {
                    return None;
                }
                f as i64
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok()?,
    };
    datetime_from_millis(millis)
}

fn cwd_from_cursor_project_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let parts = relative_components(root, path)?;
    let slug = parts.first()?;
    path_from_cursor_project_slug(slug)
}

fn path_from_cursor_project_slug(slug: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = slug.split('-').collect();
    if parts.first().copied() != Some("Users") {
        return None;
    }
    let mut current = PathBuf::from("/");
    let mut index = 0;
    while index < parts.len() {
        if !current.exists() {
            return None;
        }
        let (child, consumed) = longest_child_match(&current, &parts, index)?;
        current = child;
        index += consumed;
    }
    Some(current)
}

fn longest_child_match(current: &Path, parts: &[&str], index: usize) -> Option<(PathBuf, usize)> {
    let entries = std::fs::read_dir(current).ok()?;
    let mut best: Option<(PathBuf, usize)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let normalized = cursor_slug_component(&name);
        if normalized.is_empty() {
            continue;
        }
        let norm_parts: Vec<&str> = normalized.split('-').collect();
        let token_count = norm_parts.len();
        if index + token_count > parts.len() {
            continue;
        }
        if parts[index..index + token_count].join("-") == normalized
            && best.as_ref().is_none_or(|(_, best_len)| token_count > *best_len)
        {
            best = Some((entry.path(), token_count));
        }
    }
    best
}

fn cursor_slug_component(value: &str) -> String {
    let replaced = match slug_non_alnum_re() {
        Some(re) => re.replace_all(value, "-").into_owned(),
        None => value.to_string(),
    };
    replaced.trim_matches('-').to_string()
}
