use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{Local, NaiveDate, TimeZone};
use regex::Regex;
use s2m_core::models::{path_to_posix, SessionMessage, SessionRecord};
use walkdir::WalkDir;

use crate::base::{
    file_modified_at_local, file_modified_on_date, file_session_touches_date, make_message,
    path_stem, skipped_file_reason,
};

fn iso_prefix_re() -> &'static Option<Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[+-]\d{2}:\d{2}|Z)?\s+").ok()
    })
}

fn hermes_prefix_re() -> &'static Option<Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2},\d{3} \w+\s+").ok())
}

fn role_prefix_re() -> &'static Option<Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\[(user|assistant|tool|system)\]\s*").ok())
}

/// Candidate files under `root` modified on `date`, sorted by path.
pub fn discover_text_log_files(root: &Path, date: &str) -> Vec<PathBuf> {
    if !root.is_dir() {
        return Vec::new();
    }
    let mut paths: Vec<PathBuf> = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .flatten()
        .map(|entry| entry.path().to_path_buf())
        .filter(|path| path.is_file() && file_modified_on_date(path, date))
        .collect();
    paths.sort();
    paths
}

/// Read all text-log sessions under `root` touching `date`.
pub fn iter_text_log_sessions(
    root: &Path,
    tool: &str,
    date: &str,
    skipped: &mut Vec<String>,
) -> Vec<SessionRecord> {
    let mut records = Vec::new();
    for path in discover_text_log_files(root, date) {
        match read_log_file(&path, tool) {
            Ok(record) => {
                if file_session_touches_date(&record, date) {
                    records.push(record);
                }
            }
            Err(err) => {
                skipped.push(skipped_file_reason(tool, &path, &err));
            }
        }
    }
    records
}

/// Parse a single plain-text log file into a `SessionRecord`.
pub fn read_log_file(path: &Path, tool: &str) -> Result<SessionRecord> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("{}: failed to read UTF-8 text log", path_to_posix(path)))?;
    let session_id = path_stem(path);
    let mut messages: Vec<SessionMessage> = Vec::new();
    for (idx, raw_line) in raw.lines().enumerate() {
        let line_number = (idx + 1) as i64;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (role, text) = parse_line(line);
        if text.is_empty() {
            continue;
        }
        messages.push(make_message(
            tool,
            &session_id,
            path,
            line_number,
            &role,
            &text,
            None,
            None,
            None,
        ));
    }
    let updated_at = if messages.is_empty() {
        None
    } else {
        file_modified_at_local(path)
    };
    Ok(SessionRecord {
        tool: tool.to_string(),
        session_id,
        source_path: path.to_path_buf(),
        started_at: updated_at,
        updated_at,
        cwd: None,
        repo_root: None,
        tool_workspace_id: None,
        messages,
        home_id: None,
        agent: None,
        content_digest: None,
        record_count: 0,
    })
}

fn parse_line(line: &str) -> (String, String) {
    let mut normalized = line.to_string();
    if let Some(re) = iso_prefix_re() {
        normalized = re.replace(&normalized, "").into_owned();
    }
    if let Some(re) = hermes_prefix_re() {
        normalized = re.replace(&normalized, "").into_owned();
    }
    if let Some(re) = role_prefix_re() {
        if let Some(caps) = re.captures(&normalized) {
            if let (Some(full), Some(role_match)) = (caps.get(0), caps.get(1)) {
                let role = role_match.as_str().to_lowercase();
                let text = normalized[full.end()..].trim().to_string();
                return (role, text);
            }
        }
    }
    ("unknown".to_string(), normalized.trim().to_string())
}

/// Set `path`'s modification time to local noon on `date` (`YYYY-MM-DD`).
pub fn touch_file_mtime(path: &Path, date: &str) -> Result<()> {
    let naive_date = NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .with_context(|| format!("invalid date: {date}"))?;
    let naive_dt = naive_date
        .and_hms_opt(12, 0, 0)
        .with_context(|| format!("invalid noon timestamp for {date}"))?;
    let local_dt = Local
        .from_local_datetime(&naive_dt)
        .single()
        .or_else(|| Local.from_local_datetime(&naive_dt).earliest())
        .with_context(|| format!("could not resolve local noon for {date}"))?;
    let sys_time: SystemTime = local_dt.into();
    let file = File::options()
        .write(true)
        .open(path)
        .with_context(|| format!("{}: failed to open for mtime update", path_to_posix(path)))?;
    file.set_modified(sys_time)
        .with_context(|| format!("{}: failed to set mtime", path_to_posix(path)))?;
    Ok(())
}
