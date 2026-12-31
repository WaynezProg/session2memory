//! Core data contracts, filtering, redaction, extraction, and metadata utilities
//! shared across all `session2memory` crates.

pub mod agent_metadata;
pub mod agentic_os_index;
pub mod envfile;
pub mod evidence_index;
pub mod extraction;
pub mod filtering;
pub mod fingerprint;
pub mod ids;
pub mod llm_extract;
pub mod llm_extract_mock;
pub mod models;
pub mod redaction;
pub mod review_normalize;
pub mod secrets;
pub mod workspace;

pub mod state {
    pub use crate::fingerprint;
    pub use crate::ids;
}

pub use models::{
    digest_text, expand_user, path_to_posix, truncate_bytes_safe, truncate_chars, AgentMetadata,
    EvidencePointer, ExtractionSource, MemoryCandidate, MemoryKind, PipelineAdapter, Role,
    SessionMessage, SessionReader, SessionRecord, SourceHome, WorkspaceIdentity,
};
