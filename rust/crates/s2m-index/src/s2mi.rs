//! Memory-mapped inverted token index (`search.s2mi`) guaranteeing zero false negatives
//! for ASCII substring tokens (via 2-gram / 3-gram intersection) and CJK 1-char / bigram
//! tokens, with byte-exact ranking parity against `AutoStore::search`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use memmap2::Mmap;
use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAGIC: [u8; 8] = *b"S2MIDX01";
const VERSION: u32 = 1;
const HEADER_SIZE: usize = 160;
const PROJECT_ENTRY_SIZE: usize = 16; // off:u32, len:u32, total_coding:u32, total_openclaw:u32
const KIND_ENTRY_SIZE: usize = 8; // off:u32, len:u32
const DOC_ENTRY_SIZE: usize = 52;
const DICT_ENTRY_SIZE: usize = 24; // gram_len:u8, pad:u8, gram:[u8;6], posting_off:u64, posting_len:u32, doc_count:u32

const FLAG_IS_MEMORY: u8 = 1 << 0;
const FLAG_IS_CODING_SCOPE: u8 = 1 << 1;
const FLAG_RECENCY_HAS_UTC: u8 = 1 << 2;
const NO_PROJECT: u32 = u32::MAX;

type GramKey = (u8, [u8; 6]);

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static WORD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[a-z0-9][a-z0-9_.\-]+").ok());
static CJK_RUN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[\u{2e80}-\u{9fff}\u{f900}-\u{faff}]+").ok());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchIndexBuildInfo {
    pub path: PathBuf,
    pub docs: usize,
    pub memories: usize,
    pub sessions: usize,
    pub terms: usize,
    pub search_rev: i64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchIndexHit {
    pub kind: String,
    pub reference: String,
    pub project: Option<String>,
    pub text: String,
}

/// Path to the sidecar search index under `store_dir`.
pub fn search_index_path(store_dir: &Path) -> PathBuf {
    store_dir.join("index").join("search.s2mi")
}

/// Latin words of >= 2 characters, and overlapping character pairs (bigrams) of CJK runs.
/// Single-character CJK runs emit the single character. Deduplicated preserving order.
pub fn search_tokens(query: &str) -> Vec<String> {
    let lowered = query.to_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(word_re) = WORD_RE.as_ref() {
        for m in word_re.find_iter(&lowered) {
            let tok = m.as_str().to_string();
            if seen.insert(tok.clone()) {
                out.push(tok);
            }
        }
    }

    if let Some(cjk_re) = CJK_RUN_RE.as_ref() {
        for m in cjk_re.find_iter(&lowered) {
            let chars: Vec<char> = m.as_str().chars().collect();
            if chars.len() == 1 {
                let tok = chars[0].to_string();
                if seen.insert(tok.clone()) {
                    out.push(tok);
                }
            } else {
                for pair in chars.windows(2) {
                    let mut tok = String::with_capacity(8);
                    tok.push(pair[0]);
                    tok.push(pair[1]);
                    if seen.insert(tok.clone()) {
                        out.push(tok);
                    }
                }
            }
        }
    }

    out
}

/// Parse an ISO-8601 / RFC 3339 timestamp matching `s2m-auto/src/time.rs`.
fn parse_timestamp_utc(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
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
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
    }
    None
}

#[inline]
fn is_token_ascii_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-'
}

#[inline]
fn is_cjk_char(c: char) -> bool {
    ('\u{2e80}'..='\u{9fff}').contains(&c) || ('\u{f900}'..='\u{faff}').contains(&c)
}

#[inline]
fn make_gram(bytes: &[u8]) -> Option<(u8, [u8; 6])> {
    if bytes.is_empty() || bytes.len() > 6 {
        return None;
    }
    let mut gram = [0u8; 6];
    gram[..bytes.len()].copy_from_slice(bytes);
    Some((bytes.len() as u8, gram))
}

/// Extract all unique indexing grams from `text`:
/// - ASCII lowercased 2-grams and 3-grams over runs of `[a-z0-9_.\-]`
/// - CJK 1-char grams and overlapping 2-char bigrams over runs of CJK chars
fn collect_grams(text: &str, out: &mut HashSet<(u8, [u8; 6])>) {
    // Pass 1: ASCII token-alphabet runs.
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !is_token_ascii_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_token_ascii_byte(bytes[i]) {
            i += 1;
        }
        let run = &bytes[start..i];
        if run.len() >= 2 {
            let mut lower = Vec::with_capacity(run.len());
            for &b in run {
                lower.push(b.to_ascii_lowercase());
            }
            for w in lower.windows(2) {
                if let Some(g) = make_gram(w) {
                    out.insert(g);
                }
            }
            if lower.len() >= 3 {
                for w in lower.windows(3) {
                    if let Some(g) = make_gram(w) {
                        out.insert(g);
                    }
                }
            }
        }
    }

    // Pass 2: CJK 1-char and 2-char overlapping grams.
    let mut prev_cjk: Option<char> = None;
    let mut enc = [0u8; 8];
    for ch in text.chars() {
        if is_cjk_char(ch) {
            let one_len = ch.encode_utf8(&mut enc[..4]).len();
            if let Some(g) = make_gram(&enc[..one_len]) {
                out.insert(g);
            }
            if let Some(prev) = prev_cjk {
                let p_len = prev.encode_utf8(&mut enc[..4]).len();
                let c_len = ch.encode_utf8(&mut enc[p_len..]).len();
                if let Some(g) = make_gram(&enc[..p_len + c_len]) {
                    out.insert(g);
                }
            }
            prev_cjk = Some(ch);
        } else {
            prev_cjk = None;
        }
    }
}

#[inline]
fn encode_varint_u32(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
            out.push(byte);
        } else {
            out.push(byte);
            break;
        }
    }
}

#[inline]
fn decode_varint_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
    let mut result = 0u32;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*pos)?;
        *pos += 1;
        if shift >= 32 || (shift == 28 && (byte & 0x7f) > 0x0f) {
            return None;
        }
        result |= ((byte & 0x7f) as u32) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
}

#[inline]
fn align_up(value: usize, align: usize) -> Option<usize> {
    if align == 0 {
        return Some(value);
    }
    let rem = value % align;
    if rem == 0 {
        Some(value)
    } else {
        value.checked_add(align - rem)
    }
}

#[inline]
fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_i64_le(bytes: &[u8], off: usize) -> Option<i64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    Some(i64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[inline]
fn read_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[inline]
fn header_checksum(header_prefix: &[u8]) -> [u8; 8] {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in header_prefix {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash.to_le_bytes()
}

/// Exact ASCII case-insensitive substring check (safe on UTF-8 with multi-byte CJK).
#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    let Some(&first) = needle_lower.first() else {
        return true;
    };
    let nlen = needle_lower.len();
    let bytes = haystack.as_bytes();
    if bytes.len() < nlen {
        return false;
    }
    let first_upper = first.to_ascii_uppercase();
    let limit = bytes.len() - nlen;
    let mut i = 0;
    while i <= limit {
        let b = bytes[i];
        if (b == first || b == first_upper) && bytes[i..i + nlen].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
        i += 1;
    }
    false
}

#[inline]
fn token_matches(text: &str, token: &str, is_ascii: bool) -> bool {
    if is_ascii {
        contains_ascii_ci(text, token.as_bytes())
    } else {
        text.contains(token)
    }
}

fn unique_temp_path(dest: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("search.s2mi");
    dest.with_file_name(format!(".{name}.{pid}.{nanos}.{seq}.tmp"))
}

fn open_temp_file_0600(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .with_context(|| format!("create temp search index file {}", path.display()))
}

fn write_all_atomic(
    dest: &Path,
    write_fn: impl FnOnce(&mut BufWriter<File>) -> Result<u64>,
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create index dir {}", parent.display()))?;
    }
    let tmp = unique_temp_path(dest);
    let result = (|| -> Result<u64> {
        let file = open_temp_file_0600(&tmp)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let written = write_fn(&mut writer)?;
        writer.flush().context("flush temp search index")?;
        let file = writer
            .into_inner()
            .map_err(|e| anyhow::anyhow!("finalize temp search index buffer: {e}"))?;
        file.sync_all().context("sync temp search index")?;
        drop(file);
        fs::rename(&tmp, dest).with_context(|| {
            format!("rename {} -> {}", tmp.display(), dest.display())
        })?;
        Ok(written)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

struct ProjectStats {
    off: u32,
    len: u32,
    total_coding: u32,
    total_openclaw: u32,
}

/// Build `<store_dir>/index/search.s2mi` atomically from SQLite.
pub fn build_search_index(
    conn: &Connection,
    store_dir: &Path,
    search_rev: i64,
) -> Result<SearchIndexBuildInfo> {
    let mut arena: Vec<u8> = Vec::new();
    let mut project_map: HashMap<String, u32> = HashMap::new();
    let mut projects: Vec<ProjectStats> = Vec::new();
    let mut kind_map: HashMap<String, u16> = HashMap::new();
    let mut kinds: Vec<(u32, u32)> = Vec::new();
    let mut docs_bytes: Vec<u8> = Vec::new();
    let mut postings_map: BTreeMap<GramKey, Vec<u32>> = BTreeMap::new();
    let mut doc_grams: HashSet<GramKey> = HashSet::new();

    let mut total_coding_all = 0u64;
    let mut total_openclaw_all = 0u64;
    let mut memories = 0usize;
    let mut sessions = 0usize;
    let mut doc_id = 0u32;

    let intern_str = |s: &str, arena: &mut Vec<u8>| -> Result<(u32, u32)> {
        let off = u32::try_from(arena.len()).context("search arena exceeded u32")?;
        let len = u32::try_from(s.len()).context("search string length exceeded u32")?;
        arena.extend_from_slice(s.as_bytes());
        Ok((off, len))
    };

    // Pass 1: active memories (matches AutoStore::search_rows order).
    {
        let mut stmt = conn.prepare(
            "SELECT 'memory:' || kind, memory_id, project, scope, text, last_confirmed_at \
             FROM auto_memories WHERE status = 'active' AND scope IN ('coding', 'openclaw')",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let kind: String = row.get(0)?;
            let reference: String = row.get(1)?;
            let project: Option<String> = row.get::<_, Option<String>>(2)?.filter(|p| !p.is_empty());
            let scope: String = row.get(3)?;
            let text: String = row.get(4)?;
            let recency: String = row.get::<_, Option<String>>(5)?.unwrap_or_default();

            let is_coding = scope == "coding";
            total_coding_all += 1;
            if !is_coding {
                total_openclaw_all += 1;
            }

            let proj_idx = match project {
                None => NO_PROJECT,
                Some(p) => {
                    let idx = if let Some(&i) = project_map.get(&p) {
                        i
                    } else {
                        let (off, len) = intern_str(&p, &mut arena)?;
                        let i = u32::try_from(projects.len()).context("project count exceeded u32")?;
                        projects.push(ProjectStats {
                            off,
                            len,
                            total_coding: 0,
                            total_openclaw: 0,
                        });
                        project_map.insert(p, i);
                        i
                    };
                    if let Some(ps) = projects.get_mut(idx as usize) {
                        ps.total_coding = ps.total_coding.saturating_add(1);
                        if !is_coding {
                            ps.total_openclaw = ps.total_openclaw.saturating_add(1);
                        }
                    }
                    idx
                }
            };

            let kind_idx = if let Some(&ki) = kind_map.get(&kind) {
                ki
            } else {
                let (off, len) = intern_str(&kind, &mut arena)?;
                let ki = u16::try_from(kinds.len()).context("kind count exceeded u16")?;
                kinds.push((off, len));
                kind_map.insert(kind, ki);
                ki
            };

            let (ref_off, ref_len) = intern_str(&reference, &mut arena)?;
            let (rec_off, rec_len) = intern_str(&recency, &mut arena)?;
            let (text_off, text_len) = intern_str(&text, &mut arena)?;

            let utc = parse_timestamp_utc(&recency);
            let (rec_secs, rec_nanos) = match utc {
                Some(dt) => (dt.timestamp(), dt.timestamp_subsec_nanos()),
                None => (0i64, 0u32),
            };
            let mut flags = FLAG_IS_MEMORY;
            if is_coding {
                flags |= FLAG_IS_CODING_SCOPE;
            }
            if utc.is_some() {
                flags |= FLAG_RECENCY_HAS_UTC;
            }

            docs_bytes.push(flags);
            docs_bytes.push(0u8); // order = 0 (memory before session)
            docs_bytes.extend_from_slice(&kind_idx.to_le_bytes());
            docs_bytes.extend_from_slice(&proj_idx.to_le_bytes());
            docs_bytes.extend_from_slice(&rec_secs.to_le_bytes());
            docs_bytes.extend_from_slice(&rec_nanos.to_le_bytes());
            docs_bytes.extend_from_slice(&ref_off.to_le_bytes());
            docs_bytes.extend_from_slice(&ref_len.to_le_bytes());
            docs_bytes.extend_from_slice(&rec_off.to_le_bytes());
            docs_bytes.extend_from_slice(&rec_len.to_le_bytes());
            docs_bytes.extend_from_slice(&0u32.to_le_bytes()); // title_off
            docs_bytes.extend_from_slice(&0u32.to_le_bytes()); // title_len
            docs_bytes.extend_from_slice(&text_off.to_le_bytes());
            docs_bytes.extend_from_slice(&text_len.to_le_bytes());

            doc_grams.clear();
            collect_grams(&text, &mut doc_grams);
            for g in doc_grams.drain() {
                postings_map.entry(g).or_default().push(doc_id);
            }

            doc_id = doc_id.checked_add(1).context("doc count exceeded u32")?;
            memories += 1;
        }
    }

    // Pass 2: summarized sessions.
    {
        let mut stmt = conn.prepare(
            "SELECT source_key, project, scope, COALESCE(title, ''), summary, \
             COALESCE(last_activity, '') \
             FROM auto_sessions WHERE summary IS NOT NULL AND scope IN ('coding', 'openclaw')",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let reference: String = row.get(0)?;
            let project: Option<String> = row.get::<_, Option<String>>(1)?.filter(|p| !p.is_empty());
            let scope: String = row.get(2)?;
            let title: String = row.get(3)?;
            let summary: String = row.get(4)?;
            let recency: String = row.get(5)?;

            let is_coding = scope == "coding";
            total_coding_all += 1;
            if !is_coding {
                total_openclaw_all += 1;
            }

            let proj_idx = match project {
                None => NO_PROJECT,
                Some(p) => {
                    let idx = if let Some(&i) = project_map.get(&p) {
                        i
                    } else {
                        let (off, len) = intern_str(&p, &mut arena)?;
                        let i = u32::try_from(projects.len()).context("project count exceeded u32")?;
                        projects.push(ProjectStats {
                            off,
                            len,
                            total_coding: 0,
                            total_openclaw: 0,
                        });
                        project_map.insert(p, i);
                        i
                    };
                    if let Some(ps) = projects.get_mut(idx as usize) {
                        ps.total_coding = ps.total_coding.saturating_add(1);
                        if !is_coding {
                            ps.total_openclaw = ps.total_openclaw.saturating_add(1);
                        }
                    }
                    idx
                }
            };

            let kind = "session";
            let kind_idx = if let Some(&ki) = kind_map.get(kind) {
                ki
            } else {
                let (off, len) = intern_str(kind, &mut arena)?;
                let ki = u16::try_from(kinds.len()).context("kind count exceeded u16")?;
                kinds.push((off, len));
                kind_map.insert(kind.to_string(), ki);
                ki
            };

            let (ref_off, ref_len) = intern_str(&reference, &mut arena)?;
            let (rec_off, rec_len) = intern_str(&recency, &mut arena)?;
            let (title_off, title_len) = intern_str(&title, &mut arena)?;
            let (text_off, text_len) = intern_str(&summary, &mut arena)?;

            let utc = parse_timestamp_utc(&recency);
            let (rec_secs, rec_nanos) = match utc {
                Some(dt) => (dt.timestamp(), dt.timestamp_subsec_nanos()),
                None => (0i64, 0u32),
            };
            let mut flags = 0u8;
            if is_coding {
                flags |= FLAG_IS_CODING_SCOPE;
            }
            if utc.is_some() {
                flags |= FLAG_RECENCY_HAS_UTC;
            }

            docs_bytes.push(flags);
            docs_bytes.push(1u8); // order = 1 (session after memory)
            docs_bytes.extend_from_slice(&kind_idx.to_le_bytes());
            docs_bytes.extend_from_slice(&proj_idx.to_le_bytes());
            docs_bytes.extend_from_slice(&rec_secs.to_le_bytes());
            docs_bytes.extend_from_slice(&rec_nanos.to_le_bytes());
            docs_bytes.extend_from_slice(&ref_off.to_le_bytes());
            docs_bytes.extend_from_slice(&ref_len.to_le_bytes());
            docs_bytes.extend_from_slice(&rec_off.to_le_bytes());
            docs_bytes.extend_from_slice(&rec_len.to_le_bytes());
            docs_bytes.extend_from_slice(&title_off.to_le_bytes());
            docs_bytes.extend_from_slice(&title_len.to_le_bytes());
            docs_bytes.extend_from_slice(&text_off.to_le_bytes());
            docs_bytes.extend_from_slice(&text_len.to_le_bytes());

            // Index title and summary separately so no gram straddles the `｜` separator.
            doc_grams.clear();
            if !title.is_empty() {
                collect_grams(&title, &mut doc_grams);
            }
            collect_grams(&summary, &mut doc_grams);
            for g in doc_grams.drain() {
                postings_map.entry(g).or_default().push(doc_id);
            }

            doc_id = doc_id.checked_add(1).context("doc count exceeded u32")?;
            sessions += 1;
        }
    }

    drop(project_map);
    drop(kind_map);
    drop(doc_grams);

    // Serialize projects table.
    let mut projects_bytes = Vec::with_capacity(projects.len() * PROJECT_ENTRY_SIZE);
    for ps in &projects {
        projects_bytes.extend_from_slice(&ps.off.to_le_bytes());
        projects_bytes.extend_from_slice(&ps.len.to_le_bytes());
        projects_bytes.extend_from_slice(&ps.total_coding.to_le_bytes());
        projects_bytes.extend_from_slice(&ps.total_openclaw.to_le_bytes());
    }
    let project_count = projects.len();
    drop(projects);

    // Serialize kinds table.
    let mut kinds_bytes = Vec::with_capacity(kinds.len() * KIND_ENTRY_SIZE);
    for (off, len) in &kinds {
        kinds_bytes.extend_from_slice(&off.to_le_bytes());
        kinds_bytes.extend_from_slice(&len.to_le_bytes());
    }
    let kind_count = kinds.len();
    drop(kinds);

    // Serialize dictionary and delta-varint postings (keys sorted lexicographically by raw bytes).
    let mut sorted_terms: Vec<(GramKey, Vec<u32>)> = postings_map.into_iter().collect();
    sorted_terms.sort_by(|a, b| {
        let sa = &a.0 .1[..a.0 .0 as usize];
        let sb = &b.0 .1[..b.0 .0 as usize];
        sa.cmp(sb)
    });

    let mut dict_bytes = Vec::with_capacity(sorted_terms.len() * DICT_ENTRY_SIZE);
    let mut postings_bytes: Vec<u8> = Vec::new();
    let term_count = sorted_terms.len();
    for ((gram_len, gram), doc_ids) in sorted_terms {
        let post_off = postings_bytes.len() as u64;
        let mut prev = 0u32;
        for (idx, &id) in doc_ids.iter().enumerate() {
            let delta = if idx == 0 { id } else { id - prev };
            encode_varint_u32(delta, &mut postings_bytes);
            prev = id;
        }
        let post_len = u32::try_from(postings_bytes.len() - post_off as usize)
            .context("posting list exceeded u32")?;
        let count_u32 = u32::try_from(doc_ids.len()).context("posting count exceeded u32")?;
        dict_bytes.push(gram_len);
        dict_bytes.push(0u8);
        dict_bytes.extend_from_slice(&gram);
        dict_bytes.extend_from_slice(&post_off.to_le_bytes());
        dict_bytes.extend_from_slice(&post_len.to_le_bytes());
        dict_bytes.extend_from_slice(&count_u32.to_le_bytes());
    }

    let arena_offset = HEADER_SIZE;
    let projects_offset = align_up(arena_offset + arena.len(), 8).context("offset overflow")?;
    let kinds_offset =
        align_up(projects_offset + projects_bytes.len(), 8).context("offset overflow")?;
    let docs_offset = align_up(kinds_offset + kinds_bytes.len(), 8).context("offset overflow")?;
    let dict_offset = align_up(docs_offset + docs_bytes.len(), 8).context("offset overflow")?;
    let postings_offset =
        align_up(dict_offset + dict_bytes.len(), 8).context("offset overflow")?;
    let total_len = postings_offset
        .checked_add(postings_bytes.len())
        .context("total file length overflow")?;
    let body_len = total_len - HEADER_SIZE;

    let mut header = [0u8; HEADER_SIZE];
    header[0..8].copy_from_slice(&MAGIC);
    header[8..12].copy_from_slice(&VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&doc_id.to_le_bytes());
    header[16..20].copy_from_slice(
        &u32::try_from(project_count)
            .context("project count exceeded u32")?
            .to_le_bytes(),
    );
    header[20..24].copy_from_slice(
        &u32::try_from(kind_count)
            .context("kind count exceeded u32")?
            .to_le_bytes(),
    );
    header[24..28].copy_from_slice(
        &u32::try_from(term_count)
            .context("term count exceeded u32")?
            .to_le_bytes(),
    );
    header[28..32].copy_from_slice(&0u32.to_le_bytes());
    header[32..40].copy_from_slice(&search_rev.to_le_bytes());
    header[40..48].copy_from_slice(&total_coding_all.to_le_bytes());
    header[48..56].copy_from_slice(&total_openclaw_all.to_le_bytes());
    header[56..64].copy_from_slice(&(arena_offset as u64).to_le_bytes());
    header[64..72].copy_from_slice(&(projects_offset as u64).to_le_bytes());
    header[72..80].copy_from_slice(&(kinds_offset as u64).to_le_bytes());
    header[80..88].copy_from_slice(&(docs_offset as u64).to_le_bytes());
    header[88..96].copy_from_slice(&(dict_offset as u64).to_le_bytes());
    header[96..104].copy_from_slice(&(postings_offset as u64).to_le_bytes());
    header[104..112].copy_from_slice(&(body_len as u64).to_le_bytes());
    // [112..120] reserved = 0

    let mut hasher = Sha256::new();
    hasher.update(&header[0..112]);
    hasher.update(&projects_bytes);
    hasher.update(&kinds_bytes);
    hasher.update(&dict_bytes);
    let sha = hasher.finalize();
    header[120..152].copy_from_slice(&sha);
    let cksum = header_checksum(&header[0..112]);
    header[152..160].copy_from_slice(&cksum);

    let dest = search_index_path(store_dir);
    let bytes = write_all_atomic(&dest, |w| {
        w.write_all(&header)?;
        w.write_all(&arena)?;
        let p1 = projects_offset - (arena_offset + arena.len());
        if p1 > 0 {
            w.write_all(&vec![0u8; p1])?;
        }
        w.write_all(&projects_bytes)?;
        let p2 = kinds_offset - (projects_offset + projects_bytes.len());
        if p2 > 0 {
            w.write_all(&vec![0u8; p2])?;
        }
        w.write_all(&kinds_bytes)?;
        let p3 = docs_offset - (kinds_offset + kinds_bytes.len());
        if p3 > 0 {
            w.write_all(&vec![0u8; p3])?;
        }
        w.write_all(&docs_bytes)?;
        let p4 = dict_offset - (docs_offset + docs_bytes.len());
        if p4 > 0 {
            w.write_all(&vec![0u8; p4])?;
        }
        w.write_all(&dict_bytes)?;
        let p5 = postings_offset - (dict_offset + dict_bytes.len());
        if p5 > 0 {
            w.write_all(&vec![0u8; p5])?;
        }
        w.write_all(&postings_bytes)?;
        Ok(total_len as u64)
    })?;

    Ok(SearchIndexBuildInfo {
        path: dest,
        docs: doc_id as usize,
        memories,
        sessions,
        terms: term_count,
        search_rev,
        bytes,
    })
}

struct DocView<'a> {
    flags: u8,
    order: i64,
    kind: &'a str,
    project_idx: u32,
    recency_utc: Option<DateTime<Utc>>,
    reference: &'a str,
    recency_raw: &'a str,
    title: &'a str,
    text: &'a str,
}

/// Read-only memory-mapped inverted token index.
pub struct MmapSearchIndex {
    mmap: Mmap,
    doc_count: usize,
    project_count: usize,
    kind_count: usize,
    term_count: usize,
    search_rev: i64,
    total_coding_all: u64,
    total_openclaw_all: u64,
    arena_offset: usize,
    projects_offset: usize,
    kinds_offset: usize,
    docs_offset: usize,
    dict_offset: usize,
    postings_offset: usize,
}

impl MmapSearchIndex {
    /// Open `path` if it exists, passes header/bounds checks, and matches `expected_rev`.
    /// Returns `None` silently on missing, stale, truncated, or corrupt files.
    pub fn open_if_fresh(path: &Path, expected_rev: i64) -> Option<Self> {
        let file = File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        let file_len = usize::try_from(meta.len()).ok()?;
        if file_len < HEADER_SIZE {
            return None;
        }
        // SAFETY: sidecar index files are replaced atomically via rename (never mutated in place).
        let mmap = unsafe { Mmap::map(&file).ok()? };
        #[cfg(unix)]
        {
            let _ = mmap.advise(memmap2::Advice::Random);
        }
        let bytes = &mmap[..];
        if bytes.len() < HEADER_SIZE {
            return None;
        }
        if bytes.get(0..8)? != MAGIC.as_slice() {
            return None;
        }
        if read_u32_le(bytes, 8)? != VERSION {
            return None;
        }
        let expected_cksum = header_checksum(bytes.get(0..112)?);
        if bytes.get(152..160)? != expected_cksum.as_slice() {
            return None;
        }
        let doc_count = usize::try_from(read_u32_le(bytes, 12)?).ok()?;
        let project_count = usize::try_from(read_u32_le(bytes, 16)?).ok()?;
        let kind_count = usize::try_from(read_u32_le(bytes, 20)?).ok()?;
        let term_count = usize::try_from(read_u32_le(bytes, 24)?).ok()?;
        let search_rev = read_i64_le(bytes, 32)?;
        if search_rev != expected_rev {
            return None;
        }
        let total_coding_all = read_u64_le(bytes, 40)?;
        let total_openclaw_all = read_u64_le(bytes, 48)?;
        let arena_offset = usize::try_from(read_u64_le(bytes, 56)?).ok()?;
        let projects_offset = usize::try_from(read_u64_le(bytes, 64)?).ok()?;
        let kinds_offset = usize::try_from(read_u64_le(bytes, 72)?).ok()?;
        let docs_offset = usize::try_from(read_u64_le(bytes, 80)?).ok()?;
        let dict_offset = usize::try_from(read_u64_le(bytes, 88)?).ok()?;
        let postings_offset = usize::try_from(read_u64_le(bytes, 96)?).ok()?;
        let body_len = usize::try_from(read_u64_le(bytes, 104)?).ok()?;

        if HEADER_SIZE.checked_add(body_len)? != bytes.len() {
            return None;
        }
        if arena_offset != HEADER_SIZE {
            return None;
        }
        let projects_bytes = project_count.checked_mul(PROJECT_ENTRY_SIZE)?;
        let kinds_bytes = kind_count.checked_mul(KIND_ENTRY_SIZE)?;
        let docs_bytes = doc_count.checked_mul(DOC_ENTRY_SIZE)?;
        let dict_bytes = term_count.checked_mul(DICT_ENTRY_SIZE)?;

        if arena_offset > projects_offset {
            return None;
        }
        if projects_offset.checked_add(projects_bytes)? > kinds_offset {
            return None;
        }
        if kinds_offset.checked_add(kinds_bytes)? > docs_offset {
            return None;
        }
        if docs_offset.checked_add(docs_bytes)? > dict_offset {
            return None;
        }
        if dict_offset.checked_add(dict_bytes)? > postings_offset {
            return None;
        }
        if postings_offset > bytes.len() {
            return None;
        }

        Some(Self {
            mmap,
            doc_count,
            project_count,
            kind_count,
            term_count,
            search_rev,
            total_coding_all,
            total_openclaw_all,
            arena_offset,
            projects_offset,
            kinds_offset,
            docs_offset,
            dict_offset,
            postings_offset,
        })
    }

    pub fn search_rev(&self) -> i64 {
        self.search_rev
    }

    pub fn doc_count(&self) -> usize {
        self.doc_count
    }

    pub fn term_count(&self) -> usize {
        self.term_count
    }

    #[inline]
    fn arena_str(&self, off: u32, len: u32) -> Option<&str> {
        let arena = self.mmap.get(self.arena_offset..self.projects_offset)?;
        let start = usize::try_from(off).ok()?;
        let length = usize::try_from(len).ok()?;
        let slice = arena.get(start..start.checked_add(length)?)?;
        std::str::from_utf8(slice).ok()
    }

    #[inline]
    fn project_entry(&self, idx: u32) -> Option<(&str, u32, u32)> {
        let i = usize::try_from(idx).ok()?;
        if i >= self.project_count {
            return None;
        }
        let off = self.projects_offset.checked_add(i.checked_mul(PROJECT_ENTRY_SIZE)?)?;
        let s_off = read_u32_le(&self.mmap, off)?;
        let s_len = read_u32_le(&self.mmap, off + 4)?;
        let total_coding = read_u32_le(&self.mmap, off + 8)?;
        let total_openclaw = read_u32_le(&self.mmap, off + 12)?;
        let name = self.arena_str(s_off, s_len)?;
        Some((name, total_coding, total_openclaw))
    }

    #[inline]
    fn find_project(&self, project: &str) -> Option<(u32, u32, u32)> {
        for i in 0..self.project_count {
            let idx = u32::try_from(i).ok()?;
            let (name, coding, openclaw) = self.project_entry(idx)?;
            if name == project {
                return Some((idx, coding, openclaw));
            }
        }
        None
    }

    #[inline]
    fn kind_str(&self, idx: u16) -> Option<&str> {
        let i = usize::from(idx);
        if i >= self.kind_count {
            return None;
        }
        let off = self.kinds_offset.checked_add(i.checked_mul(KIND_ENTRY_SIZE)?)?;
        let s_off = read_u32_le(&self.mmap, off)?;
        let s_len = read_u32_le(&self.mmap, off + 4)?;
        self.arena_str(s_off, s_len)
    }

    #[inline]
    fn doc_view(&self, doc_id: u32) -> Option<DocView<'_>> {
        let i = usize::try_from(doc_id).ok()?;
        if i >= self.doc_count {
            return None;
        }
        let off = self.docs_offset.checked_add(i.checked_mul(DOC_ENTRY_SIZE)?)?;
        let flags = *self.mmap.get(off)?;
        let order = *self.mmap.get(off + 1)? as i64;
        let kind_idx = read_u16_le(&self.mmap, off + 2)?;
        let project_idx = read_u32_le(&self.mmap, off + 4)?;
        let rec_secs = read_i64_le(&self.mmap, off + 8)?;
        let rec_nanos = read_u32_le(&self.mmap, off + 16)?;
        let ref_off = read_u32_le(&self.mmap, off + 20)?;
        let ref_len = read_u32_le(&self.mmap, off + 24)?;
        let rec_off = read_u32_le(&self.mmap, off + 28)?;
        let rec_len = read_u32_le(&self.mmap, off + 32)?;
        let title_off = read_u32_le(&self.mmap, off + 36)?;
        let title_len = read_u32_le(&self.mmap, off + 40)?;
        let text_off = read_u32_le(&self.mmap, off + 44)?;
        let text_len = read_u32_le(&self.mmap, off + 48)?;

        let kind = self.kind_str(kind_idx)?;
        let reference = self.arena_str(ref_off, ref_len)?;
        let recency_raw = self.arena_str(rec_off, rec_len)?;
        let title = self.arena_str(title_off, title_len)?;
        let text = self.arena_str(text_off, text_len)?;
        let recency_utc = if (flags & FLAG_RECENCY_HAS_UTC) != 0 {
            DateTime::from_timestamp(rec_secs, rec_nanos)
        } else {
            None
        };

        Some(DocView {
            flags,
            order,
            kind,
            project_idx,
            recency_utc,
            reference,
            recency_raw,
            title,
            text,
        })
    }

    #[inline]
    fn dict_entry(&self, idx: usize) -> Option<(&[u8], usize, usize)> {
        if idx >= self.term_count {
            return None;
        }
        let off = self.dict_offset.checked_add(idx.checked_mul(DICT_ENTRY_SIZE)?)?;
        let gram_len = *self.mmap.get(off)? as usize;
        if gram_len == 0 || gram_len > 6 {
            return None;
        }
        let gram = self.mmap.get(off + 2..off + 2 + gram_len)?;
        let post_rel = usize::try_from(read_u64_le(&self.mmap, off + 8)?).ok()?;
        let post_len = usize::try_from(read_u32_le(&self.mmap, off + 16)?).ok()?;
        let post_start = self.postings_offset.checked_add(post_rel)?;
        let post_end = post_start.checked_add(post_len)?;
        if post_end > self.mmap.len() {
            return None;
        }
        Some((gram, post_start, post_end))
    }

    fn lookup_posting(&self, key: &[u8]) -> Option<(usize, usize)> {
        let mut lo = 0usize;
        let mut hi = self.term_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (gram, start, end) = self.dict_entry(mid)?;
            match gram.cmp(key) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some((start, end)),
            }
        }
        None
    }

    fn decode_posting(&self, start: usize, end: usize) -> Vec<u32> {
        let Some(slice) = self.mmap.get(start..end) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut prev = 0u32;
        let mut first = true;
        while pos < slice.len() {
            let Some(delta) = decode_varint_u32(slice, &mut pos) else {
                break;
            };
            let id = if first {
                first = false;
                delta
            } else {
                match prev.checked_add(delta) {
                    Some(v) => v,
                    None => break,
                }
            };
            if (id as usize) < self.doc_count {
                out.push(id);
            }
            prev = id;
        }
        out
    }

    fn intersect_posting(&self, current: &mut Vec<u32>, start: usize, end: usize) {
        let Some(slice) = self.mmap.get(start..end) else {
            current.clear();
            return;
        };
        let mut kept = Vec::with_capacity(current.len().min(64));
        let mut ci = 0usize;
        let mut pos = 0usize;
        let mut prev = 0u32;
        let mut first = true;
        while pos < slice.len() && ci < current.len() {
            let Some(delta) = decode_varint_u32(slice, &mut pos) else {
                break;
            };
            let id = if first {
                first = false;
                delta
            } else {
                match prev.checked_add(delta) {
                    Some(v) => v,
                    None => break,
                }
            };
            prev = id;
            while ci < current.len() && current[ci] < id {
                ci += 1;
            }
            if ci < current.len() && current[ci] == id {
                kept.push(id);
                ci += 1;
            }
        }
        *current = kept;
    }

    fn posting_candidates_for_token(&self, token: &str, is_ascii: bool) -> Vec<u32> {
        let mut lookups: Vec<(usize, usize)> = Vec::new();
        if is_ascii {
            let bytes = token.as_bytes();
            if bytes.len() < 2 {
                return Vec::new();
            }
            let mut seen_grams: HashSet<(u8, [u8; 6])> = HashSet::new();
            if bytes.len() == 2 {
                match self.lookup_posting(bytes) {
                    Some(span) => lookups.push(span),
                    None => return Vec::new(),
                }
            } else {
                for w in bytes.windows(3) {
                    let Some(g) = make_gram(w) else {
                        return Vec::new();
                    };
                    if seen_grams.insert(g) {
                        match self.lookup_posting(w) {
                            Some(span) => lookups.push(span),
                            None => return Vec::new(),
                        }
                    }
                }
            }
        } else {
            let bytes = token.as_bytes();
            match self.lookup_posting(bytes) {
                Some(span) => lookups.push(span),
                None => return Vec::new(),
            }
        }

        if lookups.is_empty() {
            return Vec::new();
        }
        // Intersect shortest posting lists first.
        lookups.sort_by_key(|&(s, e)| e.saturating_sub(s));
        let mut docs = self.decode_posting(lookups[0].0, lookups[0].1);
        for &(s, e) in &lookups[1..] {
            if docs.is_empty() {
                break;
            }
            self.intersect_posting(&mut docs, s, e);
        }
        docs
    }

    /// Full integrity verification checking header SHA-256 and all dictionary/doc bounds.
    pub fn verify_integrity(&self) -> bool {
        let Some(header_prefix) = self.mmap.get(0..112) else {
            return false;
        };
        let Some(stored_sha) = self.mmap.get(120..152) else {
            return false;
        };
        let Some(proj_end) = self
            .project_count
            .checked_mul(PROJECT_ENTRY_SIZE)
            .and_then(|n| self.projects_offset.checked_add(n))
        else {
            return false;
        };
        let Some(projects_bytes) = self.mmap.get(self.projects_offset..proj_end) else {
            return false;
        };
        let Some(kind_end) = self
            .kind_count
            .checked_mul(KIND_ENTRY_SIZE)
            .and_then(|n| self.kinds_offset.checked_add(n))
        else {
            return false;
        };
        let Some(kinds_bytes) = self.mmap.get(self.kinds_offset..kind_end) else {
            return false;
        };
        let Some(dict_end) = self
            .term_count
            .checked_mul(DICT_ENTRY_SIZE)
            .and_then(|n| self.dict_offset.checked_add(n))
        else {
            return false;
        };
        let Some(dict_bytes) = self.mmap.get(self.dict_offset..dict_end) else {
            return false;
        };
        let mut hasher = Sha256::new();
        hasher.update(header_prefix);
        hasher.update(projects_bytes);
        hasher.update(kinds_bytes);
        hasher.update(dict_bytes);
        if hasher.finalize().as_slice() != stored_sha {
            return false;
        }
        for i in 0..self.doc_count {
            let Ok(id) = u32::try_from(i) else {
                return false;
            };
            if self.doc_view(id).is_none() {
                return false;
            }
        }
        for i in 0..self.term_count {
            if self.dict_entry(i).is_none() {
                return false;
            }
        }
        true
    }

    /// Search using the inverted index and apply the exact same IDF, `needed`,
    /// deduplication, tie-break, and memory-slot reservation rules as `AutoStore::search`.
    pub fn search_candidates(
        &self,
        query: &str,
        project: Option<&str>,
        openclaw_only: bool,
        limit: usize,
    ) -> Vec<SearchIndexHit> {
        let tokens = search_tokens(query);
        if tokens.is_empty() || limit == 0 || self.doc_count == 0 {
            return Vec::new();
        }

        let (target_project_idx, total_rows) = match project {
            None => {
                let total = if openclaw_only {
                    self.total_openclaw_all
                } else {
                    self.total_coding_all
                };
                (None, total)
            }
            Some(p) => match self.find_project(p) {
                Some((idx, coding, openclaw)) => {
                    let total = if openclaw_only { openclaw } else { coding } as u64;
                    (Some(idx), total)
                }
                None => return Vec::new(),
            },
        };
        if total_rows == 0 {
            return Vec::new();
        }

        let num_tokens = tokens.len();
        let mut freq = vec![0usize; num_tokens];
        // Map doc_id -> (mask, extra_hits)
        let mut cand_map: HashMap<u32, (u64, Option<Vec<usize>>)> = HashMap::new();

        for (tok_idx, tok) in tokens.iter().enumerate() {
            let is_ascii = tok.is_ascii();
            let posting = self.posting_candidates_for_token(tok, is_ascii);
            for doc_id in posting {
                let Some(doc) = self.doc_view(doc_id) else {
                    continue;
                };
                if openclaw_only && (doc.flags & FLAG_IS_CODING_SCOPE) != 0 {
                    continue;
                }
                if let Some(wanted) = target_project_idx {
                    if doc.project_idx != wanted {
                        continue;
                    }
                }
                let is_mem = (doc.flags & FLAG_IS_MEMORY) != 0;
                let matched = if is_mem {
                    token_matches(doc.text, tok, is_ascii)
                } else {
                    token_matches(doc.text, tok, is_ascii)
                        || (!doc.title.is_empty() && token_matches(doc.title, tok, is_ascii))
                };
                if matched {
                    freq[tok_idx] += 1;
                    let entry = cand_map.entry(doc_id).or_insert((0u64, None));
                    if tok_idx < 64 {
                        entry.0 |= 1u64 << tok_idx;
                    } else {
                        entry.1.get_or_insert_with(Vec::new).push(tok_idx);
                    }
                }
            }
        }

        let known_count = freq.iter().filter(|&&f| f > 0).count();
        if known_count == 0 {
            return Vec::new();
        }
        let total_f = total_rows as f64;
        let weights: Vec<f64> = freq
            .iter()
            .map(|&f| {
                if f > 0 {
                    (1.0 + total_f / (f as f64)).ln()
                } else {
                    0.0
                }
            })
            .collect();
        let needed = std::cmp::min(2, known_count);

        struct ScoredDoc<'a> {
            doc_id: u32,
            score_rounded: i64,
            order: i64,
            recency_utc: Option<DateTime<Utc>>,
            recency_raw: &'a str,
            is_memory: bool,
            kind: &'a str,
            reference: &'a str,
            project_idx: u32,
            title: &'a str,
            text: &'a str,
        }

        let mut scored: Vec<ScoredDoc<'_>> = Vec::with_capacity(cand_map.len());
        for (doc_id, (mask, extra)) in cand_map {
            let mut matched = mask.count_ones() as usize;
            if let Some(ref ex) = extra {
                matched += ex.len();
            }
            if matched < needed {
                continue;
            }
            let Some(doc) = self.doc_view(doc_id) else {
                continue;
            };
            let mut score = 0.0f64;
            let mut m = mask;
            while m != 0 {
                let idx = m.trailing_zeros() as usize;
                score += weights[idx];
                m &= m - 1;
            }
            if let Some(ref ex) = extra {
                for &idx in ex {
                    score += weights[idx];
                }
            }
            scored.push(ScoredDoc {
                doc_id,
                score_rounded: (score * 1_000_000.0).round() as i64,
                order: doc.order,
                recency_utc: doc.recency_utc,
                recency_raw: doc.recency_raw,
                is_memory: (doc.flags & FLAG_IS_MEMORY) != 0,
                kind: doc.kind,
                reference: doc.reference,
                project_idx: doc.project_idx,
                title: doc.title,
                text: doc.text,
            });
        }

        scored.sort_by(|a, b| {
            b.score_rounded
                .cmp(&a.score_rounded)
                .then_with(|| a.order.cmp(&b.order))
                .then_with(|| match (a.recency_utc, b.recency_utc) {
                    (Some(ta), Some(tb)) => tb.cmp(&ta),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => b.recency_raw.cmp(a.recency_raw),
                })
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });

        let mut hits: Vec<SearchIndexHit> = Vec::new();
        let mut seen_texts: HashSet<String> = HashSet::new();
        for entry in scored {
            let full_text = if entry.is_memory {
                entry.text.to_string()
            } else {
                let mut s = String::with_capacity(entry.title.len() + 3 + entry.text.len());
                s.push_str(entry.title);
                s.push('｜');
                s.push_str(entry.text);
                s
            };
            if !entry.is_memory && !seen_texts.insert(full_text.clone()) {
                continue;
            }
            let project = if entry.project_idx == NO_PROJECT {
                None
            } else {
                self.project_entry(entry.project_idx)
                    .map(|(name, _, _)| name.to_string())
            };
            hits.push(SearchIndexHit {
                kind: entry.kind.to_string(),
                reference: entry.reference.to_string(),
                project,
                text: full_text,
            });
        }

        let top_len = std::cmp::min(limit, hits.len());
        let top: Vec<SearchIndexHit> = hits[..top_len].to_vec();
        let mem_in_top = top.iter().filter(|h| h.kind.starts_with("memory")).count();
        let wanted = (limit / 2).saturating_sub(mem_in_top);
        let extra: Vec<SearchIndexHit> = hits[top_len..]
            .iter()
            .filter(|h| h.kind.starts_with("memory"))
            .take(wanted)
            .cloned()
            .collect();
        if extra.is_empty() {
            return top;
        }
        let sessions: Vec<&SearchIndexHit> = top
            .iter()
            .filter(|h| !h.kind.starts_with("memory"))
            .collect();
        let drop_from = sessions.len().saturating_sub(extra.len());
        let dropped: HashSet<String> = sessions[drop_from..]
            .iter()
            .map(|h| h.reference.clone())
            .collect();
        let mut out: Vec<SearchIndexHit> = top
            .into_iter()
            .filter(|h| !dropped.contains(&h.reference))
            .collect();
        out.extend(extra);
        out
    }
}
