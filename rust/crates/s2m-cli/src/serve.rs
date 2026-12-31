//! Persistent NDJSON daemon for `session2memory auto serve`.
//!
//! Keeps a warm read-only `AutoStore` (with cached `MmapSearchIndex`, `MmapVectorIndex`,
//! and idle-TTL `LocalOnnxReranker`) open across requests while opening writable handles
//! only for the duration of mutations.
//! Matches `apps/mac/Sources/S2MConsole/Backend.swift`'s `PersistentConsole` protocol:
//! - Request line:  `{"id": <any JSON>, "args": ["memories", "--scope", "coding"]}`
//! - Response line: `{"id": <same>, "ok": true, "data": ...}` or `{"id": <same>, "ok": false, "error": "..."}`

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{ArgAction, Parser};
use s2m_auto::console;
use s2m_auto::run::DB_NAME as AUTO_DB_NAME;
use s2m_auto::scope::Reader;
use s2m_auto::semantic::{
    embed_model_name_from_env, load_embedder, load_reranker, semantic_search_with_engines,
    Reranker, RERANK_POOL,
};
use s2m_auto::{AutoStore, MmapVectorIndex};
use s2m_core::models::{expand_user, path_to_posix};
use s2m_core::workspace::resolve_non_strict;
use serde_json::{json, Value};

use crate::cli::ConsoleCliArgs;
use crate::commands::{execute_console_view, ConsoleArgs};
use crate::common::{CONSOLE_VIEWS, CONSOLE_WRITES};

pub const RERANKER_IDLE_TTL: Duration = Duration::from_secs(120);

#[derive(Debug, Parser)]
#[command(name = "console", no_binary_name = false)]
struct ServeConsoleParser {
    #[command(flatten)]
    args: ConsoleCliArgs,
}

#[derive(Debug, Parser)]
#[command(name = "semantic-search", no_binary_name = false)]
struct ServeSemanticSearchParser {
    #[arg(long = "query")]
    query: Option<String>,
    #[arg(long = "project")]
    project: Option<String>,
    #[arg(long = "scope")]
    scope: Option<String>,
    #[arg(long = "limit", default_value_t = 8)]
    limit: usize,
    #[arg(long = "rerank", action = ArgAction::SetTrue, overrides_with = "no_rerank")]
    rerank: bool,
    #[arg(long = "no-rerank", action = ArgAction::SetTrue, overrides_with = "rerank")]
    no_rerank: bool,
}

struct CachedReranker {
    model: String,
    reranker: Box<dyn Reranker>,
    last_used: Instant,
}

struct CachedVectorIndex {
    model: String,
    rev: i64,
    index: MmapVectorIndex,
}

/// Persistent session state shared across NDJSON requests.
pub struct ServeSession {
    store_dir: PathBuf,
    db_path: PathBuf,
    ro_store: Option<AutoStore>,
    #[cfg(unix)]
    ro_inode: Option<(u64, u64)>,
    cached_vec: Option<CachedVectorIndex>,
    cached_reranker: Option<CachedReranker>,
}

impl ServeSession {
    pub fn new(store: &Path) -> Self {
        let store_dir = expand_user(store);
        let db_path = store_dir.join(AUTO_DB_NAME);
        Self {
            store_dir,
            db_path,
            ro_store: None,
            #[cfg(unix)]
            ro_inode: None,
            cached_vec: None,
            cached_reranker: None,
        }
    }

    fn maybe_expire_reranker(&mut self) {
        if let Some(ref entry) = self.cached_reranker {
            if entry.last_used.elapsed() >= RERANKER_IDLE_TTL {
                self.cached_reranker = None;
            }
        }
    }

    fn ensure_ro_store(&mut self) -> Result<&AutoStore, String> {
        let Ok(meta) = std::fs::metadata(&self.db_path) else {
            self.ro_store = None;
            self.cached_vec = None;
            #[cfg(unix)]
            {
                self.ro_inode = None;
            }
            return Err(format!(
                "no store at {}; run `session2memory auto run` first",
                path_to_posix(&self.store_dir)
            ));
        };
        if !meta.is_file() {
            self.ro_store = None;
            self.cached_vec = None;
            #[cfg(unix)]
            {
                self.ro_inode = None;
            }
            return Err(format!(
                "no store at {}; run `session2memory auto run` first",
                path_to_posix(&self.store_dir)
            ));
        }
        #[cfg(unix)]
        let current_inode = {
            use std::os::unix::fs::MetadataExt;
            Some((meta.dev(), meta.ino()))
        };
        #[cfg(unix)]
        if self.ro_store.is_some() && self.ro_inode != current_inode {
            self.ro_store = None;
            self.cached_vec = None;
            self.ro_inode = None;
        }
        if self.ro_store.is_none() {
            let opened = AutoStore::open_read_only(&self.db_path)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("cannot open {}", path_to_posix(&self.db_path)))?;
            self.ro_store = Some(opened);
            #[cfg(unix)]
            {
                self.ro_inode = current_inode;
            }
        }
        match self.ro_store.as_ref() {
            Some(store) => Ok(store),
            None => Err("store unavailable".to_string()),
        }
    }

    fn handle_semantic_search(&mut self, id: &Value, argv: &[String]) -> Value {
        let parsed = match ServeSemanticSearchParser::try_parse_from(argv) {
            Ok(p) => p,
            Err(err) => return err_response(id, &err.to_string()),
        };
        let Some(query) = parsed.query.filter(|q| !q.trim().is_empty()) else {
            return err_response(id, "semantic-search needs --query");
        };
        let reader = match parsed.scope.as_deref() {
            None | Some("coding") => Reader::Coding,
            Some("openclaw") => Reader::Openclaw,
            Some(other) => return err_response(id, &format!("unknown scope {other}")),
        };
        let project = parsed
            .project
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| path_to_posix(&resolve_non_strict(&expand_user(Path::new(p)))));
        let use_rerank = !parsed.no_rerank;
        let model_name = embed_model_name_from_env();

        if let Err(err) = self.ensure_ro_store() {
            return err_response(id, &err);
        }
        let store_dir = self.store_dir.clone();

        let (has_vectors, current_rev) = match self.ro_store.as_ref() {
            Some(ro) => (
                ro.has_vectors(&model_name, project.as_deref(), reader)
                    .unwrap_or(false),
                ro.connection()
                    .query_row(
                        "SELECT val FROM auto_stats WHERE key='vectors_rev'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok(),
            ),
            None => return err_response(id, "store unavailable"),
        };

        // Refresh cached MmapVectorIndex if stale or missing.
        if let Some(rev) = current_rev {
            let need_reload = self
                .cached_vec
                .as_ref()
                .is_none_or(|c| c.model != model_name || c.rev != rev);
            if need_reload {
                let idx_path = s2m_index::s2mv::vector_index_path(&store_dir, &model_name);
                self.cached_vec = MmapVectorIndex::open_if_fresh(&idx_path, rev).map(|index| {
                    CachedVectorIndex {
                        model: model_name.clone(),
                        rev,
                        index,
                    }
                });
            }
        } else {
            self.cached_vec = None;
        }

        let hits = if has_vectors {
            let embedder = load_embedder(None).ok().flatten();
            if let Some(embedder) = embedder {
                if use_rerank {
                    let rerank_model = std::env::var("SESSION2MEMORY_RERANK_MODEL")
                        .ok()
                        .filter(|s| !s.is_empty());
                    let model_key = rerank_model.clone().unwrap_or_default();
                    let need_load = self
                        .cached_reranker
                        .as_ref()
                        .is_none_or(|c| c.model != model_key);
                    if need_load {
                        if let Ok(Some(loaded)) = load_reranker(rerank_model.as_deref()) {
                            self.cached_reranker = Some(CachedReranker {
                                model: model_key,
                                reranker: loaded,
                                last_used: Instant::now(),
                            });
                        }
                    }
                }
                if use_rerank {
                    if let Some(entry) = self.cached_reranker.as_mut() {
                        entry.last_used = Instant::now();
                    }
                }
                let cached_vec_ref = self
                    .cached_vec
                    .as_ref()
                    .filter(|c| c.model == model_name && Some(c.rev) == current_rev)
                    .map(|c| &c.index);
                let cached_rerank_ref = if use_rerank {
                    self.cached_reranker.as_ref().map(|c| c.reranker.as_ref())
                } else {
                    None
                };
                match self.ro_store.as_ref() {
                    Some(ro) => semantic_search_with_engines(
                        ro,
                        &query,
                        embedder.as_ref(),
                        None,
                        project.as_deref(),
                        reader,
                        parsed.limit,
                        RERANK_POOL,
                        cached_vec_ref,
                        cached_rerank_ref,
                    )
                    .ok()
                    .flatten(),
                    None => None,
                }
            } else {
                None
            }
        } else {
            None
        };

        let Some(ro) = self.ro_store.as_ref() else {
            return err_response(id, "store unavailable");
        };
        let final_hits = match hits {
            Some(h) => h,
            None => match ro.search(&query, project.as_deref(), reader, parsed.limit) {
                Ok(h) => h,
                Err(err) => return err_response(id, &err.to_string()),
            },
        };
        ro.shrink_memory();
        let data: Vec<Value> = final_hits
            .into_iter()
            .map(|h| {
                json!({
                    "kind": h.kind,
                    "ref": h.reference,
                    "project": h.project,
                    "text": h.text,
                })
            })
            .collect();
        json!({ "id": id, "ok": true, "data": data })
    }

    /// Handle a single decoded NDJSON request line and return the JSON response object.
    pub fn handle_line(&mut self, line: &str) -> Value {
        self.maybe_expire_reranker();

        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                return json!({
                    "id": Value::Null,
                    "ok": false,
                    "error": format!("invalid request: {err}"),
                });
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let Some(raw_args) = req.get("args").and_then(Value::as_array) else {
            return err_response(&id, "request missing `args` array");
        };
        let mut argv = Vec::with_capacity(raw_args.len() + 1);
        argv.push("console".to_string());
        for item in raw_args {
            match item.as_str() {
                Some(s) => argv.push(s.to_string()),
                None => return err_response(&id, "`args` entries must be strings"),
            }
        }

        // Phase 5 RPC views handled directly by the daemon.
        if let Some(first) = argv.get(1).map(String::as_str) {
            if first == "unload-reranker" {
                let was_loaded = self.cached_reranker.take().is_some();
                return json!({
                    "id": id,
                    "ok": true,
                    "data": { "unloaded": true, "was_loaded": was_loaded },
                });
            }
            if first == "semantic-search" {
                let mut sub_argv = Vec::with_capacity(argv.len().saturating_sub(1));
                sub_argv.push("semantic-search".to_string());
                sub_argv.extend(argv.into_iter().skip(2));
                return self.handle_semantic_search(&id, &sub_argv);
            }
        }

        let parsed = match ServeConsoleParser::try_parse_from(&argv) {
            Ok(p) => p.args,
            Err(err) => return err_response(&id, &err.to_string()),
        };

        let view = parsed.view.as_str();
        if !CONSOLE_VIEWS.contains(&view) {
            return err_response(
                &id,
                &format!("unknown view {view}; choose from {}", CONSOLE_VIEWS.join(", ")),
            );
        }
        if parsed.status != "all" && !console::STATUSES.contains(&parsed.status.as_str()) {
            return err_response(&id, &format!("unknown status {}", parsed.status));
        }
        if !matches!(parsed.scope.as_deref(), None | Some("coding") | Some("openclaw")) {
            return err_response(
                &id,
                &format!("unknown scope {}", parsed.scope.as_deref().unwrap_or("")),
            );
        }

        let store_dir = self.store_dir.clone();
        let c_args = ConsoleArgs {
            view,
            project: parsed.project.as_deref(),
            memory_id: parsed.memory_id.as_deref(),
            key: parsed.key.as_deref(),
            status: &parsed.status,
            tool: parsed.tool.as_deref(),
            reason: &parsed.reason,
            query: parsed.query.as_deref(),
            text: parsed.text.as_deref(),
            kind: parsed.kind.as_deref(),
            pending: parsed.pending,
            scope: parsed.scope.as_deref(),
            topic: parsed.topic.as_deref(),
            into: parsed.into.as_deref(),
            name: parsed.name.as_deref(),
            description: parsed.description.as_deref(),
            limit: parsed.limit,
            offset: parsed.offset,
            store: &store_dir,
        };

        let writes = CONSOLE_WRITES.contains(&view);
        let outcome = if writes {
            if !self.db_path.is_file() {
                Err(format!(
                    "no store at {}; run `session2memory auto run` first",
                    path_to_posix(&store_dir)
                ))
            } else {
                match AutoStore::open(&self.db_path) {
                    Ok(rw) => {
                        let res = execute_console_view(&rw, &store_dir, &c_args);
                        rw.shrink_memory();
                        drop(rw);
                        self.cached_vec = None;
                        if let Some(ro) = self.ro_store.as_ref() {
                            ro.shrink_memory();
                        }
                        res
                    }
                    Err(err) => Err(err.to_string()),
                }
            }
        } else {
            match self.ensure_ro_store() {
                Ok(ro) => {
                    let res = execute_console_view(ro, &store_dir, &c_args);
                    if matches!(view, "memories" | "sessions" | "projects" | "search") {
                        ro.shrink_memory();
                    }
                    res
                }
                Err(err) => Err(err),
            }
        };

        match outcome {
            Ok(Some(data)) => json!({ "id": id, "ok": true, "data": data }),
            Ok(None) => err_response(&id, "not found"),
            Err(err) => err_response(&id, &err),
        }
    }
}

fn err_response(id: &Value, error: &str) -> Value {
    json!({
        "id": id,
        "ok": false,
        "error": error,
    })
}

/// Run the NDJSON daemon loop reading from `stdin` and writing to `stdout`.
pub fn run_serve(store: &Path) -> io::Result<()> {
    let mut session = ServeSession::new(store);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = session.handle_line(trimmed);
        let write_res = serde_json::to_writer(&mut writer, &response)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush());
        if let Err(err) = write_res {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(err);
        }
    }
    Ok(())
}
