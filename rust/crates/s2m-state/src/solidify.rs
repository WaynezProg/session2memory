//! Solidify validated distill candidates into reviewable markdown & JSONL artifacts.
//!
//! Mirrors Python's `src/session2memory/solidify.py`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use s2m_core::models::path_to_posix;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::timestamps::{
    atomic_write_files, format_jsonl_rows, json_dumps_pretty_sorted, json_is_truthy,
};

pub const SCHEMA_VERSION: i64 = 1;
pub const CANDIDATE_FILES: &[(&str, &str)] = &[
    ("memory_candidate", "memory_candidates.md"),
    ("rule_candidate", "rule_candidates.md"),
    ("validator_candidate", "validator_candidates.md"),
];

#[derive(Debug, Error)]
#[error("{0}")]
pub struct SolidifyError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolidifyResult {
    pub distill_dir: PathBuf,
    pub solidified_dir: PathBuf,
    pub solidified: usize,
    pub ready_for_review: usize,
    pub needs_human_review: usize,
    pub blocked: usize,
}

pub fn solidify_distill(distill_dir: &Path) -> Result<SolidifyResult, SolidifyError> {
    let merged_path = distill_dir.join("merged_candidates.jsonl");
    let candidates_path = if merged_path.exists() {
        merged_path
    } else {
        distill_dir.join("candidates.jsonl")
    };
    let candidates = read_jsonl_strict(&candidates_path)?;
    let validation_rows = read_jsonl_strict(&distill_dir.join("validation.jsonl"))?;
    let evidence_rows = read_jsonl_strict(&distill_dir.join("evidence_index.jsonl"))?;

    let mut validation_by_id: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for row in validation_rows {
        if let Some(cid) = row.get("candidate_id").and_then(Value::as_str) {
            if !cid.is_empty() {
                validation_by_id.insert(cid.to_string(), row);
            }
        }
    }
    let mut evidence_by_id: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for row in evidence_rows {
        if let Some(eid) = row.get("evidence_id").and_then(Value::as_str) {
            if !eid.is_empty() {
                evidence_by_id.insert(eid.to_string(), row);
            }
        }
    }

    let solidified_rows: Vec<Value> = candidates
        .iter()
        .map(|c| solidified_record(c, &validation_by_id, &evidence_by_id))
        .collect();

    let solidified_dir = distill_dir.join("solidified");
    let ready_for_review = solidified_rows
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("ready_for_review"))
        .count();
    let needs_human_review = solidified_rows
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("needs_human_review"))
        .count();
    let blocked = solidified_rows
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("blocked"))
        .count();

    let manifest = json!({
        "generator": "session2memory",
        "command": "solidify",
        "schema_version": SCHEMA_VERSION,
        "counts": {
            "solidified": solidified_rows.len(),
            "ready_for_review": ready_for_review,
            "needs_human_review": needs_human_review,
            "blocked": blocked,
        },
        "output_files": [
            "solidified/solidified.jsonl",
            "solidified/memory_candidates.md",
            "solidified/rule_candidates.md",
            "solidified/validator_candidates.md",
            "solidified/manifest.json",
        ],
    });

    let mut files = vec![
        (
            solidified_dir.join("solidified.jsonl"),
            format_jsonl_rows(&solidified_rows),
        ),
        (
            solidified_dir.join("manifest.json"),
            json_dumps_pretty_sorted(&manifest),
        ),
    ];
    for &(ctype, filename) in CANDIDATE_FILES {
        files.push((
            solidified_dir.join(filename),
            render_markdown(ctype, &solidified_rows, &evidence_by_id),
        ));
    }
    atomic_write_files(&files).map_err(|e| SolidifyError(e.to_string()))?;

    Ok(SolidifyResult {
        distill_dir: distill_dir.to_path_buf(),
        solidified_dir,
        solidified: solidified_rows.len(),
        ready_for_review,
        needs_human_review,
        blocked,
    })
}

fn solidified_record(
    candidate: &Map<String, Value>,
    validation_by_id: &BTreeMap<String, Map<String, Value>>,
    evidence_by_id: &BTreeMap<String, Map<String, Value>>,
) -> Value {
    let candidate_id = val_str(candidate.get("candidate_id"));
    let empty = Map::new();
    let validation = validation_by_id.get(&candidate_id).unwrap_or(&empty);
    let outcome = candidate
        .get("validation_outcome")
        .filter(|v| json_is_truthy(v))
        .or_else(|| validation.get("validation_outcome").filter(|v| json_is_truthy(v)))
        .and_then(Value::as_str)
        .unwrap_or("blocked")
        .to_string();
    let score = candidate
        .get("validation_score")
        .or_else(|| validation.get("validation_score"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let evidence_ids = unique_strings(candidate.get("evidence_ids"));
    let blocked_by = unique_strings(
        candidate
            .get("blocked_by")
            .or_else(|| validation.get("blocked_by")),
    );
    let hard_gate_failures = unique_strings(
        candidate
            .get("hard_gate_failures")
            .or_else(|| validation.get("hard_gate_failures")),
    );
    let merged_from = unique_strings(
        candidate
            .get("merged_from")
            .or_else(|| validation.get("merged_from")),
    );
    let ctype = val_str(candidate.get("candidate_type"));
    let claim = val_str(candidate.get("claim"));
    let status = match outcome.as_str() {
        "pass" => "ready_for_review",
        "needs_review" => "needs_human_review",
        _ => "blocked",
    };
    let suggested_action = suggested_action(&outcome, &ctype, &evidence_ids, evidence_by_id);

    json!({
        "solidified_id": solidified_id(&candidate_id, &claim, &outcome),
        "candidate_id": candidate_id,
        "candidate_type": ctype,
        "claim": claim,
        "reuse_scope": val_str(candidate.get("reuse_scope")),
        "risk_level": val_str(candidate.get("risk_level")),
        "status": status,
        "validation_outcome": outcome,
        "validation_score": score,
        "evidence_ids": evidence_ids,
        "merged_from": merged_from,
        "blocked_by": blocked_by,
        "hard_gate_failures": hard_gate_failures,
        "suggested_review_action": suggested_action,
    })
}

fn suggested_action(
    outcome: &str,
    candidate_type: &str,
    evidence_ids: &[String],
    evidence_by_id: &BTreeMap<String, Map<String, Value>>,
) -> &'static str {
    if outcome == "blocked" {
        return "none";
    }
    match candidate_type {
        "validator_candidate" => "create_validator_test",
        "rule_candidate" => "review_rule_candidate",
        "memory_candidate" => "create_pending_review_row",
        _ if evidence_ids
            .iter()
            .any(|eid| !evidence_by_id.contains_key(eid)) =>
        {
            "none"
        }
        _ => "needs_manual_triage",
    }
}

fn render_markdown(
    candidate_type: &str,
    rows: &[Value],
    evidence_by_id: &BTreeMap<String, Map<String, Value>>,
) -> String {
    let title = candidate_type
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let selected: Vec<&Value> = rows
        .iter()
        .filter(|r| r.get("candidate_type").and_then(Value::as_str) == Some(candidate_type))
        .collect();
    let mut lines = vec![format!("# {title}"), String::new()];
    if selected.is_empty() {
        lines.push("No candidates.".to_string());
        lines.push(String::new());
        return lines.join("\n");
    }
    for row in selected {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let evidence_ids = unique_strings(obj.get("evidence_ids"));
        lines.push(format!("## {}", val_str(obj.get("candidate_id"))));
        lines.push(String::new());
        lines.push(format!("- claim: {}", val_str(obj.get("claim"))));
        lines.push(format!(
            "- validation: {} ({})",
            val_str(obj.get("validation_outcome")),
            obj.get("validation_score").and_then(Value::as_i64).unwrap_or(0)
        ));
        lines.push(format!("- evidence_ids: {}", evidence_ids.join(", ")));
        lines.push(format!(
            "- source_availability: {}",
            source_availability(&evidence_ids, evidence_by_id)
        ));
        lines.push(format!("- risk_level: {}", val_str(obj.get("risk_level"))));
        lines.push(format!(
            "- suggested_action: {}",
            val_str(obj.get("suggested_review_action"))
        ));
        let failures = unique_strings(obj.get("hard_gate_failures"));
        if !failures.is_empty() {
            lines.push(format!("- block_reasons: {}", failures.join(", ")));
        }
        lines.push(String::new());
    }
    lines.join("\n")
}

fn source_availability(
    evidence_ids: &[String],
    evidence_by_id: &BTreeMap<String, Map<String, Value>>,
) -> String {
    let mut available = 0usize;
    let mut unavailable = 0usize;
    let mut missing = 0usize;
    for eid in evidence_ids {
        match evidence_by_id.get(eid) {
            None => missing += 1,
            Some(row) if row.get("source_available") == Some(&Value::Bool(false)) => {
                unavailable += 1
            }
            Some(_) => available += 1,
        }
    }
    format!("available={available} unavailable={unavailable} missing={missing}")
}

fn read_jsonl_strict(path: &Path) -> Result<Vec<Map<String, Value>>, SolidifyError> {
    if !path.exists() {
        return Err(SolidifyError(format!(
            "Missing required file: {}",
            path_to_posix(path)
        )));
    }
    let content = fs::read_to_string(path).map_err(|e| SolidifyError(e.to_string()))?;
    let mut rows = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            continue;
        }
        let loaded: Value = serde_json::from_str(line).map_err(|e| {
            SolidifyError(format!(
                "Invalid JSONL in {}:{line_no}: {e}",
                path_to_posix(path)
            ))
        })?;
        let Some(obj) = loaded.as_object() else {
            return Err(SolidifyError(format!(
                "Invalid JSONL in {}:{line_no}: expected object",
                path_to_posix(path)
            )));
        };
        rows.push(obj.clone());
    }
    Ok(rows)
}

fn solidified_id(candidate_id: &str, claim: &str, outcome: &str) -> String {
    let raw = [candidate_id, claim, outcome].join("\0");
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("so_{}", &digest[..12])
}

fn unique_strings(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            if !s.is_empty() && !out.iter().any(|x| x == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

fn val_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}
