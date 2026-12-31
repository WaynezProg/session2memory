use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use s2m_core::models::{
    digest_text, path_to_posix, EvidencePointer, Role, SessionMessage, SessionRecord,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

pub const ZSTD_SUFFIXES: &[&str] = &[".zst", ".zstd"];

/// Parse an ISO-8601 datetime string (accepting trailing `Z`/`z`, colonless offsets, and naive forms).
pub fn parse_datetime(value: &str) -> Result<DateTime<FixedOffset>> {
    if value.is_empty() {
        return Err(anyhow!("empty datetime string"));
    }
    let normalized = if let Some(prefix) = value
        .strip_suffix('Z')
        .or_else(|| value.strip_suffix('z'))
    {
        format!("{prefix}+00:00")
    } else {
        value.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Ok(dt);
    }
    // Accept Python-style ISO strings with space separator, colonless offsets, or no timezone.
    let normalized = normalized.replace(' ', "T");
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M:%S%z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(&normalized, fmt) {
            return Ok(dt);
        }
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, fmt) {
            return Ok(naive.and_utc().fixed_offset());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(&normalized, "%Y-%m-%d") {
        if let Some(naive) = date.and_hms_opt(0, 0, 0) {
            return Ok(naive.and_utc().fixed_offset());
        }
    }
    Err(anyhow!("invalid ISO datetime: {value}"))
}

/// Optional wrapper matching Python's `parse_datetime(value: str | None) -> datetime | None`.
pub fn parse_datetime_opt(value: Option<&str>) -> Option<DateTime<FixedOffset>> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    parse_datetime(raw).ok()
}

/// Convert Unix epoch milliseconds to a UTC `DateTime<FixedOffset>`.
pub fn datetime_from_millis(millis: i64) -> Option<DateTime<FixedOffset>> {
    DateTime::<Utc>::from_timestamp_millis(millis).map(|dt| dt.fixed_offset())
}

/// Convert Unix epoch microseconds to a UTC `DateTime<FixedOffset>`.
pub fn datetime_from_micros(micros: i64) -> Option<DateTime<FixedOffset>> {
    DateTime::<Utc>::from_timestamp_micros(micros).map(|dt| dt.fixed_offset())
}

/// Check whether a path has a `.zst` or `.zstd` extension.
pub fn is_zstd_path(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy());
    match name {
        Some(n) => ZSTD_SUFFIXES.iter().any(|suffix| n.ends_with(suffix)),
        None => false,
    }
}

/// File name without `.jsonl` / `.jsonl.zst` / `.jsonl.zstd`.
pub fn jsonl_stem(path: &Path) -> String {
    let mut name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for suffix in ZSTD_SUFFIXES {
        if let Some(stripped) = name.strip_suffix(suffix) {
            name = stripped.to_string();
            break;
        }
    }
    match name.strip_suffix(".jsonl") {
        Some(stripped) => stripped.to_string(),
        None => name,
    }
}

/// File stem (without the last extension), matching Python `Path.stem`.
pub fn path_stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// File name as a lossy UTF-8 string.
pub fn path_file_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Parent directory name as a lossy UTF-8 string.
pub fn parent_name(path: &Path) -> String {
    path.parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Running SHA-256 digest over the non-empty stripped lines of a session.
#[derive(Debug, Clone)]
pub struct ContentDigest {
    hasher: Sha256,
    pub record_count: usize,
}

impl Default for ContentDigest {
    fn default() -> Self {
        Self::new()
    }
}

impl ContentDigest {
    pub fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            record_count: 0,
        }
    }

    pub fn add(&mut self, line: &str) {
        self.record_count += 1;
        self.hasher.update(line.as_bytes());
        self.hasher.update(b"\n");
    }

    pub fn value(&self) -> String {
        format!("sha256:{}", hex::encode(self.hasher.clone().finalize()))
    }
}

/// Open a plain or zstd-compressed file as a buffered reader using native `zstd` streaming.
pub fn open_text_reader(path: &Path) -> Result<Box<dyn BufRead>> {
    let file =
        File::open(path).with_context(|| format!("{}: failed to open file", path_to_posix(path)))?;
    if is_zstd_path(path) {
        let decoder = zstd::stream::read::Decoder::new(file)
            .with_context(|| format!("{}: failed to initialize zstd decoder", path_to_posix(path)))?;
        Ok(Box::new(BufReader::new(decoder)))
    } else {
        Ok(Box::new(BufReader::new(file)))
    }
}

/// Maximum bytes allowed for a single JSONL line (64 MiB) to guard against OOM on corrupt
/// streams lacking newline delimiters.
pub const MAX_JSONL_LINE_BYTES: usize = 64 * 1024 * 1024;

/// Stream non-empty JSON objects from a plain or `.zst`/`.zstd` JSONL file without buffering
/// the entire file in memory.
///
/// Calls `on_line` with every non-empty stripped line (before JSON parsing) and `on_object` with
/// `(line_number, object)`. Guards against unbounded lines exceeding `MAX_JSONL_LINE_BYTES`.
pub fn for_each_jsonl<F, G>(
    path: &Path,
    mut on_line: Option<&mut F>,
    mut on_object: G,
) -> Result<()>
where
    F: FnMut(&str),
    G: FnMut(i64, Map<String, Value>) -> Result<()>,
{
    let mut reader = open_text_reader(path)?;
    let mut buf = Vec::new();
    let mut line_number: i64 = 0;

    loop {
        buf.clear();
        let bytes_read = read_line_bounded(&mut reader, &mut buf, MAX_JSONL_LINE_BYTES)
            .with_context(|| format!("{}: failed to read line", path_to_posix(path)))?;
        if bytes_read == 0 {
            break;
        }
        line_number += 1;
        let line = std::str::from_utf8(&buf)
            .with_context(|| format!("{}:{line_number}: invalid UTF-8", path_to_posix(path)))?;
        let stripped = line.trim();
        if stripped.is_empty() {
            continue;
        }
        if let Some(callback) = on_line.as_deref_mut() {
            callback(stripped);
        }
        let loaded: Value = serde_json::from_str(stripped).map_err(|err| {
            anyhow!(
                "{}:{line_number}: malformed JSON: {err}",
                path_to_posix(path)
            )
        })?;
        match loaded {
            Value::Object(map) => on_object(line_number, map)?,
            _ => {
                return Err(anyhow!(
                    "{}:{line_number}: expected JSON object",
                    path_to_posix(path)
                ));
            }
        }
    }
    Ok(())
}

fn read_line_bounded(reader: &mut dyn BufRead, buf: &mut Vec<u8>, max_bytes: usize) -> Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let (done, used) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (true, pos + 1),
            None => (false, available.len()),
        };
        if total.saturating_add(used) > max_bytes {
            return Err(anyhow!(
                "JSONL line exceeds maximum size of {max_bytes} bytes"
            ));
        }
        buf.extend_from_slice(&available[..used]);
        reader.consume(used);
        total += used;
        if done {
            return Ok(total);
        }
    }
}

/// Read non-empty JSON objects from a plain or `.zst`/`.zstd` JSONL file.
///
/// Calls `on_line` with every non-empty stripped line (in original order, before JSON parsing),
/// matching Python's `read_jsonl`. Returns an error on malformed JSON, non-object JSON, invalid
/// UTF-8, or corrupt zstd stream.
pub fn read_jsonl<F>(
    path: &Path,
    on_line: Option<&mut F>,
) -> Result<Vec<(i64, Map<String, Value>)>>
where
    F: FnMut(&str),
{
    let mut records = Vec::new();
    for_each_jsonl(path, on_line, |line_number, map| {
        records.push((line_number, map));
        Ok(())
    })?;
    Ok(records)
}

/// Convenience wrapper for `read_jsonl` with no `on_line` callback.
pub fn read_jsonl_no_digest(path: &Path) -> Result<Vec<(i64, Map<String, Value>)>> {
    let mut noop: Option<&mut fn(&str)> = None;
    read_jsonl(path, noop.take())
}

/// Decode a single zstd-compressed blob natively (no external binary).
pub fn decode_zstd_bytes(blob: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(blob)
        .context("failed to initialize zstd decoder for blob")?;
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .context("failed to decode zstd blob")?;
    Ok(out)
}

/// Decode a single zstd-compressed blob with a strict upper bound to prevent decompression bombs.
pub fn decode_zstd_bytes_bounded(blob: &[u8], expected_bytes: usize) -> Result<Vec<u8>> {
    let decoder = zstd::stream::read::Decoder::new(blob)
        .context("failed to initialize zstd decoder for blob")?;
    let limit = (expected_bytes as u64).saturating_add(1);
    let mut limited = decoder.take(limit);
    let mut out = Vec::with_capacity(expected_bytes.min(1024 * 1024));
    limited
        .read_to_end(&mut out)
        .context("failed to decode zstd blob")?;
    if out.len() != expected_bytes {
        return Err(anyhow!(
            "zstd blob decoded to {} bytes (or exceeded bound), expected {expected_bytes}",
            out.len()
        ));
    }
    Ok(out)
}

/// Join the text of a JSON string or a list of `{"text": ...}` blocks.
pub fn text_from_content(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut texts = Vec::new();
            for item in items {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
            texts.join("\n")
        }
        _ => String::new(),
    }
}

/// Format a skip reason matching Python's `skipped_file_reason`.
pub fn skipped_file_reason(tool: &str, path: &Path, err: &dyn std::fmt::Display) -> String {
    format!("{tool}: skipped {}: {err}", path_to_posix(path))
}

/// Return true if any timestamp falls on `date` (`YYYY-MM-DD`).
pub fn timestamps_touch_date(date: &str, values: &[Option<DateTime<FixedOffset>>]) -> bool {
    values.iter().any(|opt| {
        opt.is_some_and(|dt| dt.date_naive().format("%Y-%m-%d").to_string() == date)
    })
}

/// Return true if the file's local mtime date equals `date` (`YYYY-MM-DD`).
pub fn file_modified_on_date(path: &Path, date: &str) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let local: DateTime<Local> = modified.into();
    local.date_naive().format("%Y-%m-%d").to_string() == date
}

/// Return true if a file-backed session's start/update timestamps or file mtime match `date`.
pub fn file_session_touches_date(record: &SessionRecord, date: &str) -> bool {
    timestamps_touch_date(date, &[record.started_at, record.updated_at])
        || file_modified_on_date(&record.source_path, date)
}

/// File modification timestamp in UTC (`DateTime<FixedOffset>`).
pub fn file_modified_at_utc(path: &Path) -> Option<DateTime<FixedOffset>> {
    let modified: SystemTime = fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Utc>::from(modified).fixed_offset())
}

/// File modification timestamp in local timezone (`DateTime<FixedOffset>`).
pub fn file_modified_at_local(path: &Path) -> Option<DateTime<FixedOffset>> {
    let modified: SystemTime = fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Local>::from(modified).fixed_offset())
}

/// Map a role string to `Role`.
pub fn normalize_role(role: &str) -> Role {
    Role::from_lossy(role)
}

/// Construct a `SessionMessage` with its `EvidencePointer` and SHA-256 text digest.
#[allow(clippy::too_many_arguments)]
pub fn make_message(
    tool: &str,
    session_id: &str,
    source_path: &Path,
    line_number: i64,
    role: &str,
    text: &str,
    timestamp: Option<DateTime<FixedOffset>>,
    cwd: Option<&Path>,
    locator: Option<String>,
) -> SessionMessage {
    let pointer = EvidencePointer {
        tool: tool.to_string(),
        session_id: session_id.to_string(),
        source_path: source_path.to_path_buf(),
        message_start: line_number,
        message_end: line_number,
        workspace_path: cwd.map(Path::to_path_buf),
        digest: digest_text(text),
    };
    SessionMessage::new(
        line_number,
        normalize_role(role),
        text,
        timestamp,
        pointer,
        locator,
    )
}

/// Open a SQLite database strictly read-only with `PRAGMA query_only=1` and a 2s busy timeout.
pub fn open_sqlite_readonly(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)
        .with_context(|| format!("{}: failed to open sqlite read-only", path_to_posix(path)))?;
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .with_context(|| format!("{}: failed to set busy timeout", path_to_posix(path)))?;
    conn.execute_batch("PRAGMA query_only=1;")
        .with_context(|| format!("{}: failed to set query_only pragma", path_to_posix(path)))?;
    Ok(conn)
}

/// Convert a JSON value to a Python-truthy string representation.
/// Returns `None` for `Null`, `Bool(false)`, `""`, `0`, `[]`, `{}`.
pub fn truthy_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::Bool(false) => None,
        Value::Bool(true) => Some("True".to_string()),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i == 0 {
                    None
                } else {
                    Some(i.to_string())
                }
            } else if let Some(u) = n.as_u64() {
                if u == 0 {
                    None
                } else {
                    Some(u.to_string())
                }
            } else if let Some(f) = n.as_f64() {
                if f == 0.0 {
                    None
                } else {
                    Some(n.to_string())
                }
            } else {
                Some(n.to_string())
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                None
            } else {
                Some(s.clone())
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                None
            } else {
                serde_json::to_string(arr).ok()
            }
        }
        Value::Object(obj) => {
            if obj.is_empty() {
                None
            } else {
                serde_json::to_string(obj).ok()
            }
        }
    }
}

/// Convert a JSON value to string matching Python `str(value)` for scalars.
pub fn value_to_string(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Decode percent-encoded UTF-8 sequences (mirrors Python `urllib.parse.unquote`).
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Collect relative path components (as lossy UTF-8 strings) of `path` relative to `root`.
pub fn relative_components(root: &Path, path: &Path) -> Option<Vec<String>> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(s) = comp {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    Some(parts)
}

/// Match a single filename/directory segment against a simple wildcard pattern (`*` and `?`).
pub fn segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Match relative path segments against a path pattern supporting `**` (zero or more segments)
/// and per-segment `*`/`?` wildcards.
pub fn path_matches_pattern(parts: &[String], pattern_parts: &[&str]) -> bool {
    fn dp(parts: &[String], pat: &[&str], pi: usize, si: usize) -> bool {
        if pi == pat.len() {
            return si == parts.len();
        }
        if pat[pi] == "**" {
            // Match zero segments or consume one segment and keep `**`.
            if dp(parts, pat, pi + 1, si) {
                return true;
            }
            return si < parts.len() && dp(parts, pat, pi, si + 1);
        }
        if si == parts.len() {
            return false;
        }
        segment_matches(pat[pi], &parts[si]) && dp(parts, pat, pi + 1, si + 1)
    }
    dp(parts, pattern_parts, 0, 0)
}

/// Walk `root` safely (skipping unreadable entries and broken symlinks) and collect all files
/// whose relative path matches any of `patterns`.
pub fn glob_files(root: &Path, patterns: &[&str]) -> Vec<PathBuf> {
    if !root.is_dir() || patterns.is_empty() {
        return Vec::new();
    }
    let split_patterns: Vec<Vec<&str>> = patterns
        .iter()
        .map(|p| p.split('/').filter(|s| !s.is_empty()).collect())
        .collect();
    let mut found = BTreeSet::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(parts) = relative_components(root, path) else {
            continue;
        };
        if split_patterns
            .iter()
            .any(|pat| path_matches_pattern(&parts, pat))
        {
            found.insert(path.to_path_buf());
        }
    }
    found.into_iter().collect()
}

/// Collect candidate JSONL paths matching `primary_patterns` unconditionally, plus any files
/// matching `modified_patterns` whose local mtime date equals `date`.
pub fn jsonl_candidate_paths<F>(
    root: &Path,
    date: &str,
    primary_patterns: &[String],
    modified_patterns: &[String],
    exclude: Option<F>,
) -> Vec<PathBuf>
where
    F: Fn(&Path) -> bool,
{
    if !root.is_dir() {
        return Vec::new();
    }
    let primary_splits: Vec<Vec<&str>> = primary_patterns
        .iter()
        .map(|p| p.split('/').filter(|s| !s.is_empty()).collect())
        .collect();
    let modified_splits: Vec<Vec<&str>> = modified_patterns
        .iter()
        .map(|p| p.split('/').filter(|s| !s.is_empty()).collect())
        .collect();

    let mut found = BTreeSet::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(parts) = relative_components(root, path) else {
            continue;
        };
        let is_primary = primary_splits
            .iter()
            .any(|pat| path_matches_pattern(&parts, pat));
        let is_modified = if !is_primary {
            modified_splits
                .iter()
                .any(|pat| path_matches_pattern(&parts, pat))
                && file_modified_on_date(path, date)
        } else {
            false
        };
        if is_primary || is_modified {
            if let Some(ref ex) = exclude {
                if ex(path) {
                    continue;
                }
            }
            found.insert(path.to_path_buf());
        }
    }
    found.into_iter().collect()
}

/// Split a `YYYY-MM-DD` date string into `(year, month, day)`.
pub fn split_date(date: &str) -> Result<(&str, &str, &str)> {
    let mut parts = date.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(anyhow!("invalid date format (expected YYYY-MM-DD): {date}"));
    };
    Ok((year, month, day))
}

/// Check if a JSONL file's line-count / sorted entries in a directory exist safely.
pub fn sorted_dir_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = read_dir
        .flatten()
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}
