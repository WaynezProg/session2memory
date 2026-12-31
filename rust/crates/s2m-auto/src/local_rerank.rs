//! Optional local cross-encoder reranker backed by dynamic `ort` (`load-dynamic`)
//! and `tokenizers` (`fancy-regex`).
//!
//! Zero bundled ONNX runtime: discovers an existing `libonnxruntime*.dylib`/`.so`
//! (e.g. from `ORT_DYLIB_PATH`, the `uv` tool venv, repo `.venv`, or Homebrew) and
//! a cached HuggingFace ONNX model under `SESSION2MEMORY_MODEL_CACHE`
//! (default `~/.cache/session2memory/models`). Returns `Ok(None)` gracefully when
//! either is absent or fails to load.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{anyhow, Result};
use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;
use s2m_core::models::expand_user;
use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

use crate::semantic::{Reranker, DEFAULT_MODEL_CACHE, DEFAULT_RERANK_MODEL, MODEL_CACHE_ENV, RERANK_MODEL_ENV};

pub const ORT_DYLIB_ENV: &str = "ORT_DYLIB_PATH";
pub const MAX_SEQ_LEN: usize = 512;

fn dylib_matches(name: &str) -> bool {
    if cfg!(target_os = "macos") {
        name == "libonnxruntime.dylib"
            || (name.starts_with("libonnxruntime.") && name.ends_with(".dylib"))
    } else {
        name == "libonnxruntime.so" || name.starts_with("libonnxruntime.so.")
    }
}

fn find_dylib_in_capi_dir(lib_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(lib_dir).ok()?;
    let mut py_dirs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("python") && entry.path().is_dir() {
            py_dirs.push(entry.path());
        }
    }
    py_dirs.sort();
    for py_dir in py_dirs {
        let capi = py_dir.join("site-packages").join("onnxruntime").join("capi");
        let Ok(files) = fs::read_dir(&capi) else {
            continue;
        };
        let mut candidates: Vec<PathBuf> = files
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_file() {
                    return None;
                }
                let fname = p.file_name()?.to_string_lossy();
                if dylib_matches(&fname) {
                    Some(p)
                } else {
                    None
                }
            })
            .collect();
        candidates.sort();
        if let Some(found) = candidates.into_iter().next() {
            return Some(found);
        }
    }
    None
}

/// Locate an existing `libonnxruntime` shared library without bundling one.
pub fn find_onnx_dylib() -> Option<PathBuf> {
    if let Ok(raw) = env::var(ORT_DYLIB_ENV) {
        let p = expand_user(Path::new(raw.trim()));
        if !raw.trim().is_empty() && p.is_file() {
            return Some(p);
        }
    }

    if let Some(home) = dirs::home_dir() {
        let uv_lib = home
            .join(".local")
            .join("share")
            .join("uv")
            .join("tools")
            .join("session2memory")
            .join("lib");
        if let Some(found) = find_dylib_in_capi_dir(&uv_lib) {
            return Some(found);
        }
    }

    for start in [env::current_dir().ok(), env::current_exe().ok()]
        .into_iter()
        .flatten()
    {
        for ancestor in start.ancestors().take(6) {
            let venv_lib = ancestor.join(".venv").join("lib");
            if let Some(found) = find_dylib_in_capi_dir(&venv_lib) {
                return Some(found);
            }
        }
    }

    let system_candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/opt/homebrew/lib/libonnxruntime.dylib",
            "/usr/local/lib/libonnxruntime.dylib",
        ]
    } else {
        &[
            "/usr/local/lib/libonnxruntime.so",
            "/usr/lib/libonnxruntime.so",
        ]
    };
    for raw in system_candidates {
        let p = Path::new(raw);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

fn model_cache_dir() -> PathBuf {
    let raw = env::var(MODEL_CACHE_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL_CACHE.to_string());
    expand_user(Path::new(raw.trim()))
}

fn hf_repo_dirs(cache_dir: &Path, model: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let lower = model.to_lowercase();
    if lower.contains("bge-reranker-v2-m3") {
        out.push(cache_dir.join("models--onnx-community--bge-reranker-v2-m3-ONNX"));
    }
    if let Some((org, repo)) = model.split_once('/') {
        let sanitized = format!("models--{org}--{repo}");
        let p = cache_dir.join(sanitized);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn snapshot_dir(repo_dir: &Path) -> Option<PathBuf> {
    let snapshots = repo_dir.join("snapshots");
    if !snapshots.is_dir() {
        return None;
    }
    if let Ok(commit) = fs::read_to_string(repo_dir.join("refs").join("main")) {
        let trimmed = commit.trim();
        if !trimmed.is_empty()
            && !trimmed.contains('/')
            && !trimmed.contains('\\')
            && !trimmed.contains("..")
        {
            let candidate = snapshots.join(trimmed);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(&snapshots)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() {
                return None;
            }
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((modified, p))
        })
        .collect();
    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    dirs.into_iter().next().map(|(_, p)| p)
}

/// Resolve `(onnx_model_path, tokenizer_json_path)` from a HuggingFace-style cache dir.
pub fn resolve_reranker_model_files(cache_dir: &Path, model: &str) -> Option<(PathBuf, PathBuf)> {
    let prefer_int8 = model.to_lowercase().contains("int8");
    let model_candidates: &[&str] = if prefer_int8 {
        &[
            "onnx/model_int8.onnx",
            "onnx/model_quantized.onnx",
            "onnx/model.onnx",
            "model_int8.onnx",
            "model.onnx",
        ]
    } else {
        &[
            "onnx/model.onnx",
            "onnx/model_int8.onnx",
            "onnx/model_quantized.onnx",
            "model.onnx",
            "model_int8.onnx",
        ]
    };

    for repo_dir in hf_repo_dirs(cache_dir, model) {
        let Some(snap) = snapshot_dir(&repo_dir) else {
            continue;
        };
        let tok = snap.join("tokenizer.json");
        if !tok.is_file() {
            continue;
        }
        for rel in model_candidates {
            let onnx = snap.join(rel);
            if onnx.is_file() {
                return Some((onnx, tok));
            }
        }
    }
    None
}

fn init_ort_env(dylib_path: &Path) -> Option<&'static Environment> {
    static ORT_ENV: OnceLock<Option<Environment>> = OnceLock::new();
    ORT_ENV
        .get_or_init(|| {
            let builder = ort::init_from(dylib_path).ok()?;
            builder.with_name("s2m-auto").build().ok()
        })
        .as_ref()
}

/// Local cross-encoder reranker running a cached ONNX model via dynamically loaded `ort`.
pub struct LocalOnnxReranker {
    model_name: String,
    tokenizer: Mutex<Tokenizer>,
    session: Mutex<Session>,
    has_attention_mask: bool,
    has_token_type_ids: bool,
    dylib_path: PathBuf,
    model_path: PathBuf,
}

impl LocalOnnxReranker {
    /// Attempt to load the local ONNX reranker using discovered dylib and model cache.
    /// Returns `Ok(None)` cleanly when either is missing or initialization fails.
    pub fn try_load(model: Option<&str>) -> Result<Option<Self>> {
        let Some(dylib) = find_onnx_dylib() else {
            return Ok(None);
        };
        let model_name = model
            .map(str::to_string)
            .or_else(|| env::var(RERANK_MODEL_ENV).ok().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| DEFAULT_RERANK_MODEL.to_string());
        let cache = model_cache_dir();
        let Some((onnx_path, tok_path)) = resolve_reranker_model_files(&cache, &model_name) else {
            return Ok(None);
        };
        Self::try_load_from(&dylib, &onnx_path, &tok_path, &model_name)
    }

    /// Load a local ONNX reranker from explicit paths. Returns `Ok(None)` if files are
    /// absent or `ort` fails to initialize.
    pub fn try_load_from(
        dylib_path: &Path,
        model_path: &Path,
        tokenizer_path: &Path,
        model_name: &str,
    ) -> Result<Option<Self>> {
        if !dylib_path.is_file() || !model_path.is_file() || !tokenizer_path.is_file() {
            return Ok(None);
        }
        let Some(ort_env) = init_ort_env(dylib_path) else {
            return Ok(None);
        };
        let mut tokenizer = match Tokenizer::from_file(tokenizer_path) {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };
        let _ = tokenizer.with_truncation(Some(TruncationParams {
            max_length: MAX_SEQ_LEN,
            ..Default::default()
        }));
        let pad_id = tokenizer
            .token_to_id("<pad>")
            .or_else(|| tokenizer.token_to_id("[PAD]"))
            .unwrap_or(0);
        let pad_token = tokenizer
            .id_to_token(pad_id)
            .unwrap_or_else(|| "<pad>".to_string());
        tokenizer.with_padding(Some(PaddingParams {
            strategy: PaddingStrategy::BatchLongest,
            pad_id,
            pad_token,
            ..Default::default()
        }));

        let intra_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 4);
        let session: Option<Session> = (|| -> Result<Session> {
            let builder = Session::builder(ort_env)
                .map_err(|e| anyhow!("ort session builder: {e}"))?;
            let mut builder = builder
                .with_intra_threads(intra_threads)
                .map_err(|e| anyhow!("ort intra threads: {e}"))?;
            builder
                .commit_from_file(model_path)
                .map_err(|e| anyhow!("ort commit_from_file: {e}"))
        })()
        .ok();
        let Some(session) = session else {
            return Ok(None);
        };

        let input_names: Vec<&str> = session.inputs().iter().map(|i| i.name()).collect();
        let has_attention_mask = input_names.contains(&"attention_mask");
        let has_token_type_ids = input_names.contains(&"token_type_ids");

        Ok(Some(Self {
            model_name: model_name.to_string(),
            tokenizer: Mutex::new(tokenizer),
            session: Mutex::new(session),
            has_attention_mask,
            has_token_type_ids,
            dylib_path: dylib_path.to_path_buf(),
            model_path: model_path.to_path_buf(),
        }))
    }

    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    pub fn dylib_path(&self) -> &Path {
        &self.dylib_path
    }

    pub fn model_path(&self) -> &Path {
        &self.model_path
    }
}

impl Reranker for LocalOnnxReranker {
    fn score(&self, query: &str, texts: &[String]) -> Result<Vec<f64>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let pairs: Vec<(String, String)> = texts
            .iter()
            .map(|doc| (query.to_string(), doc.clone()))
            .collect();
        let encodings = {
            let tok = self
                .tokenizer
                .lock()
                .map_err(|_| anyhow!("tokenizer mutex poisoned"))?;
            tok.encode_batch(pairs, true)
                .map_err(|e| anyhow!("tokenize batch failed: {e}"))?
        };
        let batch = encodings.len();
        let seq_len = encodings.first().map_or(0, |e| e.len());
        if batch == 0 || seq_len == 0 {
            return Ok(vec![0.0; batch]);
        }

        let total = batch * seq_len;
        let mut input_ids = Vec::with_capacity(total);
        let mut attention_mask = if self.has_attention_mask {
            Vec::with_capacity(total)
        } else {
            Vec::new()
        };
        let mut token_type_ids = if self.has_token_type_ids {
            Vec::with_capacity(total)
        } else {
            Vec::new()
        };

        for enc in &encodings {
            if enc.len() != seq_len {
                return Err(anyhow!(
                    "tokenized sequence length mismatch: expected {seq_len}, got {}",
                    enc.len()
                ));
            }
            for &id in enc.get_ids() {
                input_ids.push(id as i64);
            }
            if self.has_attention_mask {
                for &m in enc.get_attention_mask() {
                    attention_mask.push(m as i64);
                }
            }
            if self.has_token_type_ids {
                for &t in enc.get_type_ids() {
                    token_type_ids.push(t as i64);
                }
            }
        }

        let shape = [batch, seq_len];
        let ids_tensor = Tensor::from_array((shape, input_ids))
            .map_err(|e| anyhow!("build input_ids tensor: {e}"))?;
        let mut inputs: Vec<(&str, ort::session::SessionInputValue<'_>)> =
            vec![("input_ids", ids_tensor.into())];
        if self.has_attention_mask {
            let mask_tensor = Tensor::from_array((shape, attention_mask))
                .map_err(|e| anyhow!("build attention_mask tensor: {e}"))?;
            inputs.push(("attention_mask", mask_tensor.into()));
        }
        if self.has_token_type_ids {
            let type_tensor = Tensor::from_array((shape, token_type_ids))
                .map_err(|e| anyhow!("build token_type_ids tensor: {e}"))?;
            inputs.push(("token_type_ids", type_tensor.into()));
        }

        let mut session = self
            .session
            .lock()
            .map_err(|_| anyhow!("onnx session mutex poisoned"))?;
        let outputs = session
            .run(inputs)
            .map_err(|e| anyhow!("onnx rerank run failed: {e}"))?;
        if outputs.len() == 0 {
            return Err(anyhow!("onnx reranker returned no outputs"));
        }
        let (out_shape, out_data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("extract rerank logits failed: {e}"))?;

        let cols = if out_shape.len() >= 2 {
            out_shape[1].max(1) as usize
        } else {
            1
        };
        let mut scores = Vec::with_capacity(batch);
        for i in 0..batch {
            let idx = i * cols;
            let raw = out_data
                .get(idx)
                .copied()
                .ok_or_else(|| anyhow!("rerank logits shorter than batch size"))?;
            if !raw.is_finite() {
                return Err(anyhow!("onnx reranker produced non-finite logit: {raw}"));
            }
            scores.push(raw as f64);
        }
        Ok(scores)
    }
}
