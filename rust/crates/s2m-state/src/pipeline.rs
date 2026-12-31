//! Import pipeline connecting `PipelineAdapter`s to `StateStore` and `writer`.
//!
//! Mirrors Python's `src/session2memory/pipeline.py`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use s2m_core::agent_metadata::AgentMetadataResolver;
use s2m_core::agentic_os_index::AgenticOsIndex;
use s2m_core::extraction::extract_candidates;
use s2m_core::filtering::is_noise;
use s2m_core::fingerprint::source_file_fingerprint;
use s2m_core::llm_extract::{items_to_candidates, merge_llm_candidates, LlmExtractBackend};
use s2m_core::models::{
    expand_user, path_to_posix, MemoryCandidate, PipelineAdapter, SessionRecord, WorkspaceIdentity,
};
use s2m_core::workspace::{resolve_non_strict, resolve_workspace, workspace_id_for};

use crate::sources::message_locator;
use crate::store::StateStore;
use crate::writer::{write_output, WriteOutputParams};

pub struct PipelineParams<'a> {
    pub adapters: &'a BTreeMap<String, &'a dyn PipelineAdapter>,
    pub output_dir: &'a Path,
    pub date: &'a str,
    pub source_roots: &'a BTreeMap<String, PathBuf>,
    pub dry_run: bool,
    pub workspace: Option<&'a Path>,
    pub agentic_os_index: Option<&'a AgenticOsIndex>,
    pub agentic_os_sessions_only: bool,
    pub llm_backend: Option<&'a dyn LlmExtractBackend>,
    pub state_store: Option<&'a StateStore>,
    pub agent_metadata_resolver: Option<&'a AgentMetadataResolver>,
    /// Optional per-tool skip reasons reported by adapters (e.g. malformed JSONL lines).
    pub adapter_skipped: Option<&'a BTreeMap<String, Vec<String>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineResult {
    pub session_count: usize,
    pub candidate_count: usize,
}

/// Run the full import pipeline over the supplied adapters.
///
/// Returns `(session_count, candidate_count)`.
pub fn run_pipeline(params: PipelineParams<'_>) -> anyhow::Result<PipelineResult> {
    let mut session_count = 0usize;
    let mut message_count = 0usize;
    let mut filtered_count = 0usize;
    let mut candidates: Vec<MemoryCandidate> = Vec::new();
    let mut workspaces: BTreeMap<String, WorkspaceIdentity> = BTreeMap::new();
    let mut skipped: Vec<String> = Vec::new();

    let workspace_filter = params.workspace.map(resolve_non_strict);
    let registered_logs: Option<HashSet<PathBuf>> = if params.agentic_os_sessions_only {
        match params.agentic_os_index {
            Some(index) => Some(index.registered_log_paths_for_date(params.date)?),
            None => None,
        }
    } else {
        None
    };

    let active_store = params.state_store.filter(|_| !params.dry_run);
    let tx = match active_store {
        Some(store) => Some(store.connection().unchecked_transaction()?),
        None => None,
    };
    let mut ws_cache: HashMap<PathBuf, CachedWorkspace> = HashMap::new();

    for (tool, adapter) in params.adapters {
        if let Some(source_root) = params.source_roots.get(tool) {
            if !source_root.exists() {
                skipped.push(format!(
                    "{tool}: missing source root: {}",
                    path_to_posix(source_root)
                ));
                if !has_other_roots(*adapter, source_root) {
                    continue;
                }
            }
        }

        let sessions = adapter.iter_sessions(params.date)?;
        for record in sessions {
            if let Some(ref reg_logs) = registered_logs {
                let log_path = resolve_non_strict(&expand_user(&record.source_path));
                if !reg_logs.contains(&log_path) {
                    continue;
                }
            }

            let resolved_ws = resolve_workspace_cached(&record, &mut ws_cache);
            if let Some(ref filter_path) = workspace_filter {
                if !matches_workspace(&record, &resolved_ws, filter_path) {
                    continue;
                }
            }

            let source_path = expand_user(&record.source_path);
            let mut observation = None;
            if let Some(store) = active_store {
                if record
                    .content_digest
                    .as_deref()
                    .is_some_and(|d| !d.is_empty())
                {
                    let obs = store
                        .sources()
                        .observe(&record, Some(&resolved_ws.workspace_id))?;
                    if !obs.has_new_content() {
                        continue;
                    }
                    store.upsert_workspace(&resolved_ws)?;
                    observation = Some(obs);
                } else {
                    let (digest, mtime_ns) = source_file_fingerprint(&source_path);
                    if !digest.is_empty()
                        && !store.upsert_source_file(
                            &record.tool,
                            &path_to_posix(&source_path),
                            &digest,
                            mtime_ns,
                        )?
                    {
                        continue;
                    }
                    store.upsert_workspace(&resolved_ws)?;
                }
            }

            session_count += 1;
            message_count += record.messages.len();
            filtered_count += record.messages.iter().filter(|m| is_noise(m)).count();
            workspaces.insert(resolved_ws.workspace_id.clone(), resolved_ws.clone());

            let marker_candidates = extract_candidates(&record, &resolved_ws);
            let llm_candidates = extract_llm_candidates(&record, &resolved_ws, params.llm_backend)?;
            let mut session_candidates = marker_candidates.clone();
            session_candidates.extend(merge_llm_candidates(&marker_candidates, &llm_candidates));
            session_candidates =
                attach_agent_metadata(session_candidates, params.agent_metadata_resolver);

            if let Some(store) = active_store {
                let locators: BTreeMap<i64, String> = record
                    .messages
                    .iter()
                    .map(|m| (m.index, message_locator(m)))
                    .collect();
                for candidate in &session_candidates {
                    let stored = store.upsert_candidate(params.date, candidate)?;
                    if let (Some(ref obs), Some(locator)) =
                        (&observation, locators.get(&candidate.evidence.message_start))
                    {
                        store.sources().link_candidate(
                            &stored.candidate_id,
                            &obs.source_key,
                            locator,
                            &candidate.evidence.digest,
                        )?;
                    }
                }
            } else {
                candidates.extend(session_candidates);
            }
        }

        if let Some(extra) = params.adapter_skipped.and_then(|m| m.get(tool)) {
            skipped.extend(extra.iter().cloned());
        }
    }

    if let Some(tx) = tx {
        tx.commit()?;
    }

    let scanned_tools: Vec<String> = params.adapters.keys().cloned().collect();
    let candidate_count = if let Some(store) = active_store {
        store.export_output(
            params.output_dir,
            params.date,
            &scanned_tools,
            params.source_roots,
            &skipped,
            session_count,
            message_count,
            filtered_count,
            params.agentic_os_index,
        )?;
        store.list_candidates_for_date(params.date)?.len()
    } else {
        write_output(WriteOutputParams {
            output_dir: params.output_dir,
            date: params.date,
            candidates: Some(&candidates),
            stored_candidates: None,
            workspaces: &workspaces,
            scanned_tools: &scanned_tools,
            source_roots: params.source_roots,
            skipped: &skipped,
            session_count,
            message_count,
            filtered_count,
            dry_run: params.dry_run,
            agentic_os_index: params.agentic_os_index,
            redact_exports: true,
        })?;
        candidates.len()
    };

    Ok(PipelineResult {
        session_count,
        candidate_count,
    })
}

fn matches_workspace(
    record: &SessionRecord,
    resolved_ws: &WorkspaceIdentity,
    workspace_filter: &Path,
) -> bool {
    let record_cwd = record.cwd.as_deref().map(resolve_non_strict);
    record_cwd.as_deref() == Some(workspace_filter) || resolved_ws.canonical_path == workspace_filter
}

fn extract_llm_candidates(
    record: &SessionRecord,
    workspace: &WorkspaceIdentity,
    llm_backend: Option<&dyn LlmExtractBackend>,
) -> anyhow::Result<Vec<MemoryCandidate>> {
    let Some(backend) = llm_backend else {
        return Ok(Vec::new());
    };
    let messages: Vec<_> = record
        .messages
        .iter()
        .filter(|m| !is_noise(m))
        .cloned()
        .collect();
    if messages.is_empty() {
        return Ok(Vec::new());
    }
    let items = backend
        .extract(&messages, &workspace.workspace_id)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(items_to_candidates(&items, &messages, &workspace.workspace_id))
}

fn attach_agent_metadata(
    candidates: Vec<MemoryCandidate>,
    resolver: Option<&AgentMetadataResolver>,
) -> Vec<MemoryCandidate> {
    let Some(resolver) = resolver else {
        return candidates;
    };
    candidates
        .into_iter()
        .map(|mut candidate| {
            if candidate.evidence.tool == "claude" {
                if let Some(meta) = resolver.metadata_for(candidate.observed_at) {
                    candidate.agent_metadata = Some(meta);
                }
            }
            candidate
        })
        .collect()
}

type CachedWorkspace = (String, PathBuf, Option<PathBuf>, Option<PathBuf>);

fn resolve_workspace_cached(
    record: &SessionRecord,
    cache: &mut HashMap<PathBuf, CachedWorkspace>,
) -> WorkspaceIdentity {
    let key = record
        .cwd
        .clone()
        .or_else(|| record.source_path.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    if let Some((workspace_id, canonical_path, repo_root, opened_cwd)) = cache.get(&key) {
        return WorkspaceIdentity {
            workspace_id: workspace_id.clone(),
            canonical_path: canonical_path.clone(),
            repo_root: repo_root.clone(),
            opened_cwd: opened_cwd.clone(),
            tool_workspace_id: record.tool_workspace_id.clone(),
        };
    }
    let resolved = resolve_workspace(record);
    let id = if resolved.workspace_id.is_empty() {
        workspace_id_for(&resolved.canonical_path)
    } else {
        resolved.workspace_id.clone()
    };
    cache.insert(
        key,
        (
            id.clone(),
            resolved.canonical_path.clone(),
            resolved.repo_root.clone(),
            resolved.opened_cwd.clone(),
        ),
    );
    WorkspaceIdentity {
        workspace_id: id,
        canonical_path: resolved.canonical_path,
        repo_root: resolved.repo_root,
        opened_cwd: resolved.opened_cwd,
        tool_workspace_id: record.tool_workspace_id.clone(),
    }
}

fn has_other_roots(adapter: &dyn PipelineAdapter, source_root: &Path) -> bool {
    adapter
        .source_homes()
        .iter()
        .any(|home| home.root != source_root && home.root.exists())
}
