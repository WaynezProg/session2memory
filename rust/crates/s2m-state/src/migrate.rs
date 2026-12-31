//! Legacy output directory migration into SQLite `StateStore`.
//!
//! Mirrors Python's `src/session2memory/state/migrate.py`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use s2m_core::agent_metadata::sanitize_agent_metadata;
use s2m_core::evidence_index::EVIDENCE_DATE_FIELD;
use s2m_core::models::{EvidencePointer, ExtractionSource, MemoryCandidate, MemoryKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::memory_entries::parse_memory_markdown;
use crate::store::{StateStore, StateStoreError};
use crate::timestamps::json_dumps_pretty_sorted;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    pub migrated_candidates: usize,
    pub migrated_memory_entries: usize,
    pub unmapped_legacy_evidence_ids: Vec<String>,
}

pub fn migrate_legacy_output(
    store: &StateStore,
    output_dir: &Path,
) -> Result<MigrationReport, StateStoreError> {
    if !store.is_empty()? {
        return Ok(MigrationReport::default());
    }
    let evidence_path = output_dir.join("evidence").join("index.jsonl");
    if !evidence_path.is_file() {
        return Ok(MigrationReport::default());
    }
    let mut report = MigrationReport::default();
    let mut legacy_evidence: HashMap<(String, String), Map<String, Value>> = HashMap::new();
    let evidence_text = fs::read_to_string(&evidence_path)?;
    for line in evidence_text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let val: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(row) = val.as_object() else {
            continue;
        };
        let legacy_id = row
            .get("evidence_id")
            .or_else(|| row.get("id"))
            .and_then(val_to_string)
            .unwrap_or_default();
        let date_key = row
            .get(EVIDENCE_DATE_FIELD)
            .and_then(val_to_string)
            .unwrap_or_default();
        legacy_evidence.insert((date_key, legacy_id), row.clone());
    }

    let review_dir = output_dir.join("review");
    if !review_dir.is_dir() {
        return Ok(report);
    }

    let mut review_paths: Vec<PathBuf> = fs::read_dir(&review_dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    review_paths.sort();

    for review_path in review_paths {
        let import_date = review_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let text = fs::read_to_string(&review_path)?;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let val: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(review_row) = val.as_object() else {
                continue;
            };
            let legacy_evidence_id = review_row
                .get("evidence_id")
                .and_then(val_to_string)
                .unwrap_or_default();
            let evidence_row = legacy_evidence
                .get(&(import_date.clone(), legacy_evidence_id.clone()))
                .or_else(|| legacy_evidence.get(&(String::new(), legacy_evidence_id.clone())));
            let Some(evidence_row) = evidence_row else {
                report.unmapped_legacy_evidence_ids.push(legacy_evidence_id);
                continue;
            };
            let candidate = candidate_from_legacy(evidence_row, review_row);
            let stored = store.upsert_candidate(&import_date, &candidate)?;
            let status = review_row
                .get("status")
                .and_then(val_to_string)
                .unwrap_or_else(|| "pending".to_string());
            let note = review_row
                .get("review_note")
                .and_then(val_to_string)
                .unwrap_or_default();
            store.update_review_status(&stored.review_id, &status, Some(&note))?;
            report.migrated_candidates += 1;
        }
    }

    let memories_dir = output_dir.join("memories");
    if memories_dir.is_dir() {
        let mut memory_paths: Vec<PathBuf> = fs::read_dir(&memories_dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        memory_paths.sort();
        for memory_path in memory_paths {
            let workspace_id = memory_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let content = fs::read_to_string(&memory_path)?;
            for entry in parse_memory_markdown(&content) {
                store.insert_memory_entry(
                    &workspace_id,
                    None,
                    &entry.kind,
                    &entry.text,
                    &entry.evidence_id,
                    &entry.review_ref,
                    &entry.tool,
                    &entry.session_id,
                    None,
                    None,
                    None,
                    None,
                )?;
                report.migrated_memory_entries += 1;
            }
        }
    }

    let report_path = output_dir.join("migration_report.json");
    let report_json = json!({
        "migrated_candidates": report.migrated_candidates,
        "migrated_memory_entries": report.migrated_memory_entries,
        "unmapped_legacy_evidence_ids": report.unmapped_legacy_evidence_ids,
    });
    fs::write(report_path, json_dumps_pretty_sorted(&report_json))?;
    Ok(report)
}

fn val_to_string(val: &Value) -> Option<String> {
    match val {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b { "True" } else { "False" }.to_string()),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

fn as_i64(val: Option<&Value>, default: i64) -> i64 {
    match val {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => {
            if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
                s.parse().unwrap_or(default)
            } else {
                default
            }
        }
        _ => default,
    }
}

fn candidate_from_legacy(
    evidence_row: &Map<String, Value>,
    review_row: &Map<String, Value>,
) -> MemoryCandidate {
    let source_path = PathBuf::from(
        evidence_row
            .get("source_path")
            .and_then(val_to_string)
            .unwrap_or_default(),
    );
    let tool = evidence_row
        .get("tool")
        .and_then(val_to_string)
        .unwrap_or_else(|| "unknown".to_string());
    let session_id = evidence_row
        .get("session_id")
        .and_then(val_to_string)
        .unwrap_or_else(|| "unknown".to_string());
    let message_start = as_i64(evidence_row.get("message_start"), 0);
    let message_end = as_i64(evidence_row.get("message_end"), message_start);
    let digest = evidence_row
        .get("digest")
        .and_then(val_to_string)
        .unwrap_or_default();
    let workspace_path = evidence_row
        .get("workspace_path")
        .and_then(val_to_string)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let evidence = EvidencePointer {
        tool,
        session_id,
        source_path,
        message_start,
        message_end,
        workspace_path,
        digest,
    };

    let kind = review_row
        .get("kind")
        .and_then(Value::as_str)
        .and_then(|s| MemoryKind::from_str(s).ok())
        .unwrap_or(MemoryKind::Daily);
    let extraction = review_row
        .get("extraction")
        .and_then(Value::as_str)
        .and_then(|s| ExtractionSource::from_str(s).ok())
        .unwrap_or(ExtractionSource::Marker);
    let raw_agent_metadata = review_row
        .get("agent_metadata")
        .filter(|v| !v.is_null() && v.as_object().is_some_and(|o| !o.is_empty()))
        .or_else(|| evidence_row.get("agent_metadata"));
    let agent_metadata = raw_agent_metadata
        .and_then(Value::as_object)
        .and_then(sanitize_agent_metadata);
    let durable = review_row
        .get("durable_suggestion")
        .is_some_and(crate::timestamps::json_is_truthy);
    let confidence = review_row.get("confidence").and_then(Value::as_f64);
    let evidence_quote = review_row
        .get("evidence_quote")
        .and_then(val_to_string)
        .filter(|s| !s.is_empty());

    let mut candidate = MemoryCandidate::new(
        kind,
        review_row
            .get("text")
            .and_then(val_to_string)
            .unwrap_or_default(),
        review_row
            .get("workspace_id")
            .and_then(val_to_string)
            .unwrap_or_default(),
        evidence,
        durable,
    );
    candidate.extraction = extraction;
    candidate.confidence = confidence;
    candidate.evidence_quote = evidence_quote;
    candidate.agent_metadata = agent_metadata;
    candidate
}
