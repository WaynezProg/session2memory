use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::models::{expand_user, path_to_posix};
use crate::secrets::scrub_secrets;

static HOME_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/~").expect("valid home prefix regex"));
static ABSOLUTE_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/[A-Za-z0-9._/-]+").expect("valid absolute path regex"));
static WINDOWS_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z]:\\[^\s]+").expect("valid windows path regex"));
static ENV_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^([A-Z0-9_]+)=(['"]?)([^'"\n]{3,})(['"]?)[^\S\n]*$"#)
        .expect("valid env assign regex")
});

fn is_home_prefix_blocked(prev: char) -> bool {
    prev.is_alphanumeric() || matches!(prev, '_' | '.' | '/' | '~')
}

fn is_abs_path_blocked(prev: char) -> bool {
    prev.is_alphanumeric() || matches!(prev, '_' | '.' | '/')
}

fn replace_with_prev_char_guard(
    text: &str,
    re: &Regex,
    replacement: &str,
    blocked: fn(char) -> bool,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search_from = 0usize;

    while let Some(m) = re.find_at(text, search_from) {
        let start = m.start();
        let end = m.end();
        let is_blocked = text[..start].chars().next_back().is_some_and(blocked);
        if is_blocked {
            search_from = end;
            continue;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(replacement);
        cursor = end;
        search_from = end;
    }

    out.push_str(&text[cursor..]);
    out
}

fn redact_env_assignments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for chunk in text.split_inclusive('\n') {
        let (line, ending) = match chunk.strip_suffix('\n') {
            Some(stripped) => (stripped, "\n"),
            None => (chunk, ""),
        };
        if let Some(caps) = ENV_ASSIGN_RE.captures(line) {
            let open_q = caps.get(2).map_or("", |m| m.as_str());
            let close_q = caps.get(4).map_or("", |m| m.as_str());
            if open_q == close_q {
                out.push_str(&caps[1]);
                out.push_str("=[REDACTED:env]");
                out.push_str(ending);
                continue;
            }
        }
        out.push_str(chunk);
    }
    out
}

/// Redact credentials, home/absolute/Windows paths, and env assignments from `text`.
pub fn redact_text(text: &str, home: Option<&Path>) -> String {
    // Credentials first, with the same patterns as stored memory, so path and env rules
    // below cannot split a token (a bearer value or key block) and leave part of it behind.
    let mut redacted = scrub_secrets(text, "[REDACTED:token]");
    if let Some(home_path) = home {
        let expanded = expand_user(home_path);
        let posix = path_to_posix(&expanded);
        let home_text = posix.trim_end_matches('/');
        if !home_text.is_empty() {
            redacted = redacted.replace(home_text, "[REDACTED:home]");
        }
    }
    redacted =
        replace_with_prev_char_guard(&redacted, &HOME_PREFIX_RE, "[REDACTED:home]", is_home_prefix_blocked);
    redacted = replace_with_prev_char_guard(
        &redacted,
        &ABSOLUTE_PATH_RE,
        "[REDACTED:path]",
        is_abs_path_blocked,
    );
    redacted = WINDOWS_PATH_RE
        .replace_all(&redacted, "[REDACTED:path]")
        .into_owned();
    redact_env_assignments(&redacted)
}
