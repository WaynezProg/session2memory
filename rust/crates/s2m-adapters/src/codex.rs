use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use regex::Regex;
use s2m_core::models::{PipelineAdapter, SessionMessage, SessionRecord, SourceHome};
use serde_json::Value;

use crate::base::{
    file_session_touches_date, for_each_jsonl, jsonl_candidate_paths, jsonl_stem, make_message,
    parse_datetime_opt, segment_matches, skipped_file_reason, sorted_dir_entries, split_date,
    truthy_string, ContentDigest,
};

pub const MAIN_HOME_ID: &str = "codex@main";
pub const ROLLOUT_PATTERNS: &[&str] = &["*.jsonl", "*.jsonl.zst"];

fn state_db_re() -> &'static Option<Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^state_(\d+)\.sqlite$").ok())
}

/// The newest `state_<n>.sqlite` directly inside a `CODEX_HOME`: highest numeric `n`, not lexicographical.
pub fn latest_state_db(directory: &Path) -> Option<PathBuf> {
    let databases: Vec<PathBuf> = sorted_dir_entries(directory)
        .into_iter()
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .is_some_and(|n| segment_matches("state_*.sqlite", &n.to_string_lossy()))
        })
        .collect();
    let re = state_db_re();
    databases.into_iter().max_by(|a, b| {
        let rank_a = state_db_rank(a, re.as_ref());
        let rank_b = state_db_rank(b, re.as_ref());
        rank_a
            .0
            .cmp(&rank_b.0)
            .then_with(|| rank_a.1.cmp(&rank_b.1))
            .then_with(|| rank_a.2.total_cmp(&rank_b.2))
    })
}

fn state_db_rank(path: &Path, re: Option<&Regex>) -> (u8, u64, f64) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(regex) = re {
        if let Some(caps) = regex.captures(&name) {
            if let Some(num) = caps.get(1).and_then(|m| m.as_str().parse::<u64>().ok()) {
                return (1, num, 0.0);
            }
        }
    }
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    (0, 0, mtime)
}

/// Reads Codex rollouts (plain or natively zstd-compressed) from one or more `CODEX_HOME`s.
pub struct CodexAdapter {
    pub root: PathBuf,
    pub homes: Vec<SourceHome>,
    skipped: Mutex<Vec<String>>,
}

impl CodexAdapter {
    pub const TOOL: &'static str = "codex";

    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let homes = vec![SourceHome {
            home_id: MAIN_HOME_ID.to_string(),
            tool: Self::TOOL.to_string(),
            agent: Self::TOOL.to_string(),
            root: root.clone(),
        }];
        Self {
            root,
            homes,
            skipped: Mutex::new(Vec::new()),
        }
    }

    pub fn with_homes(root: impl Into<PathBuf>, homes: Vec<SourceHome>) -> Self {
        Self {
            root: root.into(),
            homes,
            skipped: Mutex::new(Vec::new()),
        }
    }

    pub fn skipped(&self) -> Vec<String> {
        self.skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn candidate_paths(&self, root: &Path, date: &str) -> Result<Vec<PathBuf>> {
        let (year, month, day) = split_date(date)?;
        let primary: Vec<String> = ROLLOUT_PATTERNS
            .iter()
            .map(|p| format!("{year}/{month}/{day}/{p}"))
            .collect();
        let modified: Vec<String> = ROLLOUT_PATTERNS
            .iter()
            .map(|p| format!("**/{p}"))
            .collect();
        Ok(jsonl_candidate_paths(
            root,
            date,
            &primary,
            &modified,
            None::<fn(&Path) -> bool>,
        ))
    }

    pub fn read_file(&self, path: &Path, home: Option<&SourceHome>) -> Result<SessionRecord> {
        let mut session_id = jsonl_stem(path);
        let mut cwd: Option<PathBuf> = None;
        let mut started_at = None;
        let mut content = ContentDigest::new();
        let mut pending: Vec<(i64, String, String, Option<String>)> = Vec::new();

        let mut add = |line: &str| content.add(line);
        for_each_jsonl(path, Some(&mut add), |line_number, event| {
            let event_type = event.get("type").and_then(Value::as_str);
            if event_type == Some("session_meta") {
                if let Some(payload) = event.get("payload").and_then(Value::as_object) {
                    if let Some(id) = truthy_string(payload.get("id")) {
                        session_id = id;
                    }
                    if let Some(cwd_val) = truthy_string(payload.get("cwd")) {
                        cwd = Some(PathBuf::from(cwd_val));
                    }
                    if let Some(ts) = truthy_string(payload.get("timestamp")) {
                        if let Some(parsed) = parse_datetime_opt(Some(&ts)) {
                            started_at = Some(parsed);
                        }
                    }
                }
            }
            if event_type != Some("response_item") {
                return Ok(());
            }
            let Some(payload) = event.get("payload").and_then(Value::as_object) else {
                return Ok(());
            };
            if payload.get("type").and_then(Value::as_str) != Some("message") {
                return Ok(());
            }
            let mut texts = Vec::new();
            if let Some(blocks) = payload.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        texts.push(text.to_string());
                    }
                }
            }
            if !texts.is_empty() {
                let locator = event
                    .get("ordinal")
                    .and_then(|v| {
                        // In Python isinstance(True, int) is True, exclude booleans defensively.
                        if v.is_boolean() {
                            None
                        } else {
                            v.as_i64()
                        }
                    })
                    .map(|ord| format!("ord:{ord}"));
                let role = truthy_string(payload.get("role"))
                    .unwrap_or_else(|| "unknown".to_string());
                pending.push((line_number, role, texts.join("\n"), locator));
            }
            Ok(())
        })?;

        let messages: Vec<SessionMessage> = pending
            .into_iter()
            .map(|(line_number, role, text, locator)| {
                make_message(
                    Self::TOOL,
                    &session_id,
                    path,
                    line_number,
                    &role,
                    &text,
                    None,
                    cwd.as_deref(),
                    locator,
                )
            })
            .collect();
        let updated_at = messages.last().and_then(|m| m.timestamp);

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
            home_id: home.map(|h| h.home_id.clone()),
            agent: home.map(|h| h.agent.clone()),
            content_digest: Some(content.value()),
            record_count: content.record_count,
        })
    }
}

impl PipelineAdapter for CodexAdapter {
    fn tool(&self) -> &str {
        Self::TOOL
    }

    fn discover_sessions(&self, date: &str) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for home in &self.homes {
            paths.extend(self.candidate_paths(&home.root, date)?);
        }
        Ok(paths)
    }

    fn read_session(&self, path: &Path, session_id: &str) -> Result<Option<SessionRecord>> {
        let record = self.read_file(path, None)?;
        if record.session_id == session_id {
            Ok(Some(record))
        } else {
            Ok(None)
        }
    }

    fn iter_sessions(&self, date: &str) -> Result<Vec<SessionRecord>> {
        let mut skipped = Vec::new();
        let mut records = Vec::new();
        for home in &self.homes {
            for path in self.candidate_paths(&home.root, date)? {
                match self.read_file(&path, Some(home)) {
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
        }
        *self.skipped.lock().unwrap_or_else(|e| e.into_inner()) = skipped;
        Ok(records)
    }

    fn source_homes(&self) -> Vec<SourceHome> {
        self.homes.clone()
    }
}

/// Main Codex home plus every `<state>/agents/<agent>/agent/codex-home/sessions`.
pub fn discover_codex_homes(main_root: &Path, openclaw_state_dir: Option<&Path>) -> Vec<SourceHome> {
    let mut homes = vec![SourceHome {
        home_id: MAIN_HOME_ID.to_string(),
        tool: "codex".to_string(),
        agent: "codex".to_string(),
        root: main_root.to_path_buf(),
    }];
    let Some(state_dir) = openclaw_state_dir else {
        return homes;
    };
    let agents_dir = state_dir.join("agents");
    if !agents_dir.is_dir() {
        return homes;
    }
    for agent_dir in sorted_dir_entries(&agents_dir) {
        let sessions = agent_dir.join("agent").join("codex-home").join("sessions");
        if sessions.is_dir() {
            let name = agent_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            homes.push(SourceHome {
                home_id: format!("codex@openclaw/{name}"),
                tool: "codex".to_string(),
                agent: format!("openclaw/{name}"),
                root: sessions,
            });
        }
    }
    homes
}
