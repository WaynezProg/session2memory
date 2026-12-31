//! Unattended pipeline orchestrator: scan, compress, archive, curate, reconcile, embed, export, index.

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, OpenFlags};
use s2m_core::models::{path_to_posix, truncate_chars, SourceHome};
use serde_json::{json, Value};

use crate::curate::{
    curate, curate_with_concurrency, default_llm_concurrency, default_runner_fn, Runner,
    SyncRunner,
};
use crate::export::export;
use crate::files::{archive_claude, compress_codex_rollouts, purge_holding, FileCopySink};
use crate::reconcile::{reconcile, reconcile_with_concurrency};
use crate::retopic::{refile, refile_with_concurrency, retopic, retopic_with_concurrency};
use crate::scan::{
    load_bad_files, merge_bad_files, save_bad_files, scan_with_provider_quarantined, ScanProvider,
    ScanRegistry, ScanSources, DEFAULT_MAX_FILE_BYTES,
};
use crate::scope::Reader;
use crate::semantic::{
    default_embed_concurrency, embed_pending_with_concurrency, load_embedder,
    refresh_existing_sidecars, Embedder,
};
use crate::store::AutoStore;
use crate::time::{duration_from_days, now_iso, parse_timestamp_utc};

pub const ALL_STEPS: &[&str] = &[
    "scan",
    "compress",
    "archive",
    "curate",
    "reconcile",
    "embed",
    "export",
    "index",
];
pub const DB_NAME: &str = "session2memory.db";
pub const LAST_SCAN_KEY: &str = "last_scan_at";
pub const SCAN_OVERLAP_HOURS: f64 = 2.0;

pub struct AutoConfig {
    pub store_dir: PathBuf,
    pub sources: ScanSources,
    pub compress_homes: Vec<SourceHome>,
    pub steps: Vec<String>,
    pub since_days: f64,
    pub rescan: bool,
    pub max_file_bytes: u64,
    pub max_llm_calls: usize,
    pub max_reconcile_calls: usize,
    pub max_retopic_calls: usize,
    pub llm_concurrency: usize,
    pub embed_concurrency: usize,
    pub llm_command: Option<String>,
    pub compress_min_age_days: f64,
    pub hold_days: f64,
    pub archive_min_age_days: f64,
    pub stale_after_days: i64,
    pub curate_max_age_days: f64,
    pub curate_scopes: Option<Vec<String>>,
    pub index_command: Vec<String>,
    pub index_env: HashMap<String, String>,
    pub dry_run: bool,
}

impl AutoConfig {
    pub fn new(store_dir: PathBuf, sources: ScanSources) -> Self {
        Self {
            store_dir,
            sources,
            compress_homes: Vec::new(),
            steps: ALL_STEPS.iter().map(|s| (*s).to_string()).collect(),
            since_days: 30.0,
            rescan: false,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_llm_calls: 20,
            max_reconcile_calls: 5,
            max_retopic_calls: 6,
            llm_concurrency: default_llm_concurrency(),
            embed_concurrency: default_embed_concurrency(),
            llm_command: None,
            compress_min_age_days: 14.0,
            hold_days: 3.0,
            archive_min_age_days: 10.0,
            stale_after_days: 120,
            curate_max_age_days: 21.0,
            curate_scopes: None,
            index_command: Vec::new(),
            index_env: HashMap::new(),
            dry_run: false,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.store_dir.join(DB_NAME)
    }

    pub fn memory_dir(&self) -> PathBuf {
        self.store_dir.join("memory")
    }

    pub fn archive_dir(&self) -> PathBuf {
        self.store_dir.join("archive").join("claude")
    }

    pub fn holding_dir(&self) -> PathBuf {
        self.store_dir.join("holding")
    }
}

pub type SchemaInitFn<'a> = &'a dyn Fn(&Connection) -> Result<()>;

/// Optional dependencies wired by `s2m-cli` (or tests) to keep `s2m-auto` decoupled.
#[derive(Default)]
pub struct RunHooks<'a> {
    pub runner: Option<Runner<'a>>,
    pub sync_runner: Option<SyncRunner<'a>>,
    pub provider: Option<&'a dyn ScanProvider>,
    pub registry: Option<&'a mut dyn ScanRegistry>,
    pub copy_sink: Option<&'a mut dyn FileCopySink>,
    pub embedder: Option<&'a mut dyn Embedder>,
    pub init_schema: Option<SchemaInitFn<'a>>,
}

fn clone_sqlite_to_memory(path: &Path) -> Result<Connection> {
    let mut mem = Connection::open_in_memory()?;
    if !path.is_file() {
        return Ok(mem);
    }
    let src = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = src.busy_timeout(std::time::Duration::from_secs(5));
    let tables: Vec<(String, String)> = {
        let mut stmt = src.prepare(
            "SELECT name, sql FROM sqlite_master \
             WHERE type='table' AND name NOT LIKE 'sqlite_%' AND sql IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, sql) in &tables {
        mem.execute_batch(sql)
            .map_err(|e| anyhow::anyhow!("clone table {name} schema failed: {e}"))?;
    }
    let tx = mem.transaction()?;
    for (name, _) in &tables {
        let escaped = name.replace('"', "\"\"");
        let select_sql = format!("SELECT * FROM \"{escaped}\"");
        let mut stmt = src.prepare(&select_sql)?;
        let col_count = stmt.column_count();
        if col_count == 0 {
            continue;
        }
        let placeholders = vec!["?"; col_count].join(",");
        let insert_sql = format!("INSERT OR REPLACE INTO \"{escaped}\" VALUES ({placeholders})");
        let mut ins = tx.prepare(&insert_sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let mut vals: Vec<SqlValue> = Vec::with_capacity(col_count);
            for i in 0..col_count {
                vals.push(row.get::<_, SqlValue>(i)?);
            }
            ins.execute(params_from_iter(vals))?;
        }
    }
    tx.commit()?;
    let indexes: Vec<String> = {
        let mut stmt = src.prepare(
            "SELECT sql FROM sqlite_master \
             WHERE type='index' AND name NOT LIKE 'sqlite_%' AND sql IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for sql in indexes {
        mem.execute_batch(&sql)
            .map_err(|e| anyhow::anyhow!("clone index failed: {e}"))?;
    }
    Ok(mem)
}

fn open_auto_store(config: &AutoConfig, init_schema: Option<SchemaInitFn<'_>>) -> Result<AutoStore> {
    if config.dry_run {
        let mem = clone_sqlite_to_memory(&config.db_path())?;
        if let Some(init) = init_schema {
            init(&mem)?;
        }
        return AutoStore::new(mem);
    }
    let store = AutoStore::open(&config.db_path())?;
    if let Some(init) = init_schema {
        init(store.connection())?;
    }
    Ok(store)
}

fn run_index(config: &AutoConfig) -> Value {
    if config.index_command.is_empty() {
        return json!({"skipped": "no index command configured"});
    }
    let mem_dir = path_to_posix(&config.memory_dir());
    let argv: Vec<String> = config
        .index_command
        .iter()
        .map(|part| part.replace("{memory_dir}", &mem_dir))
        .collect();
    let Some((program, args)) = argv.split_first() else {
        return json!({"skipped": "no index command configured"});
    };
    let started = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(args).envs(&config.index_env);
    match cmd.output() {
        Ok(out) => {
            let code = out.status.code().unwrap_or(-1);
            let stderr_tail = if code != 0 {
                let s = String::from_utf8_lossy(&out.stderr);
                s.chars()
                    .rev()
                    .take(300)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<String>()
            } else {
                String::new()
            };
            json!({
                "exit_code": code,
                "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                "stderr_tail": stderr_tail,
            })
        }
        Err(err) => json!({
            "error": truncate_chars(&err.to_string(), 200),
        }),
    }
}

fn file_memory(
    store: &AutoStore,
    runner: Runner<'_>,
    sync_runner: Option<SyncRunner<'_>>,
    max_calls: usize,
    llm_concurrency: usize,
    run_id: Option<&str>,
) -> Result<Option<Value>> {
    if max_calls == 0 {
        return Ok(None);
    }
    let filed = match sync_runner {
        Some(sr) if llm_concurrency > 1 => {
            retopic_with_concurrency(store, sr, max_calls, run_id, false, llm_concurrency)?
        }
        _ => retopic(store, runner, max_calls, run_id, false)?,
    };
    let moved_budget = max_calls.saturating_sub(filed.llm_calls);
    let moved = match sync_runner {
        Some(sr) if llm_concurrency > 1 => {
            refile_with_concurrency(store, sr, moved_budget, run_id, true, llm_concurrency)?
        }
        _ => refile(store, runner, moved_budget, run_id, true)?,
    };
    let mut rejections = filed.rejections;
    rejections.extend(moved.rejections);
    rejections.truncate(20);
    Ok(Some(json!({
        "llm_calls": filed.llm_calls + moved.llm_calls,
        "llm_failures": filed.llm_failures + moved.llm_failures,
        "input_tokens": filed.input_tokens + moved.input_tokens,
        "output_tokens": filed.output_tokens + moved.output_tokens,
        "cost_usd": filed.cost_usd + moved.cost_usd,
        "memories_filed": filed.filed_by_agent + filed.filed_by_topic,
        "memories_left_unfiled": filed.left_unfiled,
        "memories_moved": moved.memories_moved,
        "topics_created": filed.topics_created + moved.topics_created,
        "topics_looked_over": moved.topics_looked_over,
        "topics_left": moved.topics_left,
        "ops_rejected": filed.ops_rejected + moved.ops_rejected,
        "rejections": rejections,
    })))
}

fn generate_run_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}").chars().take(12).collect()
}

/// Run the configured unattended steps once and return the JSON report.
///
/// When `config.dry_run` is `true`, this function NEVER creates `store_dir`, `.lock`,
/// or `session2memory.db` on disk.
pub fn run_auto(
    config: &AutoConfig,
    mut hooks: RunHooks<'_>,
    now: Option<DateTime<Utc>>,
) -> Result<Value> {
    let now_dt = now.unwrap_or_else(Utc::now);
    let mut report = serde_json::Map::new();
    report.insert("started_at".to_string(), json!(now_iso(Some(now_dt))));
    report.insert("dry_run".to_string(), json!(config.dry_run));

    let _lock_guard: Option<File> = if config.dry_run {
        None
    } else {
        fs::create_dir_all(&config.store_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&config.store_dir, fs::Permissions::from_mode(0o700));
        }
        let lock_file = File::create(config.store_dir.join(".lock"))?;
        match lock_file.try_lock() {
            Ok(()) => Some(lock_file),
            Err(_) => {
                report.insert(
                    "skipped".to_string(),
                    json!("another run holds the lock"),
                );
                return Ok(Value::Object(report));
            }
        }
    };

    let mut store = open_auto_store(config, hooks.init_schema)?;
    let run_id = generate_run_id();
    report.insert("run_id".to_string(), json!(run_id));
    store.start_run(&run_id)?;

    let owned_runner;
    let default_runner_ref: Runner<'_>;
    let (runner_opt, sync_runner_opt): (Option<Runner<'_>>, Option<SyncRunner<'_>>) =
        if let Some(sr) = hooks.sync_runner {
            (Some(sr), Some(sr))
        } else if let Some(r) = hooks.runner {
            (Some(r), None)
        } else {
            owned_runner = default_runner_fn(
                config.llm_command.as_deref(),
                std::time::Duration::from_secs(180),
            );
            default_runner_ref = owned_runner.as_ref();
            (Some(default_runner_ref), Some(owned_runner.as_ref()))
        };

    for step in &config.steps {
        let started = Instant::now();
        let res = run_step(
            step,
            config,
            &mut store,
            &mut hooks,
            runner_opt,
            sync_runner_opt,
            &run_id,
            now_dt,
        );
        let mut step_val = match res {
            Ok(v) => v,
            Err(err) => {
                json!({"error": truncate_chars(&err.to_string(), 200)})
            }
        };
        let elapsed = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        if let Some(map) = step_val.as_object_mut() {
            map.insert("seconds".to_string(), json!(elapsed));
        }
        report.insert(step.clone(), step_val);
    }

    if !config.dry_run {
        // Keep any pre-existing mmap sidecars (.s2mi / .s2mv) fresh after unattended runs.
        let _ = refresh_existing_sidecars(&store);
    }

    report.insert("totals".to_string(), json!(store.counts()?));
    report.insert("finished_at".to_string(), json!(now_iso(None)));
    let final_report = Value::Object(report);
    store.finish_run(&run_id, &final_report)?;
    Ok(final_report)
}

#[allow(clippy::too_many_arguments)]
fn run_step(
    step: &str,
    config: &AutoConfig,
    store: &mut AutoStore,
    hooks: &mut RunHooks<'_>,
    runner_opt: Option<Runner<'_>>,
    sync_runner_opt: Option<SyncRunner<'_>>,
    run_id: &str,
    now: DateTime<Utc>,
) -> Result<Value> {
    match step {
        "scan" => {
            let mut since = now - duration_from_days(config.since_days);
            if !config.rescan {
                if let Some(prev) = store.get_meta(LAST_SCAN_KEY)? {
                    if let Some(prev_dt) = parse_timestamp_utc(&prev) {
                        let overlap_since = prev_dt - duration_from_days(SCAN_OVERLAP_HOURS / 24.0);
                        if overlap_since > since {
                            since = overlap_since;
                        }
                    }
                }
            }
            let (Some(provider), Some(registry)) = (hooks.provider, hooks.registry.as_deref_mut())
            else {
                return Ok(json!({
                    "skipped": "no scan provider configured",
                    "since": now_iso(Some(since)),
                }));
            };
            let existing_bad = load_bad_files(store);
            let scan_report = scan_with_provider_quarantined(
                registry,
                store,
                &config.sources,
                provider,
                since,
                config.max_file_bytes,
                &existing_bad,
            )?;
            if !config.dry_run {
                let next_bad = merge_bad_files(
                    &existing_bad,
                    &scan_report.new_bad_files,
                    &scan_report.recovered_bad_files,
                );
                if next_bad != existing_bad {
                    save_bad_files(store, &next_bad)?;
                }
                if scan_report.read_errors == 0 {
                    store.set_meta(LAST_SCAN_KEY, &now_iso(Some(now)))?;
                }
            }
            let mut val = serde_json::to_value(scan_report)?;
            if let Some(map) = val.as_object_mut() {
                map.insert("since".to_string(), json!(now_iso(Some(since))));
            }
            Ok(val)
        }
        "compress" => {
            let copy_sink: Option<&mut dyn FileCopySink> = match hooks.copy_sink {
                Some(ref mut s) => Some(&mut **s),
                None => None,
            };
            let done = compress_codex_rollouts(
                store,
                &config.compress_homes,
                &config.holding_dir(),
                now,
                config.compress_min_age_days,
                3,
                config.dry_run,
                copy_sink,
            );
            let purge = purge_holding(store, now, config.hold_days, config.dry_run);
            let mut val = serde_json::to_value(done)?;
            if let Some(map) = val.as_object_mut() {
                map.insert("purge".to_string(), serde_json::to_value(purge)?);
            }
            Ok(val)
        }
        "archive" => {
            let Some(ref claude_root) = config.sources.claude_root else {
                return Ok(json!({"skipped": "no Claude root configured"}));
            };
            let copy_sink: Option<&mut dyn FileCopySink> = match hooks.copy_sink {
                Some(ref mut s) => Some(&mut **s),
                None => None,
            };
            let res = archive_claude(
                store,
                claude_root,
                &config.archive_dir(),
                now,
                config.archive_min_age_days,
                10,
                config.dry_run,
                copy_sink,
            );
            serde_json::to_value(res).map_err(Into::into)
        }
        "curate" => {
            if config.dry_run {
                return Ok(json!({
                    "skipped": "dry run",
                    "sessions_pending": store.pending_sessions()?.len(),
                }));
            }
            let Some(llm) = runner_opt else {
                return Ok(json!({"skipped": "no LLM runner configured"}));
            };
            let llm_conc = config.llm_concurrency.max(1);
            let cur_report = match sync_runner_opt {
                Some(sr) if llm_conc > 1 => curate_with_concurrency(
                    store,
                    sr,
                    config.max_llm_calls,
                    Some(run_id),
                    Some(now),
                    Some(config.curate_max_age_days),
                    config.curate_scopes.as_deref(),
                    llm_conc,
                )?,
                _ => curate(
                    store,
                    llm,
                    config.max_llm_calls,
                    Some(run_id),
                    Some(now),
                    Some(config.curate_max_age_days),
                    config.curate_scopes.as_deref(),
                )?,
            };
            let stale = store.mark_stale(config.stale_after_days, Some(run_id), now)?;
            let mut val = serde_json::to_value(cur_report)?;
            if let Some(map) = val.as_object_mut() {
                map.insert("memories_stale".to_string(), json!(stale));
            }
            Ok(val)
        }
        "reconcile" => {
            if config.dry_run {
                return Ok(json!({"skipped": "dry run"}));
            }
            if config.max_reconcile_calls == 0 {
                return Ok(json!({"skipped": "turned off (--max-reconcile-calls 0)"}));
            }
            let Some(llm) = runner_opt else {
                return Ok(json!({"skipped": "no LLM runner configured"}));
            };
            let llm_conc = config.llm_concurrency.max(1);
            let filing = file_memory(
                store,
                llm,
                sync_runner_opt,
                config.max_retopic_calls,
                llm_conc,
                Some(run_id),
            )?;
            let mut rec_report = match sync_runner_opt {
                Some(sr) if llm_conc > 1 => reconcile_with_concurrency(
                    store,
                    sr,
                    config.max_reconcile_calls,
                    Some(run_id),
                    Some(now),
                    config.curate_scopes.as_deref(),
                    llm_conc,
                )?,
                _ => reconcile(
                    store,
                    llm,
                    config.max_reconcile_calls,
                    Some(run_id),
                    Some(now),
                    config.curate_scopes.as_deref(),
                )?,
            };
            if let Some(ref f) = filing {
                rec_report.llm_calls += f.get("llm_calls").and_then(Value::as_u64).unwrap_or(0) as usize;
                rec_report.llm_failures += f.get("llm_failures").and_then(Value::as_u64).unwrap_or(0) as usize;
                rec_report.input_tokens += f.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                rec_report.output_tokens += f.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
                rec_report.cost_usd += f.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
            }
            let mut val = serde_json::to_value(rec_report)?;
            if let Some(f) = filing {
                if let Some(map) = val.as_object_mut() {
                    map.insert("filing".to_string(), f);
                }
            }
            Ok(val)
        }
        "embed" => {
            if config.dry_run {
                return Ok(json!({"skipped": "dry run"}));
            }
            let emb_conc = config.embed_concurrency.max(1);
            if let Some(ref mut emb) = hooks.embedder {
                return serde_json::to_value(embed_pending_with_concurrency(store, *emb, emb_conc)?)
                    .map_err(Into::into);
            }
            let Some(mut emb) = load_embedder(None)? else {
                return Ok(json!({
                    "skipped": "no embedding API configured (set SESSION2MEMORY_EMBED_API_URL)"
                }));
            };
            serde_json::to_value(embed_pending_with_concurrency(
                store,
                emb.as_mut(),
                emb_conc,
            )?)
            .map_err(Into::into)
        }
        "export" => {
            if config.dry_run {
                return Ok(json!({"skipped": "dry run"}));
            }
            serde_json::to_value(export(store, &config.memory_dir(), Reader::Coding, None)?)
                .map_err(Into::into)
        }
        "index" => {
            if config.dry_run {
                Ok(json!({"skipped": "dry run"}))
            } else {
                Ok(run_index(config))
            }
        }
        other => Ok(json!({"error": format!("unknown step {other}")})),
    }
}
