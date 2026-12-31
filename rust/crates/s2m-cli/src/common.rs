//! Shared constants, error types, path/date parsing, and adapter/finder factories.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use s2m_adapters::{
    discover_codex_homes, load_plugin_adapters, AntigravityAdapter, ClaudeAdapter,
    ClaudeDesktopAdapter, CodexAdapter, CursorAdapter, CursorCliAdapter, GrokAdapter,
    HermesAdapter, MuseAdapter, OpenClawAdapter, OpenClawNativeAdapter, OpenCodeAdapter,
    QwenAdapter,
};
use s2m_core::agentic_os_index::AgenticOsIndex;
use s2m_core::models::{expand_user, path_to_posix, PipelineAdapter, SessionReader, SourceHome};
use s2m_state::handoff::{claude_summary, codex_summary, grok_summary, muse_summary, SummaryReader};
use s2m_state::handoff_find::{FoundSession, HandoffFinder};
use s2m_state::hook_install::DEFAULT_SEEN_DIR;

pub const P0_TOOLS: &[&str] = &[
    "codex",
    "claude",
    "claude-desktop",
    "qwen",
    "opencode",
    "cursor",
    "cursor-cli",
    "openclaw",
    "hermes",
];

pub const OPT_IN_TOOLS: &[&str] = &["openclaw-native", "grok", "muse", "antigravity"];

pub const SUPPORTED_TOOLS: &[&str] = &[
    "codex",
    "claude",
    "claude-desktop",
    "qwen",
    "opencode",
    "cursor",
    "cursor-cli",
    "openclaw",
    "hermes",
    "openclaw-native",
    "grok",
    "muse",
    "antigravity",
];

pub const DEFAULT_AGENTIC_OS_ROOT: &str = "~/.agentic-os";
pub const DEFAULT_AUTO_STORE: &str = "~/.local/share/session2memory/store";
pub const DEFAULT_HANDOFF_LEDGER: &str = "~/.local/share/session2memory/handoff-ledger.json";
pub const DEFAULT_CODEX_MEMORY_ROOT: &str = "~/.codex/memories_v2";
pub const DEFAULT_HOOK_MAX_CHARS: usize = 3000;
pub const DEFAULT_SEEN_DIR_PATH: &str = DEFAULT_SEEN_DIR;
pub const REPORTS_KEPT: usize = 60;

pub const CONSOLE_VIEWS: &[&str] = &[
    "overview",
    "projects",
    "memories",
    "memory",
    "search",
    "sessions",
    "session",
    "runs",
    "retire",
    "restore",
    "edit",
    "add",
    "requeue",
    "skip",
    "topics",
    "move",
    "topic-add",
    "topic-edit",
    "topic-merge",
];

pub const CONSOLE_WRITES: &[&str] = &[
    "retire",
    "restore",
    "edit",
    "add",
    "requeue",
    "skip",
    "move",
    "topic-add",
    "topic-edit",
    "topic-merge",
];

/// CLI error carrying an explicit exit status matching Python Typer conventions.
#[derive(Debug, Clone)]
pub struct CliError {
    pub code: i32,
    pub message: String,
    /// When `true`, `message` is already formatted (e.g. JSON envelope) and printed to stdout.
    pub stdout: bool,
}

impl CliError {
    pub fn bad_param(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
            stdout: false,
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
            stdout: false,
        }
    }

    pub fn silent(code: i32) -> Self {
        Self {
            code,
            message: String::new(),
            stdout: false,
        }
    }

    pub fn stdout_json(code: i32, json_line: String) -> Self {
        Self {
            code,
            message: json_line,
            stdout: true,
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for CliError {}

impl From<anyhow::Error> for CliError {
    fn from(err: anyhow::Error) -> Self {
        Self::runtime(err.to_string())
    }
}

pub fn tool_executables(tool: &str) -> &'static [&'static str] {
    match tool {
        "codex" => &["codex"],
        "claude" => &["claude"],
        "claude-desktop" => &[],
        "qwen" => &["qwen"],
        "opencode" => &["opencode"],
        "cursor" => &["cursor"],
        "cursor-cli" => &["cursor-agent", "cursor-cli"],
        "openclaw" => &["openclaw"],
        "hermes" => &["hermes"],
        "openclaw-native" => &["openclaw"],
        "grok" => &["grok"],
        "muse" => &["muse"],
        "antigravity" => &["agy"],
        _ => &[],
    }
}

pub fn openclaw_state_dir() -> PathBuf {
    let raw = env::var("OPENCLAW_STATE_DIR").unwrap_or_else(|_| "~/.openclaw".to_string());
    expand_user(Path::new(&raw))
}

pub fn default_source_roots() -> BTreeMap<String, PathBuf> {
    let mut roots = BTreeMap::new();
    let pairs = [
        ("codex", "~/.codex/sessions"),
        ("claude", "~/.claude/projects"),
        ("claude-desktop", "~/Library/Application Support/Claude"),
        ("qwen", "~/.qwen"),
        ("opencode", "~/.local/share/opencode/opencode.db"),
        ("cursor", "~/.cursor/chats"),
        ("cursor-cli", "~/.cursor/projects"),
        ("openclaw", "~/.openclaw/logs"),
        ("hermes", "~/.hermes/logs"),
        ("openclaw-native", "~/.openclaw/agents"),
        ("grok", "~/.grok/sessions"),
        ("muse", "~/.local/share/muse/sessions"),
        ("antigravity", "~/.gemini/antigravity-cli"),
    ];
    for (tool, raw) in pairs {
        roots.insert(tool.to_string(), expand_user(Path::new(raw)));
    }
    let oc = openclaw_state_dir();
    roots.insert("openclaw".to_string(), oc.join("logs"));
    roots.insert("openclaw-native".to_string(), oc.join("agents"));
    roots
}

pub fn parse_source_root(raw: &[String]) -> Result<BTreeMap<String, PathBuf>, CliError> {
    let mut roots = BTreeMap::new();
    for item in raw {
        let Some((tool, path)) = item.split_once('=') else {
            return Err(CliError::bad_param("--source-root must use tool=path"));
        };
        let tool_name = tool.trim();
        if !SUPPORTED_TOOLS.contains(&tool_name) {
            return Err(CliError::bad_param(format!(
                "Unsupported tool: {tool_name}"
            )));
        }
        roots.insert(tool_name.to_string(), expand_user(Path::new(path)));
    }
    Ok(roots)
}

pub fn selected_tools(
    requested: Option<&[String]>,
    overrides: &BTreeMap<String, PathBuf>,
) -> Result<Vec<String>, CliError> {
    let mut selected = Vec::new();
    let candidates: Vec<String> = if let Some(req) = requested.filter(|r| !r.is_empty()) {
        req.to_vec()
    } else if !overrides.is_empty() {
        overrides.keys().cloned().collect()
    } else {
        P0_TOOLS.iter().map(|s| (*s).to_string()).collect()
    };
    for tool in candidates {
        if !SUPPORTED_TOOLS.contains(&tool.as_str()) {
            return Err(CliError::bad_param(format!("Unsupported tool: {tool}")));
        }
        if !selected.contains(&tool) {
            selected.push(tool);
        }
    }
    Ok(selected)
}

pub fn parse_date(value: &str) -> Result<String, CliError> {
    match NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        Ok(d) => Ok(d.format("%Y-%m-%d").to_string()),
        Err(_) => Err(CliError::bad_param("--date must use YYYY-MM-DD")),
    }
}

pub fn codex_homes(
    source_roots: &BTreeMap<String, PathBuf>,
    include_openclaw: bool,
) -> Vec<SourceHome> {
    let main_root = source_roots
        .get("codex")
        .map(PathBuf::as_path)
        .unwrap_or_else(|| Path::new(""));
    let oc = if include_openclaw {
        Some(openclaw_state_dir())
    } else {
        None
    };
    discover_codex_homes(main_root, oc.as_deref())
}

pub fn which_executable(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = candidate.metadata() {
                    if meta.permissions().mode() & 0o111 != 0 {
                        return Some(candidate);
                    }
                }
            }
            #[cfg(not(unix))]
            {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn open_agentic_os_index(
    root: &Path,
    enabled: bool,
) -> (Option<AgenticOsIndex>, Option<String>) {
    if !enabled {
        return (None, None);
    }
    let db_path = expand_user(root).join("agentic-os.db");
    if !db_path.exists() {
        return (
            None,
            Some(format!(
                "agentic-os evidence=missing db={}",
                path_to_posix(&db_path)
            )),
        );
    }
    match AgenticOsIndex::open(&db_path) {
        Ok(index) => (
            Some(index),
            Some(format!(
                "agentic-os evidence=found db={}",
                path_to_posix(&db_path)
            )),
        ),
        Err(err) => (
            None,
            Some(format!(
                "agentic-os evidence=unreadable db={} error={err}",
                path_to_posix(&db_path)
            )),
        ),
    }
}

/// Wrapper exposing both `PipelineAdapter` and per-adapter `skipped()` reasons.
pub enum BuiltAdapter {
    Codex(CodexAdapter),
    Claude(ClaudeAdapter),
    ClaudeDesktop(ClaudeDesktopAdapter),
    Qwen(QwenAdapter),
    OpenCode(OpenCodeAdapter),
    Cursor(CursorAdapter),
    CursorCli(CursorCliAdapter),
    OpenClaw(OpenClawAdapter),
    Hermes(HermesAdapter),
    OpenClawNative(OpenClawNativeAdapter),
    Grok(GrokAdapter),
    Muse(MuseAdapter),
    Antigravity(AntigravityAdapter),
    Plugin(Box<dyn PipelineAdapter>),
}

impl BuiltAdapter {
    pub fn as_pipeline(&self) -> &dyn PipelineAdapter {
        match self {
            Self::Codex(a) => a,
            Self::Claude(a) => a,
            Self::ClaudeDesktop(a) => a,
            Self::Qwen(a) => a,
            Self::OpenCode(a) => a,
            Self::Cursor(a) => a,
            Self::CursorCli(a) => a,
            Self::OpenClaw(a) => a,
            Self::Hermes(a) => a,
            Self::OpenClawNative(a) => a,
            Self::Grok(a) => a,
            Self::Muse(a) => a,
            Self::Antigravity(a) => a,
            Self::Plugin(a) => a.as_ref(),
        }
    }

    pub fn skipped(&self) -> Vec<String> {
        match self {
            Self::Codex(a) => a.skipped(),
            Self::Claude(a) => a.skipped(),
            Self::ClaudeDesktop(a) => a.skipped(),
            Self::Qwen(a) => a.skipped(),
            Self::OpenCode(_) => Vec::new(),
            Self::Cursor(a) => a.skipped(),
            Self::CursorCli(a) => a.skipped(),
            Self::OpenClaw(a) => a.skipped(),
            Self::Hermes(a) => a.skipped(),
            Self::OpenClawNative(a) => a.skipped(),
            Self::Grok(a) => a.skipped(),
            Self::Muse(a) => a.skipped(),
            Self::Antigravity(a) => a.skipped(),
            Self::Plugin(_) => Vec::new(),
        }
    }
}

pub fn build_adapter(
    tool: &str,
    root: &Path,
    codex_homes_override: Option<&[SourceHome]>,
) -> Option<BuiltAdapter> {
    let plugins = load_plugin_adapters();
    if let Some(factory) = plugins.get(tool) {
        return Some(BuiltAdapter::Plugin(factory(root.to_path_buf())));
    }
    match tool {
        "codex" => {
            if let Some(homes) = codex_homes_override {
                Some(BuiltAdapter::Codex(CodexAdapter::with_homes(
                    root,
                    homes.to_vec(),
                )))
            } else {
                Some(BuiltAdapter::Codex(CodexAdapter::new(root)))
            }
        }
        "claude" => Some(BuiltAdapter::Claude(ClaudeAdapter::new(root))),
        "claude-desktop" => Some(BuiltAdapter::ClaudeDesktop(ClaudeDesktopAdapter::new(root))),
        "qwen" => Some(BuiltAdapter::Qwen(QwenAdapter::new(root))),
        "opencode" => Some(BuiltAdapter::OpenCode(OpenCodeAdapter::new(root))),
        "cursor" => Some(BuiltAdapter::Cursor(CursorAdapter::new(root))),
        "cursor-cli" => Some(BuiltAdapter::CursorCli(CursorCliAdapter::new(root))),
        "openclaw" => Some(BuiltAdapter::OpenClaw(OpenClawAdapter::new(root))),
        "hermes" => Some(BuiltAdapter::Hermes(HermesAdapter::new(root))),
        "openclaw-native" => Some(BuiltAdapter::OpenClawNative(OpenClawNativeAdapter::new(
            root,
        ))),
        "grok" => Some(BuiltAdapter::Grok(GrokAdapter::new(root))),
        "muse" => Some(BuiltAdapter::Muse(MuseAdapter::new(root))),
        "antigravity" => Some(BuiltAdapter::Antigravity(AntigravityAdapter::new(root))),
        _ => None,
    }
}

pub fn default_summary_readers() -> HashMap<String, SummaryReader> {
    let mut map: HashMap<String, SummaryReader> = HashMap::new();
    map.insert("grok".to_string(), Box::new(grok_summary));
    map.insert("codex".to_string(), Box::new(codex_summary));
    map.insert("claude".to_string(), Box::new(claude_summary));
    map.insert("muse".to_string(), Box::new(muse_summary));
    map
}

pub fn default_session_readers() -> HashMap<String, SessionReader> {
    s2m_adapters::default_readers().into_iter().collect()
}

pub fn handoff_finders() -> BTreeMap<String, HandoffFinder> {
    let mut map: BTreeMap<String, HandoffFinder> = BTreeMap::new();
    map.insert("codex".to_string(), Box::new(find_recent_codex));
    map.insert("claude".to_string(), Box::new(find_recent_claude));
    map.insert("grok".to_string(), Box::new(find_recent_grok));
    map.insert("muse".to_string(), Box::new(find_recent_muse));
    map.insert("antigravity".to_string(), Box::new(find_recent_antigravity));
    map.insert("cursor".to_string(), Box::new(find_recent_cursor));
    map.insert("cursor-cli".to_string(), Box::new(find_recent_cursor_cli));
    map.insert(
        "openclaw-native".to_string(),
        Box::new(find_recent_openclaw_native),
    );
    map
}

fn file_mtime(path: &Path) -> f64 {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn record_matches_workspace(record: &s2m_core::models::SessionRecord, workspace: &Path) -> bool {
    let target = s2m_core::workspace::resolve_non_strict(workspace);
    let Some(cwd) = record.cwd.as_ref() else {
        return false;
    };
    let rec_ws = s2m_core::workspace::resolve_non_strict(cwd);
    rec_ws == target || rec_ws.starts_with(&target) || target.starts_with(&rec_ws)
}

fn collect_recent_files<F>(
    paths: Vec<(PathBuf, f64)>,
    workspace: &Path,
    limit: usize,
    read_one: F,
) -> Vec<FoundSession>
where
    F: Fn(&Path) -> Option<s2m_core::models::SessionRecord>,
{
    let mut ranked = paths;
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let mut found = Vec::new();
    for (path, mtime) in ranked {
        if found.len() >= limit {
            break;
        }
        let Some(record) = read_one(&path) else {
            continue;
        };
        if !record_matches_workspace(&record, workspace) {
            continue;
        }
        found.push(FoundSession {
            record,
            recency: mtime,
        });
    }
    found
}

fn walk_files(root: &Path, pred: impl Fn(&Path) -> bool) -> Vec<(PathBuf, f64)> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        if pred(p) {
            out.push((p.to_path_buf(), file_mtime(p)));
        }
    }
    out
}

fn is_codex_rollout_name(name: &str) -> bool {
    name.starts_with("rollout-")
        && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst") || name.ends_with(".jsonl.zstd"))
}

fn find_recent_codex(root: &Path, workspace: &Path, limit: usize) -> Vec<FoundSession> {
    let adapter = CodexAdapter::new(root);
    let paths = walk_files(root, |p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_codex_rollout_name)
    });
    collect_recent_files(paths, workspace, limit, |p| adapter.read_file(p, None).ok())
}

fn find_recent_claude(root: &Path, workspace: &Path, limit: usize) -> Vec<FoundSession> {
    let adapter = ClaudeAdapter::new(root);
    let paths = walk_files(root, |p| {
        if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            return false;
        }
        let rel = p.strip_prefix(root).ok();
        rel.is_some_and(|r| r.components().count() == 2)
    });
    collect_recent_files(paths, workspace, limit, |p| adapter.read_file(p).ok())
}

fn find_recent_grok(root: &Path, workspace: &Path, limit: usize) -> Vec<FoundSession> {
    let adapter = GrokAdapter::new(root);
    let paths = walk_files(root, |p| {
        p.file_name().and_then(|n| n.to_str()) == Some("chat_history.jsonl")
    });
    collect_recent_files(paths, workspace, limit, |p| adapter.read_file(p).ok())
}

fn find_recent_muse(root: &Path, workspace: &Path, limit: usize) -> Vec<FoundSession> {
    let adapter = MuseAdapter::new(root);
    let paths = walk_files(root, |p| {
        if p.file_name().and_then(|n| n.to_str()) != Some("session.jsonl") {
            return false;
        }
        let Ok(rel) = p.strip_prefix(root) else {
            return false;
        };
        let parts: Vec<_> = rel.components().collect();
        parts.len() == 5
            && !parts
                .iter()
                .take(4)
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    });
    collect_recent_files(paths, workspace, limit, |p| adapter.read_file(p).ok())
}

fn find_recent_antigravity(root: &Path, workspace: &Path, limit: usize) -> Vec<FoundSession> {
    let adapter = AntigravityAdapter::new(root);
    let paths = walk_files(root, |p| {
        p.file_name().and_then(|n| n.to_str()) == Some("transcript_full.jsonl")
    });
    collect_recent_files(paths, workspace, limit, |p| adapter.read_file(p).ok())
}

fn find_recent_cursor(root: &Path, workspace: &Path, limit: usize) -> Vec<FoundSession> {
    let adapter = CursorAdapter::new(root);
    let paths = walk_files(root, |p| {
        p.file_name().and_then(|n| n.to_str()) == Some("store.db")
    });
    collect_recent_files(paths, workspace, limit, |p| adapter.read_file(p).ok())
}

fn find_recent_cursor_cli(root: &Path, workspace: &Path, limit: usize) -> Vec<FoundSession> {
    let adapter = CursorCliAdapter::new(root);
    let paths = walk_files(root, |p| {
        let is_jsonl = p.extension().and_then(|e| e.to_str()) == Some("jsonl");
        if !is_jsonl {
            return false;
        }
        p.components()
            .any(|c| c.as_os_str() == "agent-transcripts")
    });
    collect_recent_files(paths, workspace, limit, |p| adapter.read_file(p).ok())
}

fn find_recent_openclaw_native(root: &Path, workspace: &Path, limit: usize) -> Vec<FoundSession> {
    let adapter = OpenClawNativeAdapter::new(root);
    let mut found = Vec::new();
    for (agent, db_path) in adapter.databases() {
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };
        let _ = conn.execute_batch("PRAGMA query_only=1;");
        let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
        let Ok(mut stmt) = conn.prepare(
            "SELECT session_id, COALESCE(transcript_updated_at, created_at) \
             FROM session_windows ORDER BY COALESCE(transcript_updated_at, created_at) DESC LIMIT ?",
        ) else {
            continue;
        };
        let rows: Vec<(String, i64)> = stmt
            .query_map([limit as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1).unwrap_or(0)))
            })
            .ok()
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();
        for (native_id, ts_ms) in rows {
            if let Ok(Some(record)) = adapter.read_session(&db_path, &format!("{agent}/{native_id}"))
            {
                if record_matches_workspace(&record, workspace) {
                    found.push(FoundSession {
                        record,
                        recency: (ts_ms as f64) / 1000.0,
                    });
                }
            }
        }
    }
    found.sort_by(|a, b| {
        b.recency
            .partial_cmp(&a.recency)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    found.truncate(limit);
    found
}

/// Format an optional JSON scalar safely without panicking.
pub fn json_value_str<'a>(map: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> &'a str {
    map.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}

pub fn json_value_display(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}
