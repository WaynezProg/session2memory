//! Shared timestamp, CJK-safe string, shell-quoting, and atomic-file utilities.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, SecondsFormat, Utc};
use rand::Rng;
use serde_json::{Map, Value};

/// Parse an ISO-8601 / RFC3339 timestamp with `Z`, `+HH:MM`, `-HH:MM`, or naive (treated as UTC).
pub fn parse_timestamp_utc(value: &str) -> Option<DateTime<Utc>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if let Some(prefix) = trimmed.strip_suffix('Z') {
        format!("{prefix}+00:00")
    } else if let Some(prefix) = trimmed.strip_suffix('z') {
        format!("{prefix}+00:00")
    } else {
        trimmed.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.with_timezone(&Utc));
    }
    // Support space separator like Python `datetime.fromisoformat("2026-01-01 12:00:00+08:00")`
    if let Some(pos) = normalized.find(' ') {
        let with_t = format!("{}T{}", &normalized[..pos], &normalized[pos + 1..]);
        if let Ok(dt) = DateTime::parse_from_rfc3339(&with_t) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    // Try naive formats (treated as UTC)
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    // Date-only fallback like Python `datetime.fromisoformat("2026-05-22")`
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(naive) = date.and_hms_opt(0, 0, 0) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    None
}

/// Format current UTC time matching Python's `datetime.now(UTC).isoformat()`.
pub fn now_utc_iso() -> String {
    format_utc_iso(Utc::now())
}

/// Format a UTC datetime matching Python's `dt.isoformat()` with `+00:00`.
pub fn format_utc_iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, false)
}

/// Format a `FixedOffset` datetime with second precision matching Python's `isoformat(timespec='seconds')`.
pub fn format_fixed_seconds(dt: DateTime<FixedOffset>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Format a local timestamp suitable for backup file suffixes (`%Y%m%d-%H%M%S`).
pub fn local_stamp_seconds(now: Option<DateTime<Local>>) -> String {
    now.unwrap_or_else(Local::now)
        .format("%Y%m%d-%H%M%S")
        .to_string()
}

/// Format a local timestamp with microseconds suitable for sync backup suffixes (`%Y%m%d-%H%M%S-%f`).
pub fn local_stamp_micros() -> String {
    Local::now().format("%Y%m%d-%H%M%S-%6f").to_string()
}

/// Truncate `text` to at most `limit` Unicode scalar values, appending `ellipsis` when cut.
pub fn truncate_with_ellipsis(text: &str, limit: usize, ellipsis: &str) -> String {
    let char_count = text.chars().count();
    if char_count <= limit {
        return text.to_string();
    }
    let e_count = ellipsis.chars().count();
    let keep = limit.saturating_sub(e_count);
    let prefix: String = text.chars().take(keep).collect();
    format!("{prefix}{ellipsis}")
}

/// Truncate `text` to at most `limit` Unicode scalar values, stripping trailing whitespace before `...`.
pub fn truncate_dots(text: &str, limit: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= limit {
        return text.to_string();
    }
    let keep = limit.saturating_sub(3);
    let prefix: String = text.chars().take(keep).collect();
    format!("{}...", prefix.trim_end())
}

/// Return a POSIX shell-quoted representation of `s`, mirroring Python `shlex.quote`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let is_safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
    });
    if is_safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// Join tokens using POSIX shell quoting, mirroring Python `shlex.join`.
pub fn shlex_join<I, S>(tokens: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    tokens
        .into_iter()
        .map(|t| shlex_quote(t.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Serialize a JSON map with sorted keys (matching Python `json.dumps(..., ensure_ascii=False, sort_keys=True)`).
pub fn json_dumps_sorted(value: &Value) -> String {
    let sorted = sort_json_value(value);
    serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".to_string())
}

/// Pretty-print JSON with sorted keys and 2-space indent plus trailing newline.
pub fn json_dumps_pretty_sorted(value: &Value) -> String {
    let sorted = sort_json_value(value);
    let mut out = serde_json::to_string_pretty(&sorted).unwrap_or_else(|_| "{}".to_string());
    out.push('\n');
    out
}

/// Recursively sort object keys so `serde_json` outputs deterministic key order.
pub fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::with_capacity(map.len());
            for key in keys {
                if let Some(v) = map.get(key) {
                    out.insert(key.clone(), sort_json_value(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

/// Format a slice of JSON values as compact sorted-key JSONL.
pub fn format_jsonl_rows(rows: &[Value]) -> String {
    let mut out = String::new();
    for row in rows {
        out.push_str(&json_dumps_sorted(row));
        out.push('\n');
    }
    out
}

/// Atomically write multiple files by staging `.name.tmp` next to each destination and renaming.
pub fn atomic_write_files(files: &[(PathBuf, String)]) -> std::io::Result<()> {
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(files.len());
    let write_res = (|| -> std::io::Result<()> {
        for (dest, content) in files {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let file_name = dest
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("output");
            let tmp = dest.with_file_name(format!(".{file_name}.tmp"));
            fs::write(&tmp, content.as_bytes())?;
            staged.push((tmp, dest.clone()));
        }
        for (tmp, dest) in &staged {
            fs::rename(tmp, dest)?;
        }
        Ok(())
    })();
    if write_res.is_err() {
        for (tmp, _) in &staged {
            let _ = fs::remove_file(tmp);
        }
    }
    write_res
}

/// Atomically write a single UTF-8 file while preserving existing file mode (or `default_mode`).
pub fn atomic_write_text_preserve_mode(path: &Path, content: &str, default_mode: u32) -> std::io::Result<()> {
    let target = path_realpath(path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(&target)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(default_mode)
    };
    #[cfg(not(unix))]
    let _ = default_mode;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let suffix: u32 = rand::thread_rng().gen();
    let tmp = target.with_file_name(format!(".{file_name}.{suffix:08x}.session2memory-tmp"));

    let res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.flush()?;
        let _ = file.sync_all();
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
        }
        fs::rename(&tmp, &target)?;
        fsync_directory(&target);
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(unix)]
pub fn current_default_file_mode() -> u32 {
    // Avoid mutating process-global umask (unsafe in multithreaded Rust); use standard 0o644.
    0o644
}

#[cfg(not(unix))]
pub fn current_default_file_mode() -> u32 {
    0o644
}

#[cfg(unix)]
fn fsync_directory(target: &Path) {
    if let Some(parent) = target.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

#[cfg(not(unix))]
fn fsync_directory(_target: &Path) {}

/// Resolve symlinks on `path` if it exists; otherwise resolve the parent prefix non-strictly.
pub fn path_realpath(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    s2m_core::workspace::resolve_non_strict(path)
}

/// Remove a file if it exists, ignoring `NotFound`.
pub fn unlink_missing_ok(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Return true if a JSON value is truthy according to Python semantics.
pub fn json_is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Return a file's size and `mtime_ns`, or `(0, 0)` on error.
pub fn file_size_and_mtime_ns(path: &Path) -> (i64, i64) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let size = meta.len().min(i64::MAX as u64) as i64;
    #[cfg(unix)]
    let mtime_ns = {
        use std::os::unix::fs::MetadataExt;
        meta.mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec())
    };
    #[cfg(not(unix))]
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64);
    (size, mtime_ns)
}

/// Return a file's `mtime` in fractional seconds since epoch, if readable.
pub fn file_mtime_secs(path: &Path) -> Option<f64> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let dur = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(dur.as_secs_f64())
}
