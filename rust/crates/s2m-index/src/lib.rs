//! Memory-mapped vector and search index sidecar for `session2memory`.

pub mod s2mi;
pub mod s2mv;
pub mod stats;

pub use s2mi::{
    build_search_index, search_index_path, search_tokens, MmapSearchIndex, SearchIndexBuildInfo,
    SearchIndexHit,
};
pub use s2mv::{
    build_vector_index, model_slug, quantize_i8, vector_index_path, MmapVectorIndex,
    VectorCandidate, VectorIndexBuildInfo,
};
pub use stats::{
    drop_stats_sql, install_and_rebuild_stats, read_fast_counts, read_rev, StatsSnapshot,
    AUTO_STATS_TABLE_SQL, PENDING_V2_INDEX_SQL, SEARCH_REV_KEY, STATS_KEYS, VECTORS_REV_KEY,
};
