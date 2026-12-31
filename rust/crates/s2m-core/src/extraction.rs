use std::sync::LazyLock;

use regex::Regex;

use crate::filtering::is_noise;
use crate::models::{MemoryCandidate, MemoryKind, SessionRecord, WorkspaceIdentity};

pub const NEGATION_MARKERS: &[&str] = &["不是決定", "不要記", "先別記"];

struct ExtractionRule {
    kind: MemoryKind,
    regex: Regex,
    durable: bool,
}

static RULES: LazyLock<Vec<ExtractionRule>> = LazyLock::new(|| {
    vec![
        ExtractionRule {
            kind: MemoryKind::Decision,
            regex: Regex::new(r"(?m)^\s*(?:決定|Decision)[:：]\s*(.+)").expect("valid rule"),
            durable: true,
        },
        ExtractionRule {
            kind: MemoryKind::Completed,
            regex: Regex::new(r"(?m)^\s*(?:完成|Done)[:：]\s*(.+)").expect("valid rule"),
            durable: false,
        },
        ExtractionRule {
            kind: MemoryKind::Pitfall,
            regex: Regex::new(r"(?m)^\s*(?:坑|Pitfall)[:：]\s*(.+)").expect("valid rule"),
            durable: true,
        },
        ExtractionRule {
            kind: MemoryKind::Constraint,
            regex: Regex::new(r"(?m)^\s*(?:限制|Constraint)[:：]\s*(.+)").expect("valid rule"),
            durable: true,
        },
        ExtractionRule {
            kind: MemoryKind::Verification,
            regex: Regex::new(r"(?m)^\s*(?:驗證|Verification)[:：]\s*(.+)").expect("valid rule"),
            durable: false,
        },
    ]
});

static OAI_MEMORY_CITATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<oai-mem-citation>.*?</oai-mem-citation>|</?oai-mem-citation>")
        .expect("valid citation regex")
});

/// Extract marker-based memory candidates from non-noise messages in `record`.
pub fn extract_candidates(
    record: &SessionRecord,
    workspace: &WorkspaceIdentity,
) -> Vec<MemoryCandidate> {
    let mut candidates = Vec::new();
    for message in &record.messages {
        if is_noise(message) || contains_negation(&message.text) {
            continue;
        }
        for rule in RULES.iter() {
            let Some(caps) = rule.regex.captures(&message.text) else {
                continue;
            };
            let matched = caps.get(1).map_or("", |m| m.as_str());
            let text = clean_candidate_text(matched);
            if text.is_empty() {
                continue;
            }
            let mut candidate = MemoryCandidate::new(
                rule.kind,
                text,
                workspace.workspace_id.clone(),
                message.raw_pointer.clone(),
                rule.durable,
            );
            candidate.observed_at = message.timestamp;
            candidates.push(candidate);
            break;
        }
    }
    candidates
}

fn contains_negation(text: &str) -> bool {
    NEGATION_MARKERS.iter().any(|marker| text.contains(marker))
}

fn clean_candidate_text(text: &str) -> String {
    OAI_MEMORY_CITATION_RE
        .replace_all(text, "")
        .trim()
        .to_string()
}
