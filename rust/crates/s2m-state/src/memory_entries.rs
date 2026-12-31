//! Parsing and loading of `memories/<workspace_id>.md` entries.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

static MEMORY_ENTRY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^- \[([^\]]+)\] (.+?) \{([^}]+)\}\s*$").expect("valid memory entry regex")
});

static META_PAIR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\w+)=([^\s}]+)").expect("valid meta pair regex"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntry {
    pub kind: String,
    pub text: String,
    pub evidence_id: String,
    pub review_ref: String,
    pub tool: String,
    pub session_id: String,
    pub memory_id: String,
    pub supersedes: String,
}

/// Parse promoted memory lines from a `memories/<workspace_id>.md` document.
pub fn parse_memory_markdown(content: &str) -> Vec<MemoryEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let Some(caps) = MEMORY_ENTRY_RE.captures(line.trim()) else {
            continue;
        };
        let kind = caps.get(1).map_or("", |m| m.as_str()).to_string();
        let text = caps.get(2).map_or("", |m| m.as_str()).trim().to_string();
        let meta_raw = caps.get(3).map_or("", |m| m.as_str());
        let mut meta = BTreeMap::new();
        for m in META_PAIR_RE.captures_iter(meta_raw) {
            if let (Some(k), Some(v)) = (m.get(1), m.get(2)) {
                meta.insert(k.as_str().to_string(), v.as_str().to_string());
            }
        }
        entries.push(MemoryEntry {
            kind,
            text,
            evidence_id: meta.get("evidence_id").cloned().unwrap_or_default(),
            review_ref: meta.get("review").cloned().unwrap_or_default(),
            tool: meta
                .get("tool")
                .cloned()
                .unwrap_or_else(|| "unknown".to_string()),
            session_id: meta
                .get("session_id")
                .cloned()
                .unwrap_or_else(|| "unknown".to_string()),
            memory_id: meta.get("memory_id").cloned().unwrap_or_default(),
            supersedes: meta.get("supersedes").cloned().unwrap_or_default(),
        });
    }
    entries
}

/// Load promoted memory entries for `workspace_id` from `<output_dir>/memories/<workspace_id>.md`.
pub fn load_workspace_memory_entries(output_dir: &Path, workspace_id: &str) -> Vec<MemoryEntry> {
    let memory_path = output_dir.join("memories").join(format!("{workspace_id}.md"));
    let Ok(content) = fs::read_to_string(memory_path) else {
        return Vec::new();
    };
    parse_memory_markdown(&content)
}
