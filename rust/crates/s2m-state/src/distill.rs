//! Distill approved review rows into `distill/<date>/` artifacts.
//!
//! Mirrors Python's `src/session2memory/distill.py`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use s2m_core::evidence_index::evidence_rows_for_date;
use s2m_core::models::{expand_user, path_to_posix};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::timestamps::{
    atomic_write_files, format_jsonl_rows, json_dumps_pretty_sorted, json_is_truthy,
};

pub const SCHEMA_VERSION: i64 = 1;
pub const TIMESTAMP_UNAVAILABLE: &str = "1970-01-01T00:00:00+00:00";

#[derive(Debug, Error)]
#[error("{0}")]
pub struct DistillError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistillResult {
    pub date: String,
    pub distill_dir: PathBuf,
    pub review_rows: usize,
    pub approved_reviews: usize,
    pub evidence_records: usize,
    pub candidates: usize,
}

pub fn distill_reviews(output_dir: &Path, date: &str) -> Result<DistillResult, DistillError> {
    let review_path = output_dir.join("review").join(format!("{date}.jsonl"));
    let evidence_path = output_dir.join("evidence").join("index.jsonl");
    let manifest_path = output_dir.join("manifest.json");
    let distill_dir = output_dir.join("distill").join(date);

    let rows = if review_path.exists() {
        read_jsonl_strict(&review_path)?
    } else {
        Vec::new()
    };
    let evidence_rows = if evidence_path.exists() {
        read_jsonl_strict(&evidence_path)?
    } else {
        Vec::new()
    };
    let evidence_for_date = evidence_rows_for_date(&evidence_rows, date);
    let evidence_by_id = index_evidence_by_id(&evidence_for_date);

    let mut approved: Vec<Map<String, Value>> = Vec::new();
    for row in &rows {
        if row.get("status").and_then(Value::as_str) != Some("approved") {
            continue;
        }
        if let Some(normalized) = normalize_review_row(row) {
            approved.push(normalized);
        }
    }

    let mut distilled_evidence: Vec<Value> = Vec::new();
    let mut candidates: Vec<Value> = Vec::new();
    let mut seen_evidence_ids: HashSet<String> = HashSet::new();

    for row in &approved {
        let review_id = get_str(row, "id");
        let evidence_id = match row.get("evidence_id").filter(|v| json_is_truthy(v)) {
            Some(v) => val_to_str(v),
            None => format!("missing:{review_id}"),
        };
        let source_evidence = evidence_by_id.get(&evidence_id);
        let evidence_record = distill_evidence(row, &evidence_id, source_evidence);
        if seen_evidence_ids.insert(evidence_id.clone()) {
            distilled_evidence.push(evidence_record);
        }
        candidates.push(candidate_from_review(row, &evidence_id));
    }

    let manifest = build_manifest(
        date,
        output_dir,
        &review_path,
        &evidence_path,
        &manifest_path,
        rows.len(),
        approved.len(),
        distilled_evidence.len(),
        candidates.len(),
    );

    let owned_files = vec![
        (
            distill_dir.join("evidence_index.jsonl"),
            format_jsonl_rows(&distilled_evidence),
        ),
        (
            distill_dir.join("candidates.jsonl"),
            format_jsonl_rows(&candidates),
        ),
        (
            distill_dir.join("manifest.json"),
            json_dumps_pretty_sorted(&manifest),
        ),
    ];
    atomic_write_files(&owned_files).map_err(|e| DistillError(e.to_string()))?;

    Ok(DistillResult {
        date: date.to_string(),
        distill_dir,
        review_rows: rows.len(),
        approved_reviews: approved.len(),
        evidence_records: distilled_evidence.len(),
        candidates: candidates.len(),
    })
}

fn normalize_review_row(row: &Map<String, Value>) -> Option<Map<String, Value>> {
    let review_id = row.get("id")?.as_str()?;
    if review_id.is_empty() {
        return None;
    }
    let text = row.get("text")?.as_str()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(row.clone())
}

fn index_evidence_by_id(rows: &[Map<String, Value>]) -> BTreeMap<String, Map<String, Value>> {
    let mut indexed = BTreeMap::new();
    for row in rows {
        let eid = row
            .get("evidence_id")
            .or_else(|| row.get("id"))
            .and_then(Value::as_str);
        if let Some(id) = eid {
            if !id.is_empty() {
                indexed.insert(id.to_string(), row.clone());
            }
        }
    }
    indexed
}

fn distill_evidence(
    row: &Map<String, Value>,
    evidence_id: &str,
    evidence: Option<&Map<String, Value>>,
) -> Value {
    let empty = Map::new();
    let source = evidence.unwrap_or(&empty);
    let source_path = get_str(source, "source_path");
    let (mut source_available, mut unavailable_reason) = source_availability(&source_path, source);

    let row_source = row
        .get("source")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let linked_session_id = first_truthy_str(&[
        source.get("linked_session_id"),
        source.get("session_id"),
        row_source.get("session_id"),
    ]);
    let timestamp = {
        let t = first_truthy_str(&[source.get("timestamp"), row.get("timestamp")]);
        if t.is_empty() {
            TIMESTAMP_UNAVAILABLE.to_string()
        } else {
            t
        }
    };
    let summary = if evidence.is_none() {
        "Review row referenced evidence that was not present in evidence/index.jsonl."
    } else if timestamp == TIMESTAMP_UNAVAILABLE {
        "Source timestamp unavailable; using deterministic sentinel timestamp."
    } else {
        "Reviewer-approved evidence span for a distill candidate."
    };
    let mut source_type = {
        let st = get_str(source, "source_type");
        if st.is_empty() {
            "session_message".to_string()
        } else {
            st
        }
    };
    let mut evidence_mode = {
        let em = get_str(source, "evidence_mode");
        if em.is_empty() {
            "real".to_string()
        } else {
            em
        }
    };
    if evidence.is_none() {
        source_type = "review_row".to_string();
        source_available = false;
        unavailable_reason = Some("missing_evidence_record".to_string());
        evidence_mode = "unknown".to_string();
    }

    let actor_roles = {
        let roles = string_list(source.get("actor_roles"));
        if roles.is_empty() {
            vec!["unknown".to_string()]
        } else {
            roles
        }
    };
    let confidence = row
        .get("confidence")
        .or_else(|| source.get("confidence"))
        .map(clamp_confidence)
        .unwrap_or(1.0);
    let tool = first_truthy_str(&[source.get("tool"), row_source.get("tool")]);
    let workspace_id = first_truthy_str(&[row.get("workspace_id"), source.get("workspace_id")]);
    let message_start = optional_int(source.get("message_start").filter(|v| json_is_truthy(v)).or_else(|| row_source.get("message_start")));
    let message_end = optional_int(source.get("message_end").filter(|v| json_is_truthy(v)).or_else(|| row_source.get("message_end")));
    let digest = get_str(source, "digest");

    json!({
        "evidence_id": evidence_id,
        "source_path": source_path,
        "source_type": source_type,
        "timestamp": timestamp,
        "linked_session_id": linked_session_id,
        "confidence": confidence,
        "source_available": source_available,
        "source_unavailable_reason": unavailable_reason,
        "tool": tool,
        "workspace_id": workspace_id,
        "review_ids": [get_str(row, "id")],
        "message_start": message_start,
        "message_end": message_end,
        "actor_roles": actor_roles,
        "evidence_mode": evidence_mode,
        "summary": summary,
        "digest": digest,
    })
}

fn candidate_from_review(row: &Map<String, Value>, evidence_id: &str) -> Value {
    let ctype = candidate_type(row);
    let claim = row
        .get("text")
        .map(val_to_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let workspace_id = get_str(row, "workspace_id");
    let reuse_scope = if row.get("workspace_id").is_some_and(json_is_truthy) {
        "workspace"
    } else {
        "session"
    };
    let risk_level = match ctype {
        "validator_candidate" => "low",
        "rule_candidate" => "high",
        _ => "medium",
    };
    let claim_mode = if ctype == "validator_candidate" {
        "plan_or_validation"
    } else {
        "real_completion"
    };
    let review_notes: Vec<String> = if row.get("review_note").is_some_and(json_is_truthy) {
        vec![get_str(row, "review_note")]
    } else {
        Vec::new()
    };

    json!({
        "candidate_id": distill_candidate_id(ctype, &workspace_id, &claim, evidence_id),
        "candidate_type": ctype,
        "claim": claim,
        "evidence_ids": [evidence_id],
        "reuse_scope": reuse_scope,
        "risk_level": risk_level,
        "status": "proposed",
        "normalized_claim": normalize_claim(&claim),
        "source_review_ids": [get_str(row, "id")],
        "workspace_id": workspace_id,
        "created_at": TIMESTAMP_UNAVAILABLE,
        "distiller": "session2memory",
        "claim_mode": claim_mode,
        "merged_from": [],
        "blocked_by": [],
        "review_notes": review_notes,
    })
}

fn candidate_type(row: &Map<String, Value>) -> &'static str {
    match get_str(row, "kind").as_str() {
        "verification" => "validator_candidate",
        "constraint" | "pitfall" => "rule_candidate",
        _ => "memory_candidate",
    }
}

fn distill_candidate_id(
    candidate_type: &str,
    workspace_id: &str,
    claim: &str,
    evidence_id: &str,
) -> String {
    let norm = normalize_claim(claim);
    let raw = [candidate_type, workspace_id, &norm, evidence_id].join("\0");
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let hex = hex::encode(hasher.finalize());
    format!("dc_{}", &hex[..12])
}

fn source_availability(source_path: &str, evidence: &Map<String, Value>) -> (bool, Option<String>) {
    if evidence.get("source_available") == Some(&Value::Bool(false)) {
        let reason = first_truthy_str(&[evidence.get("source_unavailable_reason")]);
        return (
            false,
            Some(if reason.is_empty() {
                "source_unavailable".to_string()
            } else {
                reason
            }),
        );
    }
    if source_path.is_empty() {
        return (false, Some("source_path_unavailable".to_string()));
    }
    let exists = expand_user(Path::new(source_path)).exists();
    if exists {
        (true, None)
    } else {
        (false, Some("source_path_not_found".to_string()))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_manifest(
    date: &str,
    output_dir: &Path,
    review_path: &Path,
    evidence_path: &Path,
    manifest_path: &Path,
    review_rows: usize,
    approved_reviews: usize,
    evidence_records: usize,
    candidates: usize,
) -> Value {
    let distill_rel = format!("distill/{date}");
    json!({
        "generator": "session2memory",
        "command": "distill",
        "schema_version": SCHEMA_VERSION,
        "date": date,
        "input_files": [
            relative_or_absolute(review_path, output_dir),
            relative_or_absolute(evidence_path, output_dir),
            relative_or_absolute(manifest_path, output_dir),
        ],
        "output_files": [
            format!("{distill_rel}/evidence_index.jsonl"),
            format!("{distill_rel}/candidates.jsonl"),
            format!("{distill_rel}/manifest.json"),
        ],
        "counts": {
            "review_rows": review_rows,
            "approved_reviews": approved_reviews,
            "evidence_records": evidence_records,
            "candidates": candidates,
        },
    })
}

fn read_jsonl_strict(path: &Path) -> Result<Vec<Map<String, Value>>, DistillError> {
    let content = fs::read_to_string(path).map_err(|e| DistillError(e.to_string()))?;
    let mut rows = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            continue;
        }
        let loaded: Value = serde_json::from_str(line).map_err(|e| {
            DistillError(format!(
                "Invalid JSONL in {}:{line_no}: {e}",
                path_to_posix(path)
            ))
        })?;
        let Some(obj) = loaded.as_object() else {
            return Err(DistillError(format!(
                "Invalid JSONL in {}:{line_no}: expected object",
                path_to_posix(path)
            )));
        };
        rows.push(obj.clone());
    }
    Ok(rows)
}

fn get_str(row: &Map<String, Value>, key: &str) -> String {
    row.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn val_to_str(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        other => other.to_string(),
    }
}

fn first_truthy_str(vals: &[Option<&Value>]) -> String {
    for v in vals.iter().flatten() {
        if json_is_truthy(v) {
            return match v {
                Value::String(s) => s.clone(),
                _ => String::new(),
            };
        }
    }
    String::new()
}

fn optional_int(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

fn string_list(val: Option<&Value>) -> Vec<String> {
    match val.and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        None => Vec::new(),
    }
}

fn clamp_confidence(val: &Value) -> f64 {
    match val {
        Value::Number(n) => n.as_f64().unwrap_or(1.0).clamp(0.0, 1.0),
        Value::Bool(b) => if *b { 1.0 } else { 0.0 },
        _ => 1.0,
    }
}

fn normalize_claim(value: &str) -> String {
    value
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn relative_or_absolute(path: &Path, root: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) => path_to_posix(rel),
        Err(_) => path_to_posix(path),
    }
}
