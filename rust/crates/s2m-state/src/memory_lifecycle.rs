//! Memory entry lifecycle operations (`revoke_memory`, `supersede_memory`).
//!
//! Mirrors Python's `src/session2memory/memory_lifecycle.py`.

use std::path::Path;

use s2m_core::models::path_to_posix;
use thiserror::Error;

use crate::state_store_or_none;
use crate::store::StateStore;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct MemoryLifecycleError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryLifecycleResult {
    pub memory_entry_id: String,
    pub status: String,
    pub exported_workspaces: Vec<String>,
    pub synced_targets: usize,
}

/// Open `<output_dir>/session2memory.db` if it exists; returns `Ok(None)` when absent.
pub fn open_state_store(output_dir: &Path) -> Result<Option<StateStore>, MemoryLifecycleError> {
    state_store_or_none(output_dir).map_err(|e| MemoryLifecycleError(e.to_string()))
}

pub fn revoke_memory(
    output_dir: &Path,
    memory_entry_id: &str,
) -> Result<MemoryLifecycleResult, MemoryLifecycleError> {
    let store = require_store(output_dir)?;
    let entry = store
        .get_memory_entry(memory_entry_id)
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    let Some(entry) = entry else {
        return Err(MemoryLifecycleError(format!(
            "Memory entry not found: {memory_entry_id}"
        )));
    };
    let workspace_id = entry.workspace_id;
    store
        .set_memory_status(memory_entry_id, "revoked")
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    let exported = store
        .export_memory_entries(output_dir)
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    store
        .close()
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;

    let synced = crate::sync_back::sync_recorded_targets(
        output_dir,
        std::slice::from_ref(&workspace_id),
        false,
    )
    .map_err(|e| MemoryLifecycleError(e.to_string()))?
    .len();

    Ok(MemoryLifecycleResult {
        memory_entry_id: memory_entry_id.to_string(),
        status: "revoked".to_string(),
        exported_workspaces: exported,
        synced_targets: synced,
    })
}

pub fn supersede_memory(
    output_dir: &Path,
    old_id: &str,
    new_id: &str,
) -> Result<MemoryLifecycleResult, MemoryLifecycleError> {
    let store = require_store(output_dir)?;
    let old_entry = store
        .get_memory_entry(old_id)
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    if old_entry.is_none() {
        return Err(MemoryLifecycleError(format!(
            "Memory entry not found: {old_id}"
        )));
    }
    let new_entry = store
        .get_memory_entry(new_id)
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    let Some(new_entry) = new_entry else {
        return Err(MemoryLifecycleError(format!(
            "Memory entry not found: {new_id}"
        )));
    };
    let workspace_id = new_entry.workspace_id;
    store
        .set_memory_status(old_id, "superseded")
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    store
        .set_memory_status(new_id, "active")
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    store
        .set_memory_supersedes(new_id, old_id)
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    let exported = store
        .export_memory_entries(output_dir)
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;
    store
        .close()
        .map_err(|e| MemoryLifecycleError(e.to_string()))?;

    let synced = crate::sync_back::sync_recorded_targets(
        output_dir,
        std::slice::from_ref(&workspace_id),
        false,
    )
    .map_err(|e| MemoryLifecycleError(e.to_string()))?
    .len();

    Ok(MemoryLifecycleResult {
        memory_entry_id: new_id.to_string(),
        status: "superseded".to_string(),
        exported_workspaces: exported,
        synced_targets: synced,
    })
}

fn require_store(output_dir: &Path) -> Result<StateStore, MemoryLifecycleError> {
    match open_state_store(output_dir)? {
        Some(store) => Ok(store),
        None => Err(MemoryLifecycleError(format!(
            "No state database at {}",
            path_to_posix(&output_dir.join("session2memory.db"))
        ))),
    }
}
