//! Meaning-based search over distilled memory and session summaries.
//!
//! Vectors are stored as raw IEEE 754 little-endian `f32` BLOBs (100% compatible with
//! Python's `array("f").tobytes()`). During search, rows are streamed directly from
//! SQLite and dot-produced in place without cloning unused vectors.

use std::collections::{HashMap, HashSet};
use std::env;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Result};
use s2m_core::models::truncate_chars;
use s2m_index::s2mi::{build_search_index, search_index_path};
use s2m_index::s2mv::{build_vector_index, vector_index_path, MmapVectorIndex};
use s2m_index::stats::{read_rev, SEARCH_REV_KEY, VECTORS_REV_KEY};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::scope::{Reader, Scope};
use crate::store::{is_memory, readable_scopes, search_tokens, AutoStore, SearchHit, ACTIVE};

pub const EMBED_MODEL_ENV: &str = "SESSION2MEMORY_EMBED_MODEL";
pub const RERANK_MODEL_ENV: &str = "SESSION2MEMORY_RERANK_MODEL";
pub const MODEL_CACHE_ENV: &str = "SESSION2MEMORY_MODEL_CACHE";

pub const RERANK_API_URL_ENV: &str = "SESSION2MEMORY_RERANK_API_URL";
pub const RERANK_API_KEY_ENV: &str = "SESSION2MEMORY_RERANK_API_KEY";
pub const RERANK_API_MODEL_ENV: &str = "SESSION2MEMORY_RERANK_API_MODEL";
pub const RERANK_API_TIMEOUT_ENV: &str = "SESSION2MEMORY_RERANK_API_TIMEOUT";
pub const DEFAULT_RERANK_API_TIMEOUT: f64 = 5.0;

pub const EMBED_API_URL_ENV: &str = "SESSION2MEMORY_EMBED_API_URL";
pub const EMBED_API_KEY_ENV: &str = "SESSION2MEMORY_EMBED_API_KEY";
pub const EMBED_API_MODEL_ENV: &str = "SESSION2MEMORY_EMBED_API_MODEL";
pub const EMBED_API_TIMEOUT_ENV: &str = "SESSION2MEMORY_EMBED_API_TIMEOUT";
pub const DEFAULT_EMBED_API_MODEL: &str = "text-embedding-3-small";
pub const DEFAULT_EMBED_API_TIMEOUT: f64 = 30.0;

pub const EMBED_API_RETRIES: usize = 6;
pub const EMBED_API_BATCH: usize = 128;
pub const EMBED_CONCURRENCY_ENV: &str = "SESSION2MEMORY_EMBED_CONCURRENCY";
pub const DEFAULT_EMBED_CONCURRENCY: usize = 4;
pub const MAX_API_EMBED_CONCURRENCY: usize = 32;
pub const RETRIED_STATUS: &[u16] = &[429, 500, 502, 503, 504];

/// Default HTTP embedding concurrency read from `SESSION2MEMORY_EMBED_CONCURRENCY` (clamped >= 1).
pub fn default_embed_concurrency() -> usize {
    env::var(EMBED_CONCURRENCY_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_EMBED_CONCURRENCY)
        .max(1)
}

pub const DEFAULT_MODEL_CACHE: &str = "~/.cache/session2memory/models";
pub const DEFAULT_EMBED_MODEL: &str = "intfloat/multilingual-e5-large";
pub const DEFAULT_RERANK_MODEL: &str = "BAAI/bge-reranker-v2-m3-int8";

pub const DOCUMENT_CHARS: usize = 1000;
pub const RERANK_POOL: usize = 20;
pub const RERANK_CHARS: usize = 400;
pub const KEYWORD_SLOTS: usize = 5;
pub const FRESH_MEMORIES: usize = 8;

/// `(document_prefix, query_prefix)` required by models trained with asymmetric prefixes.
pub fn task_prefixes(model: &str) -> (&'static str, &'static str) {
    let lowered = model.to_lowercase();
    if lowered.contains("e5") {
        ("passage: ", "query: ")
    } else if lowered.contains("nomic-embed") {
        ("search_document: ", "search_query: ")
    } else {
        ("", "")
    }
}

pub trait Embedder: Send + Sync {
    fn model(&self) -> &str;
    fn batch_size(&self) -> usize {
        32
    }
    fn max_concurrency(&self) -> usize {
        1
    }
    fn set_retries(&mut self, _retries: usize) {}
    fn embed(&self, texts: &[String], query: bool) -> Result<Vec<Vec<f32>>>;
}

pub trait Reranker: Send + Sync {
    fn score(&self, query: &str, texts: &[String]) -> Result<Vec<f64>>;
    fn last_failure(&self) -> Option<&str> {
        None
    }
}

/// Encode `f32` slice as IEEE 754 little-endian bytes (matches Python `array("f").tobytes()`).
pub fn encode_f32_le(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(std::mem::size_of_val(vec));
    for &x in vec {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decode IEEE 754 little-endian bytes into `Vec<f32>`. Returns `None` if length is not a multiple of 4.
pub fn decode_f32_le(blob: &[u8]) -> Option<Vec<f32>> {
    if !blob.len().is_multiple_of(4) {
        return None;
    }
    let (chunks, _) = blob.as_chunks::<4>();
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        out.push(f32::from_le_bytes(*chunk));
    }
    Some(out)
}

/// Normalize a vector to unit length in `f32` (zero vectors remain zero, norm=1.0 guard).
pub fn normalise_f32(vector: &[f32]) -> Vec<f32> {
    let sum_sq: f64 = vector.iter().map(|&x| (x as f64) * (x as f64)).sum();
    let norm = sum_sq.sqrt();
    let denom = if norm == 0.0 || !norm.is_finite() {
        1.0
    } else {
        norm
    };
    vector.iter().map(|&x| (x as f64 / denom) as f32).collect()
}

/// Zero-allocation dot product between normalized query vector and raw LE `f32` BLOB slice.
/// Uses 4-wide unrolled accumulators for clean auto-vectorization on Apple Silicon / x86_64.
pub fn cosine_dot_blob(query: &[f32], blob: &[u8]) -> Option<f32> {
    let expected_bytes = query.len().checked_mul(4)?;
    if blob.len() != expected_bytes {
        return None;
    }
    let (mut acc0, mut acc1, mut acc2, mut acc3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let (q_chunks, q_rem) = query.as_chunks::<4>();
    let (b_chunks, b_rem) = blob.as_chunks::<16>();

    for (qc, bc) in q_chunks.iter().zip(b_chunks.iter()) {
        let v0 = f32::from_le_bytes([bc[0], bc[1], bc[2], bc[3]]);
        let v1 = f32::from_le_bytes([bc[4], bc[5], bc[6], bc[7]]);
        let v2 = f32::from_le_bytes([bc[8], bc[9], bc[10], bc[11]]);
        let v3 = f32::from_le_bytes([bc[12], bc[13], bc[14], bc[15]]);
        acc0 += qc[0] * v0;
        acc1 += qc[1] * v1;
        acc2 += qc[2] * v2;
        acc3 += qc[3] * v3;
    }
    let mut sum = (acc0 + acc1) + (acc2 + acc3);
    let (b_rem_chunks, _) = b_rem.as_chunks::<4>();
    for (&qv, bc) in q_rem.iter().zip(b_rem_chunks.iter()) {
        let vv = f32::from_le_bytes(*bc);
        sum += qv * vv;
    }
    Some(sum)
}

fn text_digest(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let full = hex::encode(hasher.finalize());
    truncate_chars(&full, 16).to_string()
}

fn document_text(text: &str) -> String {
    truncate_chars(text, DOCUMENT_CHARS).to_string()
}

/// Validate that an API URL uses `https`, or `http` only for loopback hosts.
pub fn validate_service_url(raw_url: &str, variable: &str) -> Result<String> {
    let parsed = Url::parse(raw_url)
        .map_err(|e| anyhow!("{variable} is not a valid URL: {e}"))?;
    let scheme = parsed.scheme();
    let host = parsed.host_str().unwrap_or("");
    let local = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
    if scheme != "https" && !(scheme == "http" && local) {
        return Err(anyhow!(
            "{variable} must be an https URL (http only for localhost)"
        ));
    }
    Ok(raw_url.to_string())
}

fn post_json_with_status(
    agent: &ureq::Agent,
    url: &str,
    key: &str,
    body: &Value,
) -> Result<Value, (Option<u16>, Option<String>, String)> {
    let mut req = agent
        .post(url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json");
    if !key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {key}"));
    }
    match req.send_json(body) {
        Ok(resp) => resp
            .into_json::<Value>()
            .map_err(|e| (None, None, format!("invalid JSON response: {e}"))),
        Err(ureq::Error::Status(code, resp)) => {
            let retry_after = resp.header("Retry-After").map(str::to_string);
            let msg = format!("HTTP {code}");
            Err((Some(code), retry_after, msg))
        }
        Err(ureq::Error::Transport(t)) => Err((None, None, t.to_string())),
    }
}

/// OpenAI-compatible HTTP embeddings client (`POST {"model", "input"}`).
pub struct ApiEmbedder {
    url: String,
    key: String,
    model_name: String,
    agent: ureq::Agent,
    batch_size: usize,
    retries: usize,
}

impl ApiEmbedder {
    pub fn new(url: &str, key: &str, model: &str, timeout_secs: f64) -> Result<Self> {
        let validated = validate_service_url(url, EMBED_API_URL_ENV)?;
        let timeout = Duration::from_secs_f64(timeout_secs.max(0.1));
        let agent = ureq::AgentBuilder::new()
            .timeout(timeout)
            .build();
        Ok(Self {
            url: validated,
            key: key.to_string(),
            model_name: model.to_string(),
            agent,
            batch_size: EMBED_API_BATCH,
            retries: 0,
        })
    }

    fn ask(&self, texts: &[String]) -> Result<Value> {
        let body = json!({
            "model": self.model_name,
            "input": texts,
        });
        for attempt in 0..=self.retries {
            match post_json_with_status(&self.agent, &self.url, &self.key, &body) {
                Ok(val) => return Ok(val),
                Err((Some(code), retry_after, msg))
                    if RETRIED_STATUS.contains(&code) && attempt < self.retries =>
                {
                    let wait = retry_after
                        .as_deref()
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or_else(|| 2.0f64.powi(attempt as i32))
                        .clamp(0.0, 60.0);
                    thread::sleep(Duration::from_secs_f64(wait));
                    let _ = msg;
                }
                Err((_, _, msg)) => return Err(anyhow!("embeddings API error: {msg}")),
            }
        }
        Err(anyhow!("embeddings API retries exhausted"))
    }
}

impl Embedder for ApiEmbedder {
    fn model(&self) -> &str {
        &self.model_name
    }

    fn batch_size(&self) -> usize {
        self.batch_size
    }

    fn max_concurrency(&self) -> usize {
        // Explicit `--embed-concurrency` controls runtime parallelism; don't silently
        // clamp it to the env default (e.g. 4).
        MAX_API_EMBED_CONCURRENCY
    }

    fn set_retries(&mut self, retries: usize) {
        self.retries = retries;
    }

    fn embed(&self, texts: &[String], _query: bool) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let payload = self.ask(texts)?;
        let data = payload
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("embeddings service reply has no data list"))?;
        let mut by_index: HashMap<usize, Vec<f32>> = HashMap::with_capacity(data.len());
        for item in data {
            let idx = item
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("embeddings item missing index"))? as usize;
            let arr = item
                .get("embedding")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("embeddings item missing embedding array"))?;
            let vec: Vec<f32> = arr
                .iter()
                .filter_map(Value::as_f64)
                .map(|x| x as f32)
                .collect();
            by_index.insert(idx, vec);
        }
        if by_index.len() != texts.len() {
            return Err(anyhow!("embeddings service did not embed every text"));
        }
        let mut out = Vec::with_capacity(texts.len());
        for i in 0..texts.len() {
            out.push(
                by_index
                    .remove(&i)
                    .ok_or_else(|| anyhow!("embeddings service skipped index {i}"))?,
            );
        }
        Ok(out)
    }
}

/// Cohere/Jina/Voyage-compatible HTTP rerank client (`POST {"query", "documents", "model"?}`).
pub struct ApiReranker {
    url: String,
    key: String,
    model_name: String,
    agent: ureq::Agent,
}

impl ApiReranker {
    pub fn new(url: &str, key: &str, model: &str, timeout_secs: f64) -> Result<Self> {
        let validated = validate_service_url(url, RERANK_API_URL_ENV)?;
        let timeout = Duration::from_secs_f64(timeout_secs.max(0.1));
        let agent = ureq::AgentBuilder::new()
            .timeout(timeout)
            .build();
        Ok(Self {
            url: validated,
            key: key.to_string(),
            model_name: model.to_string(),
            agent,
        })
    }
}

impl Reranker for ApiReranker {
    fn score(&self, query: &str, texts: &[String]) -> Result<Vec<f64>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut body = json!({
            "query": query,
            "documents": texts,
        });
        if !self.model_name.is_empty() {
            if let Some(map) = body.as_object_mut() {
                map.insert("model".to_string(), json!(self.model_name));
            }
        }
        let payload = post_json_with_status(&self.agent, &self.url, &self.key, &body)
            .map_err(|(_, _, msg)| anyhow!("rerank API error: {msg}"))?;
        let results = payload
            .get("results")
            .or_else(|| payload.get("data"))
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("rerank service reply has no result list"))?;
        let mut by_index: HashMap<usize, f64> = HashMap::with_capacity(results.len());
        for item in results {
            let idx = item
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("rerank item missing index"))? as usize;
            let score = item
                .get("relevance_score")
                .and_then(Value::as_f64)
                .ok_or_else(|| anyhow!("rerank item missing relevance_score"))?;
            by_index.insert(idx, score);
        }
        if by_index.len() != texts.len() {
            return Err(anyhow!("rerank service did not score every candidate"));
        }
        let mut out = Vec::with_capacity(texts.len());
        for i in 0..texts.len() {
            out.push(
                *by_index
                    .get(&i)
                    .ok_or_else(|| anyhow!("rerank service skipped index {i}"))?,
            );
        }
        Ok(out)
    }
}

pub fn embed_model_name(env_map: &HashMap<String, String>) -> String {
    let url = env_map
        .get(EMBED_API_URL_ENV)
        .map(|s| s.trim())
        .unwrap_or("");
    if !url.is_empty() {
        env_map
            .get(EMBED_API_MODEL_ENV)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_EMBED_API_MODEL)
            .to_string()
    } else {
        env_map
            .get(EMBED_MODEL_ENV)
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or(DEFAULT_EMBED_MODEL)
            .to_string()
    }
}

pub fn embed_model_name_from_env() -> String {
    let url = env::var(EMBED_API_URL_ENV).unwrap_or_default();
    if !url.trim().is_empty() {
        env::var(EMBED_API_MODEL_ENV)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_EMBED_API_MODEL.to_string())
    } else {
        env::var(EMBED_MODEL_ENV)
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_EMBED_MODEL.to_string())
    }
}

/// Load the configured HTTP embeddings client if `SESSION2MEMORY_EMBED_API_URL` is set.
pub fn load_embedder(model: Option<&str>) -> Result<Option<Box<dyn Embedder>>> {
    let url = env::var(EMBED_API_URL_ENV).unwrap_or_default();
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let key = env::var(EMBED_API_KEY_ENV).unwrap_or_default();
    let model_name = model
        .map(str::to_string)
        .unwrap_or_else(embed_model_name_from_env);
    let timeout = env::var(EMBED_API_TIMEOUT_ENV)
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(DEFAULT_EMBED_API_TIMEOUT);
    Ok(Some(Box::new(ApiEmbedder::new(
        trimmed,
        key.trim(),
        &model_name,
        timeout,
    )?)))
}

/// Load the configured HTTP reranker client if `SESSION2MEMORY_RERANK_API_URL` is set,
/// otherwise try loading a cached local ONNX cross-encoder via dynamic `ort`.
pub fn load_reranker(model: Option<&str>) -> Result<Option<Box<dyn Reranker>>> {
    let url = env::var(RERANK_API_URL_ENV).unwrap_or_default();
    let trimmed = url.trim();
    if !trimmed.is_empty() {
        let key = env::var(RERANK_API_KEY_ENV).unwrap_or_default();
        let model_name = model
            .map(str::to_string)
            .or_else(|| env::var(RERANK_API_MODEL_ENV).ok())
            .unwrap_or_default();
        let timeout = env::var(RERANK_API_TIMEOUT_ENV)
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(DEFAULT_RERANK_API_TIMEOUT);
        return Ok(Some(Box::new(ApiReranker::new(
            trimmed,
            key.trim(),
            model_name.trim(),
            timeout,
        )?)));
    }
    if let Some(local) = crate::local_rerank::LocalOnnxReranker::try_load(model)? {
        return Ok(Some(Box::new(local)));
    }
    Ok(None)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbedReport {
    pub model: String,
    pub embedded: usize,
    pub unchanged: usize,
    pub removed: usize,
}

/// Give every searchable row a current normalized `f32` LE vector; drop stale vectors.
pub fn embed_pending(
    store: &mut AutoStore,
    embedder: &mut dyn Embedder,
) -> Result<EmbedReport> {
    embed_pending_with_concurrency(store, embedder, 1)
}

/// Concurrent version of `embed_pending`: dispatches waves of up to `concurrency`
/// batches via `std::thread::scope`, normalizes & encodes `f32` LE in parallel, and
/// commits each wave to SQLite in ONE batched `put_vectors` transaction.
pub fn embed_pending_with_concurrency(
    store: &mut AutoStore,
    embedder: &mut dyn Embedder,
    concurrency: usize,
) -> Result<EmbedReport> {
    let model = embedder.model().to_string();
    let mut report = EmbedReport {
        model: model.clone(),
        ..Default::default()
    };
    let batch = embedder.batch_size().max(1);
    let eff = concurrency.min(embedder.max_concurrency().max(1)).max(1);
    embedder.set_retries(EMBED_API_RETRIES);

    let rows: HashMap<String, String> = store
        .search_rows(None, Reader::Coding)?
        .into_iter()
        .map(|h| (h.reference, document_text(&h.text)))
        .collect();
    let known = store.vector_digests(&model)?;
    let mut todo: Vec<(String, String, String)> = Vec::new();
    for (reference, doc) in &rows {
        let dig = text_digest(doc);
        if known.get(reference) != Some(&dig) {
            todo.push((reference.clone(), doc.clone(), dig));
        }
    }
    todo.sort_by(|a, b| a.0.cmp(&b.0));
    report.unchanged = rows.len() - todo.len();

    let chunks: Vec<&[(String, String, String)]> = todo.chunks(batch).collect();
    let mut c_idx = 0usize;
    while c_idx < chunks.len() {
        let take = eff.min(chunks.len() - c_idx);
        let wave = &chunks[c_idx..c_idx + take];
        c_idx += take;

        type VectorRow = (String, String, Vec<u8>);
        let wave_items: Vec<VectorRow> = if wave.len() == 1 {
            let chunk = wave[0];
            let texts: Vec<String> = chunk.iter().map(|(_, t, _)| t.clone()).collect();
            let vectors = embedder.embed(&texts, false)?;
            if vectors.len() != chunk.len() {
                return Err(anyhow!("embedder returned wrong vector count"));
            }
            chunk
                .iter()
                .zip(vectors)
                .map(|((reference, _, dig), vec)| {
                    let norm = normalise_f32(&vec);
                    (reference.clone(), dig.clone(), encode_f32_le(&norm))
                })
                .collect()
        } else {
            let emb_ref: &dyn Embedder = embedder;
            let wave_results: Vec<Result<Vec<VectorRow>>> = thread::scope(|scope| {
                let handles: Vec<_> = wave
                    .iter()
                    .map(|chunk| {
                        scope.spawn(move || -> Result<Vec<VectorRow>> {
                            let texts: Vec<String> =
                                chunk.iter().map(|(_, t, _)| t.clone()).collect();
                            let vectors = emb_ref.embed(&texts, false)?;
                            if vectors.len() != chunk.len() {
                                return Err(anyhow!("embedder returned wrong vector count"));
                            }
                            Ok(chunk
                                .iter()
                                .zip(vectors)
                                .map(|((reference, _, dig), vec)| {
                                    let norm = normalise_f32(&vec);
                                    (reference.clone(), dig.clone(), encode_f32_le(&norm))
                                })
                                .collect())
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| match h.join() {
                        Ok(res) => res,
                        Err(_) => Err(anyhow!("embedding worker thread panicked")),
                    })
                    .collect()
            });
            let mut merged = Vec::new();
            for res in wave_results {
                merged.extend(res?);
            }
            merged
        };

        store.put_vectors(&model, &wave_items)?;
        report.embedded += wave_items.len();
    }

    let keep: HashSet<String> = rows.into_keys().collect();
    report.removed = store.drop_vectors(&model, &keep)?;
    Ok(report)
}

/// Remove duplicate session summaries whose text already appeared earlier.
pub fn without_repeats(refs: &[String], rows: &HashMap<String, SearchHit>) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut kept = Vec::with_capacity(refs.len());
    for reference in refs {
        if let Some(hit) = rows.get(reference) {
            if !is_memory(&hit.kind) && !seen.insert(hit.text.as_str()) {
                continue;
            }
            kept.push(reference.clone());
        }
    }
    kept
}

/// Interleave memory and session summaries in turn, preserving each kind's internal order.
/// Memory always takes the first slot of each pair (commit `a1c949c`).
pub fn alternating(refs: &[String], rows: &HashMap<String, SearchHit>) -> Vec<String> {
    let memories: Vec<String> = refs
        .iter()
        .filter(|r| rows.get(*r).is_some_and(|h| is_memory(&h.kind)))
        .cloned()
        .collect();
    let sessions: Vec<String> = refs
        .iter()
        .filter(|r| rows.get(*r).is_some_and(|h| !is_memory(&h.kind)))
        .cloned()
        .collect();
    let max_len = memories.len().max(sessions.len());
    let mut mixed = Vec::with_capacity(memories.len() + sessions.len());
    for i in 0..max_len {
        if let Some(m) = memories.get(i) {
            mixed.push(m.clone());
        }
        if let Some(s) = sessions.get(i) {
            mixed.push(s.clone());
        }
    }
    mixed
}

fn fresh_memories(query: &str, unembedded: &[&SearchHit]) -> Vec<String> {
    let tokens = search_tokens(query);
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut shared: Vec<(usize, &str)> = Vec::new();
    for hit in unembedded {
        if !is_memory(&hit.kind) {
            continue;
        }
        let lowered = hit.text.to_lowercase();
        let count = tokens
            .iter()
            .filter(|t| lowered.contains(t.as_str()))
            .count();
        if count > 0 {
            shared.push((count, hit.reference.as_str()));
        }
    }
    shared.sort_by_key(|a| std::cmp::Reverse(a.0));
    shared
        .into_iter()
        .take(FRESH_MEMORIES)
        .map(|(_, r)| r.to_string())
        .collect()
}

/// Fetch `SearchHit` rows for a specific list of `ref`s (memories or sessions) respecting
/// `project` and `reader` scope.
fn fetch_hits_for_refs(
    store: &AutoStore,
    refs: &[String],
    project: Option<&str>,
    reader: Reader,
) -> Result<HashMap<String, SearchHit>> {
    let mut out = HashMap::with_capacity(refs.len());
    if refs.is_empty() {
        return Ok(out);
    }
    let scopes = readable_scopes(reader);
    let scope_marks = vec!["?"; scopes.len()].join(",");
    for chunk in refs.chunks(200) {
        let ref_marks = vec!["?"; chunk.len()].join(",");
        let mut mem_sql = format!(
            "SELECT 'memory:' || kind, memory_id, project, text \
             FROM auto_memories WHERE status=? AND scope IN ({scope_marks}) \
             AND memory_id IN ({ref_marks})"
        );
        let mut mem_args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(ACTIVE.into())];
        for s in scopes {
            mem_args.push(rusqlite::types::Value::Text((*s).into()));
        }
        for r in chunk {
            mem_args.push(rusqlite::types::Value::Text(r.clone()));
        }
        if let Some(proj) = project {
            mem_sql.push_str(" AND project=?");
            mem_args.push(rusqlite::types::Value::Text(proj.to_string()));
        }
        let mut stmt = store.connection().prepare(&mem_sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(mem_args), |row| {
            let proj: Option<String> = row.get(2)?;
            Ok(SearchHit {
                kind: row.get(0)?,
                reference: row.get(1)?,
                project: proj.filter(|p| !p.is_empty()),
                text: row.get(3)?,
            })
        })?;
        for r in rows {
            let hit = r?;
            out.insert(hit.reference.clone(), hit);
        }

        let mut ses_sql = format!(
            "SELECT 'session', source_key, project, COALESCE(title, '') || '｜' || summary \
             FROM auto_sessions WHERE summary IS NOT NULL AND scope IN ({scope_marks}) \
             AND source_key IN ({ref_marks})"
        );
        let mut ses_args: Vec<rusqlite::types::Value> = scopes
            .iter()
            .map(|s| rusqlite::types::Value::Text((*s).into()))
            .collect();
        for r in chunk {
            ses_args.push(rusqlite::types::Value::Text(r.clone()));
        }
        if let Some(proj) = project {
            ses_sql.push_str(" AND project=?");
            ses_args.push(rusqlite::types::Value::Text(proj.to_string()));
        }
        let mut stmt = store.connection().prepare(&ses_sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(ses_args), |row| {
            let proj: Option<String> = row.get(2)?;
            Ok(SearchHit {
                kind: row.get(0)?,
                reference: row.get(1)?,
                project: proj.filter(|p| !p.is_empty()),
                text: row.get(3)?,
            })
        })?;
        for r in rows {
            let hit = r?;
            out.insert(hit.reference.clone(), hit);
        }
    }
    Ok(out)
}

fn fetch_exact_vectors(
    store: &AutoStore,
    model: &str,
    refs: &[String],
) -> Result<HashMap<String, Vec<u8>>> {
    let mut out = HashMap::with_capacity(refs.len());
    if refs.is_empty() {
        return Ok(out);
    }
    for chunk in refs.chunks(200) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT ref, vector FROM auto_vectors WHERE model=? AND ref IN ({marks})");
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(model.to_string())];
        for r in chunk {
            args.push(rusqlite::types::Value::Text(r.clone()));
        }
        let mut stmt = store.connection().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        for r in rows {
            let (k, v) = r?;
            out.insert(k, v);
        }
    }
    Ok(out)
}

fn fetch_unembedded_memories(
    store: &AutoStore,
    model: &str,
    project: Option<&str>,
    reader: Reader,
) -> Result<Vec<SearchHit>> {
    let scopes = readable_scopes(reader);
    let marks = vec!["?"; scopes.len()].join(",");
    let mut sql = format!(
        "SELECT 'memory:' || m.kind, m.memory_id, m.project, m.text \
         FROM auto_memories m WHERE m.status=? AND m.scope IN ({marks}) \
         AND NOT EXISTS (SELECT 1 FROM auto_vectors v WHERE v.model=? AND v.ref=m.memory_id)"
    );
    let mut args: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(ACTIVE.into())];
    for s in scopes {
        args.push(rusqlite::types::Value::Text((*s).into()));
    }
    args.push(rusqlite::types::Value::Text(model.to_string()));
    if let Some(proj) = project {
        sql.push_str(" AND m.project=?");
        args.push(rusqlite::types::Value::Text(proj.to_string()));
    }
    let mut stmt = store.connection().prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
        let proj: Option<String> = row.get(2)?;
        Ok(SearchHit {
            kind: row.get(0)?,
            reference: row.get(1)?,
            project: proj.filter(|p| !p.is_empty()),
            text: row.get(3)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

/// Rebuild sidecar indexes (`search.s2mi` and existing `vectors.*.s2mv`) if and only if
/// they already exist under `<store_dir>/index/` and `auto_stats` revs are available.
pub fn refresh_existing_sidecars(store: &AutoStore) -> Result<()> {
    let Some(dir) = store.store_dir() else {
        return Ok(());
    };
    let s2mi_path = search_index_path(dir);
    if s2mi_path.is_file() {
        if let Some(rev) = read_rev(store.connection(), SEARCH_REV_KEY).ok().flatten() {
            let _ = build_search_index(store.connection(), dir, rev)?;
        }
    }
    if let Some(rev) = read_rev(store.connection(), VECTORS_REV_KEY).ok().flatten() {
        let models: Vec<String> = store
            .connection()
            .prepare("SELECT DISTINCT model FROM auto_vectors ORDER BY model")
            .and_then(|mut s| {
                let rows = s.query_map([], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default();
        for model in models {
            if vector_index_path(dir, &model).is_file() {
                let _ = build_vector_index(store.connection(), dir, &model, rev)?;
            }
        }
    }
    Ok(())
}

/// Meaning-based search over active memories and session summaries.
/// Uses the mmap `i8` quantized `.s2mv` sidecar index with exact `f32` reranking when
/// `vectors_rev` is fresh; falls back seamlessly to streaming SQLite `visit_vectors`.
#[allow(clippy::too_many_arguments)]
pub fn semantic_search(
    store: &AutoStore,
    query: &str,
    embedder: &dyn Embedder,
    reranker: Option<&dyn Reranker>,
    project: Option<&str>,
    reader: Reader,
    limit: usize,
    pool: usize,
) -> Result<Option<Vec<SearchHit>>> {
    semantic_search_with_index(
        store, query, embedder, reranker, project, reader, limit, pool, None,
    )
}

/// Same as `semantic_search`, optionally reusing a pre-loaded `MmapVectorIndex` (for `auto serve`).
#[allow(clippy::too_many_arguments)]
pub fn semantic_search_with_index(
    store: &AutoStore,
    query: &str,
    embedder: &dyn Embedder,
    reranker: Option<&dyn Reranker>,
    project: Option<&str>,
    reader: Reader,
    limit: usize,
    pool: usize,
    cached_index: Option<&MmapVectorIndex>,
) -> Result<Option<Vec<SearchHit>>> {
    semantic_search_with_engines(
        store,
        query,
        embedder,
        reranker,
        project,
        reader,
        limit,
        pool,
        cached_index,
        None,
    )
}

/// Same as `semantic_search`, optionally reusing both a cached `MmapVectorIndex` and
/// a warm `Reranker` (e.g. `LocalOnnxReranker` with idle TTL in `auto serve`).
#[allow(clippy::too_many_arguments)]
pub fn semantic_search_with_engines(
    store: &AutoStore,
    query: &str,
    embedder: &dyn Embedder,
    reranker: Option<&dyn Reranker>,
    project: Option<&str>,
    reader: Reader,
    limit: usize,
    pool: usize,
    cached_index: Option<&MmapVectorIndex>,
    cached_reranker: Option<&dyn Reranker>,
) -> Result<Option<Vec<SearchHit>>> {
    let reranker = reranker.or(cached_reranker);
    if query.trim().is_empty() || limit == 0 {
        return Ok(Some(Vec::new()));
    }

    // Attempt mmap `s2mv` fast path when `vectors_rev` matches.
    let expected_rev = read_rev(store.connection(), VECTORS_REV_KEY).ok().flatten();
    let owned_mmap: Option<MmapVectorIndex> = match (cached_index, expected_rev, store.store_dir()) {
        (Some(idx), Some(rev), _) if idx.vectors_rev() == rev => None,
        (_, Some(rev), Some(dir)) => {
            MmapVectorIndex::open_if_fresh(&vector_index_path(dir, embedder.model()), rev)
        }
        _ => None,
    };
    let mmap_idx: Option<&MmapVectorIndex> = match (cached_index, expected_rev) {
        (Some(idx), Some(rev)) if idx.vectors_rev() == rev => Some(idx),
        _ => owned_mmap.as_ref(),
    };

    let mut cached_query_vec: Option<Vec<f32>> = None;

    if let Some(idx) = mmap_idx {
        if idx.count() > 0 {
            let q_vecs = embedder.embed(&[query.to_string()], true)?;
            let first = q_vecs
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("embedder returned no query vector"))?;
            let wanted = normalise_f32(&first);
            cached_query_vec = Some(wanted.clone());

            if wanted.len() == idx.dims() {
                let per_kind_k = (pool.max(limit) * 4).max(64);
                let (top_mem, top_ses) =
                    idx.search_top_k(&wanted, project, reader == Scope::Openclaw, per_kind_k);
                let mut cand_refs: Vec<String> =
                    Vec::with_capacity(top_mem.len() + top_ses.len());
                for c in top_mem.into_iter().chain(top_ses) {
                    cand_refs.push(c.reference);
                }

                let by_words: Vec<SearchHit> =
                    store.search(query, project, reader, KEYWORD_SLOTS)?;
                let mut fetch_refs = cand_refs.clone();
                for hit in &by_words {
                    if !fetch_refs.contains(&hit.reference) {
                        fetch_refs.push(hit.reference.clone());
                    }
                }

                let mut rows = fetch_hits_for_refs(store, &fetch_refs, project, reader)?;
                for hit in &by_words {
                    rows.entry(hit.reference.clone())
                        .or_insert_with(|| hit.clone());
                }

                // Exact f32 cosine rerank on only the <= 2*per_kind_k candidate refs.
                let blobs = fetch_exact_vectors(store, embedder.model(), &cand_refs)?;
                let mut similar: HashMap<String, f32> = HashMap::with_capacity(blobs.len());
                for (r, blob) in &blobs {
                    if rows.contains_key(r) {
                        if let Some(score) = cosine_dot_blob(&wanted, blob) {
                            similar.insert(r.clone(), score);
                        }
                    }
                }

                // Also embed up to FRESH_MEMORIES unembedded memories sharing words with query.
                let unembedded_mems =
                    fetch_unembedded_memories(store, embedder.model(), project, reader)?;
                let unembedded_refs: Vec<&SearchHit> = unembedded_mems.iter().collect();
                let fresh = fresh_memories(query, &unembedded_refs);
                if !fresh.is_empty() {
                    for mem in unembedded_mems {
                        if fresh.contains(&mem.reference) {
                            rows.insert(mem.reference.clone(), mem);
                        }
                    }
                    let fresh_texts: Vec<String> = fresh
                        .iter()
                        .filter_map(|r| rows.get(r).map(|h| document_text(&h.text)))
                        .collect();
                    if let Ok(made) = embedder.embed(&fresh_texts, false) {
                        for (reference, vec) in fresh.into_iter().zip(made) {
                            let norm = normalise_f32(&vec);
                            let dot: f32 =
                                wanted.iter().zip(norm.iter()).map(|(a, b)| a * b).sum();
                            similar.insert(reference, dot);
                        }
                    }
                }

                if !similar.is_empty() {
                    let word_refs: Vec<String> = by_words
                        .into_iter()
                        .map(|h| h.reference)
                        .filter(|r| rows.contains_key(r))
                        .collect();
                    return finalize_semantic_ranking(
                        query, similar, word_refs, &rows, reranker, limit, pool,
                    )
                    .map(Some);
                }
            }
        }
    }

    // Fallback: full streaming SQLite `visit_vectors`.
    let rows: HashMap<String, SearchHit> = store
        .search_rows(project, reader)?
        .into_iter()
        .map(|h| (h.reference.clone(), h))
        .collect();
    if rows.is_empty() {
        return Ok(None);
    }

    if !store.has_vectors(embedder.model(), project, reader)? {
        return Ok(None);
    }

    // Reuse query vector computed in the `s2mv` branch so we never double-embed.
    let wanted = match cached_query_vec {
        Some(v) => v,
        None => {
            let q_vecs = embedder.embed(&[query.to_string()], true)?;
            let first = q_vecs
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("embedder returned no query vector"))?;
            normalise_f32(&first)
        }
    };

    // Stream stored vectors directly from SQLite and dot in place.
    let mut similar: HashMap<String, f32> = HashMap::new();
    store.visit_vectors(embedder.model(), |reference, blob| {
        if !rows.contains_key(reference) {
            return;
        }
        if let Some(score) = cosine_dot_blob(&wanted, blob) {
            similar.insert(reference.to_string(), score);
        }
    })?;
    if similar.is_empty() {
        return Ok(None);
    }

    // Embed up to FRESH_MEMORIES unembedded memories sharing words with query.
    let unembedded: Vec<&SearchHit> = rows
        .values()
        .filter(|h| !similar.contains_key(&h.reference))
        .collect();
    let fresh = fresh_memories(query, &unembedded);
    if !fresh.is_empty() {
        let fresh_texts: Vec<String> = fresh
            .iter()
            .filter_map(|r| rows.get(r).map(|h| document_text(&h.text)))
            .collect();
        if let Ok(made) = embedder.embed(&fresh_texts, false) {
            for (reference, vec) in fresh.into_iter().zip(made) {
                let norm = normalise_f32(&vec);
                let dot: f32 = wanted.iter().zip(norm.iter()).map(|(a, b)| a * b).sum();
                similar.insert(reference, dot);
            }
        }
    }

    let by_words: Vec<String> = store
        .search(query, project, reader, KEYWORD_SLOTS)?
        .into_iter()
        .map(|h| h.reference)
        .filter(|r| rows.contains_key(r))
        .collect();

    finalize_semantic_ranking(query, similar, by_words, &rows, reranker, limit, pool).map(Some)
}

fn finalize_semantic_ranking(
    query: &str,
    similar: HashMap<String, f32>,
    by_words: Vec<String>,
    rows: &HashMap<String, SearchHit>,
    reranker: Option<&dyn Reranker>,
    limit: usize,
    pool: usize,
) -> Result<Vec<SearchHit>> {
    let size = pool.max(limit);
    let mut by_meaning: Vec<String> = similar.keys().cloned().collect();
    by_meaning.sort_by(|a, b| {
        let sa = similar.get(a).copied().unwrap_or(f32::NEG_INFINITY);
        let sb = similar.get(b).copied().unwrap_or(f32::NEG_INFINITY);
        sb.total_cmp(&sa).then_with(|| a.cmp(b))
    });

    let chosen_set: HashSet<&str> = by_words.iter().map(String::as_str).collect();
    let others: Vec<String> = without_repeats(&by_meaning, rows)
        .into_iter()
        .filter(|r| !chosen_set.contains(r.as_str()))
        .collect();
    let memories: Vec<&String> = others
        .iter()
        .filter(|r| rows.get(*r).is_some_and(|h| is_memory(&h.kind)))
        .collect();
    let sessions: Vec<&String> = others
        .iter()
        .filter(|r| rows.get(*r).is_some_and(|h| !is_memory(&h.kind)))
        .collect();

    let room = size.saturating_sub(by_words.len());
    let for_memory = memories
        .len()
        .min(room.div_ceil(2).max(room.saturating_sub(sessions.len())));
    let mut picked: HashSet<&str> = chosen_set.clone();
    for r in memories.iter().take(for_memory) {
        picked.insert(r.as_str());
    }
    for r in sessions.iter().take(room.saturating_sub(for_memory)) {
        picked.insert(r.as_str());
    }

    let mut head: Vec<String> = by_meaning
        .iter()
        .filter(|r| picked.contains(r.as_str()))
        .cloned()
        .collect();
    for r in &by_words {
        if !similar.contains_key(r) {
            head.push(r.clone());
        }
    }

    if let Some(rr) = reranker {
        if !head.is_empty() {
            let texts: Vec<String> = head
                .iter()
                .map(|r| {
                    rows.get(r)
                        .map(|h| truncate_chars(&h.text, RERANK_CHARS).to_string())
                        .unwrap_or_default()
                })
                .collect();
            let scores = rr.score(query, &texts)?;
            let mut ranked: Vec<(String, f64)> = head.into_iter().zip(scores).collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
            let ordered_refs: Vec<String> = ranked.into_iter().map(|(r, _)| r).collect();
            head = alternating(&ordered_refs, rows);
        }
    } else {
        let unranked: Vec<String> = head
            .iter()
            .filter(|r| !similar.contains_key(*r))
            .cloned()
            .collect();
        let ranked: Vec<String> = head
            .into_iter()
            .filter(|r| similar.contains_key(r))
            .collect();
        let mut combined = unranked;
        combined.extend(alternating(&ranked, rows));
        head = combined;
    }

    let listed: HashSet<String> = head.iter().cloned().collect();
    let mut ordered = head;
    for r in by_meaning {
        if !listed.contains(&r) {
            ordered.push(r);
        }
    }

    let result: Vec<SearchHit> = without_repeats(&ordered, rows)
        .into_iter()
        .take(limit)
        .filter_map(|r| rows.get(&r).cloned())
        .collect();
    Ok(result)
}
