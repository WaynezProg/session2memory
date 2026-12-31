//! Bulk review status updates.
//!
//! Mirrors Python's `src/session2memory/review_bulk.py`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use crate::timestamps::format_jsonl_rows;

#[derive(Debug, Clone, Default)]
pub struct BulkFilter {
    pub status: Option<String>,
    pub kinds: Option<BTreeSet<String>>,
    pub workspace_id: Option<String>,
    pub tool: Option<String>,
    pub review_ids: Option<BTreeSet<String>>,
}

impl BulkFilter {
    pub fn pending() -> Self {
        Self {
            status: Some("pending".to_string()),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkResult {
    pub matched: usize,
    pub updated: usize,
    pub skipped: usize,
}

pub fn bulk_update_reviews(
    output_dir: &Path,
    date: &str,
    target_status: &str,
    filters: &BulkFilter,
    durable: Option<bool>,
    note: Option<&str>,
    dry_run: bool,
) -> anyhow::Result<BulkResult> {
    let review_path = output_dir.join("review").join(format!("{date}.jsonl"));
    if !review_path.exists() {
        return Ok(BulkResult {
            matched: 0,
            updated: 0,
            skipped: 0,
        });
    }

    let mut rows = read_jsonl(&review_path)?;
    let mut matched = 0usize;
    let mut updated = 0usize;
    let mut skipped = 0usize;

    for row in &mut rows {
        if !matches_filter(row, filters) {
            continue;
        }
        matched += 1;
        let current_status = row.get("status").and_then(Value::as_str).unwrap_or("");
        if current_status == "promoted" || current_status == target_status {
            skipped += 1;
            continue;
        }
        if !dry_run {
            row.insert(
                "status".to_string(),
                Value::String(target_status.to_string()),
            );
            if let Some(n) = note {
                row.insert("review_note".to_string(), Value::String(n.to_string()));
            }
            if let Some(d) = durable {
                row.insert("durable_suggestion".to_string(), Value::Bool(d));
            }
        }
        updated += 1;
    }

    if !dry_run && updated > 0 {
        let vals: Vec<Value> = rows.into_iter().map(Value::Object).collect();
        fs::write(&review_path, format_jsonl_rows(&vals))?;
    }

    Ok(BulkResult {
        matched,
        updated,
        skipped,
    })
}

fn matches_filter(row: &Map<String, Value>, filters: &BulkFilter) -> bool {
    if let Some(ref ids) = filters.review_ids {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        if !ids.contains(id) {
            return false;
        }
    }
    if let Some(ref status) = filters.status {
        if row.get("status").and_then(Value::as_str) != Some(status.as_str()) {
            return false;
        }
    }
    if let Some(ref kinds) = filters.kinds {
        let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
        if !kinds.contains(kind) {
            return false;
        }
    }
    if let Some(ref ws) = filters.workspace_id {
        if row.get("workspace_id").and_then(Value::as_str) != Some(ws.as_str()) {
            return false;
        }
    }
    if let Some(ref tool) = filters.tool {
        let source_tool = row
            .get("source")
            .and_then(Value::as_object)
            .and_then(|s| s.get("tool"))
            .and_then(Value::as_str);
        if source_tool != Some(tool.as_str()) {
            return false;
        }
    }
    true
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
