//! Validation gate and duplicate merger for `distill/<date>/` artifacts.
//!
//! Mirrors Python's `src/session2memory/validate.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use s2m_core::models::{expand_user, path_to_posix};
use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::timestamps::{
    atomic_write_files, format_jsonl_rows, json_dumps_pretty_sorted, json_is_truthy,
    parse_timestamp_utc,
};

pub const VALID_CANDIDATE_TYPES: &[&str] = &[
    "memory_candidate",
    "rule_candidate",
    "validator_candidate",
];
pub const MOCK_MODES: &[&str] = &["mock", "dry_run"];
pub const SCHEMA_VERSION: i64 = 1;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct ValidateError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidateResult {
    pub distill_dir: PathBuf,
    pub validated: usize,
    pub passed: usize,
    pub needs_review: usize,
    pub blocked: usize,
    pub merged_candidates: usize,
}

pub fn validate_distill(distill_dir: &Path) -> Result<ValidateResult, ValidateError> {
    let evidence = read_jsonl_strict(&distill_dir.join("evidence_index.jsonl"))?;
    let candidates = read_jsonl_strict(&distill_dir.join("candidates.jsonl"))?;

    let mut evidence_by_id: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for row in &evidence {
        if let Some(eid) = row.get("evidence_id").and_then(Value::as_str) {
            if !eid.is_empty() {
                evidence_by_id.insert(eid.to_string(), row.clone());
            }
        }
    }

    let merged_candidates = merge_duplicates(&candidates);
    let mut validation_rows: Vec<Value> = Vec::new();
    let mut enriched_candidates: Vec<Value> = Vec::new();
    let mut pass_count = 0usize;
    let mut needs_review_count = 0usize;
    let mut blocked_count = 0usize;

    for candidate in &merged_candidates {
        let validation = validate_candidate(candidate, &evidence_by_id, &evidence);
        let outcome = validation
            .get("validation_outcome")
            .and_then(Value::as_str)
            .unwrap_or("blocked");
        match outcome {
            "pass" => pass_count += 1,
            "needs_review" => needs_review_count += 1,
            "blocked" => blocked_count += 1,
            _ => {}
        }

        let mut enriched = candidate.clone();
        for key in [
            "validation_outcome",
            "validation_score",
            "hard_gate_failures",
            "blocked_by",
            "merged_from",
        ] {
            if let Some(val) = validation.get(key) {
                enriched.insert(key.to_string(), val.clone());
            }
        }
        let merged_non_empty = validation
            .get("merged_from")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if outcome == "blocked" {
            enriched.insert("status".to_string(), Value::String("blocked".to_string()));
        } else if merged_non_empty {
            enriched.insert("status".to_string(), Value::String("merged".to_string()));
        }
        validation_rows.push(Value::Object(validation));
        enriched_candidates.push(Value::Object(enriched));
    }

    let report = json!({
        "generator": "session2memory",
        "command": "validate",
        "schema_version": SCHEMA_VERSION,
        "counts": {
            "pass": pass_count,
            "needs_review": needs_review_count,
            "blocked": blocked_count,
            "merged": 0,
        },
    });

    let files = vec![
        (
            distill_dir.join("validation.jsonl"),
            format_jsonl_rows(&validation_rows),
        ),
        (
            distill_dir.join("validation_report.json"),
            json_dumps_pretty_sorted(&report),
        ),
        (
            distill_dir.join("merged_candidates.jsonl"),
            format_jsonl_rows(&enriched_candidates),
        ),
    ];
    atomic_write_files(&files).map_err(|e| ValidateError(e.to_string()))?;

    Ok(ValidateResult {
        distill_dir: distill_dir.to_path_buf(),
        validated: validation_rows.len(),
        passed: pass_count,
        needs_review: needs_review_count,
        blocked: blocked_count,
        merged_candidates: enriched_candidates.len(),
    })
}

fn merge_duplicates(candidates: &[Map<String, Value>]) -> Vec<Map<String, Value>> {
    let mut grouped: BTreeMap<(String, String, String, String), Map<String, Value>> =
        BTreeMap::new();
    let mut order: Vec<(String, String, String, String)> = Vec::new();
    for candidate in candidates {
        let claim_raw = candidate
            .get("normalized_claim")
            .filter(|v| json_is_truthy(v))
            .or_else(|| candidate.get("claim"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let key = (
            val_str(candidate.get("candidate_type")),
            val_str(candidate.get("reuse_scope")),
            val_str(candidate.get("workspace_id")),
            normalize_claim(claim_raw),
        );
        if let Some(existing) = grouped.get_mut(&key) {
            let mut eids = unique_strings(existing.get("evidence_ids"));
            eids.extend(unique_strings(candidate.get("evidence_ids")));
            existing.insert(
                "evidence_ids".to_string(),
                Value::Array(dedup_preserve_order(eids).into_iter().map(Value::String).collect()),
            );
            let mut merged_from = unique_strings(existing.get("merged_from"));
            if let Some(cid) = candidate.get("candidate_id").and_then(Value::as_str) {
                if !cid.is_empty() {
                    merged_from.push(cid.to_string());
                }
            }
            existing.insert(
                "merged_from".to_string(),
                Value::Array(
                    dedup_preserve_order(merged_from)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ),
            );
        } else {
            let mut clone = candidate.clone();
            clone.insert(
                "evidence_ids".to_string(),
                Value::Array(
                    unique_strings(candidate.get("evidence_ids"))
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ),
            );
            clone.insert(
                "merged_from".to_string(),
                Value::Array(
                    unique_strings(candidate.get("merged_from"))
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ),
            );
            grouped.insert(key.clone(), clone);
            order.push(key);
        }
    }
    order
        .into_iter()
        .filter_map(|k| grouped.remove(&k))
        .collect()
}

fn validate_candidate(
    candidate: &Map<String, Value>,
    evidence_by_id: &BTreeMap<String, Map<String, Value>>,
    all_evidence_rows: &[Map<String, Value>],
) -> Map<String, Value> {
    let candidate_id = val_str(candidate.get("candidate_id"));
    let evidence_ids = unique_strings(candidate.get("evidence_ids"));
    let evidence_rows: Vec<&Map<String, Value>> = evidence_ids
        .iter()
        .filter_map(|eid| evidence_by_id.get(eid))
        .collect();
    let mut failures: Vec<String> = Vec::new();
    let mut blocked_by: Vec<String> = Vec::new();

    if evidence_ids.is_empty() {
        failures.push("missing_evidence_ids".to_string());
    }
    let missing: Vec<String> = evidence_ids
        .iter()
        .filter(|eid| !evidence_by_id.contains_key(*eid))
        .cloned()
        .collect();
    if !missing.is_empty() {
        failures.push("missing_evidence_record".to_string());
        blocked_by.extend(missing);
    }
    let ctype = candidate.get("candidate_type").and_then(Value::as_str);
    if !ctype.is_some_and(|t| VALID_CANDIDATE_TYPES.contains(&t)) {
        failures.push("invalid_candidate_type".to_string());
    }
    if missing_source_path_without_marker(&evidence_rows) {
        failures.push("missing_source_path".to_string());
    }
    let missing_paths = missing_existing_source_paths(&evidence_rows);
    if !missing_paths.is_empty() {
        failures.push("missing_source_path".to_string());
        blocked_by.extend(missing_paths);
    }
    if source_unavailable_without_reason(&evidence_rows) {
        failures.push("source_unavailable_without_reason".to_string());
    }
    if evidence_rows
        .iter()
        .any(|r| r.get("source_unavailable_reason").and_then(Value::as_str) == Some("missing_evidence_record"))
    {
        failures.push("missing_evidence_record".to_string());
    }
    if !evidence_rows.is_empty() && assistant_only(&evidence_rows) {
        failures.push("assistant_only_claim".to_string());
    }
    if mock_or_dry_run_real_completion(candidate, &evidence_rows) {
        failures.push("mock_or_dry_run_real_completion".to_string());
    }
    let invalid_ts = invalid_timestamp_evidence_ids(&evidence_rows);
    if !invalid_ts.is_empty() {
        failures.push("invalid_timestamp".to_string());
        blocked_by.extend(invalid_ts);
    }
    let (contradicting_ids, contra_invalid_ts) =
        contradicting_evidence_ids(&candidate_id, &evidence_rows, all_evidence_rows);
    if !contra_invalid_ts.is_empty() {
        failures.push("invalid_timestamp".to_string());
        blocked_by.extend(contra_invalid_ts);
    }
    if !contradicting_ids.is_empty() {
        failures.push("newer_contradictory_evidence".to_string());
        blocked_by.extend(contradicting_ids);
    }

    let mut score = score_candidate(candidate, &evidence_ids, &evidence_rows);
    let outcome = if !failures.is_empty() {
        score = score.min(49);
        "blocked"
    } else if score >= 70 {
        "pass"
    } else if score >= 50 {
        "needs_review"
    } else {
        "blocked"
    };

    let mut out = Map::new();
    out.insert("candidate_id".to_string(), Value::String(candidate_id));
    out.insert(
        "validation_outcome".to_string(),
        Value::String(outcome.to_string()),
    );
    out.insert("validation_score".to_string(), json!(score));
    out.insert(
        "hard_gate_failures".to_string(),
        Value::Array(
            dedup_preserve_order(failures)
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    out.insert(
        "evidence_ids".to_string(),
        Value::Array(evidence_ids.into_iter().map(Value::String).collect()),
    );
    out.insert(
        "merged_from".to_string(),
        Value::Array(
            unique_strings(candidate.get("merged_from"))
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    out.insert(
        "blocked_by".to_string(),
        Value::Array(
            dedup_preserve_order(blocked_by)
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    out
}

fn score_candidate(
    candidate: &Map<String, Value>,
    evidence_ids: &[String],
    evidence_rows: &[&Map<String, Value>],
) -> i64 {
    let mut score: i64 = 50;
    if evidence_rows
        .iter()
        .any(|r| r.get("source_type").and_then(Value::as_str) == Some("user_correction"))
    {
        score += 30;
    }
    if evidence_rows
        .iter()
        .any(|r| unique_strings(r.get("actor_roles")).iter().any(|role| role == "user"))
    {
        score += 25;
    }
    if evidence_rows.iter().any(|r| {
        matches!(
            r.get("source_type").and_then(Value::as_str),
            Some("tool_output" | "test_result" | "file_snapshot")
        )
    }) {
        score += 20;
    }
    if !unique_strings(candidate.get("source_review_ids")).is_empty() {
        score += 15;
    }
    if evidence_ids.len() > 1 {
        score += 10;
    }
    if evidence_rows
        .iter()
        .any(|r| r.get("source_type").and_then(Value::as_str) == Some("assistant_summary"))
    {
        score += 5;
    }
    if evidence_rows
        .iter()
        .any(|r| r.get("source_available") == Some(&Value::Bool(false)))
    {
        score -= 15;
    }
    if evidence_rows
        .iter()
        .any(|r| r.get("evidence_mode").and_then(Value::as_str) == Some("unknown"))
    {
        score -= 10;
    }
    match candidate.get("risk_level").and_then(Value::as_str) {
        Some("high") => score -= 10,
        Some("critical") => score -= 25,
        _ => {}
    }
    score.clamp(0, 100)
}

fn missing_source_path_without_marker(evidence_rows: &[&Map<String, Value>]) -> bool {
    evidence_rows.iter().any(|r| {
        let no_path = r.get("source_path").is_none_or(|v| !json_is_truthy(v));
        let not_marked_unavailable = r.get("source_available") != Some(&Value::Bool(false));
        no_path && not_marked_unavailable
    })
}

fn missing_existing_source_paths(evidence_rows: &[&Map<String, Value>]) -> Vec<String> {
    let mut missing = Vec::new();
    for row in evidence_rows {
        if source_explicitly_unavailable(row) {
            continue;
        }
        let Some(source_path) = row.get("source_path").and_then(Value::as_str) else {
            continue;
        };
        if source_path.is_empty() {
            continue;
        }
        let exists = expand_user(Path::new(source_path)).exists();
        if !exists {
            if let Some(eid) = row.get("evidence_id").and_then(Value::as_str) {
                missing.push(eid.to_string());
            }
        }
    }
    missing
}

fn source_explicitly_unavailable(row: &Map<String, Value>) -> bool {
    let reason = row.get("source_unavailable_reason");
    let has_reason = reason.is_some_and(json_is_truthy);
    if row.get("source_available") == Some(&Value::Bool(false)) && has_reason {
        return true;
    }
    matches!(
        reason.and_then(Value::as_str),
        Some("unavailable" | "permission_denied")
    )
}

fn source_unavailable_without_reason(evidence_rows: &[&Map<String, Value>]) -> bool {
    evidence_rows.iter().any(|r| {
        r.get("source_available") == Some(&Value::Bool(false))
            && r.get("source_unavailable_reason")
                .is_none_or(|v| !json_is_truthy(v))
    })
}

fn assistant_only(evidence_rows: &[&Map<String, Value>]) -> bool {
    for row in evidence_rows {
        let roles: BTreeSet<String> = unique_strings(row.get("actor_roles")).into_iter().collect();
        let is_assistant_summary =
            row.get("source_type").and_then(Value::as_str) == Some("assistant_summary");
        let only_assistant_role = roles.len() == 1 && roles.contains("assistant");
        if !is_assistant_summary && !only_assistant_role {
            return false;
        }
    }
    true
}

fn mock_or_dry_run_real_completion(
    candidate: &Map<String, Value>,
    evidence_rows: &[&Map<String, Value>],
) -> bool {
    if candidate.get("claim_mode").and_then(Value::as_str) != Some("real_completion")
        || evidence_rows.is_empty()
    {
        return false;
    }
    evidence_rows.iter().all(|r| {
        let mode = r
            .get("evidence_mode")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        MOCK_MODES.contains(&mode)
    })
}

fn contradicting_evidence_ids(
    candidate_id: &str,
    candidate_evidence_rows: &[&Map<String, Value>],
    all_evidence_rows: &[Map<String, Value>],
) -> (Vec<String>, Vec<String>) {
    let mut contradicting = Vec::new();
    let mut invalid_ts = Vec::new();
    let latest_ts = latest_timestamp(candidate_evidence_rows);
    for row in all_evidence_rows {
        let mut ids = unique_strings(row.get("contradicts_candidate_ids"));
        if let Some(single) = row.get("contradicts_candidate_id").and_then(Value::as_str) {
            ids.push(single.to_string());
        }
        let Some(eid) = row.get("evidence_id").and_then(Value::as_str) else {
            continue;
        };
        if !ids.iter().any(|id| id == candidate_id) {
            continue;
        }
        let Some(parsed_ts) = row
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp_utc)
        else {
            invalid_ts.push(eid.to_string());
            continue;
        };
        let is_user_correction =
            row.get("source_type").and_then(Value::as_str) == Some("user_correction");
        let is_newer = latest_ts.is_none_or(|latest| parsed_ts > latest);
        if is_user_correction || is_newer {
            contradicting.push(eid.to_string());
        }
    }
    (
        dedup_preserve_order(contradicting),
        dedup_preserve_order(invalid_ts),
    )
}

fn invalid_timestamp_evidence_ids(evidence_rows: &[&Map<String, Value>]) -> Vec<String> {
    let mut invalid = Vec::new();
    for row in evidence_rows {
        let valid = row
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp_utc)
            .is_some();
        if !valid {
            if let Some(eid) = row.get("evidence_id").and_then(Value::as_str) {
                invalid.push(eid.to_string());
            }
        }
    }
    invalid
}

fn latest_timestamp(evidence_rows: &[&Map<String, Value>]) -> Option<DateTime<Utc>> {
    evidence_rows
        .iter()
        .filter_map(|r| {
            r.get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_timestamp_utc)
        })
        .max()
}

fn read_jsonl_strict(path: &Path) -> Result<Vec<Map<String, Value>>, ValidateError> {
    if !path.exists() {
        return Err(ValidateError(format!(
            "Missing required file: {}",
            path_to_posix(path)
        )));
    }
    let content = fs::read_to_string(path).map_err(|e| ValidateError(e.to_string()))?;
    let mut rows = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            continue;
        }
        let loaded: Value = serde_json::from_str(line).map_err(|e| {
            ValidateError(format!(
                "Invalid JSONL in {}:{line_no}: {e}",
                path_to_posix(path)
            ))
        })?;
        let Some(obj) = loaded.as_object() else {
            return Err(ValidateError(format!(
                "Invalid JSONL in {}:{line_no}: expected object",
                path_to_posix(path)
            )));
        };
        rows.push(obj.clone());
    }
    Ok(rows)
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

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        if !item.is_empty() && !out.iter().any(|x| x == &item) {
            out.push(item);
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

fn normalize_claim(value: &str) -> String {
    value
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
