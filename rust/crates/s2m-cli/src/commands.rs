//! Command handlers for `session2memory`.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use chrono::Local;
use s2m_auto::console::{self, err_envelope, ok_envelope};
use s2m_auto::curate::{default_llm_concurrency, default_runner_fn};
use s2m_auto::rehome::rehome;
use s2m_auto::retopic::{refile_with_concurrency, retopic_with_concurrency, BATCH_MEMORIES};
use s2m_auto::run::{run_auto, AutoConfig, RunHooks, ALL_STEPS, DB_NAME as AUTO_DB_NAME};
use s2m_auto::scan::ScanSources;
use s2m_auto::scope::{forced_reader, openclaw_roots, Reader};
use s2m_auto::semantic::{
    default_embed_concurrency, embed_model_name_from_env, load_embedder, load_reranker,
    semantic_search,
};
use s2m_auto::AutoStore;
use s2m_core::agent_metadata::load_agent_metadata_resolver;
use s2m_core::llm_extract::{shlex_split, LlmExtractBackend, LlmInputMode, SubprocessLlmExtractBackend};
use s2m_core::llm_extract_mock::MockLlmExtractBackend;
use s2m_core::models::{expand_user, path_to_posix, truncate_chars, PipelineAdapter};
use s2m_core::workspace::resolve_non_strict;
use s2m_state::distill::distill_reviews;
use s2m_state::handoff::{
    build_packet, find_message, native_summary, parse_reference, MIN_MAX_CHARS,
};
use s2m_state::handoff_find::{
    find_session, latest_session, select_session, split_session_spec, DEFAULT_HANDOFF_TOOLS,
    DEFAULT_LIMIT,
};
use s2m_state::hook_install::{agent_hooks, pinned_openclaw_state_dir, update_settings};
use s2m_state::memory_lifecycle::{revoke_memory, supersede_memory};
use s2m_state::pipeline::{run_pipeline, PipelineParams};
use s2m_state::review::{
    approve_review, inspect_review, list_review_conflicts, list_reviews, promote_reviews,
    reject_review, ReviewNotFoundError,
};
use s2m_state::review_bulk::{bulk_update_reviews, BulkFilter};
use s2m_state::review_conflicts::ConflictResolve;
use s2m_state::session_start::{
    first_time, hook_output, host_agent, is_resume, payload_session_id, release, run_hook, served,
    HookCallbacks, HookConfig,
};
use s2m_state::setup::{render as render_setup, run_setup};
use s2m_state::solidify::solidify_distill;
use s2m_state::sync_back::sync_workspace_memory;
use s2m_state::validate::validate_distill;
use s2m_state::worklog::{
    format_missing_state_db_error, generate_worklog, resolve_state_db_path, resolve_worklog_range,
};
use s2m_state::StateStore;
use serde_json::{json, Map, Value};

use crate::auto_bridge::{
    find_extra_hook_candidates, init_state_schema, render_project_memory,
    resolve_openclaw_workspace, AdapterScanProvider, DryRunScanRegistry, LazyStateStore,
    StateFileCopySink, StateScanRegistry,
};
use crate::cli::{AutoCommands, Commands, MemoryCommands, ReviewCommands};
use crate::common::{
    build_adapter, codex_homes, default_session_readers, default_source_roots,
    default_summary_readers, handoff_finders, json_value_display, json_value_str,
    open_agentic_os_index, openclaw_state_dir, parse_date, parse_source_root, selected_tools,
    tool_executables, which_executable, CliError, DEFAULT_CODEX_MEMORY_ROOT, REPORTS_KEPT,
    SUPPORTED_TOOLS,
};
use crate::review_ui::{run_review_ui, ReviewAppConfig};
use crate::review_web::{is_loopback_host, run_review_web, ReviewWebConfig};

pub fn dispatch(command: Commands) -> Result<(), CliError> {
    match command {
        Commands::Discover {
            tools,
            source_roots,
            json_output,
            agentic_os_root,
            no_agentic_os,
            include_openclaw_codex_homes,
        } => cmd_discover(
            &tools,
            &source_roots,
            json_output,
            &agentic_os_root,
            no_agentic_os,
            include_openclaw_codex_homes,
        ),
        Commands::Import {
            date,
            output,
            tools,
            workspace,
            source_roots,
            dry_run,
            agentic_os_root,
            no_agentic_os,
            agentic_os_sessions_only,
            llm_extract,
            llm_backend,
            llm_cmd,
            llm_timeout,
            llm_input,
            strict_llm,
            use_state: _,
            no_state,
            state_db,
            agent_metadata_file,
            agent_metadata_log,
            include_openclaw_codex_homes,
        } => cmd_import(ImportArgs {
            date,
            output,
            tools,
            workspace,
            source_roots,
            dry_run,
            agentic_os_root,
            no_agentic_os,
            agentic_os_sessions_only,
            llm_extract,
            llm_backend,
            llm_cmd,
            llm_timeout,
            llm_input,
            strict_llm,
            use_state: !no_state,
            state_db,
            agent_metadata_file,
            agent_metadata_log,
            include_openclaw_codex_homes,
        }),
        Commands::Distill { date, output } => cmd_distill(&date, &output),
        Commands::Validate { distill } => cmd_validate(&distill),
        Commands::Solidify { distill } => cmd_solidify(&distill),
        Commands::Worklog {
            period,
            output,
            date_from,
            date_to,
            state_db,
        } => cmd_worklog(
            period.as_deref(),
            &output,
            date_from.as_deref(),
            date_to.as_deref(),
            state_db.as_deref(),
        ),
        Commands::Sync {
            workspace,
            output,
            targets,
            dry_run,
            force,
            since_last_sync,
        } => cmd_sync(&workspace, &output, &targets, dry_run, force, since_last_sync),
        Commands::Promote { date, output } => cmd_promote(&date, &output, None, true),
        Commands::Handoff {
            workspace,
            from_tools,
            max_chars,
            source_roots,
            out,
            session,
        } => cmd_handoff(
            &workspace,
            &from_tools,
            max_chars,
            &source_roots,
            out.as_deref(),
            session.as_deref(),
        ),
        Commands::HandoffShow {
            reference,
            workspace,
            source_roots,
        } => cmd_handoff_show(&reference, &workspace, &source_roots),
        Commands::SessionStartHook {
            agent,
            event,
            once,
            observe,
            seen_dir,
            max_chars,
            max_age_hours,
            include_automated,
            memory: _,
            no_memory,
            handoff: _,
            no_handoff,
            ledger,
            codex_memory_root,
            source_roots,
            explain,
            auto_store,
            openclaw_state_dir,
        } => {
            let mut stdin_buf = String::new();
            let _ = io::stdin().read_to_string(&mut stdin_buf);
            let output_json = cmd_session_start(SessionStartArgs {
                agent: &agent,
                event: &event,
                once,
                observe,
                seen_dir: &seen_dir,
                max_chars,
                max_age_hours,
                include_automated,
                memory: !no_memory,
                handoff: !no_handoff,
                ledger: &ledger,
                codex_memory_root: &codex_memory_root,
                source_roots: &source_roots,
                explain,
                auto_store: &auto_store,
                openclaw_state_dir: openclaw_state_dir.as_deref(),
                stdin_raw: &stdin_buf,
            });
            println!("{output_json}");
            Ok(())
        }
        Commands::HookInstall {
            agent,
            settings,
            remove,
            apply,
        } => cmd_hook_install(&agent, settings.as_deref(), remove, apply),
        Commands::Setup {
            apply,
            remove,
            hooks: _,
            no_hooks,
            schedule: _,
            no_schedule,
            hour,
            minute,
            compress,
            store,
            json_output,
        } => cmd_setup(
            apply,
            remove,
            !no_hooks,
            !no_schedule,
            hour,
            minute,
            compress,
            &store,
            json_output,
        ),
        Commands::Review { command } => dispatch_review(command),
        Commands::Memory { command } => dispatch_memory(command),
        Commands::Auto { command } => dispatch_auto(command),
    }
}

fn cmd_discover(
    tools: &[String],
    source_root_args: &[String],
    json_output: bool,
    agentic_os_root: &Path,
    no_agentic_os: bool,
    include_openclaw_codex_homes: bool,
) -> Result<(), CliError> {
    let overrides = parse_source_root(source_root_args)?;
    let mut source_roots = default_source_roots();
    source_roots.extend(overrides);
    let selected = selected_tools(
        if tools.is_empty() { None } else { Some(tools) },
        &source_roots,
    )?;
    let homes = if include_openclaw_codex_homes && selected.iter().any(|t| t == "codex") {
        codex_homes(&source_roots, true)
    } else {
        Vec::new()
    };
    let (_, agentic_os_status) = open_agentic_os_index(agentic_os_root, !no_agentic_os);
    let mut rows = Vec::new();
    for tool_name in &selected {
        let root = source_roots
            .get(tool_name)
            .cloned()
            .unwrap_or_default();
        let found_execs: Vec<String> = tool_executables(tool_name)
            .iter()
            .filter(|name| which_executable(name).is_some())
            .map(|s| (*s).to_string())
            .collect();
        rows.push(json!({
            "tool": tool_name,
            "source_found": root.exists(),
            "source_root": path_to_posix(&root),
            "executables": found_execs,
            "supported": SUPPORTED_TOOLS.contains(&tool_name.as_str()),
        }));
    }
    if json_output {
        let mut payload = Map::new();
        payload.insert("tools".to_string(), Value::Array(rows));
        if !homes.is_empty() {
            payload.insert(
                "codex_homes".to_string(),
                Value::Array(
                    homes
                        .iter()
                        .map(|h| {
                            json!({
                                "home_id": h.home_id,
                                "agent": h.agent,
                                "root": path_to_posix(&h.root),
                            })
                        })
                        .collect(),
                ),
            );
        }
        if let Some(status) = agentic_os_status {
            payload.insert("agentic_os".to_string(), Value::String(status));
        }
        println!("{}", Value::Object(payload));
        return Ok(());
    }
    if let Some(status) = agentic_os_status {
        println!("{status}");
    }
    for row in rows {
        let tool_name = row.get("tool").and_then(Value::as_str).unwrap_or("");
        let source_found = row
            .get("source_found")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_root = row.get("source_root").and_then(Value::as_str).unwrap_or("");
        let execs: Vec<&str> = row
            .get("executables")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let exec_status = if execs.is_empty() {
            "missing".to_string()
        } else {
            execs.join(",")
        };
        let supported = row
            .get("supported")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        println!(
            "{tool_name} source={} root={source_root} executable={exec_status} supported={supported}",
            if source_found { "found" } else { "missing" }
        );
    }
    for home in homes {
        println!(
            "codex-home id={} agent={} root={}",
            home.home_id,
            home.agent,
            path_to_posix(&home.root)
        );
    }
    Ok(())
}

struct ImportArgs {
    date: String,
    output: PathBuf,
    tools: Vec<String>,
    workspace: Option<PathBuf>,
    source_roots: Vec<String>,
    dry_run: bool,
    agentic_os_root: PathBuf,
    no_agentic_os: bool,
    agentic_os_sessions_only: bool,
    llm_extract: bool,
    llm_backend: String,
    llm_cmd: Option<String>,
    llm_timeout: u64,
    llm_input: String,
    strict_llm: bool,
    use_state: bool,
    state_db: Option<PathBuf>,
    agent_metadata_file: PathBuf,
    agent_metadata_log: PathBuf,
    include_openclaw_codex_homes: bool,
}

fn cmd_import(args: ImportArgs) -> Result<(), CliError> {
    let parsed_date = parse_date(&args.date)?;
    let overrides = parse_source_root(&args.source_roots)?;
    let selected = selected_tools(
        if args.tools.is_empty() {
            None
        } else {
            Some(&args.tools)
        },
        &overrides,
    )?;
    let agent_metadata_resolver = if selected.iter().any(|t| t == "claude") {
        let (resolver, warnings) =
            load_agent_metadata_resolver(&args.agent_metadata_file, &args.agent_metadata_log);
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
        Some(resolver)
    } else {
        None
    };

    let mut source_roots = default_source_roots();
    source_roots.extend(overrides);
    let mut selected_roots = BTreeMap::new();
    for tool_name in &selected {
        if let Some(root) = source_roots.get(tool_name) {
            selected_roots.insert(tool_name.clone(), root.clone());
        }
    }

    let (agentic_os_index, _) =
        open_agentic_os_index(&args.agentic_os_root, !args.no_agentic_os);

    let llm_backend_box: Option<Box<dyn LlmExtractBackend>> = if args.llm_extract {
        let mode = match args.llm_input.as_str() {
            "argument" => LlmInputMode::Argument,
            "stdin" => LlmInputMode::Stdin,
            _ => {
                return Err(CliError::bad_param(
                    "--llm-input must be argument or stdin",
                ));
            }
        };
        match args.llm_backend.as_str() {
            "mock" => Some(Box::new(MockLlmExtractBackend::new(Vec::new()))),
            "subprocess" => Some(Box::new(SubprocessLlmExtractBackend::new(
                args.llm_cmd,
                args.llm_timeout,
                mode,
                args.strict_llm,
            ))),
            _ => {
                return Err(CliError::bad_param(
                    "Unsupported --llm-backend (use subprocess or mock)",
                ));
            }
        }
    } else {
        None
    };

    let state_store = if args.use_state && !args.dry_run {
        let db_path = args
            .state_db
            .unwrap_or_else(|| args.output.join("session2memory.db"));
        let db_path = expand_user(&db_path);
        Some(
            StateStore::open(&db_path, Some(&args.output))
                .map_err(|err| CliError::runtime(err.to_string()))?,
        )
    } else {
        None
    };

    let homes = if selected.iter().any(|t| t == "codex") {
        Some(codex_homes(&source_roots, args.include_openclaw_codex_homes))
    } else {
        None
    };
    if let (Some(store), Some(homes_list)) = (state_store.as_ref(), homes.as_ref()) {
        for home in homes_list {
            store
                .sources()
                .register_home(home)
                .map_err(|err| CliError::runtime(err.to_string()))?;
        }
    }

    let mut owned_adapters: BTreeMap<String, crate::common::BuiltAdapter> = BTreeMap::new();
    for tool_name in &selected {
        let Some(root) = selected_roots.get(tool_name) else {
            continue;
        };
        let homes_ref = if tool_name == "codex" {
            homes.as_deref()
        } else {
            None
        };
        if let Some(adapter) = build_adapter(tool_name, root, homes_ref) {
            owned_adapters.insert(tool_name.clone(), adapter);
        }
    }
    let adapter_refs: BTreeMap<String, &dyn PipelineAdapter> = owned_adapters
        .iter()
        .map(|(k, v)| (k.clone(), v.as_pipeline()))
        .collect();

    let result = run_pipeline(PipelineParams {
        adapters: &adapter_refs,
        output_dir: &args.output,
        date: &parsed_date,
        source_roots: &selected_roots,
        dry_run: args.dry_run,
        workspace: args.workspace.as_deref(),
        agentic_os_index: agentic_os_index.as_ref(),
        agentic_os_sessions_only: args.agentic_os_sessions_only,
        llm_backend: llm_backend_box.as_deref(),
        state_store: state_store.as_ref(),
        agent_metadata_resolver: agent_metadata_resolver.as_ref().and_then(|r| r.as_ref()),
        adapter_skipped: None,
    })
    .map_err(|err| CliError::runtime(err.to_string()))?;

    if !args.dry_run {
        let mut post_skipped: Vec<String> = Vec::new();
        for adapter in owned_adapters.values() {
            post_skipped.extend(adapter.skipped());
        }
        if !post_skipped.is_empty() {
            merge_manifest_skipped(&args.output, &post_skipped)?;
        }
    }

    println!(
        "date={parsed_date} tools={} sessions={} written={} candidates={}",
        selected.len(),
        result.session_count,
        if args.dry_run { 0 } else { 1 },
        result.candidate_count
    );
    Ok(())
}

fn merge_manifest_skipped(output_dir: &Path, extra: &[String]) -> Result<(), CliError> {
    let manifest_path = output_dir.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok(());
    }
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|err| CliError::runtime(err.to_string()))?;
    let mut val: Value = serde_json::from_str(&raw)
        .map_err(|err| CliError::runtime(err.to_string()))?;
    if let Some(obj) = val.as_object_mut() {
        let mut items: Vec<String> = obj
            .get("skipped")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        items.extend(extra.iter().cloned());
        items.sort();
        obj.insert(
            "skipped".to_string(),
            Value::Array(items.into_iter().map(Value::String).collect()),
        );
    }
    let rendered = s2m_state::timestamps::json_dumps_pretty_sorted(&val);
    fs::write(&manifest_path, rendered).map_err(|err| CliError::runtime(err.to_string()))?;
    Ok(())
}

fn cmd_distill(date: &str, output: &Path) -> Result<(), CliError> {
    let parsed_date = parse_date(date)?;
    let res = distill_reviews(output, &parsed_date).map_err(|e| CliError::bad_param(e.to_string()))?;
    println!(
        "date={parsed_date} review_rows={} approved_reviews={} candidates={} distill={}",
        res.review_rows,
        res.approved_reviews,
        res.candidates,
        path_to_posix(&res.distill_dir)
    );
    Ok(())
}

fn cmd_validate(distill_dir: &Path) -> Result<(), CliError> {
    let res = validate_distill(distill_dir).map_err(|e| CliError::bad_param(e.to_string()))?;
    println!(
        "distill={} validated={} pass={} needs_review={} blocked={}",
        path_to_posix(&res.distill_dir),
        res.validated,
        res.passed,
        res.needs_review,
        res.blocked
    );
    Ok(())
}

fn cmd_solidify(distill_dir: &Path) -> Result<(), CliError> {
    let res = solidify_distill(distill_dir).map_err(|e| CliError::bad_param(e.to_string()))?;
    println!(
        "distill={} solidified={} ready_for_review={} needs_human_review={} blocked={}",
        path_to_posix(&res.distill_dir),
        res.solidified,
        res.ready_for_review,
        res.needs_human_review,
        res.blocked
    );
    Ok(())
}

fn cmd_worklog(
    period: Option<&str>,
    output: &Path,
    date_from: Option<&str>,
    date_to: Option<&str>,
    state_db: Option<&Path>,
) -> Result<(), CliError> {
    let df = match date_from {
        Some(v) => Some(parse_date(v)?),
        None => None,
    };
    let dt = match date_to {
        Some(v) => Some(parse_date(v)?),
        None => None,
    };
    let range = resolve_worklog_range(period, df.as_deref(), dt.as_deref(), None)
        .map_err(|e| CliError::bad_param(e.to_string()))?;
    let db_path = resolve_state_db_path(output, state_db);
    if !db_path.is_file() {
        return Err(CliError::bad_param(format_missing_state_db_error(
            output,
            state_db,
            period,
            df.as_deref(),
            dt.as_deref(),
        )));
    }
    let store = StateStore::open(&db_path, Some(output))
        .map_err(|err| CliError::runtime(err.to_string()))?;
    let res = generate_worklog(output, &store, &range)
        .map_err(|err| CliError::runtime(err.to_string()))?;
    println!(
        "period={} date_from={} date_to={} entries={} workspaces={} worklog={}",
        res.label,
        res.date_from,
        res.date_to,
        res.entry_count,
        res.workspace_count,
        path_to_posix(&res.path)
    );
    Ok(())
}

fn cmd_sync(
    workspace: &Path,
    output: &Path,
    targets: &[String],
    dry_run: bool,
    force: bool,
    since_last_sync: bool,
) -> Result<(), CliError> {
    let target_slice = if targets.is_empty() {
        None
    } else {
        Some(targets)
    };
    let res = sync_workspace_memory(
        output,
        workspace,
        target_slice,
        dry_run,
        80,
        force,
        since_last_sync,
    )
    .map_err(|e| CliError::bad_param(e.to_string()))?;
    for w in res.writes {
        let action = if dry_run { "would_write" } else { "wrote" };
        let status = if w.created {
            "created"
        } else if w.changed {
            "updated"
        } else {
            "unchanged"
        };
        let backup = w
            .backup
            .as_ref()
            .map(|p| format!(" backup={}", path_to_posix(p)))
            .unwrap_or_default();
        println!(
            "workspace_id={} target={} path={} entries={} {action}={status}{backup}",
            res.workspace_id,
            w.target,
            path_to_posix(&w.path),
            w.entry_count
        );
    }
    Ok(())
}

fn handoff_roots(
    tools: Option<&[String]>,
    source_root_args: &[String],
) -> Result<BTreeMap<String, PathBuf>, CliError> {
    let mut all = default_source_roots();
    all.extend(parse_source_root(source_root_args)?);
    let finders = handoff_finders();
    let selected: Vec<String> = match tools.filter(|t| !t.is_empty()) {
        Some(list) => list.to_vec(),
        None => DEFAULT_HANDOFF_TOOLS.iter().map(|s| (*s).to_string()).collect(),
    };
    let mut out = BTreeMap::new();
    for tool in selected {
        if !finders.contains_key(&tool) {
            let mut supported: Vec<&str> = finders.keys().map(String::as_str).collect();
            supported.sort();
            return Err(CliError::bad_param(format!(
                "handoff does not support tool: {tool} (supported: {})",
                supported.join(", ")
            )));
        }
        if let Some(root) = all.get(&tool) {
            out.insert(tool, root.clone());
        }
    }
    Ok(out)
}

fn cmd_handoff(
    workspace: &Path,
    from_tools: &[String],
    max_chars: usize,
    source_roots: &[String],
    out: Option<&Path>,
    session: Option<&str>,
) -> Result<(), CliError> {
    if max_chars < MIN_MAX_CHARS {
        return Err(CliError::bad_param(format!(
            "--max-chars must be at least {MIN_MAX_CHARS}"
        )));
    }
    let finders = handoff_finders();
    let known: Vec<&str> = finders.keys().map(String::as_str).collect();
    let named_tool = session.and_then(|s| split_session_spec(s, &known).0);
    let tool_vec: Vec<String>;
    let chosen_tools = if !from_tools.is_empty() {
        Some(from_tools)
    } else if let Some(t) = named_tool {
        tool_vec = vec![t];
        Some(tool_vec.as_slice())
    } else {
        None
    };
    let roots = handoff_roots(chosen_tools, source_roots)?;
    let ws = expand_user(workspace);
    let found = if let Some(spec) = session {
        select_session(&roots, &ws, spec, &finders, DEFAULT_LIMIT)
            .map(Some)
            .map_err(|e| CliError::runtime(e.to_string()))?
    } else {
        latest_session(&roots, &ws, &finders, DEFAULT_LIMIT)
    };
    let Some(found) = found else {
        let names: Vec<&str> = roots.keys().map(String::as_str).collect();
        return Err(CliError::runtime(format!(
            "no session with conversation found for {} in: {}",
            workspace.display(),
            names.join(", ")
        )));
    };
    let summary_readers = default_summary_readers();
    let summary = native_summary(&found.record, Some(&summary_readers));
    let packet = build_packet(&found.record, Some(&summary), max_chars, 3)
        .map_err(|e| CliError::bad_param(e.to_string()))?;
    if let Some(out_path) = out {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| CliError::runtime(e.to_string()))?;
            }
        }
        fs::write(out_path, format!("{packet}\n"))
            .map_err(|e| CliError::runtime(e.to_string()))?;
        println!(
            "wrote {} chars to {}",
            packet.chars().count(),
            path_to_posix(out_path)
        );
        return Ok(());
    }
    println!("{packet}");
    Ok(())
}

fn cmd_handoff_show(
    reference: &str,
    workspace: &Path,
    source_roots: &[String],
) -> Result<(), CliError> {
    let (tool, session_id, locator) =
        parse_reference(reference).map_err(|e| CliError::bad_param(e.to_string()))?;
    let tool_slice = [tool.clone()];
    let roots = handoff_roots(Some(&tool_slice), source_roots)?;
    let root = roots
        .get(&tool)
        .ok_or_else(|| CliError::bad_param(format!("missing root for {tool}")))?;
    let finders = handoff_finders();
    let ws = expand_user(workspace);
    let record = find_session(&tool, root, &ws, &session_id, &finders, DEFAULT_LIMIT);
    let message = record.as_ref().and_then(|r| find_message(r, &locator));
    let Some(message) = message else {
        let missing = if record.is_none() {
            "session"
        } else {
            "message"
        };
        return Err(CliError::runtime(format!(
            "{missing} not found for {reference}"
        )));
    };
    println!("{}", message.text);
    Ok(())
}

pub struct SessionStartArgs<'a> {
    pub agent: &'a str,
    pub event: &'a str,
    pub once: bool,
    pub observe: bool,
    pub seen_dir: &'a Path,
    pub max_chars: usize,
    pub max_age_hours: f64,
    pub include_automated: bool,
    pub memory: bool,
    pub handoff: bool,
    pub ledger: &'a Path,
    pub codex_memory_root: &'a Path,
    pub source_roots: &'a [String],
    pub explain: bool,
    pub auto_store: &'a Path,
    pub openclaw_state_dir: Option<&'a Path>,
    pub stdin_raw: &'a str,
}

/// Pure testable entrypoint for `session-start-hook`. Always returns valid JSON and never fails.
pub fn cmd_session_start(args: SessionStartArgs<'_>) -> String {
    let env_map: BTreeMap<String, String> = env::vars().collect();
    let seen_dir = expand_user(args.seen_dir);
    let mut claimed = String::new();
    let mut host = args.agent.to_string();

    let result: Result<String, String> = (|| {
        let mut payload: Map<String, Value> = if args.stdin_raw.trim().is_empty() {
            Map::new()
        } else {
            match serde_json::from_str::<Value>(args.stdin_raw) {
                Ok(Value::Object(map)) => map,
                _ => Map::new(),
            }
        };
        host = host_agent(args.agent, &payload, &env_map);
        if args.observe {
            let sid = payload_session_id(&payload);
            if !sid.is_empty() && is_resume(&payload) {
                served(&seen_dir, args.agent, &sid);
            }
            return Ok("{}".to_string());
        }
        let sid = payload_session_id(&payload);
        if args.once || (host == "cursor" && !sid.is_empty()) {
            claimed = sid;
            if !first_time(&seen_dir, &host, &claimed, None) {
                return Ok("{}".to_string());
            }
        }
        if args.once {
            payload
                .entry("source".to_string())
                .or_insert_with(|| Value::String("startup".to_string()));
        }
        let mut all_roots = default_source_roots();
        if let Ok(overrides) = parse_source_root(args.source_roots) {
            all_roots.extend(overrides);
        }
        let mut session_roots = BTreeMap::new();
        for tool in [
            "claude",
            "codex",
            "grok",
            "antigravity",
            "muse",
            "cursor",
            "cursor-cli",
        ] {
            if let Some(root) = all_roots.get(tool) {
                session_roots.insert(tool.to_string(), root.clone());
            }
        }
        let claude_root = all_roots.get("claude").cloned().unwrap_or_default();
        let oc_dir = args
            .openclaw_state_dir
            .map(expand_user)
            .unwrap_or_else(openclaw_state_dir);
        let config = HookConfig {
            agent: host.clone(),
            session_roots,
            codex_memory_root: expand_user(args.codex_memory_root),
            claude_projects_root: claude_root,
            ledger_path: expand_user(args.ledger),
            max_chars: args.max_chars,
            max_age_hours: args.max_age_hours,
            memory_items: s2m_state::session_start::DEFAULT_MEMORY_ITEMS,
            include_automated: args.include_automated,
            memory: args.memory,
            handoff: args.handoff,
            temp_roots: s2m_state::session_start::TEMP_ROOTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            auto_db: Some(expand_user(args.auto_store).join(AUTO_DB_NAME)),
            project_memory_items: 8,
            openclaw_state_dir: Some(oc_dir),
        };
        let readers = default_session_readers();
        let summary_readers = default_summary_readers();
        let callbacks = HookCallbacks {
            readers: Some(&readers),
            summary_readers: Some(&summary_readers),
            project_memory_renderer: Some(&render_project_memory),
            openclaw_workspace_resolver: Some(&resolve_openclaw_workspace),
            extra_candidates: Some(&find_extra_hook_candidates),
        };
        let res = run_hook(&config, &payload, &env_map, None, &callbacks);
        if !claimed.is_empty() {
            served(&seen_dir, &host, &claimed);
        }
        if args.explain {
            for note in &res.notes {
                eprintln!("{note}");
            }
        }
        let hooks = agent_hooks();
        let style = hooks.get(args.agent).map(|h| h.output()).unwrap_or("claude");
        Ok(hook_output(res.context.as_deref(), args.event, style))
    })();

    match result {
        Ok(json_str) => json_str,
        Err(err) => {
            if !claimed.is_empty() {
                release(&seen_dir, &host, &claimed);
            }
            if args.explain {
                eprintln!("session-start-hook: {err}");
            }
            "{}".to_string()
        }
    }
}

fn cmd_hook_install(
    agent: &str,
    settings: Option<&Path>,
    remove: bool,
    apply: bool,
) -> Result<(), CliError> {
    let hooks = agent_hooks();
    let Some(spec) = hooks.get(agent) else {
        let names: Vec<&str> = hooks.keys().copied().collect();
        return Err(CliError::runtime(format!(
            "unknown agent '{agent}'; expected one of {}",
            names.join(", ")
        )));
    };
    let target = settings
        .map(expand_user)
        .unwrap_or_else(|| expand_user(Path::new(spec.settings)));
    let pinned = pinned_openclaw_state_dir();
    let plan = update_settings(
        &target,
        agent,
        None,
        s2m_state::hook_install::DEFAULT_SEEN_DIR,
        pinned.as_deref(),
        remove,
        apply,
        None,
    )
    .map_err(|e| CliError::runtime(e.to_string()))?;
    println!("settings: {}", path_to_posix(&plan.settings_path));
    let suffix = if apply || plan.action == "none" {
        ""
    } else {
        " (dry run)"
    };
    println!("action: {}{suffix}", plan.action);
    println!("command: {}", plan.command);
    if let Some(backup) = plan.backup_path {
        println!("backup: {}", path_to_posix(&backup));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_setup(
    apply: bool,
    remove: bool,
    hooks: bool,
    schedule: bool,
    hour: u32,
    minute: u32,
    compress: bool,
    store: &Path,
    json_output: bool,
) -> Result<(), CliError> {
    let plan = run_setup(
        store, apply, remove, hooks, schedule, hour, minute, compress, None, None, None,
    );
    if json_output {
        let encoded = serde_json::to_string_pretty(&plan)
            .map_err(|e| CliError::runtime(e.to_string()))?;
        println!("{encoded}");
    } else {
        println!("{}", render_setup(&plan));
    }
    if plan.failed() {
        return Err(CliError::silent(1));
    }
    Ok(())
}

fn dispatch_review(cmd: ReviewCommands) -> Result<(), CliError> {
    match cmd {
        ReviewCommands::List {
            date,
            output,
            status,
        } => {
            let parsed_date = parse_date(&date)?;
            let rows = list_reviews(&output, &parsed_date, status.as_deref())?;
            for row in rows {
                let durable = if row.get("durable_suggestion") == Some(&Value::Bool(true)) {
                    "durable"
                } else {
                    "daily"
                };
                let source = review_source_label(&row);
                let extraction = row
                    .get("extraction")
                    .and_then(Value::as_str)
                    .unwrap_or("marker");
                let conf = match row.get("confidence") {
                    Some(Value::Null) | None => String::new(),
                    Some(v) => format!(" confidence={v}"),
                };
                println!(
                    "{} {} {durable} extraction={extraction}{conf} {} {} {} {source}{}",
                    json_value_str(&row, "id"),
                    json_value_str(&row, "status"),
                    json_value_str(&row, "kind"),
                    json_value_str(&row, "workspace_id"),
                    json_value_str(&row, "evidence_id"),
                    json_value_display(&row, "text")
                );
            }
            Ok(())
        }
        ReviewCommands::Ui { date, output } => {
            let parsed_date = parse_date(&date)?;
            run_review_ui(ReviewAppConfig {
                output_dir: output,
                date: parsed_date,
            })
            .map_err(|e| CliError::runtime(e.to_string()))
        }
        ReviewCommands::Web {
            date,
            output,
            host,
            port,
        } => {
            let parsed_date = parse_date(&date)?;
            if !is_loopback_host(&host) {
                return Err(CliError::bad_param(format!(
                    "review web refuses non-loopback host '{host}'; use 127.0.0.1, localhost, or [::1]"
                )));
            }
            run_review_web(ReviewWebConfig::new(output, parsed_date), &host, port)
                .map_err(|e| CliError::runtime(e.to_string()))
        }
        ReviewCommands::Inspect {
            review_id,
            date,
            output,
        } => {
            let parsed_date = parse_date(&date)?;
            let readers = default_session_readers();
            let inspection = inspect_review(&output, &parsed_date, &review_id, Some(&readers))
                .map_err(|err| {
                    if err.downcast_ref::<ReviewNotFoundError>().is_some() {
                        CliError::bad_param(err.to_string())
                    } else {
                        CliError::runtime(err.to_string())
                    }
                })?;
            let row = &inspection.row;
            let durable = if row.get("durable_suggestion") == Some(&Value::Bool(true)) {
                "durable"
            } else {
                "daily"
            };
            println!(
                "id={} status={} durable={durable} kind={} workspace={} evidence={}",
                json_value_str(row, "id"),
                json_value_str(row, "status"),
                json_value_str(row, "kind"),
                json_value_str(row, "workspace_id"),
                json_value_str(row, "evidence_id"),
            );
            println!("candidate:");
            println!("{}", json_value_display(row, "text"));
            println!("evidence:");
            match inspection.evidence {
                None => println!("missing"),
                Some(ev) => println!(
                    "tool={} session={} source={} lines={}-{} digest={}",
                    json_value_str(&ev, "tool"),
                    json_value_str(&ev, "session_id"),
                    json_value_str(&ev, "source_path"),
                    json_value_display(&ev, "message_start"),
                    json_value_display(&ev, "message_end"),
                    json_value_str(&ev, "digest"),
                ),
            }
            println!("preview:");
            println!("{}", inspection.preview);
            Ok(())
        }
        ReviewCommands::Approve {
            review_id,
            date,
            output,
            note,
            durable,
        } => {
            let parsed_date = parse_date(&date)?;
            let res = approve_review(&output, &parsed_date, &review_id, note.as_deref(), durable)
                .map_err(|err| {
                    if err.downcast_ref::<ReviewNotFoundError>().is_some() {
                        CliError::bad_param(err.to_string())
                    } else {
                        CliError::runtime(err.to_string())
                    }
                })?;
            println!("date={parsed_date} id={} status={}", res.review_id, res.status);
            Ok(())
        }
        ReviewCommands::Reject {
            review_id,
            date,
            output,
            note,
        } => {
            let parsed_date = parse_date(&date)?;
            let res = reject_review(&output, &parsed_date, &review_id, note.as_deref()).map_err(
                |err| {
                    if err.downcast_ref::<ReviewNotFoundError>().is_some() {
                        CliError::bad_param(err.to_string())
                    } else {
                        CliError::runtime(err.to_string())
                    }
                },
            )?;
            println!("date={parsed_date} id={} status={}", res.review_id, res.status);
            Ok(())
        }
        ReviewCommands::ApproveBulk {
            date,
            output,
            status,
            kinds,
            workspace_id,
            tool,
            review_ids,
            durable,
            note,
            dry_run,
        } => {
            let parsed_date = parse_date(&date)?;
            let filter = BulkFilter {
                status: Some(status),
                kinds: (!kinds.is_empty()).then(|| kinds.into_iter().collect::<BTreeSet<_>>()),
                workspace_id,
                tool,
                review_ids: (!review_ids.is_empty())
                    .then(|| review_ids.into_iter().collect::<BTreeSet<_>>()),
            };
            let res = bulk_update_reviews(
                &output,
                &parsed_date,
                "approved",
                &filter,
                durable.then_some(true),
                note.as_deref(),
                dry_run,
            )?;
            println!(
                "date={parsed_date} matched={} updated={} skipped={}",
                res.matched, res.updated, res.skipped
            );
            Ok(())
        }
        ReviewCommands::RejectBulk {
            date,
            output,
            status,
            kinds,
            workspace_id,
            tool,
            review_ids,
            note,
            dry_run,
        } => {
            let parsed_date = parse_date(&date)?;
            let filter = BulkFilter {
                status: Some(status),
                kinds: (!kinds.is_empty()).then(|| kinds.into_iter().collect::<BTreeSet<_>>()),
                workspace_id,
                tool,
                review_ids: (!review_ids.is_empty())
                    .then(|| review_ids.into_iter().collect::<BTreeSet<_>>()),
            };
            let res = bulk_update_reviews(
                &output,
                &parsed_date,
                "rejected",
                &filter,
                None,
                note.as_deref(),
                dry_run,
            )?;
            println!(
                "date={parsed_date} matched={} updated={} skipped={}",
                res.matched, res.updated, res.skipped
            );
            Ok(())
        }
        ReviewCommands::Conflicts {
            date,
            output,
            json_output,
        } => {
            let parsed_date = parse_date(&date)?;
            let groups = list_review_conflicts(&output, &parsed_date)?;
            if json_output {
                println!("{}", Value::Array(groups));
                return Ok(());
            }
            if groups.is_empty() {
                println!("date={parsed_date} conflicts=0");
                return Ok(());
            }
            println!("date={parsed_date} conflicts={}", groups.len());
            for group in groups {
                let Some(obj) = group.as_object() else {
                    continue;
                };
                let ids: Vec<&str> = obj
                    .get("review_ids")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                println!(
                    "{} workspace={} kind={} reviews={}",
                    json_value_str(obj, "conflict_id"),
                    json_value_str(obj, "workspace_id"),
                    json_value_str(obj, "kind"),
                    ids.join(",")
                );
            }
            Ok(())
        }
        ReviewCommands::Promote {
            date,
            output,
            resolve,
        } => {
            let mode = match resolve {
                Some(ref raw) => Some(raw.parse::<ConflictResolve>().map_err(CliError::bad_param)?),
                None => None,
            };
            cmd_promote(&date, &output, mode, false)
        }
    }
}

fn cmd_promote(
    date: &str,
    output: &Path,
    resolve: Option<ConflictResolve>,
    legacy_silent: bool,
) -> Result<(), CliError> {
    let parsed_date = parse_date(date)?;
    let res = promote_reviews(output, &parsed_date, resolve)?;
    if res.blocked {
        if !legacy_silent {
            eprintln!(
                "date={parsed_date} reviewed={} promoted=0 conflicts={}",
                res.reviewed, res.conflicts
            );
        }
        return Err(CliError::silent(2));
    }
    println!(
        "date={parsed_date} reviewed={} promoted={} skipped_duplicate={} skipped_conflict={}",
        res.reviewed, res.promoted, res.skipped_duplicate, res.skipped_conflict
    );
    Ok(())
}

fn review_source_label(row: &Map<String, Value>) -> String {
    let Some(source) = row.get("source").and_then(Value::as_object) else {
        return String::new();
    };
    let tool = json_value_str(source, "tool");
    let session_id = json_value_str(source, "session_id");
    let start = json_value_display(source, "message_start");
    let end = json_value_display(source, "message_end");
    if tool.is_empty() || session_id.is_empty() || start.is_empty() || end.is_empty() {
        return String::new();
    }
    format!("source={tool} session={session_id} lines={start}-{end} ")
}

fn dispatch_memory(cmd: MemoryCommands) -> Result<(), CliError> {
    match cmd {
        MemoryCommands::Revoke {
            memory_entry_id,
            output,
        } => {
            let res = revoke_memory(&output, &memory_entry_id)
                .map_err(|e| CliError::bad_param(e.to_string()))?;
            println!(
                "id={} status={} exported_workspaces={} synced_targets={}",
                res.memory_entry_id,
                res.status,
                res.exported_workspaces.len(),
                res.synced_targets
            );
            Ok(())
        }
        MemoryCommands::Supersede {
            old_id,
            new_id,
            output,
        } => {
            let res = supersede_memory(&output, &old_id, &new_id)
                .map_err(|e| CliError::bad_param(e.to_string()))?;
            println!(
                "id={} status={} exported_workspaces={} synced_targets={}",
                res.memory_entry_id,
                res.status,
                res.exported_workspaces.len(),
                res.synced_targets
            );
            Ok(())
        }
    }
}

fn effective_reader(requested: &str) -> Result<Reader, CliError> {
    if requested != "coding" && requested != "openclaw" {
        return Err(CliError::bad_param("--reader must be coding or openclaw"));
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let oc_dir = openclaw_state_dir();
    let env_map: std::collections::HashMap<String, String> = env::vars().collect();
    if let Some(forced) = forced_reader(&env_map, &cwd, &oc_dir) {
        return Ok(forced);
    }
    Ok(if requested == "openclaw" {
        Reader::Openclaw
    } else {
        Reader::Coding
    })
}

fn save_auto_report(store_dir: &Path, report: &Value) -> Result<PathBuf, CliError> {
    let logs = store_dir.join("logs");
    fs::create_dir_all(&logs).map_err(|e| CliError::runtime(e.to_string()))?;
    let stem = format!("run-{}", Local::now().format("%Y%m%d-%H%M%S"));
    let mut path = logs.join(format!("{stem}.json"));
    let mut extra = 0usize;
    while path.exists() {
        extra += 1;
        path = logs.join(format!("{stem}-{extra}.json"));
    }
    let body = serde_json::to_string_pretty(report).map_err(|e| CliError::runtime(e.to_string()))?;
    fs::write(&path, format!("{body}\n")).map_err(|e| CliError::runtime(e.to_string()))?;

    let is_scheduled_name = |name: &str| -> bool {
        let Some(rest) = name.strip_prefix("run-").and_then(|s| s.strip_suffix(".json")) else {
            return false;
        };
        let bytes = rest.as_bytes();
        if bytes.len() < 15 {
            return false;
        }
        bytes[..8].iter().all(u8::is_ascii_digit)
            && bytes[8] == b'-'
            && bytes[9..15].iter().all(u8::is_ascii_digit)
            && (bytes.len() == 15
                || (bytes.len() > 16
                    && bytes[15] == b'-'
                    && bytes[16..].iter().all(u8::is_ascii_digit)))
    };

    if let Ok(rd) = fs::read_dir(&logs) {
        let mut scheduled: Vec<(std::time::SystemTime, String, PathBuf)> = rd
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !is_scheduled_name(&name) {
                    return None;
                }
                let mtime = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                Some((mtime, name, e.path()))
            })
            .collect();
        scheduled.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (_, _, old) in scheduled.into_iter().skip(REPORTS_KEPT) {
            let _ = fs::remove_file(old);
        }
    }
    Ok(path)
}

fn dispatch_auto(cmd: AutoCommands) -> Result<(), CliError> {
    match cmd {
        AutoCommands::Run {
            store,
            steps,
            since_days,
            rescan,
            max_llm_calls,
            max_reconcile_calls,
            max_retopic_calls,
            llm_concurrency,
            embed_concurrency,
            curate_scopes,
            llm_cmd,
            index_cmd,
            openclaw: _,
            no_openclaw,
            dry_run,
            json_output,
            save_report,
        } => {
            for s in &curate_scopes {
                if s != "coding" && s != "openclaw" {
                    return Err(CliError::bad_param(
                        "--curate-scope must be coding or openclaw",
                    ));
                }
            }
            for step in &steps {
                if !ALL_STEPS.contains(&step.as_str()) {
                    return Err(CliError::bad_param(format!(
                        "unknown step {step}; choose from {}",
                        ALL_STEPS.join(", ")
                    )));
                }
            }
            let include_openclaw = !no_openclaw;
            let roots = default_source_roots();
            let oc_dir = openclaw_state_dir();
            let homes = codex_homes(&roots, include_openclaw);
            let sources = ScanSources {
                codex_homes: homes.clone(),
                claude_root: roots.get("claude").cloned(),
                grok_root: roots.get("grok").cloned(),
                muse_root: roots.get("muse").cloned(),
                antigravity_root: roots.get("antigravity").cloned(),
                cursor_root: roots.get("cursor").cloned(),
                cursor_cli_root: roots.get("cursor-cli").cloned(),
                openclaw_agents_root: if include_openclaw {
                    roots.get("openclaw-native").cloned()
                } else {
                    None
                },
                codex_memory_root: Some(expand_user(Path::new(DEFAULT_CODEX_MEMORY_ROOT))),
                openclaw_roots: openclaw_roots(&oc_dir),
            };
            let store_dir = expand_user(&store);
            let mut config = AutoConfig::new(store_dir.clone(), sources);
            config.compress_homes = homes
                .into_iter()
                .filter(|h| h.home_id != "codex@main")
                .collect();
            if !steps.is_empty() {
                config.steps = steps;
            }
            config.since_days = since_days;
            config.rescan = rescan;
            config.max_llm_calls = max_llm_calls;
            config.max_reconcile_calls = max_reconcile_calls;
            config.max_retopic_calls = max_retopic_calls;
            config.llm_concurrency = llm_concurrency
                .unwrap_or_else(default_llm_concurrency)
                .max(1);
            config.embed_concurrency = embed_concurrency
                .unwrap_or_else(default_embed_concurrency)
                .max(1);
            config.curate_scopes = (!curate_scopes.is_empty()).then_some(curate_scopes);
            config.llm_command = llm_cmd;
            config.index_command = match index_cmd {
                Some(ref raw) => shlex_split(raw).map_err(CliError::bad_param)?,
                None => Vec::new(),
            };
            config.dry_run = dry_run;

            let provider = AdapterScanProvider;
            let lazy_state = (!dry_run)
                .then(|| LazyStateStore::new(store_dir.join(AUTO_DB_NAME), store_dir.clone()));
            let mut scan_reg = lazy_state.as_ref().map(StateScanRegistry::new);
            let mut dry_reg = dry_run
                .then(|| DryRunScanRegistry::from_db_read_only(&store_dir.join(AUTO_DB_NAME)));
            let mut copy_sink = lazy_state.as_ref().map(StateFileCopySink::new);
            let registry_ref: Option<&mut dyn s2m_auto::scan::ScanRegistry> = if dry_run {
                dry_reg
                    .as_mut()
                    .map(|r| r as &mut dyn s2m_auto::scan::ScanRegistry)
            } else {
                scan_reg
                    .as_mut()
                    .map(|r| r as &mut dyn s2m_auto::scan::ScanRegistry)
            };
            let hooks = RunHooks {
                provider: Some(&provider),
                registry: registry_ref,
                copy_sink: copy_sink
                    .as_mut()
                    .map(|c| c as &mut dyn s2m_auto::FileCopySink),
                init_schema: Some(&init_state_schema),
                ..RunHooks::default()
            };
            let report = run_auto(&config, hooks, None)
                .map_err(|e| CliError::runtime(e.to_string()))?;
            drop(lazy_state);

            if save_report && !dry_run {
                let saved = save_auto_report(&store_dir, &report)?;
                if !json_output {
                    println!("report={}", path_to_posix(&saved));
                    return Ok(());
                }
            }
            if json_output {
                let encoded = serde_json::to_string_pretty(&report)
                    .map_err(|e| CliError::runtime(e.to_string()))?;
                println!("{encoded}");
                return Ok(());
            }
            if let Some(obj) = report.as_object() {
                for (k, v) in obj {
                    println!("{k}: {v}");
                }
            } else {
                println!("{report}");
            }
            Ok(())
        }
        AutoCommands::Status { store } => {
            let db_path = expand_user(&store).join(AUTO_DB_NAME);
            let Some(opened) = AutoStore::open_read_only(&db_path)? else {
                return Err(CliError::runtime(
                    "no store yet; run `session2memory auto run` first",
                ));
            };
            println!(
                "{}",
                serde_json::to_string(&opened.counts()?)
                    .map_err(|e| CliError::runtime(e.to_string()))?
            );
            if let Some((run_id, finished_at, report)) = opened.last_run()? {
                println!(
                    "last run {run_id} finished {}",
                    finished_at.unwrap_or_default()
                );
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .map_err(|e| CliError::runtime(e.to_string()))?
                );
            }
            Ok(())
        }
        AutoCommands::Search {
            query,
            mode,
            rerank: _,
            no_rerank,
            workspace,
            reader,
            limit,
            store,
        } => {
            let scope = effective_reader(&reader)?;
            if !matches!(mode.as_str(), "auto" | "keyword" | "semantic") {
                return Err(CliError::bad_param(
                    "--mode must be auto, keyword or semantic",
                ));
            }
            let db_path = expand_user(&store).join(AUTO_DB_NAME);
            let Some(opened) = AutoStore::open_read_only(&db_path)? else {
                return Err(CliError::silent(1));
            };
            let project = workspace
                .as_ref()
                .map(|p| path_to_posix(&resolve_non_strict(&expand_user(p))));
            let mut hits = None;
            let model_name = embed_model_name_from_env();
            if mode != "keyword"
                && opened
                    .has_vectors(&model_name, project.as_deref(), scope)
                    .unwrap_or(false)
            {
                let embedder_res = load_embedder(None);
                let reranker = if no_rerank {
                    None
                } else {
                    load_reranker(None).ok().flatten()
                };
                match embedder_res {
                    Ok(Some(embedder)) => {
                        match semantic_search(
                            &opened,
                            &query,
                            embedder.as_ref(),
                            reranker.as_deref(),
                            project.as_deref(),
                            scope,
                            limit,
                            s2m_auto::semantic::RERANK_POOL,
                        ) {
                            Ok(Some(found)) => hits = Some(found),
                            Ok(None) => {}
                            Err(err) => {
                                eprintln!("semantic search failed ({err})");
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        eprintln!("semantic search failed ({err})");
                    }
                }
            }
            let final_hits = match hits {
                Some(h) => h,
                None => {
                    if mode == "semantic" {
                        eprintln!(
                            "semantic search is unavailable (run `auto run --step embed` with the embedding service configured); using keyword search"
                        );
                    }
                    opened.search(&query, project.as_deref(), scope, limit)?
                }
            };
            if final_hits.is_empty() {
                println!("no match");
                return Ok(());
            }
            for hit in final_hits {
                println!(
                    "[{}] {}｜{}\n  {}",
                    hit.kind,
                    hit.reference,
                    hit.project.as_deref().unwrap_or("-"),
                    truncate_chars(&hit.text, 500)
                );
            }
            Ok(())
        }
        AutoCommands::Topics {
            name,
            reader,
            limit,
            store,
        } => {
            let scope = effective_reader(&reader)?;
            let db_path = expand_user(&store).join(AUTO_DB_NAME);
            let Some(opened) = AutoStore::open_read_only(&db_path)? else {
                return Err(CliError::silent(1));
            };
            let found: Vec<_> = opened
                .topics(scope, None)?
                .into_iter()
                .filter(|t| t.active > 0)
                .collect();
            let Some(name) = name else {
                for t in &found {
                    let about = match t.description.as_deref() {
                        Some(d) if !d.is_empty() => format!("｜{d}"),
                        _ => String::new(),
                    };
                    println!("{}｜{} 筆{about}", t.name, t.active);
                }
                if found.is_empty() {
                    println!("no topics yet");
                }
                return Ok(());
            };
            let wanted = name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            let exact: Vec<_> = found
                .iter()
                .filter(|t| t.name.to_lowercase() == wanted)
                .collect();
            let chosen: Vec<_> = if !exact.is_empty() {
                exact
            } else {
                found
                    .iter()
                    .filter(|t| t.name.to_lowercase().contains(&wanted))
                    .collect()
            };
            if chosen.is_empty() {
                println!("no topic with that name; run `session2memory auto topics` for the list");
                return Err(CliError::silent(1));
            }
            for t in chosen {
                println!("# {}", t.name);
                let topic_filter = [t.topic_id.clone()];
                let rows = opened.memories(
                    None,
                    Some("active"),
                    scope,
                    limit,
                    Some(&topic_filter),
                )?;
                for row in rows {
                    println!("- [{}] {}", row.kind, row.text);
                }
            }
            Ok(())
        }
        AutoCommands::Retopic {
            max_calls,
            dry_run,
            refile_topics,
            llm_command,
            llm_concurrency,
            store,
        } => {
            let db_path = expand_user(&store).join(AUTO_DB_NAME);
            if !db_path.is_file() {
                return Err(CliError::silent(1));
            }
            if dry_run {
                let Some(opened) = AutoStore::open_read_only(&db_path)? else {
                    return Err(CliError::silent(1));
                };
                let unfiled = if opened.has_topics() {
                    opened.unfiled_memories(5000)?
                } else {
                    opened.memories(None, Some("active"), Reader::Coding, 5000, None)?
                };
                let by_agent = unfiled.iter().filter(|r| r.scope == "openclaw").count();
                let rest = unfiled.len() - by_agent;
                let calls = if rest == 0 {
                    0
                } else {
                    rest.div_ceil(BATCH_MEMORIES) + 1
                };
                println!(
                    "{}",
                    json!({
                        "unfiled": unfiled.len(),
                        "by_agent": by_agent,
                        "by_topic": rest,
                        "calls": calls,
                    })
                );
                return Ok(());
            }
            let writable = AutoStore::open(&db_path)?;
            let owned_runner = default_runner_fn(
                llm_command.as_deref(),
                std::time::Duration::from_secs(300),
            );
            let concurrency = llm_concurrency
                .unwrap_or_else(default_llm_concurrency)
                .max(1);
            let runner_ref = owned_runner.as_ref();
            let report =
                retopic_with_concurrency(&writable, runner_ref, max_calls, None, !refile_topics, concurrency)?;
            let mut result = Map::new();
            result.insert(
                "file".to_string(),
                serde_json::to_value(&report).unwrap_or(Value::Null),
            );
            if refile_topics {
                let left = max_calls.saturating_sub(report.llm_calls);
                let ref_report =
                    refile_with_concurrency(&writable, runner_ref, left, None, false, concurrency)?;
                result.insert(
                    "refile".to_string(),
                    serde_json::to_value(&ref_report).unwrap_or(Value::Null),
                );
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&Value::Object(result))
                    .map_err(|e| CliError::runtime(e.to_string()))?
            );
            Ok(())
        }
        AutoCommands::Optimize {
            store,
            no_sidecars,
            json_output,
        } => {
            let db_path = expand_user(&store).join(AUTO_DB_NAME);
            if !db_path.is_file() {
                return Err(CliError::runtime(
                    "no store yet; run `session2memory auto run` first",
                ));
            }
            let writable = AutoStore::open(&db_path)?;
            let report = writable.optimize_with_options(!no_sidecars)?;
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .map_err(|e| CliError::runtime(e.to_string()))?
                );
            } else {
                println!(
                    "indexes_ensured={} stats_triggers={} search_docs={} vector_indexes={} \
                     sidecar_bytes={} db_bytes_before={} db_bytes_after={} elapsed_ms={:.2}",
                    report.indexes_ensured,
                    report.stats_triggers_installed,
                    report.search_index_docs,
                    report.vector_indexes.len(),
                    report.sidecar_bytes,
                    report.db_bytes_before,
                    report.db_bytes_after,
                    report.elapsed_ms
                );
            }
            Ok(())
        }
        AutoCommands::Serve { store } => crate::serve::run_serve(&store)
            .map_err(|e| CliError::runtime(e.to_string())),
        AutoCommands::Rehome { dry_run, store } => {
            let db_path = expand_user(&store).join(AUTO_DB_NAME);
            if !db_path.is_file() {
                return Err(CliError::silent(1));
            }
            let opened = AutoStore::open(&db_path)?;
            let report = rehome(&opened, &openclaw_roots(&openclaw_state_dir()), dry_run)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&report)
                    .map_err(|e| CliError::runtime(e.to_string()))?
            );
            Ok(())
        }
        AutoCommands::Memory {
            workspace,
            retire,
            all_statuses,
            reader,
            store,
        } => {
            let scope = effective_reader(&reader)?;
            let project = path_to_posix(&resolve_non_strict(&expand_user(&workspace)));
            let db_path = expand_user(&store).join(AUTO_DB_NAME);
            if let Some(mem_id) = retire {
                if !db_path.is_file() {
                    return Err(CliError::silent(1));
                }
                let writable = AutoStore::open(&db_path)?;
                let target = writable.get_memory(&mem_id)?;
                let allowed = target.as_ref().is_some_and(|t| {
                    t.project == project && (scope == Reader::Coding || t.scope == "openclaw")
                });
                let changed = if allowed {
                    writable.set_memory_status(
                        &mem_id,
                        "retired",
                        "retired by hand",
                        None,
                        &[],
                    )?
                } else {
                    false
                };
                println!(
                    "{}",
                    if changed {
                        "retired"
                    } else {
                        "no active memory with that id"
                    }
                );
                return Ok(());
            }
            let Some(opened) = AutoStore::open_read_only(&db_path)? else {
                return Err(CliError::silent(1));
            };
            let status_filter = if all_statuses { None } else { Some("active") };
            let rows = opened.memories(Some(&project), status_filter, scope, 500, None)?;
            for row in &rows {
                println!(
                    "{}｜{}｜{}｜{}",
                    row.memory_id, row.status, row.kind, row.text
                );
            }
            if rows.is_empty() {
                println!("no memory for this workspace");
            }
            Ok(())
        }
        AutoCommands::Console(args) => cmd_auto_console(ConsoleArgs {
            view: &args.view,
            project: args.project.as_deref(),
            memory_id: args.memory_id.as_deref(),
            key: args.key.as_deref(),
            status: &args.status,
            tool: args.tool.as_deref(),
            reason: &args.reason,
            query: args.query.as_deref(),
            text: args.text.as_deref(),
            kind: args.kind.as_deref(),
            pending: args.pending,
            scope: args.scope.as_deref(),
            topic: args.topic.as_deref(),
            into: args.into.as_deref(),
            name: args.name.as_deref(),
            description: args.description.as_deref(),
            limit: args.limit,
            offset: args.offset,
            store: &args.store,
        }),
    }
}

pub struct ConsoleArgs<'a> {
    pub view: &'a str,
    pub project: Option<&'a str>,
    pub memory_id: Option<&'a str>,
    pub key: Option<&'a str>,
    pub status: &'a str,
    pub tool: Option<&'a str>,
    pub reason: &'a str,
    pub query: Option<&'a str>,
    pub text: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub pending: bool,
    pub scope: Option<&'a str>,
    pub topic: Option<&'a str>,
    pub into: Option<&'a str>,
    pub name: Option<&'a str>,
    pub description: Option<&'a str>,
    pub limit: usize,
    pub offset: usize,
    pub store: &'a Path,
}

fn console_fail(message: impl Into<String>) -> CliError {
    CliError::stdout_json(1, err_envelope(message).to_string())
}

fn console_need_str<'a>(view: &str, value: Option<&'a str>, option: &str) -> Result<&'a str, String> {
    match value {
        Some(v) if !v.is_empty() => Ok(v),
        _ => Err(format!("{view} needs {option}")),
    }
}

/// Shared console view/mutation executor used by both `auto console` and `auto serve`.
pub fn execute_console_view(
    opened: &AutoStore,
    store_dir: &Path,
    args: &ConsoleArgs<'_>,
) -> Result<Option<Value>, String> {
    let view = args.view;
    let reason_opt = (!args.reason.is_empty()).then_some(args.reason);
    match view {
        "overview" => console::overview(opened, store_dir)
            .map(Some)
            .map_err(|e| e.to_string()),
        "projects" => console::projects(opened)
            .map(|v| Some(Value::Array(v)))
            .map_err(|e| e.to_string()),
        "memories" => console::memories(
            opened,
            args.project,
            args.scope,
            args.topic,
            args.status,
            2000,
        )
        .map(|v| Some(Value::Array(v)))
        .map_err(|e| e.to_string()),
        "memory" => console::memory(opened, console_need_str(view, args.memory_id, "--id")?)
            .map_err(|e| e.to_string()),
        "search" => console::search(
            opened,
            console_need_str(view, args.query, "--query")?,
            args.project,
            args.scope,
            args.status,
            args.limit,
        )
        .map(|v| Some(Value::Array(v)))
        .map_err(|e| e.to_string()),
        "sessions" => console::sessions(
            opened,
            args.project,
            args.tool,
            args.scope,
            args.query,
            args.pending,
            args.limit,
            args.offset,
        )
        .map(|v| Some(Value::Array(v)))
        .map_err(|e| e.to_string()),
        "session" => console::session(opened, console_need_str(view, args.key, "--key")?)
            .map_err(|e| e.to_string()),
        "runs" => console::runs(opened, args.limit)
            .map(|v| Some(Value::Array(v)))
            .map_err(|e| e.to_string()),
        "retire" => console::retire(
            opened,
            console_need_str(view, args.memory_id, "--id")?,
            console_need_str(view, reason_opt, "--reason")?,
        )
        .map(Some)
        .map_err(|e| e.to_string()),
        "restore" => console::restore(
            opened,
            console_need_str(view, args.memory_id, "--id")?,
            console_need_str(view, reason_opt, "--reason")?,
        )
        .map(Some)
        .map_err(|e| e.to_string()),
        "edit" => console::edit(
            opened,
            console_need_str(view, args.memory_id, "--id")?,
            console_need_str(view, args.text, "--text")?,
            console_need_str(view, reason_opt, "--reason")?,
        )
        .map(Some)
        .map_err(|e| e.to_string()),
        "add" => {
            if args.topic.is_none() {
                console_need_str(view, args.project, "--topic")?;
            }
            console::add(
                opened,
                args.project,
                console_need_str(view, args.kind, "--kind")?,
                console_need_str(view, args.text, "--text")?,
                console_need_str(view, reason_opt, "--reason")?,
                args.topic,
            )
            .map(Some)
            .map_err(|e| e.to_string())
        }
        "topics" => console::topics(opened, args.scope)
            .map(|v| Some(Value::Array(v)))
            .map_err(|e| e.to_string()),
        "move" => console::move_memory(
            opened,
            console_need_str(view, args.memory_id, "--id")?,
            console_need_str(view, args.topic, "--topic")?,
            console_need_str(view, reason_opt, "--reason")?,
        )
        .map(Some)
        .map_err(|e| e.to_string()),
        "topic-add" => console::topic_add(
            opened,
            console_need_str(view, args.name, "--name")?,
            args.scope.unwrap_or("coding"),
            args.description,
        )
        .map(Some)
        .map_err(|e| e.to_string()),
        "topic-edit" => {
            if args.name.is_none() && args.description.is_none() {
                console_need_str(view, args.name, "--name")?;
            }
            console::topic_edit(
                opened,
                console_need_str(view, args.topic, "--topic")?,
                args.name,
                args.description,
            )
            .map(Some)
            .map_err(|e| e.to_string())
        }
        "topic-merge" => console::topic_merge(
            opened,
            console_need_str(view, args.topic, "--topic")?,
            console_need_str(view, args.into, "--into")?,
            console_need_str(view, reason_opt, "--reason")?,
        )
        .map(Some)
        .map_err(|e| e.to_string()),
        "requeue" => console::requeue(opened, console_need_str(view, args.key, "--key")?)
            .map(Some)
            .map_err(|e| e.to_string()),
        _ => console::skip(opened, console_need_str(view, args.key, "--key")?)
            .map(Some)
            .map_err(|e| e.to_string()),
    }
}

fn cmd_auto_console(args: ConsoleArgs<'_>) -> Result<(), CliError> {
    let view = args.view;
    if !crate::common::CONSOLE_VIEWS.contains(&view) {
        return Err(console_fail(format!(
            "unknown view {view}; choose from {}",
            crate::common::CONSOLE_VIEWS.join(", ")
        )));
    }
    if args.status != "all" && !console::STATUSES.contains(&args.status) {
        return Err(console_fail(format!("unknown status {}", args.status)));
    }
    if !matches!(args.scope, None | Some("coding") | Some("openclaw")) {
        return Err(console_fail(format!(
            "unknown scope {}",
            args.scope.unwrap_or("")
        )));
    }
    let store_dir = expand_user(args.store);
    let db_path = store_dir.join(AUTO_DB_NAME);
    if !db_path.is_file() {
        return Err(console_fail(format!(
            "no store at {}; run `session2memory auto run` first",
            path_to_posix(&store_dir)
        )));
    }
    let writes = crate::common::CONSOLE_WRITES.contains(&view);
    let opened = if writes {
        AutoStore::open(&db_path).map_err(|e| console_fail(e.to_string()))?
    } else {
        AutoStore::open_read_only(&db_path)
            .map_err(|e| console_fail(e.to_string()))?
            .ok_or_else(|| console_fail(format!("cannot open {}", path_to_posix(&db_path))))?
    };

    let data = execute_console_view(&opened, &store_dir, &args).map_err(console_fail)?;
    let Some(payload) = data else {
        return Err(console_fail("not found"));
    };
    println!("{}", ok_envelope(payload));
    Ok(())
}
