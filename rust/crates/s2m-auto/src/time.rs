//! Timestamp helpers matching Python's `datetime` ISO-8601 handling.
//!
//! All comparisons treat naive timestamps (missing timezone offset) as UTC and
//! convert offset timestamps (`Z`, `+08:00`, `-08:00`, etc.) to `DateTime<Utc>`.

use chrono::{DateTime, NaiveDateTime, Utc};

/// Format a UTC instant as `YYYY-MM-DDTHH:MM:SS+00:00` (matching Python's
/// `datetime.isoformat(timespec="seconds")` for UTC).
pub fn format_iso_seconds(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

/// Current time (or `now`) formatted in UTC to second precision.
pub fn now_iso(now: Option<DateTime<Utc>>) -> String {
    format_iso_seconds(now.unwrap_or_else(Utc::now))
}

/// Parse an RFC 3339 / ISO-8601 timestamp (supporting `Z`, `+HH:MM`, `-HH:MM`,
/// optional fractional seconds, space separator) or a naive timestamp (assumed UTC).
pub fn parse_timestamp_utc(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    // Python's `fromisoformat` also allows a space separator and offsets without colon.
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M:%S%z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    // Naive formats treated as UTC.
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
    }
    None
}

/// Return `true` when `stamp` is strictly older than `now - days`.
/// Unparseable or missing timestamps are treated as older (matching `console._older_than`).
pub fn is_older_than(stamp: Option<&str>, days: f64, now: DateTime<Utc>) -> bool {
    let Some(seen) = stamp.and_then(parse_timestamp_utc) else {
        return true;
    };
    let cutoff = now - duration_from_days(days);
    seen < cutoff
}

/// Convert fractional days into a `chrono::Duration` (clamped at 0 if negative/NaN).
pub fn duration_from_days(days: f64) -> chrono::Duration {
    if !days.is_finite() || days <= 0.0 {
        return chrono::Duration::zero();
    }
    let millis = (days * 86_400_000.0).round() as i64;
    chrono::Duration::milliseconds(millis)
}

/// Return `true` if `a` represents a strictly earlier moment than `b`.
/// Falls back to lexicographic ordering only if either cannot be parsed.
pub fn is_moment_before(a: Option<&str>, b: &str) -> bool {
    match (a.and_then(parse_timestamp_utc), parse_timestamp_utc(b)) {
        (Some(ta), Some(tb)) => ta < tb,
        (None, Some(_)) => true,
        _ => a.unwrap_or("") < b,
    }
}
