//! Credential scrubbing shared by everything that stores or sends session text.

use std::sync::LazyLock;

use regex::Regex;

// Mirrors Python's `auto/secrets.py` without look-around (unsupported by `regex`).
// Group 1 (`token`): ASCII-only boundaries so CJK adjacent tokens (e.g. "用ghp_...推")
// are still scrubbed.
// Group 2 (`bearer`): case-insensitive `bearer <token>`.
// Group 3 (`key`): full PEM private key block (through END marker or end-of-string).
static SECRETS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)(?P<token>sk-[A-Za-z0-9_-]{8,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{30,}|xox[abprs]-[A-Za-z0-9-]{10,})|(?P<bearer>(?i:bearer)\s+[A-Za-z0-9._~+/-]{20,}=*)|(?P<key>-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z))",
    )
    .expect("valid secrets regex")
});

fn is_ascii_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Scrub credentials from `text`, replacing each match with `placeholder`.
pub fn scrub_secrets(text: &str, placeholder: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut cursor = 0usize;
    let mut search_from = 0usize;

    while let Some(caps) = SECRETS_RE.captures_at(text, search_from) {
        let full = caps.get(0).expect("group 0 present");
        let start = full.start();
        let end = full.end();

        if caps.name("token").is_some() {
            let left_ok = start == 0 || !is_ascii_ident_byte(bytes[start - 1]);
            let right_ok = end == bytes.len() || !is_ascii_ident_byte(bytes[end]);
            if !left_ok || !right_ok {
                // Reject this token match and advance by one UTF-8 scalar from `start`
                // so a later secret (e.g. a bearer token or PEM block) can still match.
                let next_char_len = text[start..].chars().next().map_or(1, char::len_utf8);
                search_from = start + next_char_len;
                continue;
            }
        }

        out.push_str(&text[cursor..start]);
        out.push_str(placeholder);
        cursor = end;
        search_from = end;
        if start == end {
            // Defensive guard against zero-width loops.
            let next_char_len = text[end..].chars().next().map_or(1, char::len_utf8);
            search_from = end.saturating_add(next_char_len);
            if search_from > text.len() {
                break;
            }
        }
    }

    out.push_str(&text[cursor..]);
    out
}

/// Scrub credentials using the default `"[REDACTED]"` placeholder.
pub fn scrub_secrets_default(text: &str) -> String {
    scrub_secrets(text, "[REDACTED]")
}
