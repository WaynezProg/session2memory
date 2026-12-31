//! Merge promoted workspace memories into managed blocks of harness context files.
//!
//! Mirrors Python's `src/session2memory/sync_back.py`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use s2m_core::models::{expand_user, path_to_posix};
use s2m_core::redaction::redact_text;
use s2m_core::workspace::{find_git_root, resolve_non_strict, workspace_id_for};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::memory_entries::{load_workspace_memory_entries, MemoryEntry};
use crate::memory_lifecycle::open_state_store;
use crate::timestamps::{
    atomic_write_text_preserve_mode, current_default_file_mode, local_stamp_micros, path_realpath,
    unlink_missing_ok,
};

pub const MARKER_START: &str = "<!-- session2memory:sync-start -->";
pub const MARKER_END: &str = "<!-- session2memory:sync-end -->";
pub const SECTION_HEADING: &str = "## Session memory (session2memory)";
pub const SECTION_INTRO: &str =
    "Promoted durable memory from `session2memory`. Refresh with `uv run session2memory sync`.";

pub const SYNC_TARGET_IDS: &[&str] = &[
    "agents", "claude", "cursor", "codex", "openclaw", "hermes",
];
pub const DEFAULT_SYNC_TARGETS: &[&str] = &["agents", "claude", "cursor"];
pub const SYNC_BACKUP_DIR_ENV: &str = "SESSION2MEMORY_SYNC_BACKUP_DIR";
pub const DEFAULT_SYNC_BACKUP_DIR: &str = "~/.local/share/session2memory/sync-backups";
pub const SYNC_BACKUPS_KEPT: usize = 10;

static MARKER_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = format!(
        "(?ms){}.*?{}",
        regex::escape(MARKER_START),
        regex::escape(MARKER_END)
    );
    Regex::new(&pattern).expect("valid marker block regex")
});

#[derive(Debug, Error)]
#[error("{0}")]
pub struct SyncError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncWrite {
    pub target: String,
    pub path: PathBuf,
    pub created: bool,
    pub changed: bool,
    pub entry_count: usize,
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncResult {
    pub workspace_id: String,
    pub writes: Vec<SyncWrite>,
}

struct DestinationPlan {
    target_ids: Vec<String>,
    path: PathBuf,
    is_cursor_rule: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn sync_workspace_memory(
    output_dir: &Path,
    workspace: &Path,
    targets: Option<&[String]>,
    dry_run: bool,
    max_entries: usize,
    force: bool,
    since_last_sync: bool,
) -> Result<SyncResult, SyncError> {
    let workspace_id = resolve_workspace_id(output_dir, workspace)?;
    let mut entries = load_workspace_memory_entries(output_dir, &workspace_id);
    if entries.is_empty() {
        return Err(SyncError(format!(
            "No promoted memory at memories/{workspace_id}.md (run review promote first)."
        )));
    }
    if entries.len() > max_entries {
        let start = entries.len() - max_entries;
        entries = entries.split_off(start);
    }

    let store = open_state_store(output_dir).map_err(|e| SyncError(e.to_string()))?;
    let resolved_ws = resolve_non_strict(&expand_user(workspace));
    let normalized = normalize_targets(targets)?;
    let plans = destination_plans(&resolved_ws, &workspace_id, &normalized)?;
    let home = dirs::home_dir();
    let mut writes = Vec::new();

    for plan in plans {
        let target_label = plan.target_ids.join(",");
        let rendered_body = redact_text(&render_harness_memory_body(&entries), home.as_deref());
        let body_hash = sha256_hex(&rendered_body);

        if since_last_sync && !force {
            if let Some(ref st) = store {
                let last_hash = st
                    .get_sync_hash(&workspace_id, &target_label, &path_to_posix(&plan.path))
                    .map_err(|e| SyncError(e.to_string()))?;
                if last_hash.as_deref() == Some(body_hash.as_str()) {
                    writes.push(SyncWrite {
                        target: target_label,
                        path: plan.path.clone(),
                        created: !plan.path.is_file(),
                        changed: false,
                        entry_count: entries.len(),
                        backup: None,
                    });
                    continue;
                }
            }
        }

        let existing = read_text(&plan.path)?;
        let merged = if plan.is_cursor_rule {
            merge_cursor_rule(&existing, &rendered_body)
        } else {
            merge_marked_section(&existing, SECTION_HEADING, SECTION_INTRO, &rendered_body)
        };
        let existed = plan.path.is_file();
        let changed = !existed || merged != existing;
        let mut backup = None;
        if !dry_run && changed {
            backup = write_destination(&plan.path, &merged, existed)?;
        }
        if !dry_run {
            if let Some(ref st) = store {
                st.record_sync_hash(
                    &workspace_id,
                    &target_label,
                    &path_to_posix(&plan.path),
                    &body_hash,
                )
                .map_err(|e| SyncError(e.to_string()))?;
            }
        }
        writes.push(SyncWrite {
            target: target_label,
            path: plan.path,
            created: !existed,
            changed,
            entry_count: entries.len(),
            backup,
        });
    }

    if let Some(st) = store {
        let _ = st.close();
    }
    Ok(SyncResult {
        workspace_id,
        writes,
    })
}

pub fn sync_recorded_targets(
    output_dir: &Path,
    workspace_ids: &[String],
    dry_run: bool,
) -> Result<Vec<SyncWrite>, SyncError> {
    let Some(store) = open_state_store(output_dir).map_err(|e| SyncError(e.to_string()))? else {
        return Ok(Vec::new());
    };
    let home = dirs::home_dir();
    let mut writes = Vec::new();
    for workspace_id in workspace_ids {
        let entries = load_workspace_memory_entries(output_dir, workspace_id);
        let targets = store
            .list_sync_targets(Some(workspace_id))
            .map_err(|e| SyncError(e.to_string()))?;
        for row in targets {
            let path = PathBuf::from(&row.dest_path);
            let rendered_body =
                redact_text(&render_harness_memory_body(&entries), home.as_deref());
            let body_hash = sha256_hex(&rendered_body);
            let existing = read_text(&path)?;
            let merged = if is_cursor_recorded_target(&row.target) {
                merge_cursor_rule(&existing, &rendered_body)
            } else {
                merge_marked_section(&existing, SECTION_HEADING, SECTION_INTRO, &rendered_body)
            };
            let existed = path.is_file();
            let changed = !existed || merged != existing;
            let mut backup = None;
            if !dry_run && changed {
                backup = write_destination(&path, &merged, existed)?;
            }
            if !dry_run {
                store
                    .record_sync_hash(workspace_id, &row.target, &path_to_posix(&path), &body_hash)
                    .map_err(|e| SyncError(e.to_string()))?;
            }
            writes.push(SyncWrite {
                target: row.target,
                path,
                created: !existed,
                changed,
                entry_count: entries.len(),
                backup,
            });
        }
    }
    let _ = store.close();
    Ok(writes)
}

pub fn resolve_workspace_id(output_dir: &Path, workspace: &Path) -> Result<String, SyncError> {
    let resolved = resolve_non_strict(&expand_user(workspace));
    let manifest_path = output_dir.join("manifest.json");
    if manifest_path.is_file() {
        let raw = fs::read_to_string(&manifest_path).map_err(|e| SyncError(e.to_string()))?;
        let manifest: Value = serde_json::from_str(&raw).map_err(|e| SyncError(e.to_string()))?;
        if let Some(workspaces) = manifest.get("workspaces").and_then(Value::as_object) {
            for (ws_id, info) in workspaces {
                let Some(info_obj) = info.as_object() else {
                    continue;
                };
                for key in ["canonical_path", "repo_root", "opened_cwd"] {
                    if let Some(raw_p) = info_obj.get(key).and_then(Value::as_str) {
                        if !raw_p.is_empty()
                            && resolve_non_strict(&expand_user(Path::new(raw_p))) == resolved
                        {
                            return Ok(ws_id.clone());
                        }
                    }
                }
            }
        }
    }

    let canonical = if resolved.is_dir() {
        find_git_root(&resolved).unwrap_or_else(|| resolved.clone())
    } else {
        resolved.clone()
    };
    let mut candidates = vec![canonical];
    if candidates[0] != resolved {
        candidates.push(resolved.clone());
    }
    for cand in &candidates {
        let derived = workspace_id_for(cand);
        if output_dir
            .join("memories")
            .join(format!("{derived}.md"))
            .is_file()
        {
            return Ok(derived);
        }
    }

    Err(SyncError(format!(
        "Could not map workspace {} to a session2memory workspace_id. \
         Re-run import with --workspace or pass output that includes manifest.json.",
        path_to_posix(&resolved)
    )))
}

pub fn merge_marked_section(
    existing: &str,
    section_heading: &str,
    section_intro: &str,
    body: &str,
) -> String {
    let block = format!("{MARKER_START}\n{}\n{MARKER_END}", body.trim_end());
    if MARKER_BLOCK_RE.is_match(existing) {
        let merged = MARKER_BLOCK_RE
            .replace(existing, regex::NoExpand(block.as_str()))
            .into_owned();
        return if merged.ends_with('\n') {
            merged
        } else {
            format!("{merged}\n")
        };
    }
    let section = format!("\n{section_heading}\n\n{section_intro}\n\n{block}\n");
    if existing.is_empty() {
        section.trim_start_matches('\n').to_string()
    } else {
        format!("{}{section}", existing.trim_end())
    }
}

pub fn render_harness_memory_body(entries: &[MemoryEntry]) -> String {
    let mut lines = vec![
        "Use these promoted memories when continuing work in this repo.".to_string(),
        String::new(),
    ];
    for entry in entries {
        let evidence = if !entry.evidence_id.is_empty() {
            format!(" _(evidence: {})_", entry.evidence_id)
        } else {
            String::new()
        };
        lines.push(format!("- **[{}]** {}{evidence}", entry.kind, entry.text));
    }
    lines.push(String::new());
    lines.push(format!("_entries: {}_", entries.len()));
    lines.join("\n")
}

pub fn sync_backup_dir() -> PathBuf {
    let raw = env::var(SYNC_BACKUP_DIR_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SYNC_BACKUP_DIR.to_string());
    expand_user(Path::new(&raw))
}

fn merge_cursor_rule(existing: &str, body: &str) -> String {
    let block = format!("{MARKER_START}\n{}\n{MARKER_END}", body.trim_end());
    if !existing.is_empty() && MARKER_BLOCK_RE.is_match(existing) {
        let merged = MARKER_BLOCK_RE
            .replace(existing, regex::NoExpand(block.as_str()))
            .into_owned();
        return if merged.ends_with('\n') {
            merged
        } else {
            format!("{merged}\n")
        };
    }
    format!(
        "---\n\
         description: Promoted session memory from session2memory (managed sync block)\n\
         alwaysApply: false\n\
         ---\n\n\
         {SECTION_HEADING}\n\n\
         {SECTION_INTRO}\n\n\
         {block}\n"
    )
}

fn write_destination(path: &Path, content: &str, existed: bool) -> Result<Option<PathBuf>, SyncError> {
    let target = path_realpath(path);
    let backup = if existed {
        Some(backup_previous(&target).map_err(|e| {
            SyncError(format!(
                "Could not back up {} before writing it (backup dir {}): {e}",
                path_to_posix(&target),
                path_to_posix(&sync_backup_dir())
            ))
        })?)
    } else {
        None
    };
    atomic_write_text_preserve_mode(&target, content, current_default_file_mode())
        .map_err(|e| SyncError(e.to_string()))?;
    Ok(backup)
}

fn backup_previous(target: &Path) -> std::io::Result<PathBuf> {
    let root = sync_backup_dir();
    fs::create_dir_all(&root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
    }
    let key = &sha256_hex(&path_to_posix(target))[..12];
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let prefix = format!("{file_name}.{key}.bak-session2memory-");
    let stamp = local_stamp_micros();
    let backup = root.join(format!("{prefix}{stamp}"));
    fs::copy(target, &backup)?;

    let mut matching: Vec<PathBuf> = fs::read_dir(&root)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .collect();
    matching.sort();
    if matching.len() > SYNC_BACKUPS_KEPT {
        let remove_count = matching.len() - SYNC_BACKUPS_KEPT;
        for stale in &matching[..remove_count] {
            unlink_missing_ok(stale);
        }
    }
    Ok(backup)
}

fn read_text(path: &Path) -> Result<String, SyncError> {
    if !path.is_file() {
        return Ok(String::new());
    }
    fs::read_to_string(path).map_err(|e| SyncError(e.to_string()))
}

fn normalize_targets(targets: Option<&[String]>) -> Result<Vec<String>, SyncError> {
    let selected: Vec<String> = match targets {
        Some(t) if !t.is_empty() => t.to_vec(),
        _ => DEFAULT_SYNC_TARGETS.iter().map(|s| s.to_string()).collect(),
    };
    let mut normalized = Vec::new();
    for target in selected {
        if !SYNC_TARGET_IDS.contains(&target.as_str()) {
            return Err(SyncError(format!(
                "Unsupported sync target: {target} (supported: {})",
                SYNC_TARGET_IDS.join(", ")
            )));
        }
        if !normalized.contains(&target) {
            normalized.push(target);
        }
    }
    Ok(normalized)
}

fn is_cursor_recorded_target(target: &str) -> bool {
    target.split(',').any(|part| part.trim() == "cursor")
}

fn destination_plans(
    workspace: &Path,
    workspace_id: &str,
    targets: &[String],
) -> Result<Vec<DestinationPlan>, SyncError> {
    let mut by_path: BTreeMap<PathBuf, DestinationPlan> = BTreeMap::new();
    let mut order = Vec::new();
    for target in targets {
        let (path, is_cursor_rule) = destination_path(target, workspace, workspace_id)?;
        if let Some(existing) = by_path.get_mut(&path) {
            existing.target_ids.push(target.clone());
        } else {
            order.push(path.clone());
            by_path.insert(
                path.clone(),
                DestinationPlan {
                    target_ids: vec![target.clone()],
                    path,
                    is_cursor_rule,
                },
            );
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|p| by_path.remove(&p))
        .collect())
}

fn destination_path(
    target: &str,
    workspace: &Path,
    workspace_id: &str,
) -> Result<(PathBuf, bool), SyncError> {
    match target {
        "agents" | "codex" => Ok((workspace.join("AGENTS.md"), false)),
        "claude" => Ok((workspace.join("CLAUDE.md"), false)),
        "cursor" => Ok((
            workspace
                .join(".cursor")
                .join("rules")
                .join("session2memory-memory.mdc"),
            true,
        )),
        "openclaw" => {
            let state_dir_raw = env::var("OPENCLAW_STATE_DIR")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "~/.openclaw".to_string());
            let state_dir = expand_user(Path::new(&state_dir_raw));
            Ok((
                state_dir.join("memory").join(format!("{workspace_id}.md")),
                false,
            ))
        }
        "hermes" => Ok((
            expand_user(Path::new("~/.hermes/memory")).join(format!("{workspace_id}.md")),
            false,
        )),
        other => Err(SyncError(format!("Unsupported sync target: {other}"))),
    }
}

fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}
