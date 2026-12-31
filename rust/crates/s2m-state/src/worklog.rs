//! Worklog aggregation from `StateStore` candidates.
//!
//! Mirrors Python's `src/session2memory/worklog.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Duration, Local, NaiveDate};
use s2m_core::models::{expand_user, path_to_posix};

use crate::store::{StateStore, StoredCandidate};
use crate::timestamps::shlex_join;

pub const WORKLOG_KIND_SECTIONS: &[(&str, &str)] = &[
    ("completed", "Shipped"),
    ("verification", "Verified"),
    ("decision", "Decisions"),
    ("constraint", "Constraints"),
    ("pitfall", "Pitfalls"),
    ("daily", "Notes"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorklogRange {
    pub label: String,
    pub date_from: NaiveDate,
    pub date_to: NaiveDate,
    pub output_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorklogResult {
    pub path: PathBuf,
    pub entry_count: usize,
    pub workspace_count: usize,
    pub date_from: String,
    pub date_to: String,
    pub label: String,
}

pub fn resolve_worklog_range(
    period: Option<&str>,
    date_from: Option<&str>,
    date_to: Option<&str>,
    reference_date: Option<NaiveDate>,
) -> anyhow::Result<WorklogRange> {
    let today = reference_date.unwrap_or_else(|| Local::now().date_naive());
    if let Some(p) = period {
        if date_from.is_some() || date_to.is_some() {
            anyhow::bail!("Use either a period argument or --from/--to, not both.");
        }
        return match p {
            "yesterday" => {
                let target = today - Duration::days(1);
                Ok(WorklogRange {
                    label: "yesterday".to_string(),
                    date_from: target,
                    date_to: target,
                    output_name: output_name(target, target),
                })
            }
            "last-week" => {
                let (start, end) = previous_calendar_week(today);
                Ok(WorklogRange {
                    label: "last-week".to_string(),
                    date_from: start,
                    date_to: end,
                    output_name: output_name(start, end),
                })
            }
            "last-month" => {
                let (start, end) = previous_calendar_month(today);
                Ok(WorklogRange {
                    label: "last-month".to_string(),
                    date_from: start,
                    date_to: end,
                    output_name: output_name(start, end),
                })
            }
            other => anyhow::bail!("Unsupported period: {other}"),
        };
    }

    let (Some(from_s), Some(to_s)) = (date_from, date_to) else {
        anyhow::bail!(
            "Provide a period (yesterday, last-week, last-month) or both --from and --to."
        );
    };
    let parsed_from = NaiveDate::parse_from_str(from_s, "%Y-%m-%d")?;
    let parsed_to = NaiveDate::parse_from_str(to_s, "%Y-%m-%d")?;
    if parsed_from > parsed_to {
        anyhow::bail!("--from must be on or before --to.");
    }
    let from_iso = parsed_from.format("%Y-%m-%d").to_string();
    let to_iso = parsed_to.format("%Y-%m-%d").to_string();
    Ok(WorklogRange {
        label: format!("{from_iso}..{to_iso}"),
        date_from: parsed_from,
        date_to: parsed_to,
        output_name: output_name(parsed_from, parsed_to),
    })
}

pub fn generate_worklog(
    output_dir: &Path,
    state_store: &StateStore,
    worklog_range: &WorklogRange,
) -> anyhow::Result<WorklogResult> {
    let date_from = worklog_range.date_from.format("%Y-%m-%d").to_string();
    let date_to = worklog_range.date_to.format("%Y-%m-%d").to_string();
    let rows = state_store.list_candidates_in_range(&date_from, &date_to)?;
    let markdown = render_worklog_markdown(worklog_range, &rows);
    let worklogs_dir = output_dir.join("worklogs");
    fs::create_dir_all(&worklogs_dir)?;
    let output_path = worklogs_dir.join(&worklog_range.output_name);
    fs::write(&output_path, markdown.as_bytes())?;
    let workspace_ids: BTreeSet<&str> = rows
        .iter()
        .map(|(_, stored)| stored.candidate.workspace_id.as_str())
        .collect();
    Ok(WorklogResult {
        path: output_path,
        entry_count: rows.len(),
        workspace_count: workspace_ids.len(),
        date_from,
        date_to,
        label: worklog_range.label.clone(),
    })
}

/// Render worklog markdown matching `tests/golden/worklog_2026-06-01_2026-06-07.md`.
pub fn render_worklog_markdown(
    worklog_range: &WorklogRange,
    rows: &[(String, StoredCandidate)],
) -> String {
    let date_from = worklog_range.date_from.format("%Y-%m-%d").to_string();
    let date_to = worklog_range.date_to.format("%Y-%m-%d").to_string();
    let workspace_ids: BTreeSet<&str> = rows
        .iter()
        .map(|(_, stored)| stored.candidate.workspace_id.as_str())
        .collect();
    let mut lines = vec![
        "---".to_string(),
        "hks_type: session_worklog".to_string(),
        format!("period: {}", worklog_range.label),
        format!("date_from: {date_from}"),
        format!("date_to: {date_to}"),
        "generator: session2memory".to_string(),
        "source_domain: coding_session".to_string(),
        "schema_version: 1".to_string(),
        "---".to_string(),
        format!("# Worklog: {}", worklog_range.label),
        String::new(),
        "## Summary".to_string(),
        format!("- entries: {}", rows.len()),
        format!("- workspaces: {}", workspace_ids.len()),
        format!("- date_range: {date_from} .. {date_to}"),
        String::new(),
    ];

    let mut grouped: BTreeMap<&str, Vec<(&str, &StoredCandidate)>> = BTreeMap::new();
    for &(kind, _) in WORKLOG_KIND_SECTIONS {
        grouped.insert(kind, Vec::new());
    }
    for (import_date, stored) in rows {
        grouped
            .entry(stored.candidate.kind.as_str())
            .or_default()
            .push((import_date.as_str(), stored));
    }

    for &(kind, section) in WORKLOG_KIND_SECTIONS {
        lines.push(format!("## {section}"));
        let section_rows = grouped.get(kind).map(Vec::as_slice).unwrap_or(&[]);
        if section_rows.is_empty() {
            lines.push("_No entries._".to_string());
        } else {
            for (import_date, stored) in section_rows {
                lines.push(worklog_entry_line(import_date, stored));
            }
        }
        lines.push(String::new());
    }

    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn worklog_entry_line(import_date: &str, stored: &StoredCandidate) -> String {
    let c = &stored.candidate;
    let ev = &c.evidence;
    format!(
        "- [{}] {} {{evidence_id={} tool={} session_id={} lines={}-{} workspace_id={} import_date={}}}",
        c.kind.as_str(),
        c.text,
        stored.evidence_id,
        ev.tool,
        ev.session_id,
        ev.message_start,
        ev.message_end,
        c.workspace_id,
        import_date
    )
}

pub fn resolve_state_db_path(output_dir: &Path, state_db: Option<&Path>) -> PathBuf {
    let raw = match state_db {
        Some(p) => p.to_path_buf(),
        None => output_dir.join("session2memory.db"),
    };
    expand_user(&raw)
}

pub fn format_missing_state_db_error(
    output_dir: &Path,
    state_db: Option<&Path>,
    period: Option<&str>,
    date_from: Option<&str>,
    date_to: Option<&str>,
) -> String {
    let looked_up = resolve_state_db_path(output_dir, state_db);
    let mut lines = vec![
        format!("State database not found: {}", path_to_posix(&looked_up)),
        "worklog reads candidates from session2memory.db (default: <output>/session2memory.db)."
            .to_string(),
    ];
    if state_db.is_some() {
        lines.push(
            "Pass a different --state-db path, or drop --state-db and set --output to the folder \
             that contains session2memory.db."
                .to_string(),
        );
        return lines.join("\n");
    }

    let parent = looked_up.parent().unwrap_or(output_dir);
    let candidates = discover_state_db_candidates(parent, 5);
    if !candidates.is_empty() {
        lines.push("Nearby databases:".to_string());
        for path in &candidates {
            lines.push(format!("  - {}", path_to_posix(path)));
        }
        lines.push("Suggested command:".to_string());
        lines.push(suggest_worklog_command(
            parent,
            &candidates[0],
            period,
            date_from,
            date_to,
        ));
    } else {
        lines.push(
            "Run import first, or pass --state-db <path/to/session2memory.db>.".to_string(),
        );
    }
    lines.join("\n")
}

pub fn discover_state_db_candidates(output_dir: &Path, limit: usize) -> Vec<PathBuf> {
    if !output_dir.is_dir() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let Ok(entries) = fs::read_dir(output_dir) else {
        return Vec::new();
    };
    for entry in entries.filter_map(Result::ok) {
        let candidate = entry.path().join("session2memory.db");
        if candidate.is_file() {
            matches.push(candidate);
        }
    }
    matches.sort_by(|a, b| {
        let name_a = a.parent().and_then(|p| p.file_name()).unwrap_or_default();
        let name_b = b.parent().and_then(|p| p.file_name()).unwrap_or_default();
        name_b.cmp(name_a)
    });
    matches.truncate(limit);
    matches
}

pub fn suggest_worklog_command(
    output_dir: &Path,
    state_db: &Path,
    period: Option<&str>,
    date_from: Option<&str>,
    date_to: Option<&str>,
) -> String {
    let mut parts = vec![
        "uv".to_string(),
        "run".to_string(),
        "session2memory".to_string(),
        "worklog".to_string(),
    ];
    if let Some(p) = period {
        parts.push(p.to_string());
    }
    if let Some(f) = date_from {
        parts.push("--from".to_string());
        parts.push(f.to_string());
    }
    if let Some(t) = date_to {
        parts.push("--to".to_string());
        parts.push(t.to_string());
    }
    parts.push("--output".to_string());
    parts.push(path_to_posix(output_dir));
    parts.push("--state-db".to_string());
    parts.push(path_to_posix(state_db));
    shlex_join(&parts)
}

fn output_name(date_from: NaiveDate, date_to: NaiveDate) -> String {
    if date_from == date_to {
        format!("{}.md", date_from.format("%Y-%m-%d"))
    } else {
        format!(
            "{}_{}.md",
            date_from.format("%Y-%m-%d"),
            date_to.format("%Y-%m-%d")
        )
    }
}

fn previous_calendar_week(today: NaiveDate) -> (NaiveDate, NaiveDate) {
    let days_from_monday = today.weekday().num_days_from_monday() as i64;
    let this_week_monday = today - Duration::days(days_from_monday);
    let last_week_sunday = this_week_monday - Duration::days(1);
    let last_week_monday = last_week_sunday - Duration::days(6);
    (last_week_monday, last_week_sunday)
}

fn previous_calendar_month(today: NaiveDate) -> (NaiveDate, NaiveDate) {
    let first_of_this_month = NaiveDate::from_ymd_opt(today.year(), today.month(), 1)
        .unwrap_or(today);
    let last_day_prev = first_of_this_month - Duration::days(1);
    let first_day_prev = NaiveDate::from_ymd_opt(last_day_prev.year(), last_day_prev.month(), 1)
        .unwrap_or(last_day_prev);
    (first_day_prev, last_day_prev)
}
