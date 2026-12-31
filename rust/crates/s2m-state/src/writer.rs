//! Output writer for HKS-ingestable daily logs, evidence index, review queue, and manifest.
//!
//! Mirrors Python's `src/session2memory/writer.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use s2m_core::agentic_os_index::AgenticOsIndex;
use s2m_core::evidence_index::EVIDENCE_DATE_FIELD;
use s2m_core::models::{path_to_posix, MemoryCandidate, WorkspaceIdentity};
use s2m_core::redaction::redact_text;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::store::StoredCandidate;
use crate::timestamps::{
    format_jsonl_rows, json_dumps_pretty_sorted, unlink_missing_ok,
};

pub const P0_TOOL_ORDER: &[&str] = &[
    "codex",
    "claude",
    "claude-desktop",
    "qwen",
    "opencode",
    "cursor",
    "cursor-cli",
    "openclaw",
    "hermes",
];

pub struct WriteOutputParams<'a> {
    pub output_dir: &'a Path,
    pub date: &'a str,
    pub candidates: Option<&'a [MemoryCandidate]>,
    pub stored_candidates: Option<&'a [StoredCandidate]>,
    pub workspaces: &'a BTreeMap<String, WorkspaceIdentity>,
    pub scanned_tools: &'a [String],
    pub source_roots: &'a BTreeMap<String, PathBuf>,
    pub skipped: &'a [String],
    pub session_count: usize,
    pub message_count: usize,
    pub filtered_count: usize,
    pub dry_run: bool,
    pub agentic_os_index: Option<&'a AgenticOsIndex>,
    pub redact_exports: bool,
}

/// Write daily markdown, evidence index, review queue, and manifest for `date`.
///
/// When `dry_run` is true, returns immediately without creating any directory or file.
pub fn write_output(params: WriteOutputParams<'_>) -> anyhow::Result<()> {
    if params.dry_run {
        return Ok(());
    }

    let home = dirs::home_dir();
    let (ordered_refs, evidence_ids, review_rows): (
        Vec<&MemoryCandidate>,
        Vec<String>,
        Option<Vec<&StoredCandidate>>,
    ) = if let Some(stored) = params.stored_candidates {
        let mut sorted: Vec<&StoredCandidate> = stored.iter().collect();
        sorted.sort_by(|a, b| a.evidence_id.cmp(&b.evidence_id));
        let cands: Vec<&MemoryCandidate> = sorted.iter().map(|r| &r.candidate).collect();
        let eids: Vec<String> = sorted.iter().map(|r| r.evidence_id.clone()).collect();
        (cands, eids, Some(sorted))
    } else if let Some(candidates) = params.candidates {
        let mut sorted: Vec<&MemoryCandidate> = candidates.iter().collect();
        sorted.sort_by(|a, b| candidate_sort_key(a).cmp(&candidate_sort_key(b)));
        let eids: Vec<String> = (1..=sorted.len()).map(|i| format!("e{i:06}")).collect();
        (sorted, eids, None)
    } else {
        anyhow::bail!("candidates or stored_candidates is required");
    };

    let previous_date = previous_manifest_date(params.output_dir);
    clear_managed_output(params.output_dir, params.date);
    fs::create_dir_all(params.output_dir.join("daily"))?;
    fs::create_dir_all(params.output_dir.join("memories"))?;
    fs::create_dir_all(params.output_dir.join("evidence"))?;
    fs::create_dir_all(params.output_dir.join("review"))?;

    let daily_path = params
        .output_dir
        .join("daily")
        .join(format!("{}.md", params.date));
    let raw_daily = render_daily_markdown(
        params.date,
        &ordered_refs,
        &evidence_ids,
        params.workspaces,
        params.scanned_tools,
    );
    let daily_text = if params.redact_exports {
        redact_text(&raw_daily, home.as_deref())
    } else {
        raw_daily
    };
    fs::write(&daily_path, daily_text.as_bytes())?;

    let evidence_path = params.output_dir.join("evidence").join("index.jsonl");
    let current_evidence: Vec<Value> = ordered_refs
        .iter()
        .zip(evidence_ids.iter())
        .map(|(candidate, eid)| {
            evidence_record(eid, candidate, params.date, params.agentic_os_index)
        })
        .collect();
    let merged_evidence = merge_evidence_index(
        &read_evidence_index(&evidence_path),
        &current_evidence,
        params.date,
        previous_date.as_deref(),
    );
    fs::write(&evidence_path, format_jsonl_rows(&merged_evidence))?;

    let review_path = params
        .output_dir
        .join("review")
        .join(format!("{}.jsonl", params.date));
    let review_records: Vec<Value> = if let Some(stored_rows) = review_rows {
        stored_rows
            .iter()
            .map(|stored| {
                review_record(
                    &stored.review_id,
                    &stored.evidence_id,
                    &stored.candidate,
                    &stored.review_status,
                    &stored.review_note,
                )
            })
            .collect()
    } else {
        ordered_refs
            .iter()
            .zip(evidence_ids.iter())
            .map(|(candidate, eid)| {
                review_record(&review_id_for_candidate(candidate), eid, candidate, "pending", "")
            })
            .collect()
    };
    fs::write(&review_path, format_jsonl_rows(&review_records))?;

    let mut memory_files: Vec<String> = Vec::new();
    let memories_dir = params.output_dir.join("memories");
    if memories_dir.is_dir() {
        for entry in fs::read_dir(&memories_dir)?.filter_map(Result::ok) {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("md") {
                if let Ok(rel) = p.strip_prefix(params.output_dir) {
                    memory_files.push(path_to_posix(rel));
                }
            }
        }
        memory_files.sort();
    }

    let mut output_files = vec![
        format!("daily/{}.md", params.date),
        "evidence/index.jsonl".to_string(),
        "manifest.json".to_string(),
        format!("review/{}.jsonl", params.date),
    ];
    output_files.extend(memory_files);

    let mut sorted_tools: Vec<String> = params.scanned_tools.to_vec();
    sorted_tools.sort();
    let mut sorted_skipped: Vec<String> = params.skipped.to_vec();
    sorted_skipped.sort();

    let mut source_roots_map = Map::new();
    for (tool, root) in params.source_roots {
        source_roots_map.insert(tool.clone(), Value::String(path_to_posix(root)));
    }
    let mut workspaces_map = Map::new();
    for (ws_id, ws) in params.workspaces {
        workspaces_map.insert(ws_id.clone(), workspace_record(ws));
    }

    let durable_suggestions = ordered_refs.iter().filter(|c| c.durable).count();
    let manifest = json!({
        "date": params.date,
        "generator": "session2memory",
        "version": env!("CARGO_PKG_VERSION"),
        "counts": {
            "sessions": params.session_count,
            "messages": params.message_count,
            "filtered": params.filtered_count,
            "evidence_records": ordered_refs.len(),
            "durable_memories": 0,
            "durable_suggestions": durable_suggestions,
            "daily_entries": ordered_refs.len(),
            "review_entries": ordered_refs.len(),
        },
        "output_files": output_files,
        "scanned_tools": sorted_tools,
        "source_roots": Value::Object(source_roots_map),
        "skipped": sorted_skipped,
        "workspaces": Value::Object(workspaces_map),
        "hks": hks_manifest_hint(params.date),
    });
    fs::write(
        params.output_dir.join("manifest.json"),
        json_dumps_pretty_sorted(&manifest),
    )?;
    Ok(())
}

/// Render `daily/<date>.md` markdown matching `tests/golden/daily_2026-05-22_single_entry.md`.
pub fn render_daily_markdown(
    date: &str,
    candidates: &[&MemoryCandidate],
    evidence_ids: &[String],
    workspaces: &BTreeMap<String, WorkspaceIdentity>,
    scanned_tools: &[String],
) -> String {
    let mut grouped: BTreeMap<&str, Vec<&MemoryCandidate>> = BTreeMap::new();
    for &c in candidates {
        grouped.entry(c.workspace_id.as_str()).or_default().push(c);
    }

    let mut ws_ids: BTreeSet<&str> = BTreeSet::new();
    for k in workspaces.keys() {
        ws_ids.insert(k.as_str());
    }
    for k in grouped.keys() {
        ws_ids.insert(k);
    }

    let durable_suggestions = candidates.iter().filter(|c| c.durable).count();
    let mut lines = vec![
        "---".to_string(),
        "hks_type: session_daily".to_string(),
        format!("date: {date}"),
        "generator: session2memory".to_string(),
        "source_domain: coding_session".to_string(),
        format!("tools: {}", yaml_flow_list(&ordered_tools(scanned_tools))),
        "schema_version: 1".to_string(),
        "---".to_string(),
        format!("# {date}"),
        String::new(),
        "## Summary".to_string(),
        format!("- entries: {}", candidates.len()),
        format!("- workspaces: {}", ws_ids.len()),
        format!("- durable_suggestions: {durable_suggestions}"),
        String::new(),
        "## Workspaces".to_string(),
    ];

    if !ws_ids.is_empty() {
        for ws_id in &ws_ids {
            let ws_cands = grouped.get(ws_id).map(Vec::as_slice).unwrap_or(&[]);
            let kind_set: BTreeSet<&str> = ws_cands.iter().map(|c| c.kind.as_str()).collect();
            let memory_kinds: Vec<&str> = kind_set.into_iter().collect();
            let tool_list: Vec<String> = ws_cands
                .iter()
                .map(|c| c.evidence.tool.clone())
                .collect();
            let tools = ordered_tools(&tool_list);
            lines.push(format!("### {ws_id}"));
            lines.push(format!("- entries: {}", ws_cands.len()));
            lines.push(format!(
                "- memory_kinds: {}",
                if memory_kinds.is_empty() {
                    "none".to_string()
                } else {
                    memory_kinds.join(", ")
                }
            ));
            lines.push(format!(
                "- tools: {}",
                if tools.is_empty() {
                    "none".to_string()
                } else {
                    tools.join(", ")
                }
            ));
            lines.push(String::new());
        }
        lines.pop();
    } else {
        lines.push("_No workspaces._".to_string());
    }

    lines.push(String::new());
    lines.push("## Entries".to_string());
    for (candidate, eid) in candidates.iter().zip(evidence_ids.iter()) {
        lines.push(daily_entry_line(candidate, eid));
    }
    if candidates.is_empty() {
        lines.push("_No entries._".to_string());
    }
    let mut out = lines.join("\n");
    out = out.trim_end().to_string();
    out.push('\n');
    out
}

fn clear_managed_output(output_dir: &Path, date: &str) {
    unlink_missing_ok(&output_dir.join("daily").join(format!("{date}.md")));
    unlink_missing_ok(&output_dir.join("review").join(format!("{date}.jsonl")));
    unlink_missing_ok(&output_dir.join("manifest.json"));
}

fn previous_manifest_date(output_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(output_dir.join("manifest.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("date")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn read_evidence_index(path: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if val.is_object() {
                rows.push(val);
            }
        }
    }
    rows
}

fn merge_evidence_index(
    existing: &[Value],
    current: &[Value],
    date: &str,
    legacy_date: Option<&str>,
) -> Vec<Value> {
    let mut by_date: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in existing {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let row_date_opt = obj
            .get(EVIDENCE_DATE_FIELD)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let (row_date, effective_row) = match row_date_opt {
            Some(d) => (d.to_string(), row.clone()),
            None => {
                let Some(leg) = legacy_date else {
                    continue;
                };
                let mut cloned = obj.clone();
                cloned.insert(
                    EVIDENCE_DATE_FIELD.to_string(),
                    Value::String(leg.to_string()),
                );
                (leg.to_string(), Value::Object(cloned))
            }
        };
        if row_date == date {
            continue;
        }
        by_date.entry(row_date).or_default().push(effective_row);
    }
    by_date.insert(date.to_string(), current.to_vec());
    let mut out = Vec::new();
    for (_, rows) in by_date {
        out.extend(rows);
    }
    out
}

fn candidate_sort_key(
    c: &MemoryCandidate,
) -> (
    &str,
    &str,
    &str,
    &str,
    i64,
    &str,
    String,
    i64,
    &str,
    String,
    bool,
) {
    (
        c.workspace_id.as_str(),
        c.kind.as_str(),
        c.text.as_str(),
        c.evidence.session_id.as_str(),
        c.evidence.message_start,
        c.evidence.tool.as_str(),
        path_to_posix(&c.evidence.source_path),
        c.evidence.message_end,
        c.evidence.digest.as_str(),
        c.evidence
            .workspace_path
            .as_deref()
            .map(path_to_posix)
            .unwrap_or_default(),
        c.durable,
    )
}

fn evidence_record(
    evidence_id: &str,
    candidate: &MemoryCandidate,
    date: &str,
    agentic_os_index: Option<&AgenticOsIndex>,
) -> Value {
    let mut record = candidate
        .evidence
        .to_json()
        .as_object()
        .cloned()
        .unwrap_or_default();
    record.insert("id".to_string(), Value::String(evidence_id.to_string()));
    record.insert(
        "evidence_id".to_string(),
        Value::String(evidence_id.to_string()),
    );
    record.insert(
        EVIDENCE_DATE_FIELD.to_string(),
        Value::String(date.to_string()),
    );
    record.insert(
        "kind".to_string(),
        Value::String(candidate.kind.as_str().to_string()),
    );
    record.insert(
        "workspace_id".to_string(),
        Value::String(candidate.workspace_id.clone()),
    );
    record.insert("durable".to_string(), Value::Bool(candidate.durable));
    if let Some(index) = agentic_os_index {
        record = index.enrich_evidence_record(&record, &candidate.evidence.source_path);
    }
    if let Some(meta) = &candidate.agent_metadata {
        if !meta.is_empty() {
            let meta_map: Map<String, Value> = meta
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            record.insert("agent_metadata".to_string(), Value::Object(meta_map));
        }
    }
    Value::Object(record)
}

fn review_record(
    review_id: &str,
    evidence_id: &str,
    candidate: &MemoryCandidate,
    status: &str,
    review_note: &str,
) -> Value {
    let mut record = Map::new();
    record.insert("id".to_string(), Value::String(review_id.to_string()));
    record.insert("status".to_string(), Value::String(status.to_string()));
    record.insert(
        "kind".to_string(),
        Value::String(candidate.kind.as_str().to_string()),
    );
    record.insert(
        "text".to_string(),
        Value::String(candidate.text.clone()),
    );
    record.insert(
        "workspace_id".to_string(),
        Value::String(candidate.workspace_id.clone()),
    );
    record.insert(
        "evidence_id".to_string(),
        Value::String(evidence_id.to_string()),
    );
    record.insert(
        "source".to_string(),
        json!({
            "tool": candidate.evidence.tool,
            "session_id": candidate.evidence.session_id,
            "message_start": candidate.evidence.message_start,
            "message_end": candidate.evidence.message_end,
        }),
    );
    record.insert(
        "durable_suggestion".to_string(),
        Value::Bool(candidate.durable),
    );
    record.insert(
        "review_note".to_string(),
        Value::String(review_note.to_string()),
    );
    record.insert(
        "extraction".to_string(),
        Value::String(candidate.extraction.as_str().to_string()),
    );
    if let Some(confidence) = candidate.confidence {
        record.insert("confidence".to_string(), json!(confidence));
    }
    if let Some(quote) = candidate.evidence_quote.as_deref().filter(|s| !s.is_empty()) {
        record.insert("evidence_quote".to_string(), Value::String(quote.to_string()));
    }
    if let Some(meta) = &candidate.agent_metadata {
        if !meta.is_empty() {
            let meta_map: Map<String, Value> = meta
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            record.insert("agent_metadata".to_string(), Value::Object(meta_map));
        }
    }
    Value::Object(record)
}

fn daily_entry_line(candidate: &MemoryCandidate, evidence_id: &str) -> String {
    format!(
        "- [{}] {} {{workspace_id={} memory_kind={} tool={} session_id={} evidence_id={} lines={}-{}}}",
        candidate.kind.as_str(),
        candidate.text,
        candidate.workspace_id,
        candidate.kind.as_str(),
        candidate.evidence.tool,
        candidate.evidence.session_id,
        evidence_id,
        candidate.evidence.message_start,
        candidate.evidence.message_end,
    )
}

fn review_id_for_candidate(candidate: &MemoryCandidate) -> String {
    let start_s = candidate.evidence.message_start.to_string();
    let end_s = candidate.evidence.message_end.to_string();
    let src = path_to_posix(&candidate.evidence.source_path);
    let raw = [
        candidate.workspace_id.as_str(),
        candidate.kind.as_str(),
        candidate.text.as_str(),
        candidate.evidence.tool.as_str(),
        candidate.evidence.session_id.as_str(),
        src.as_str(),
        start_s.as_str(),
        end_s.as_str(),
        candidate.evidence.digest.as_str(),
    ]
    .join("\0");
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("r{}", &digest[..16])
}

fn workspace_record(ws: &WorkspaceIdentity) -> Value {
    json!({
        "canonical_path": path_to_posix(&ws.canonical_path),
        "repo_root": ws.repo_root.as_deref().map(path_to_posix),
        "opened_cwd": ws.opened_cwd.as_deref().map(path_to_posix),
        "tool_workspace_id": ws.tool_workspace_id,
    })
}

fn hks_manifest_hint(date: &str) -> Value {
    json!({
        "source_type": "session_memory",
        "primary_documents": [format!("daily/{date}.md")],
        "metadata_fields": ["date", "workspace_id", "tool", "memory_kind"],
    })
}

fn ordered_tools(tools: &[String]) -> Vec<String> {
    let tool_set: BTreeSet<&str> = tools
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    let mut ordered = Vec::new();
    for &tool in P0_TOOL_ORDER {
        if tool_set.contains(tool) {
            ordered.push(tool.to_string());
        }
    }
    for &tool in &tool_set {
        if !P0_TOOL_ORDER.contains(&tool) {
            ordered.push(tool.to_string());
        }
    }
    ordered
}

fn yaml_flow_list(values: &[String]) -> String {
    format!("[{}]", values.join(", "))
}
