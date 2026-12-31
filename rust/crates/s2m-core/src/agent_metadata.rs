use std::fs;
use std::path::Path;

use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};
use serde_json::{Map, Value};

use crate::models::{expand_user, path_to_posix, AgentMetadata};

pub const DEFAULT_AGENT_METADATA_FILE: &str = "~/.local/share/session2memory/active-agent.json";
pub const DEFAULT_AGENT_METADATA_LOG_FILE: &str = "~/.local/share/session2memory/agent-events.jsonl";

pub const AGENT_METADATA_KEYS: &[&str] = &[
    "agent_runtime",
    "agent_id",
    "provider",
    "model",
    "entrypoint",
    "profile",
    "source_app",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMetadataEvent {
    pub timestamp: DateTime<FixedOffset>,
    pub metadata: AgentMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMetadataResolver {
    pub events: Vec<AgentMetadataEvent>,
    pub fallback: Option<AgentMetadata>,
}

impl AgentMetadataResolver {
    pub fn metadata_for(&self, timestamp: Option<DateTime<FixedOffset>>) -> Option<AgentMetadata> {
        if !self.events.is_empty() {
            let candidate_ts = timestamp?.with_timezone(&Utc);
            let mut matched: Option<&AgentMetadata> = None;
            for event in &self.events {
                if event.timestamp.with_timezone(&Utc) <= candidate_ts {
                    matched = Some(&event.metadata);
                } else {
                    break;
                }
            }
            return matched.cloned();
        }
        self.fallback.clone()
    }
}

pub fn load_agent_metadata(path: &Path) -> (Option<AgentMetadata>, Option<String>) {
    let marker_path = expand_user(path);
    if !marker_path.exists() {
        return (None, None);
    }
    let text = match fs::read_to_string(&marker_path) {
        Ok(content) => content,
        Err(err) => {
            return (
                None,
                Some(format!(
                    "unreadable agent metadata file: {}: {err}",
                    path_to_posix(&marker_path)
                )),
            );
        }
    };
    let loaded: Value = match serde_json::from_str(&text) {
        Ok(val) => val,
        Err(err) => {
            return (
                None,
                Some(format!(
                    "invalid agent metadata JSON: {}: {err}",
                    path_to_posix(&marker_path)
                )),
            );
        }
    };
    let Some(obj) = loaded.as_object() else {
        return (
            None,
            Some(format!(
                "invalid agent metadata JSON: {}: expected object",
                path_to_posix(&marker_path)
            )),
        );
    };
    (sanitize_agent_metadata(obj), None)
}

pub fn load_agent_metadata_resolver(
    marker_path: &Path,
    log_path: &Path,
) -> (Option<AgentMetadataResolver>, Vec<String>) {
    let (events, mut warnings) = load_agent_metadata_events(log_path);
    let (marker, marker_warning) = load_agent_metadata(marker_path);
    if let Some(warning) = marker_warning {
        warnings.push(warning);
    }
    if events.is_empty() && marker.is_none() {
        return (None, warnings);
    }
    (
        Some(AgentMetadataResolver {
            events,
            fallback: marker,
        }),
        warnings,
    )
}

pub fn load_agent_metadata_events(path: &Path) -> (Vec<AgentMetadataEvent>, Vec<String>) {
    let log_path = expand_user(path);
    if !log_path.exists() {
        return (Vec::new(), Vec::new());
    }
    let text = match fs::read_to_string(&log_path) {
        Ok(content) => content,
        Err(err) => {
            return (
                Vec::new(),
                vec![format!(
                    "unreadable agent metadata log: {}: {err}",
                    path_to_posix(&log_path)
                )],
            );
        }
    };

    let mut events = Vec::new();
    let mut warnings = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let line_number = idx + 1;
        if line.trim().is_empty() {
            continue;
        }
        let loaded: Value = match serde_json::from_str(line) {
            Ok(val) => val,
            Err(err) => {
                warnings.push(format!(
                    "invalid agent metadata log JSON: {}:{line_number}: {err}",
                    path_to_posix(&log_path)
                ));
                continue;
            }
        };
        let Some(obj) = loaded.as_object() else {
            warnings.push(format!(
                "invalid agent metadata log JSON: {}:{line_number}: expected object",
                path_to_posix(&log_path)
            ));
            continue;
        };
        let timestamp = obj.get("timestamp").and_then(parse_timestamp);
        let metadata = sanitize_agent_metadata(obj);
        match (timestamp, metadata) {
            (Some(ts), Some(meta)) => events.push(AgentMetadataEvent {
                timestamp: ts,
                metadata: meta,
            }),
            _ => warnings.push(format!(
                "invalid agent metadata log row: {}:{line_number}",
                path_to_posix(&log_path)
            )),
        }
    }

    events.sort_by_key(|event| event.timestamp.with_timezone(&Utc));
    (events, warnings)
}

pub fn sanitize_agent_metadata(raw: &Map<String, Value>) -> Option<AgentMetadata> {
    let mut metadata = AgentMetadata::new();
    for &key in AGENT_METADATA_KEYS {
        if let Some(value) = raw.get(key).and_then(Value::as_str) {
            if !value.is_empty() {
                metadata.insert(key.to_string(), value.to_string());
            }
        }
    }
    if metadata.is_empty() {
        None
    } else {
        Some(metadata)
    }
}

fn parse_timestamp(raw: &Value) -> Option<DateTime<FixedOffset>> {
    let text = raw.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let normalized = match text.strip_suffix(['Z', 'z']) {
        Some(prefix) => format!("{prefix}+00:00"),
        None => text.to_string(),
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt);
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return Some(dt);
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%:z") {
        return Some(dt);
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(dt);
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f%z") {
        return Some(dt);
    }
    // Naive timestamps are interpreted as UTC.
    let utc_offset = FixedOffset::east_opt(0)?;
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, fmt) {
            return Some(DateTime::from_naive_utc_and_offset(naive, utc_offset));
        }
    }
    None
}
