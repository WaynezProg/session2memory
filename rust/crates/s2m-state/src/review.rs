//! Review queue operations: list, inspect, approve, reject, conflicts, promote.
//!
//! Mirrors Python's `src/session2memory/review.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags};
use s2m_core::agent_metadata::{sanitize_agent_metadata, AGENT_METADATA_KEYS};
use s2m_core::evidence_index::evidence_rows_for_date;
use s2m_core::models::{expand_user, path_to_posix, AgentMetadata, SessionReader};
use s2m_core::review_normalize::normalize_review_text;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::memory_lifecycle::open_state_store;
use crate::review_conflicts::{
    blocked_without_resolve, find_conflicts, winners_for_resolve, ConflictResolve,
};
use crate::store::StateStore;
use crate::timestamps::{
    atomic_write_files, format_jsonl_rows, json_dumps_pretty_sorted, truncate_dots,
};

/// Sources whose evidence index is not a physical line of a JSONL file.
pub const LOCATOR_PREVIEW_TOOLS: &[&str] = &["openclaw-native", "muse"];

#[derive(Debug, Error)]
#[error("{0}")]
pub struct ReviewNotFoundError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteResult {
    pub reviewed: usize,
    pub promoted: usize,
    pub conflicts: usize,
    pub skipped_duplicate: usize,
    pub skipped_conflict: usize,
    pub blocked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewUpdateResult {
    pub review_id: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReviewInspection {
    pub row: Map<String, Value>,
    pub evidence: Option<Map<String, Value>>,
    pub preview: String,
}

pub fn list_reviews(
    output_dir: &Path,
    date: &str,
    status: Option<&str>,
) -> anyhow::Result<Vec<Map<String, Value>>> {
    let rows = read_reviews(output_dir, date)?;
    Ok(match status {
        None => rows,
        Some(s) => rows
            .into_iter()
            .filter(|r| r.get("status").and_then(Value::as_str) == Some(s))
            .collect(),
    })
}

pub fn inspect_review(
    output_dir: &Path,
    date: &str,
    review_id: &str,
    readers: Option<&HashMap<String, SessionReader>>,
) -> anyhow::Result<ReviewInspection> {
    let rows = read_reviews(output_dir, date)?;
    for row in rows {
        if row.get("id").and_then(Value::as_str) != Some(review_id) {
            continue;
        }
        let evidence = find_evidence(output_dir, date, &row)?;
        let preview = evidence_preview(evidence.as_ref(), readers, 1200);
        return Ok(ReviewInspection {
            row,
            evidence,
            preview,
        });
    }
    Err(ReviewNotFoundError(format!("Review id not found: {review_id}")).into())
}

pub fn approve_review(
    output_dir: &Path,
    date: &str,
    review_id: &str,
    note: Option<&str>,
    durable: bool,
) -> anyhow::Result<ReviewUpdateResult> {
    update_review_status(
        output_dir,
        date,
        review_id,
        "approved",
        note,
        if durable { Some(true) } else { None },
    )
}

pub fn reject_review(
    output_dir: &Path,
    date: &str,
    review_id: &str,
    note: Option<&str>,
) -> anyhow::Result<ReviewUpdateResult> {
    update_review_status(output_dir, date, review_id, "rejected", note, None)
}

pub fn list_review_conflicts(output_dir: &Path, date: &str) -> anyhow::Result<Vec<Value>> {
    let rows = read_reviews(output_dir, date)?;
    let eligible: Vec<Map<String, Value>> = rows
        .into_iter()
        .filter(|row| {
            row.get("durable_suggestion") == Some(&Value::Bool(true))
                && matches!(
                    row.get("status").and_then(Value::as_str),
                    Some("pending" | "approved")
                )
        })
        .collect();
    Ok(find_conflicts(&eligible)
        .into_iter()
        .map(|g| {
            json!({
                "conflict_id": g.conflict_id,
                "workspace_id": g.workspace_id,
                "kind": g.kind,
                "normalized_text": g.normalized_text,
                "review_ids": g.review_ids,
                "evidence_ids": g.evidence_ids,
            })
        })
        .collect())
}

pub fn promote_reviews(
    output_dir: &Path,
    date: &str,
    resolve: Option<ConflictResolve>,
) -> anyhow::Result<PromoteResult> {
    let review_path = review_path(output_dir, date);
    if !review_path.exists() {
        return Ok(PromoteResult {
            reviewed: 0,
            promoted: 0,
            conflicts: 0,
            skipped_duplicate: 0,
            skipped_conflict: 0,
            blocked: false,
        });
    }

    let mut rows = read_jsonl(&review_path)?;
    let approved_indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.get("status").and_then(Value::as_str) == Some("approved")
                && r.get("durable_suggestion") == Some(&Value::Bool(true))
        })
        .map(|(i, _)| i)
        .collect();

    if approved_indices.is_empty() {
        return Ok(PromoteResult {
            reviewed: rows.len(),
            promoted: 0,
            conflicts: 0,
            skipped_duplicate: 0,
            skipped_conflict: 0,
            blocked: false,
        });
    }

    let approved_rows: Vec<Map<String, Value>> =
        approved_indices.iter().map(|&i| rows[i].clone()).collect();
    let groups = find_conflicts(&approved_rows);
    if blocked_without_resolve(&groups, resolve) {
        return Ok(PromoteResult {
            reviewed: rows.len(),
            promoted: 0,
            conflicts: groups.len(),
            skipped_duplicate: 0,
            skipped_conflict: 0,
            blocked: true,
        });
    }

    let existing_memory = existing_memory_corpus(output_dir);
    let winners = if !groups.is_empty() {
        winners_for_resolve(
            &groups,
            &rows,
            resolve.unwrap_or(ConflictResolve::KeepNew),
            &existing_memory,
        )
    } else {
        BTreeSet::new()
    };
    let conflict_review_ids: BTreeSet<String> = groups
        .iter()
        .flat_map(|g| g.review_ids.iter().cloned())
        .collect();

    let manifest_path = output_dir.join("manifest.json");
    let mut manifest = read_manifest(&manifest_path);
    let mut promoted_count = 0usize;
    let mut skipped_duplicate = 0usize;
    let mut skipped_conflict = 0usize;
    let mut touched_memory_files: BTreeSet<String> = BTreeSet::new();
    let mut planned: Vec<(usize, String, bool)> = Vec::new();
    let store = open_state_store(output_dir).ok().flatten();

    for &row_idx in &approved_indices {
        let review_id = val_str(rows[row_idx].get("id"));
        if conflict_review_ids.contains(&review_id) && !winners.contains(&review_id) {
            skipped_conflict += 1;
            continue;
        }
        let (memory_relpath, created, duplicate_kind) =
            plan_workspace_memory(output_dir, date, &rows[row_idx], &existing_memory);
        match duplicate_kind {
            Some("exact") => {
                rows[row_idx].insert("status".to_string(), Value::String("promoted".to_string()));
                if let Some(ref st) = store {
                    let _ = insert_memory_entry_from_review(st, &rows[row_idx], date);
                }
                skipped_duplicate += 1;
                continue;
            }
            Some("semantic") => {
                rows[row_idx].insert("status".to_string(), Value::String("promoted".to_string()));
                skipped_duplicate += 1;
                continue;
            }
            _ => {}
        }
        planned.push((row_idx, memory_relpath, created));
    }

    let mut memory_contents: BTreeMap<String, String> = BTreeMap::new();
    for (row_idx, memory_relpath, created) in planned {
        let base = if let Some(b) = memory_contents.get(&memory_relpath) {
            b.clone()
        } else {
            let mp = output_dir.join(&memory_relpath);
            if mp.exists() {
                fs::read_to_string(&mp)?
            } else {
                String::new()
            }
        };
        if let Some(ref st) = store {
            if let Ok(Some(mid)) = insert_memory_entry_from_review(st, &rows[row_idx], date) {
                rows[row_idx].insert("memory_entry_id".to_string(), Value::String(mid));
            }
        }
        let workspace_id = val_str(rows[row_idx].get("workspace_id"));
        let rendered = render_workspace_memory_append(&base, &workspace_id, &rows[row_idx], date);
        memory_contents.insert(memory_relpath.clone(), rendered);
        touched_memory_files.insert(memory_relpath);
        rows[row_idx].insert("status".to_string(), Value::String("promoted".to_string()));
        if created {
            promoted_count += 1;
        }
    }

    if let Some(st) = store {
        let _ = st.close();
    }

    let manifest_text = render_manifest(
        &mut manifest,
        date,
        &touched_memory_files,
        promoted_count,
        skipped_duplicate,
        skipped_conflict,
    );
    let review_vals: Vec<Value> = rows.into_iter().map(Value::Object).collect();
    let mut writes: Vec<(PathBuf, String)> = vec![
        (review_path, format_jsonl_rows(&review_vals)),
        (manifest_path, manifest_text),
    ];
    for (relpath, content) in memory_contents {
        writes.push((output_dir.join(relpath), content));
    }
    atomic_write_files(&writes)?;

    Ok(PromoteResult {
        reviewed: review_vals.len(),
        promoted: promoted_count,
        conflicts: groups.len(),
        skipped_duplicate,
        skipped_conflict,
        blocked: false,
    })
}

fn update_review_status(
    output_dir: &Path,
    date: &str,
    review_id: &str,
    status: &str,
    note: Option<&str>,
    durable: Option<bool>,
) -> anyhow::Result<ReviewUpdateResult> {
    let rpath = review_path(output_dir, date);
    let mut rows = read_jsonl(&rpath)?;
    for row in &mut rows {
        if row.get("id").and_then(Value::as_str) != Some(review_id) {
            continue;
        }
        row.insert("status".to_string(), Value::String(status.to_string()));
        if let Some(n) = note {
            row.insert("review_note".to_string(), Value::String(n.to_string()));
        }
        if let Some(d) = durable {
            row.insert("durable_suggestion".to_string(), Value::Bool(d));
        }
        let note_to_store = note
            .map(String::from)
            .unwrap_or_else(|| val_str(row.get("review_note")));
        if let Ok(Some(store)) = open_state_store(output_dir) {
            let _ = store.update_review_status(review_id, status, Some(&note_to_store));
            let _ = store.close();
        }
        let vals: Vec<Value> = rows.into_iter().map(Value::Object).collect();
        fs::write(&rpath, format_jsonl_rows(&vals))?;
        return Ok(ReviewUpdateResult {
            review_id: review_id.to_string(),
            status: status.to_string(),
        });
    }
    Err(ReviewNotFoundError(format!("Review id not found: {review_id}")).into())
}

fn read_reviews(output_dir: &Path, date: &str) -> anyhow::Result<Vec<Map<String, Value>>> {
    read_jsonl(&review_path(output_dir, date))
}

fn review_path(output_dir: &Path, date: &str) -> PathBuf {
    output_dir.join("review").join(format!("{date}.jsonl"))
}

fn find_evidence(
    output_dir: &Path,
    date: &str,
    row: &Map<String, Value>,
) -> anyhow::Result<Option<Map<String, Value>>> {
    let evidence_id = val_str(row.get("evidence_id"));
    let rows = read_jsonl(&output_dir.join("evidence").join("index.jsonl"))?;
    let mut found = None;
    for evidence in evidence_rows_for_date(&rows, date) {
        let id_match = evidence.get("id").and_then(Value::as_str) == Some(evidence_id.as_str());
        let eid_match =
            evidence.get("evidence_id").and_then(Value::as_str) == Some(evidence_id.as_str());
        if id_match || eid_match {
            found = Some(evidence);
        }
    }
    Ok(found)
}

pub fn evidence_preview(
    evidence: Option<&Map<String, Value>>,
    readers: Option<&HashMap<String, SessionReader>>,
    limit: usize,
) -> String {
    let Some(ev) = evidence else {
        return "[evidence unavailable]".to_string();
    };
    let Some(source_value) = ev.get("source_path").and_then(Value::as_str) else {
        return "[source unavailable]".to_string();
    };
    if source_value.is_empty() {
        return "[source unavailable]".to_string();
    }
    let mut source_path = PathBuf::from(source_value);
    let Some(start) = positive_int(ev.get("message_start")) else {
        return "[source range unavailable]".to_string();
    };
    let end = positive_int(ev.get("message_end"))
        .filter(|&e| e >= start)
        .unwrap_or(start);

    if !source_path.exists() {
        let name = source_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let compressed = source_path.with_file_name(format!("{name}.zst"));
        let replacement = if compressed.exists() {
            Some(compressed)
        } else {
            registered_copies(&source_path)
                .into_iter()
                .find(|copy| copy_holds_evidence(copy, ev, readers))
        };
        match replacement {
            Some(rep) => source_path = rep,
            None => {
                return format!("[source unavailable: {}]", path_to_posix(&source_path));
            }
        }
    }

    let tool = ev.get("tool").and_then(Value::as_str).unwrap_or("");
    let is_zst = source_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".zst") || n.ends_with(".zstd"));
    let preview = if LOCATOR_PREVIEW_TOOLS.contains(&tool) || is_zst {
        reader_preview(ev, &source_path, start, end, readers)
    } else if tool == "opencode" {
        opencode_preview(&source_path, ev, start, end)
    } else if tool == "cursor" {
        cursor_sqlite_preview(&source_path, start, end)
    } else {
        jsonl_preview(&source_path, tool, start, end)
    };
    truncate_dots(&preview, limit)
}

fn registered_copies(source_path: &Path) -> Vec<PathBuf> {
    let store_raw = env::var("SESSION2MEMORY_AUTO_STORE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "~/.local/share/session2memory/store".to_string());
    let database = expand_user(Path::new(&store_raw)).join("session2memory.db");
    if !database.is_file() {
        return Vec::new();
    }
    let Ok(conn) = open_sqlite_readonly(&database) else {
        return Vec::new();
    };
    let original = path_to_posix(source_path);
    let mut found = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT target FROM auto_files WHERE path=? AND action='archive'",
    ) {
        if let Ok(rows) = stmt.query_map(params![original], |row| row.get::<_, String>(0)) {
            for candidate in rows.flatten() {
                let p = PathBuf::from(&candidate);
                if p.exists() {
                    found.push(p);
                }
            }
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT other.path FROM source_locations here
         JOIN source_locations other ON other.source_key = here.source_key
         WHERE here.path=? AND other.path!=?
         AND other.content_digest = here.content_digest",
    ) {
        if let Ok(rows) = stmt.query_map(params![original, original], |row| row.get::<_, String>(0))
        {
            for candidate in rows.flatten() {
                let p = PathBuf::from(&candidate);
                if p.exists() {
                    found.push(p);
                }
            }
        }
    }
    found
}

fn copy_holds_evidence(
    path: &Path,
    evidence: &Map<String, Value>,
    readers: Option<&HashMap<String, SessionReader>>,
) -> bool {
    let Some(digest) = evidence.get("digest").and_then(Value::as_str) else {
        return false;
    };
    if digest.is_empty() {
        return false;
    }
    let tool = evidence.get("tool").and_then(Value::as_str).unwrap_or("");
    let session_id = evidence
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(reader) = readers.and_then(|r| r.get(tool)) else {
        return false;
    };
    let Ok(Some(record)) = reader(path, session_id) else {
        return false;
    };
    record.messages.iter().any(|m| m.raw_pointer.digest == digest)
}

fn reader_preview(
    evidence: &Map<String, Value>,
    source_path: &Path,
    start: i64,
    end: i64,
    readers: Option<&HashMap<String, SessionReader>>,
) -> String {
    let tool = evidence.get("tool").and_then(Value::as_str).unwrap_or("");
    let session_id = evidence
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(reader) = readers.and_then(|r| r.get(tool)) else {
        return "[source unreadable: no reader]".to_string();
    };
    let record = match reader(source_path, session_id) {
        Ok(Some(rec)) => rec,
        Ok(None) => return "[source range unavailable]".to_string(),
        Err(exc) => return format!("[source unreadable: {exc}]"),
    };
    if let Some(digest) = evidence.get("digest").and_then(Value::as_str) {
        if !digest.is_empty() {
            return record
                .messages
                .iter()
                .find(|m| m.raw_pointer.digest == digest)
                .map(|m| m.text.clone())
                .unwrap_or_else(|| "[source unavailable: evidence no longer in source]".to_string());
        }
    }
    let texts: Vec<&str> = record
        .messages
        .iter()
        .filter(|m| m.index >= start && m.index <= end)
        .map(|m| m.text.as_str())
        .collect();
    if texts.is_empty() {
        "[source range unavailable]".to_string()
    } else {
        texts.join("\n")
    }
}

fn open_sqlite_readonly(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let _ = conn.execute_batch("PRAGMA query_only=1;");
    Ok(conn)
}

fn jsonl_preview(source_path: &Path, tool: &str, start: i64, end: i64) -> String {
    let file = match File::open(source_path) {
        Ok(f) => f,
        Err(exc) => return format!("[source unreadable: {exc}]"),
    };
    let reader = BufReader::new(file);
    let mut seen_start = false;
    let mut preview_lines = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = (idx + 1) as i64;
        if line_no < start {
            continue;
        }
        if line_no > end {
            break;
        }
        seen_start = true;
        let raw = match line_res {
            Ok(line) => line,
            Err(exc) => return format!("[source unreadable: {exc}]"),
        };
        let text = event_preview_text(&raw, tool);
        if !text.is_empty() {
            preview_lines.push(text);
        }
    }
    if !seen_start {
        return "[source range unavailable]".to_string();
    }
    let joined = preview_lines.join("\n").trim().to_string();
    if joined.is_empty() {
        "[empty evidence preview]".to_string()
    } else {
        joined
    }
}

fn event_preview_text(raw: &str, tool: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return raw.trim().to_string();
    };
    let Some(event) = val.as_object() else {
        return raw.trim().to_string();
    };
    let text = match tool {
        "codex" => event
            .get("payload")
            .and_then(Value::as_object)
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("message"))
            .and_then(|p| p.get("content"))
            .map(join_text_blocks)
            .unwrap_or_default(),
        "claude" | "claude-desktop" | "cursor-cli" => event
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"))
            .map(join_text_blocks)
            .unwrap_or_default(),
        "qwen" => event
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("parts"))
            .map(join_text_blocks)
            .unwrap_or_default(),
        _ => String::new(),
    };
    if text.is_empty() {
        raw.trim().to_string()
    } else {
        text
    }
}

fn join_text_blocks(val: &Value) -> String {
    match val {
        Value::String(s) => s.trim().to_string(),
        Value::Array(items) => {
            let mut texts = Vec::new();
            for item in items {
                if let Some(t) = item
                    .as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(Value::as_str)
                {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        texts.push(trimmed.to_string());
                    }
                }
            }
            texts.join("\n")
        }
        _ => String::new(),
    }
}

fn opencode_preview(
    source_path: &Path,
    evidence: &Map<String, Value>,
    start: i64,
    end: i64,
) -> String {
    let session_id = evidence
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if session_id.is_empty() {
        return "[source range unavailable]".to_string();
    }
    let conn = match open_sqlite_readonly(source_path) {
        Ok(c) => c,
        Err(exc) => return format!("[source unreadable: {exc}]"),
    };
    let mut stmt = match conn.prepare(
        "SELECT p.data
         FROM message m
         JOIN part p ON p.message_id = m.id AND p.session_id = m.session_id
         WHERE m.session_id = ?
         ORDER BY m.time_created, m.id, p.id",
    ) {
        Ok(s) => s,
        Err(exc) => return format!("[source unreadable: {exc}]"),
    };
    let rows = match stmt.query_map(params![session_id], |row| row.get::<_, String>(0)) {
        Ok(r) => r,
        Err(exc) => return format!("[source unreadable: {exc}]"),
    };
    let mut preview_lines = Vec::new();
    for (idx, part_res) in rows.enumerate() {
        let row_index = (idx + 1) as i64;
        if row_index < start || row_index > end {
            continue;
        }
        let Ok(part_data) = part_res else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&part_data) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        if let Some(t) = obj.get("text").and_then(Value::as_str) {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                preview_lines.push(trimmed.to_string());
            }
        }
    }
    let joined = preview_lines.join("\n").trim().to_string();
    if joined.is_empty() {
        "[empty evidence preview]".to_string()
    } else {
        joined
    }
}

fn cursor_sqlite_preview(source_path: &Path, start: i64, end: i64) -> String {
    let conn = match open_sqlite_readonly(source_path) {
        Ok(c) => c,
        Err(exc) => return format!("[source unreadable: {exc}]"),
    };
    let mut stmt = match conn.prepare("SELECT rowid, data FROM blobs ORDER BY rowid") {
        Ok(s) => s,
        Err(exc) => return format!("[source unreadable: {exc}]"),
    };
    let rows = match stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
    }) {
        Ok(r) => r,
        Err(exc) => return format!("[source unreadable: {exc}]"),
    };
    let mut preview_lines = Vec::new();
    for pair in rows.flatten() {
        let (rowid, data) = pair;
        if rowid < start || rowid > end {
            continue;
        }
        if !data.starts_with(b"{") {
            continue;
        }
        let Ok(text_json) = std::str::from_utf8(&data) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(text_json) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) == Some("system") {
            continue;
        }
        if let Some(content) = obj.get("content") {
            let text = join_text_blocks(content);
            if !text.is_empty() {
                preview_lines.push(text);
            }
        }
    }
    let joined = preview_lines.join("\n").trim().to_string();
    if joined.is_empty() {
        "[empty evidence preview]".to_string()
    } else {
        joined
    }
}

fn positive_int(val: Option<&Value>) -> Option<i64> {
    let parsed = match val {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }?;
    (parsed > 0).then_some(parsed)
}

fn read_jsonl(path: &Path) -> anyhow::Result<Vec<Map<String, Value>>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)?;
    let mut rows = Vec::new();
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let loaded: Value = serde_json::from_str(line)?;
        if let Some(obj) = loaded.as_object() {
            rows.push(obj.clone());
        }
    }
    Ok(rows)
}

fn read_manifest(path: &Path) -> Map<String, Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Map::new();
    };
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn existing_memory_corpus(output_dir: &Path) -> String {
    let memories_dir = output_dir.join("memories");
    if !memories_dir.is_dir() {
        return String::new();
    }
    let mut paths: Vec<PathBuf> = fs::read_dir(&memories_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|p| fs::read_to_string(p).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

fn plan_workspace_memory(
    output_dir: &Path,
    date: &str,
    row: &Map<String, Value>,
    existing_memory: &str,
) -> (String, bool, Option<&'static str>) {
    let workspace_id = val_str(row.get("workspace_id"));
    let memory_relpath = format!("memories/{workspace_id}.md");
    let memory_path = output_dir.join(&memory_relpath);
    let existing = if memory_path.exists() {
        fs::read_to_string(&memory_path).unwrap_or_default()
    } else {
        String::new()
    };
    let review_ref = format!("{date}/{}", promotion_key(row));
    if existing.contains(&format!("review={review_ref}"))
        || existing.contains(&format!("review: {review_ref}"))
    {
        return (memory_relpath, false, Some("exact"));
    }
    let normalized = normalize_review_text(&val_str(row.get("text")));
    if !normalized.is_empty() && existing_memory.contains(&normalized) {
        return (memory_relpath, false, Some("semantic"));
    }
    (memory_relpath, true, None)
}

fn render_workspace_memory_append(
    existing: &str,
    workspace_id: &str,
    row: &Map<String, Value>,
    date: &str,
) -> String {
    let mut content = existing.to_string();
    if !content.is_empty() && !content.starts_with("---\n") {
        content = add_workspace_frontmatter(&content, workspace_id);
    }
    let evidence_id = val_str(row.get("evidence_id"));
    let review_ref = format!("{date}/{}", promotion_key(row));
    let mut lines = Vec::new();
    if content.is_empty() {
        lines.extend(memory_header(workspace_id));
    } else if !content.ends_with('\n') {
        lines.push(String::new());
    }
    lines.push(memory_entry_line(row, &evidence_id, &review_ref));
    let append_block = format!("{}\n", lines.join("\n").trim_end());
    format!("{content}{append_block}")
}

fn memory_header(workspace_id: &str) -> Vec<String> {
    vec![
        "---".to_string(),
        "hks_type: workspace_memory".to_string(),
        "source_domain: coding_session".to_string(),
        format!("workspace_id: {workspace_id}"),
        "generator: session2memory".to_string(),
        "schema_version: 1".to_string(),
        "---".to_string(),
        format!("# {workspace_id}"),
        String::new(),
    ]
}

fn add_workspace_frontmatter(existing: &str, workspace_id: &str) -> String {
    let header = format!("{}\n", memory_header(workspace_id).join("\n").trim_end());
    let title = format!("# {workspace_id}\n");
    if let Some(rest) = existing.strip_prefix(&title) {
        format!("{header}{}", rest.trim_start_matches('\n'))
    } else {
        format!("{header}{}", existing.trim_start_matches('\n'))
    }
}

fn memory_entry_line(row: &Map<String, Value>, evidence_id: &str, review_ref: &str) -> String {
    format!(
        "- [{}] {} {}",
        val_str(row.get("kind")),
        val_str(row.get("text")),
        memory_metadata(row, evidence_id, review_ref)
    )
}

fn memory_metadata(row: &Map<String, Value>, evidence_id: &str, review_ref: &str) -> String {
    let empty = Map::new();
    let source = row.get("source").and_then(Value::as_object).unwrap_or(&empty);
    let tool = source
        .get("tool")
        .map(val_to_str_plain)
        .unwrap_or_else(|| "unknown".to_string());
    let session_id = source
        .get("session_id")
        .map(val_to_str_plain)
        .unwrap_or_else(|| "unknown".to_string());
    let message_start = source
        .get("message_start")
        .map(val_to_str_plain)
        .unwrap_or_else(|| "unknown".to_string());
    let message_end = source
        .get("message_end")
        .map(val_to_str_plain)
        .unwrap_or_else(|| "unknown".to_string());
    let mut metadata = vec![
        format!("workspace_id={}", val_str(row.get("workspace_id"))),
        format!("memory_kind={}", val_str(row.get("kind"))),
        format!("tool={tool}"),
        format!("session_id={session_id}"),
        format!("evidence_id={evidence_id}"),
        format!("lines={message_start}-{message_end}"),
        format!("review={review_ref}"),
    ];
    if let Some(agent_meta) = row_agent_metadata(row) {
        for &key in AGENT_METADATA_KEYS {
            if let Some(val) = agent_meta.get(key) {
                metadata.push(format!("{key}={val}"));
            }
        }
    }
    if let Some(mid) = row.get("memory_entry_id").and_then(Value::as_str) {
        if !mid.is_empty() {
            metadata.push(format!("memory_id={mid}"));
        }
    }
    if let Some(sup) = row.get("supersedes").and_then(Value::as_str) {
        if !sup.is_empty() {
            metadata.push(format!("supersedes={sup}"));
        }
    }
    format!("{{{}}}", metadata.join(" "))
}

fn insert_memory_entry_from_review(
    store: &StateStore,
    row: &Map<String, Value>,
    date: &str,
) -> anyhow::Result<Option<String>> {
    let review_id = val_str(row.get("id"));
    let Some(stored) = store.get_candidate_by_review_id(&review_id)? else {
        return Ok(None);
    };
    let empty = Map::new();
    let source = row.get("source").and_then(Value::as_object).unwrap_or(&empty);
    let workspace_id = val_str(row.get("workspace_id"));
    let kind = val_str(row.get("kind"));
    let text = val_str(row.get("text"));
    let evidence_id = row
        .get("evidence_id")
        .and_then(Value::as_str)
        .unwrap_or(&stored.evidence_id);
    let review_ref = format!("{date}/{}", promotion_key(row));
    let tool = source
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let session_id = source
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let message_start = positive_int(source.get("message_start"));
    let message_end = positive_int(source.get("message_end"));
    let agent_meta = row_agent_metadata(row);

    let mid = store.insert_memory_entry(
        &workspace_id,
        Some(&stored.candidate_id),
        &kind,
        &text,
        evidence_id,
        &review_ref,
        tool,
        session_id,
        message_start,
        message_end,
        agent_meta.as_ref(),
        None,
    )?;
    Ok(Some(mid))
}

fn row_agent_metadata(row: &Map<String, Value>) -> Option<AgentMetadata> {
    let obj = row.get("agent_metadata")?.as_object()?;
    sanitize_agent_metadata(obj)
}

fn promotion_key(row: &Map<String, Value>) -> String {
    let raw = [
        val_str(row.get("workspace_id")),
        val_str(row.get("kind")),
        val_str(row.get("text")),
        val_str(row.get("evidence_id")),
    ]
    .join("\0");
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("p{}", &digest[..16])
}

fn render_manifest(
    manifest: &mut Map<String, Value>,
    date: &str,
    memory_files: &BTreeSet<String>,
    promoted_count: usize,
    skipped_duplicate: usize,
    skipped_conflict: usize,
) -> String {
    let mut output_file_set: BTreeSet<String> = BTreeSet::new();
    if let Some(arr) = manifest.get("output_files").and_then(Value::as_array) {
        for item in arr {
            output_file_set.insert(val_to_str_plain(item));
        }
    }
    output_file_set.extend(memory_files.iter().cloned());
    manifest.insert(
        "output_files".to_string(),
        Value::Array(output_file_set.into_iter().map(Value::String).collect()),
    );

    let counts = manifest
        .entry("counts".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(c) = counts.as_object_mut() {
        let cur_dur = c
            .get("durable_memories")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        c.insert(
            "durable_memories".to_string(),
            json!(cur_dur + promoted_count as i64),
        );
        if skipped_duplicate > 0 {
            let cur_dup = c
                .get("promote_skipped_duplicate")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            c.insert(
                "promote_skipped_duplicate".to_string(),
                json!(cur_dup + skipped_duplicate as i64),
            );
        }
        if skipped_conflict > 0 {
            let cur_conf = c
                .get("promote_conflicts_skipped")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            c.insert(
                "promote_conflicts_skipped".to_string(),
                json!(cur_conf + skipped_conflict as i64),
            );
        }
    }
    manifest.insert(
        "hks".to_string(),
        json!({
            "source_type": "session_memory",
            "primary_documents": [format!("daily/{date}.md")],
            "metadata_fields": ["date", "workspace_id", "tool", "memory_kind"],
        }),
    );

    json_dumps_pretty_sorted(&Value::Object(manifest.clone()))
}

fn val_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn val_to_str_plain(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}
