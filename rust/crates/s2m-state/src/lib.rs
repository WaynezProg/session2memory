//! Persistent SQLite state, source registry, pipeline, review, writer, worklog,
//! distill/validate/solidify, sync, handoff, hook, and setup contracts for `session2memory`.

pub mod distill;
pub mod handoff;
pub mod handoff_find;
pub mod hook_install;
pub mod memory_entries;
pub mod memory_lifecycle;
pub mod migrate;
pub mod opencode_plugin;
pub mod pipeline;
pub mod review;
pub mod review_bulk;
pub mod review_conflicts;
pub mod session_start;
pub mod setup;
pub mod solidify;
pub mod sources;
pub mod store;
pub mod sync_back;
pub mod timestamps;
pub mod validate;
pub mod worklog;
pub mod writer;

use std::path::Path;

pub use s2m_core::models::{PipelineAdapter, SessionReader};
pub use sources::{
    message_locator, ObservationReason, ResolvedEvidence, SourceLocation, SourceObservation,
    SourceRegistry, SourceRegistryError,
};
pub use store::{
    MemoryEntryRow, SourceFileRow, StateStore, StateStoreError, StoredCandidate, SyncTargetRow,
    SCHEMA_SQL,
};

pub(crate) fn state_store_or_none(output_dir: &Path) -> Result<Option<StateStore>, StateStoreError> {
    let db_path = output_dir.join("session2memory.db");
    if !db_path.exists() {
        return Ok(None);
    }
    StateStore::open(&db_path, Some(output_dir)).map(Some)
}
