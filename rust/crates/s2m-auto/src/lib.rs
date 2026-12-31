//! Unattended session-to-memory engine: store, scope, scan, native zstd file management,
//! curation, reconciliation, topic filing, rehoming, Markdown export, semantic search,
//! operator console JSON views, and pipeline runner.

pub mod console;
pub mod curate;
pub mod export;
pub mod files;
pub mod local_rerank;
pub mod reconcile;
pub mod rehome;
pub mod retopic;
pub mod run;
pub mod scan;
pub mod scope;
pub mod secrets;
pub mod semantic;
pub mod store;
pub mod time;

pub use console::{err_envelope, ok_envelope, Envelope};
pub use curate::{
    curate, curate_with_concurrency, default_llm_concurrency, default_runner_fn, extract_json,
    is_ephemeral_project, parse_cli_output, CurateReport, LlmReply, OwnedRunner, Runner,
    SyncRunner, DEFAULT_LLM_CONCURRENCY, LLM_CONCURRENCY_ENV,
};
pub use export::{
    bounded_threads, export, project_slug, render_project, render_session, session_path,
    ExportReport, EXPORT_MANIFEST_FILE, EXPORT_SESSION_CHUNK, THREADS_ENV,
};
pub use local_rerank::{find_onnx_dylib, resolve_reranker_model_files, LocalOnnxReranker, ORT_DYLIB_ENV};
pub use s2m_index::s2mi::MmapSearchIndex;
pub use s2m_index::s2mv::{MmapVectorIndex, VectorIndexBuildInfo};
pub use files::{
    archive_claude, compress_codex_rollouts, compress_verified, purge_holding, restore_compressed,
    sha256_file, sha256_of_decompressed, FileCopySink, FilesReport, ARCHIVE_ACTION,
    COMPRESS_ACTION,
};
pub use reconcile::{
    cross_topic_groups, reconcile, reconcile_with_concurrency, ReconcileReport,
};
pub use rehome::{rehome, RehomeReport};
pub use retopic::{
    merge_topics, refile, refile_with_concurrency, retopic, retopic_with_concurrency,
    RetopicReport,
};
pub use run::{run_auto, AutoConfig, RunHooks, SchemaInitFn, ALL_STEPS, DB_NAME, LAST_SCAN_KEY};
pub use scan::{
    build_digest, load_bad_files, merge_bad_files, read_rollout_summary, save_bad_files,
    scan_records, scan_with_provider, scan_with_provider_quarantined, scope_for, user_request,
    RolloutSummary, ScanObservation, ScanProvider, ScanRegistry, ScanReport, ScanSources,
    MAX_BAD_FILES, MAX_ERROR_PATHS, SCAN_BAD_FILES_KEY,
};
pub use scope::{forced_reader, forced_reader_lookup, openclaw_roots, plugin_session_owner, within, Reader, Scope};
pub use secrets::{scrub_secrets, scrub_secrets_default};
pub use semantic::{
    alternating, cosine_dot_blob, decode_f32_le, default_embed_concurrency, embed_model_name,
    embed_model_name_from_env, embed_pending, embed_pending_with_concurrency, encode_f32_le,
    load_embedder, load_reranker, normalise_f32, refresh_existing_sidecars, semantic_search,
    semantic_search_with_engines, semantic_search_with_index, task_prefixes, validate_service_url,
    without_repeats, ApiEmbedder, ApiReranker, EmbedReport, Embedder, Reranker,
    DEFAULT_EMBED_API_MODEL, DEFAULT_EMBED_CONCURRENCY, DEFAULT_EMBED_MODEL, DEFAULT_RERANK_MODEL,
    EMBED_API_RETRIES, EMBED_CONCURRENCY_ENV, FRESH_MEMORIES, KEYWORD_SLOTS,
    MAX_API_EMBED_CONCURRENCY, RERANK_CHARS, RERANK_POOL,
};
pub use store::{
    is_memory, memory_id_for, normalize, search_tokens, topic_name, AddMemoryInput, AutoStore,
    FileActionRow, MemoryRow, OptimizeReport, SearchHit, SessionRow, TopicRow, UpsertSessionInput,
    ACTIVE, MAX_TOPIC_DESCRIPTION_CHARS, MAX_TOPIC_NAME_CHARS, MEMORY_KINDS, PERF_INDEXES,
    PERF_INDEX_NAMES, SCHEMA,
};
pub use time::{duration_from_days, format_iso_seconds, is_moment_before, is_older_than, now_iso, parse_timestamp_utc};
