use std::sync::LazyLock;

use regex::Regex;

use crate::models::{Role, SessionMessage};

pub const NOISE_PREFIXES: &[&str] = &["You are Codex", "You are Claude"];

pub const TELEMETRY_MARKERS: &[&str] = &[
    "ui_telemetry",
    "token_count",
    "cached_content_token_count",
];

pub const SIGNAL_MARKERS: &[&str] = &["決定", "驗證", "坑", "完成", "failed", "passed"];

static INSTRUCTION_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        ^\s*
        [-*>`'\x22\[\]().:：\s]*
        (?:\#+\s*)?
        (?:agents\.md\ instructions|claude\.md\ instructions|gemini\.md\ instructions|<instructions>)
        (?:
            \s*$ |
            \s+for\s+(?:/|~/|[a-z]:[\\/]).*$ |
            \s*[:：].*$ |
            \s*[`'\x22>\])}]+$
        )",
    )
    .expect("valid instruction heading regex")
});

/// Return `true` when `message` is boilerplate, telemetry, system prompt, or uninformative noise.
pub fn is_noise(message: &SessionMessage) -> bool {
    let text = message.text.trim();
    if message.role == Role::System {
        return true;
    }
    if NOISE_PREFIXES.iter().any(|prefix| text.starts_with(prefix)) {
        return true;
    }
    if contains_instruction_heading(text) {
        return true;
    }
    if TELEMETRY_MARKERS.iter().any(|marker| text.contains(marker)) {
        return true;
    }
    if message.role == Role::Tool
        && (text.matches('\n').count() > 300 || text.chars().count() > 20_000)
    {
        return true;
    }
    if text.starts_with("Traceback (most recent call last)") && !contains_signal(text) {
        return true;
    }
    false
}

fn contains_signal(text: &str) -> bool {
    SIGNAL_MARKERS.iter().any(|marker| text.contains(marker))
}

fn contains_instruction_heading(text: &str) -> bool {
    text.lines()
        .any(|line| INSTRUCTION_HEADING_RE.is_match(line))
}
