//! Read-only recent session discovery for cross-agent handoff.
//!
//! Mirrors Python's `src/session2memory/handoff_find.py`.
//! Adapter-specific readers are injected via callback map so `s2m-state` stays decoupled
//! from `s2m-adapters`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use s2m_core::filtering::is_noise;
use s2m_core::models::{Role, SessionRecord};
use thiserror::Error;

use crate::handoff::{continuation_summary, user_request};

pub const DEFAULT_LIMIT: usize = 20;

/// Searched when no tool is named. `openclaw-native` holds agent-private sessions and is
/// only searched when asked for explicitly.
pub const DEFAULT_HANDOFF_TOOLS: &[&str] = &[
    "codex",
    "claude",
    "grok",
    "muse",
    "antigravity",
    "cursor",
    "cursor-cli",
];

#[derive(Debug, Clone, PartialEq)]
pub struct FoundSession {
    pub record: SessionRecord,
    /// Seconds since Unix epoch of the last activity.
    pub recency: f64,
}

pub type HandoffFinder =
    Box<dyn Fn(&Path, &Path, usize) -> Vec<FoundSession> + Send + Sync>;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct SessionSelectionError(pub String);

/// Return `true` when the session holds a real request or reply, not only injected context.
pub fn has_conversation(record: &SessionRecord) -> bool {
    for message in &record.messages {
        if is_noise(message) {
            continue;
        }
        if message.role == Role::Assistant && !message.text.trim().is_empty() {
            return true;
        }
        if message.role == Role::User {
            if continuation_summary(&message.text).is_some() {
                continue;
            }
            if user_request(&message.text).is_some() {
                return true;
            }
        }
    }
    false
}

/// Sessions of `workspace` in one tool's store, newest first.
pub fn recent_sessions(
    tool: &str,
    root: &Path,
    workspace: &Path,
    finders: &BTreeMap<String, HandoffFinder>,
    limit: usize,
) -> Vec<FoundSession> {
    let Some(finder) = finders.get(tool) else {
        return Vec::new();
    };
    if !root.exists() {
        return Vec::new();
    }
    let mut found = finder(root, workspace, limit);
    found.sort_by(|a, b| {
        b.recency
            .partial_cmp(&a.recency)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    found
}

/// The most recent session with actual conversation across the given tools.
pub fn latest_session(
    roots: &BTreeMap<String, PathBuf>,
    workspace: &Path,
    finders: &BTreeMap<String, HandoffFinder>,
    limit: usize,
) -> Option<FoundSession> {
    let mut best: Option<FoundSession> = None;
    for (tool, root) in roots {
        for found in recent_sessions(tool, root, workspace, finders, limit) {
            if !has_conversation(&found.record) {
                continue;
            }
            if best.as_ref().is_none_or(|b| found.recency > b.recency) {
                best = Some(found);
            }
            break;
        }
    }
    best
}

pub fn find_session(
    tool: &str,
    root: &Path,
    workspace: &Path,
    session_id: &str,
    finders: &BTreeMap<String, HandoffFinder>,
    limit: usize,
) -> Option<SessionRecord> {
    recent_sessions(tool, root, workspace, finders, limit)
        .into_iter()
        .find(|f| f.record.session_id == session_id)
        .map(|f| f.record)
}

/// Split `<tool>:<id>` into `(Some(tool), id)` if `tool` is known; otherwise `(None, spec)`.
pub fn split_session_spec(spec: &str, known_tools: &[&str]) -> (Option<String>, String) {
    let trimmed = spec.trim();
    if let Some((tool, rest)) = trimmed.split_once(':') {
        if known_tools.contains(&tool) && !rest.is_empty() {
            return (Some(tool.to_string()), rest.to_string());
        }
    }
    (None, trimmed.to_string())
}

/// Select the session of `workspace` whose id equals `spec` or uniquely starts with it.
pub fn select_session(
    roots: &BTreeMap<String, PathBuf>,
    workspace: &Path,
    spec: &str,
    finders: &BTreeMap<String, HandoffFinder>,
    limit: usize,
) -> Result<FoundSession, SessionSelectionError> {
    let known: Vec<&str> = finders.keys().map(String::as_str).collect();
    let (tool, wanted) = split_session_spec(spec, &known);
    let mut available = Vec::new();
    for (name, root) in roots {
        if tool.as_deref().is_none() || tool.as_deref() == Some(name.as_str()) {
            available.extend(recent_sessions(name, root, workspace, finders, limit));
        }
    }
    let exact: Vec<FoundSession> = available
        .iter()
        .filter(|f| f.record.session_id == wanted)
        .cloned()
        .collect();
    let matches = if !exact.is_empty() {
        exact
    } else {
        available
            .iter()
            .filter(|f| f.record.session_id.starts_with(&wanted))
            .cloned()
            .collect()
    };
    if matches.len() == 1 {
        return Ok(matches.into_iter().next().unwrap_or_else(|| unreachable!()));
    }
    let mut listing = if !matches.is_empty() {
        matches.clone()
    } else {
        available
    };
    listing.sort_by(|a, b| {
        b.recency
            .partial_cmp(&a.recency)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    listing.truncate(8);
    let shown = if listing.is_empty() {
        "(none)".to_string()
    } else {
        listing
            .iter()
            .map(|f| f.record.source_key())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !matches.is_empty() {
        Err(SessionSelectionError(format!(
            "session id {wanted:?} is ambiguous; it matches: {shown}"
        )))
    } else {
        Err(SessionSelectionError(format!(
            "no session {wanted:?} for this workspace; most recent sessions: {shown}"
        )))
    }
}
