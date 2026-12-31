use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Map of runtime/agent provenance tags attached to extracted memory candidates.
pub type AgentMetadata = BTreeMap<String, String>;

/// Re-reads one session from a location: `(path, session_id) -> Option<SessionRecord>`.
///
/// Mirrors Python's `state.sources.SessionReader`. Returns `Ok(None)` when the container
/// no longer holds that session (e.g. rows deleted from a SQLite store).
pub type SessionReader =
    Arc<dyn Fn(&Path, &str) -> anyhow::Result<Option<SessionRecord>> + Send + Sync>;

/// Shared adapter interface implemented by `s2m-adapters` and consumed by pipeline/CLI code.
pub trait PipelineAdapter: Send + Sync {
    /// Canonical tool identifier (e.g. `"codex"`, `"claude"`, `"cursor"`).
    fn tool(&self) -> &str;

    /// Discover candidate session paths for the given `YYYY-MM-DD` date.
    fn discover_sessions(&self, date: &str) -> anyhow::Result<Vec<PathBuf>>;

    /// Re-read a single session by location path and native session id.
    fn read_session(&self, path: &Path, session_id: &str)
        -> anyhow::Result<Option<SessionRecord>>;

    /// Load all sessions touching `date`. Adapters backed by SQLite or multi-session
    /// containers may override this directly.
    fn iter_sessions(&self, date: &str) -> anyhow::Result<Vec<SessionRecord>> {
        let mut records = Vec::new();
        for path in self.discover_sessions(date)? {
            if let Some(record) = self.read_session(&path, "")? {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Optional list of on-disk homes/profiles managed by this adapter.
    fn source_homes(&self) -> Vec<SourceHome> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
    System,
    Unknown,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            Role::System => "system",
            Role::Unknown => "unknown",
        }
    }

    pub fn from_lossy(value: &str) -> Self {
        match value {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            "tool" => Role::Tool,
            "system" => Role::System,
            _ => Role::Unknown,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "user" => Ok(Role::User),
            "assistant" => Ok(Role::Assistant),
            "tool" => Ok(Role::Tool),
            "system" => Ok(Role::System),
            "unknown" => Ok(Role::Unknown),
            other => Err(format!("invalid role: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryKind {
    Decision,
    Completed,
    Pitfall,
    Constraint,
    Verification,
    Daily,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryKind::Decision => "decision",
            MemoryKind::Completed => "completed",
            MemoryKind::Pitfall => "pitfall",
            MemoryKind::Constraint => "constraint",
            MemoryKind::Verification => "verification",
            MemoryKind::Daily => "daily",
        }
    }
}

impl fmt::Display for MemoryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MemoryKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "decision" => Ok(MemoryKind::Decision),
            "completed" => Ok(MemoryKind::Completed),
            "pitfall" => Ok(MemoryKind::Pitfall),
            "constraint" => Ok(MemoryKind::Constraint),
            "verification" => Ok(MemoryKind::Verification),
            "daily" => Ok(MemoryKind::Daily),
            other => Err(format!("invalid memory kind: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtractionSource {
    #[default]
    Marker,
    Llm,
}

impl ExtractionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ExtractionSource::Marker => "marker",
            ExtractionSource::Llm => "llm",
        }
    }
}

impl fmt::Display for ExtractionSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExtractionSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "marker" => Ok(ExtractionSource::Marker),
            "llm" => Ok(ExtractionSource::Llm),
            other => Err(format!("invalid extraction source: {other}")),
        }
    }
}

/// SHA-256 digest of UTF-8 text formatted as `"sha256:<64-char lowercase hex>"`.
pub fn digest_text(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// Render a path using forward slashes, mirroring Python's `Path.as_posix()`.
pub fn path_to_posix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if std::path::MAIN_SEPARATOR == '/' {
        raw.into_owned()
    } else {
        raw.replace(std::path::MAIN_SEPARATOR, "/")
    }
}

/// Expand leading `~` or `~/` using `dirs::home_dir()`, mirroring Python's `Path.expanduser()`.
pub fn expand_user(path: &Path) -> PathBuf {
    let raw = path.as_os_str().to_string_lossy();
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    let mut comps = path.components();
    if let Some(Component::Normal(first)) = comps.next() {
        if first == "~" {
            if let Some(home) = dirs::home_dir() {
                let mut out = home;
                for c in comps {
                    out.push(c.as_os_str());
                }
                return out;
            }
        }
    }
    path.to_path_buf()
}

/// Return a prefix of `text` containing at most `max_chars` Unicode scalar values.
/// Safe for multi-byte UTF-8 and CJK strings.
pub fn truncate_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

/// Return the longest valid UTF-8 prefix of `text` whose byte length is `<= max_bytes`.
/// Safe for multi-byte UTF-8 and CJK strings.
pub fn truncate_bytes_safe(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidencePointer {
    pub tool: String,
    pub session_id: String,
    pub source_path: PathBuf,
    pub message_start: i64,
    pub message_end: i64,
    pub workspace_path: Option<PathBuf>,
    pub digest: String,
}

impl EvidencePointer {
    /// Serialize with exact Python `EvidencePointer.to_json()` keys and value types.
    pub fn to_json(&self) -> Value {
        json!({
            "tool": self.tool,
            "session_id": self.session_id,
            "source_path": path_to_posix(&self.source_path),
            "message_start": self.message_start,
            "message_end": self.message_end,
            "workspace_path": self.workspace_path.as_deref().map(path_to_posix),
            "digest": self.digest,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMessage {
    pub index: i64,
    pub role: Role,
    pub text: String,
    pub timestamp: Option<DateTime<FixedOffset>>,
    pub raw_pointer: EvidencePointer,
    /// Native, path-independent position inside the session (e.g. `"ord:42"`).
    pub locator: Option<String>,
}

impl SessionMessage {
    /// Create a `SessionMessage` with `text` trimmed (matching Python `__post_init__`).
    pub fn new(
        index: i64,
        role: Role,
        text: impl Into<String>,
        timestamp: Option<DateTime<FixedOffset>>,
        raw_pointer: EvidencePointer,
        locator: Option<String>,
    ) -> Self {
        let trimmed = text.into().trim().to_string();
        Self {
            index,
            role,
            text: trimmed,
            timestamp,
            raw_pointer,
            locator,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub tool: String,
    pub session_id: String,
    pub source_path: PathBuf,
    pub started_at: Option<DateTime<FixedOffset>>,
    pub updated_at: Option<DateTime<FixedOffset>>,
    pub cwd: Option<PathBuf>,
    pub repo_root: Option<PathBuf>,
    pub tool_workspace_id: Option<String>,
    pub messages: Vec<SessionMessage>,
    pub home_id: Option<String>,
    pub agent: Option<String>,
    pub content_digest: Option<String>,
    pub record_count: usize,
}

impl SessionRecord {
    /// Stable identity of the session: tool plus native session id, never a path.
    pub fn source_key(&self) -> String {
        format!("{}:{}", self.tool, self.session_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceHome {
    pub home_id: String,
    pub tool: String,
    pub agent: String,
    pub root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceIdentity {
    pub workspace_id: String,
    pub canonical_path: PathBuf,
    pub repo_root: Option<PathBuf>,
    pub opened_cwd: Option<PathBuf>,
    pub tool_workspace_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryCandidate {
    pub kind: MemoryKind,
    pub text: String,
    pub workspace_id: String,
    pub evidence: EvidencePointer,
    pub durable: bool,
    #[serde(default)]
    pub extraction: ExtractionSource,
    pub confidence: Option<f64>,
    pub evidence_quote: Option<String>,
    pub agent_metadata: Option<AgentMetadata>,
    pub observed_at: Option<DateTime<FixedOffset>>,
}

impl MemoryCandidate {
    pub fn new(
        kind: MemoryKind,
        text: impl Into<String>,
        workspace_id: impl Into<String>,
        evidence: EvidencePointer,
        durable: bool,
    ) -> Self {
        Self {
            kind,
            text: text.into(),
            workspace_id: workspace_id.into(),
            evidence,
            durable,
            extraction: ExtractionSource::Marker,
            confidence: None,
            evidence_quote: None,
            agent_metadata: None,
            observed_at: None,
        }
    }
}
