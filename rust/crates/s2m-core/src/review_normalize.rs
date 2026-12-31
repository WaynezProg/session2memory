use std::sync::LazyLock;

use regex::Regex;

static COLLAPSE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid regex"));

/// Trim leading/trailing whitespace and collapse internal whitespace runs to a single space.
pub fn normalize_review_text(text: &str) -> String {
    COLLAPSE_RE.replace_all(text.trim(), " ").into_owned()
}
