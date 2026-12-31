//! Integration and unit tests for `s2m-cli` (`session2memory` binary).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::io::Write;

use clap::Parser;
use crossterm::event::KeyCode;
use s2m_auto::store::{AddMemoryInput, AutoStore};
use s2m_cli::cli::{AutoCommands, Cli, Commands, ReviewCommands};
use s2m_cli::commands::{cmd_session_start, SessionStartArgs};
use s2m_cli::review_ui::{ReviewAppConfig, ReviewAppState};
use s2m_cli::review_web::{
    allowed_hosts, constant_time_eq, generate_csrf_token, handle_http_request, is_loopback_host,
    run_review_web, ReviewWebConfig,
};
use serde_json::Value;
use tempfile::TempDir;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_session2memory")
}

fn run_cli(args: &[&str], env_overrides: &[(&str, &Path)]) -> Output {
    let mut cmd = Command::new(bin_path());
    cmd.args(args);
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn session2memory")
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/fixtures")
}

fn write_codex_fixture(root: &Path, workspace: &Path) -> PathBuf {
    let day_dir = root.join("2026/05/22");
    fs::create_dir_all(&day_dir).expect("mkdir day");
    let rollout = day_dir.join("rollout-2026-05-22T10-00-00-sess1.jsonl");
    let ws = workspace.to_string_lossy();
    let lines = [
        serde_json::json!({
            "type": "session_meta",
            "payload": {
                "id": "sess-codex-1",
                "cwd": ws,
                "timestamp": "2026-05-22T10:00:00Z"
            }
        }),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-05-22T10:01:00Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "Please implement the CLI parity layer and remember we always use strict mypy." }]
            }
        }),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-05-22T10:02:00Z",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Decision: keep strict loopback-only host validation in review web." }]
            }
        }),
    ];
    let mut body = String::new();
    for line in lines {
        body.push_str(&line.to_string());
        body.push('\n');
    }
    fs::write(&rollout, body).expect("write rollout");
    rollout
}

fn write_review_queue(output_dir: &Path, date: &str, rows: &[Value]) {
    let review_dir = output_dir.join("review");
    let evidence_dir = output_dir.join("evidence");
    fs::create_dir_all(&review_dir).expect("mkdir review");
    fs::create_dir_all(&evidence_dir).expect("mkdir evidence");
    let mut body = String::new();
    for r in rows {
        body.push_str(&r.to_string());
        body.push('\n');
    }
    fs::write(review_dir.join(format!("{date}.jsonl")), body).expect("write review");
    fs::write(evidence_dir.join("index.jsonl"), "").expect("write evidence");
}

#[test]
fn cli_parses_all_command_groups_and_aliases() {
    let c = Cli::try_parse_from(["session2memory", "discover", "--json"]).expect("discover");
    assert!(matches!(c.command, Commands::Discover { json_output: true, .. }));

    let c = Cli::try_parse_from([
        "session2memory",
        "session-start-hook",
        "--agent",
        "claude",
        "--once",
    ])
    .expect("session-start-hook");
    assert!(matches!(
        c.command,
        Commands::SessionStartHook { once: true, .. }
    ));
    // Undocumented `session-start` alias must be rejected for strict Python parity
    assert!(Cli::try_parse_from(["session2memory", "session-start", "--help"]).is_err());

    let c = Cli::try_parse_from([
        "session2memory",
        "review",
        "web",
        "--date",
        "2026-05-22",
        "--output",
        "/tmp/out",
    ])
    .expect("review web");
    assert!(matches!(
        c.command,
        Commands::Review {
            command: ReviewCommands::Web { .. }
        }
    ));

    let c = Cli::try_parse_from([
        "session2memory",
        "auto",
        "console",
        "overview",
        "--store",
        "/tmp/store",
    ])
    .expect("auto console");
    assert!(matches!(
        c.command,
        Commands::Auto {
            command: AutoCommands::Console(_)
        }
    ));

    let c = Cli::try_parse_from([
        "session2memory",
        "auto",
        "optimize",
        "--store",
        "/tmp/store",
        "--json",
    ])
    .expect("auto optimize");
    assert!(matches!(
        c.command,
        Commands::Auto {
            command: AutoCommands::Optimize {
                json_output: true,
                ..
            }
        }
    ));

    let c = Cli::try_parse_from([
        "session2memory",
        "auto",
        "run",
        "--llm-concurrency",
        "8",
        "--embed-concurrency",
        "2",
        "--dry-run",
    ])
    .expect("auto run concurrency flags");
    assert!(matches!(
        c.command,
        Commands::Auto {
            command: AutoCommands::Run {
                llm_concurrency: Some(8),
                embed_concurrency: Some(2),
                dry_run: true,
                ..
            }
        }
    ));

    for cmd in [
        &["session2memory", "promote", "--date", "2026-05-22", "--output", "/tmp/o"][..],
        &["session2memory", "distill", "--date", "2026-05-22"][..],
        &["session2memory", "validate", "--distill", "/tmp/d"][..],
        &["session2memory", "solidify", "--distill", "/tmp/d"][..],
        &["session2memory", "worklog", "last-week"][..],
        &["session2memory", "sync", "--workspace", "/tmp/w", "--output", "/tmp/o"][..],
        &["session2memory", "memory", "revoke", "m_1", "--output", "/tmp/o"][..],
        &["session2memory", "memory", "supersede", "--old", "m_1", "--new", "m_2", "--output", "/tmp/o"][..],
        &["session2memory", "hook-install", "--agent", "claude"][..],
        &["session2memory", "setup", "--json"][..],
    ] {
        assert!(Cli::try_parse_from(cmd).is_ok(), "failed to parse {cmd:?}");
    }
}

#[test]
fn discover_json_and_bad_params_exit_codes() {
    let tmp = TempDir::new().expect("tempdir");
    let fake_home = tmp.path().join("home");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&fake_home).expect("mkdir home");
    fs::create_dir_all(&codex_dir).expect("mkdir codex");

    let out = run_cli(
        &[
            "discover",
            "--tool",
            "codex",
            "--source-root",
            &format!("codex={}", codex_dir.display()),
            "--no-agentic-os",
            "--json",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid json");
    let tools = parsed["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["tool"], "codex");
    assert_eq!(tools[0]["source_found"], true);
    assert_eq!(tools[0]["supported"], true);

    // Bad tool -> exit 2
    let bad = run_cli(&["discover", "--tool", "nonexistent"], &[("HOME", &fake_home)]);
    assert_eq!(bad.status.code(), Some(2));

    // Bad --date -> exit 2
    let bad_date = run_cli(
        &[
            "import",
            "--date",
            "2026-99-99",
            "--output",
            &tmp.path().join("out").to_string_lossy(),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(bad_date.status.code(), Some(2));
}

#[test]
fn import_dry_run_and_real_import_with_fixtures() {
    let tmp = TempDir::new().expect("tempdir");
    let fake_home = tmp.path().join("home");
    fs::create_dir_all(&fake_home).expect("mkdir home");

    let codex_fixture = fixtures_dir().join("codex");
    let dry_out = tmp.path().join("dry-out");
    let dry = run_cli(
        &[
            "import",
            "--date",
            "2026-05-22",
            "--tool",
            "codex",
            "--source-root",
            &format!("codex={}", codex_fixture.display()),
            "--no-agentic-os",
            "--output",
            &dry_out.to_string_lossy(),
            "--dry-run",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(
        dry.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_stdout.contains("written=0"), "stdout={dry_stdout}");
    assert!(!dry_out.exists(), "dry-run must not create output dir");

    // Real import from synthetic rollout
    let ws = tmp.path().join("ws");
    let codex_root = tmp.path().join("codex-sessions");
    fs::create_dir_all(&ws).expect("mkdir ws");
    write_codex_fixture(&codex_root, &ws);
    let real_out = tmp.path().join("real-out");
    let real = run_cli(
        &[
            "import",
            "--date",
            "2026-05-22",
            "--tool",
            "codex",
            "--source-root",
            &format!("codex={}", codex_root.display()),
            "--no-agentic-os",
            "--output",
            &real_out.to_string_lossy(),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(
        real.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&real.stderr)
    );
    let real_stdout = String::from_utf8_lossy(&real.stdout);
    assert!(real_stdout.contains("written=1"), "stdout={real_stdout}");
    assert!(real_out.join("daily/2026-05-22.md").is_file());
    assert!(real_out.join("evidence/index.jsonl").is_file());
    assert!(real_out.join("session2memory.db").is_file());

    // Corrupt JSONL line must be reported in manifest.json "skipped" post-run
    let corrupt_root = tmp.path().join("codex-corrupt");
    let corrupt_day = corrupt_root.join("2026/05/22");
    fs::create_dir_all(&corrupt_day).expect("mkdir corrupt day");
    fs::write(
        corrupt_day.join("rollout-2026-05-22T10-00-00-bad.jsonl"),
        "{not valid json\n",
    )
    .expect("write corrupt jsonl");
    let corrupt_out = tmp.path().join("corrupt-out");
    let corrupt = run_cli(
        &[
            "import",
            "--date",
            "2026-05-22",
            "--tool",
            "codex",
            "--source-root",
            &format!("codex={}", corrupt_root.display()),
            "--no-agentic-os",
            "--output",
            &corrupt_out.to_string_lossy(),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(corrupt.status.code(), Some(0));
    let manifest_raw = fs::read_to_string(corrupt_out.join("manifest.json")).expect("read manifest");
    let manifest: Value = serde_json::from_str(&manifest_raw).expect("parse manifest");
    let skipped = manifest["skipped"].as_array().expect("skipped array");
    assert!(!skipped.is_empty(), "manifest skipped must include corrupt JSONL: {manifest}");
}

#[test]
fn review_lifecycle_conflicts_and_exit_codes() {
    let tmp = TempDir::new().expect("tempdir");
    let fake_home = tmp.path().join("home");
    fs::create_dir_all(&fake_home).expect("mkdir home");
    let out_dir = tmp.path().join("out");
    let date = "2026-05-22";

    write_review_queue(
        &out_dir,
        date,
        &[
            serde_json::json!({
                "id": "r_1",
                "status": "pending",
                "durable_suggestion": true,
                "kind": "decision",
                "workspace_id": "ws_demo",
                "evidence_id": "e_1",
                "text": "Always keep loopback host validation.",
                "timestamp": "2026-05-22T10:00:00Z"
            }),
            serde_json::json!({
                "id": "r_2",
                "status": "pending",
                "durable_suggestion": true,
                "kind": "decision",
                "workspace_id": "ws_demo",
                "evidence_id": "e_2",
                "text": "  Always   keep loopback host validation. ",
                "timestamp": "2026-05-22T11:00:00Z"
            }),
            serde_json::json!({
                "id": "r_3",
                "status": "pending",
                "durable_suggestion": false,
                "kind": "completed",
                "workspace_id": "ws_demo",
                "evidence_id": "e_3",
                "text": "Implemented CLI tests.",
                "timestamp": "2026-05-22T12:00:00Z"
            }),
        ],
    );

    // list
    let list_out = run_cli(
        &["review", "list", "--date", date, "--output", &out_dir.to_string_lossy()],
        &[("HOME", &fake_home)],
    );
    assert_eq!(list_out.status.code(), Some(0));
    let list_txt = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_txt.contains("r_1"));
    assert!(list_txt.contains("r_2"));
    assert!(list_txt.contains("r_3"));

    // inspect
    let insp = run_cli(
        &[
            "review",
            "inspect",
            "r_1",
            "--date",
            date,
            "--output",
            &out_dir.to_string_lossy(),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(insp.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&insp.stdout).contains("loopback host validation"));

    // conflicts
    let conf = run_cli(
        &[
            "review",
            "conflicts",
            "--date",
            date,
            "--output",
            &out_dir.to_string_lossy(),
            "--json",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(conf.status.code(), Some(0));
    let conf_json: Value = serde_json::from_slice(&conf.stdout).expect("conflicts json");
    assert_eq!(conf_json.as_array().map(Vec::len), Some(1));

    // approve-bulk durable decisions
    let bulk = run_cli(
        &[
            "review",
            "approve-bulk",
            "--date",
            date,
            "--output",
            &out_dir.to_string_lossy(),
            "--kind",
            "decision",
            "--durable",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(bulk.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&bulk.stdout).contains("updated=2"));

    // reject r_3
    let rej = run_cli(
        &[
            "review",
            "reject",
            "r_3",
            "--date",
            date,
            "--output",
            &out_dir.to_string_lossy(),
            "--note",
            "duplicate",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(rej.status.code(), Some(0));

    // promote without --resolve should be blocked with exit code 2
    let blocked = run_cli(
        &[
            "review",
            "promote",
            "--date",
            date,
            "--output",
            &out_dir.to_string_lossy(),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(blocked.status.code(), Some(2));

    // promote with --resolve keep-new succeeds with exit code 0
    let ok = run_cli(
        &[
            "review",
            "promote",
            "--date",
            date,
            "--output",
            &out_dir.to_string_lossy(),
            "--resolve",
            "keep-new",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8_lossy(&ok.stdout).contains("promoted=1"));

    // unknown review id -> exit 2
    let miss = run_cli(
        &[
            "review",
            "approve",
            "r_missing",
            "--date",
            date,
            "--output",
            &out_dir.to_string_lossy(),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(miss.status.code(), Some(2));
}

#[test]
fn review_web_csrf_loopback_origin_and_actions() {
    assert!(is_loopback_host("127.0.0.1"));
    assert!(is_loopback_host("localhost"));
    assert!(is_loopback_host("::1"));
    assert!(is_loopback_host("[::1]"));
    assert!(!is_loopback_host("0.0.0.0"));
    assert!(!is_loopback_host("example.com"));

    let t1 = generate_csrf_token();
    let t2 = generate_csrf_token();
    assert_eq!(t1.len(), 64);
    assert_ne!(t1, t2);
    assert!(constant_time_eq(t1.as_bytes(), t1.as_bytes()));
    assert!(!constant_time_eq(t1.as_bytes(), t2.as_bytes()));
    assert!(!constant_time_eq(b"short", b"longer"));

    let tmp = TempDir::new().expect("tempdir");
    let out_dir = tmp.path().join("out");
    let date = "2026-05-22";
    write_review_queue(
        &out_dir,
        date,
        &[
            serde_json::json!({
                "id": "r_web_1",
                "status": "pending",
                "durable_suggestion": true,
                "kind": "decision",
                "workspace_id": "ws_web",
                "evidence_id": "e_1",
                "text": "測試中文 <script>alert(1)</script>",
                "timestamp": "2026-05-22T10:00:00Z"
            }),
            serde_json::json!({
                "id": "r&b#1",
                "status": "pending",
                "durable_suggestion": false,
                "kind": "completed",
                "workspace_id": "ws_web",
                "evidence_id": "e_2",
                "text": "special id redirect check",
                "timestamp": "2026-05-22T11:00:00Z"
            }),
        ],
    );

    let cfg = ReviewWebConfig::new(out_dir.clone(), date.to_string());
    // Refuses non-loopback bind host
    assert!(run_review_web(cfg.clone(), "0.0.0.0", 0).is_err());

    let hosts = allowed_hosts("127.0.0.1", 8765);

    // Bad Host header -> 421
    let bad_host = handle_http_request(
        &cfg,
        "GET",
        "/",
        Some("evil.example:8765"),
        None,
        None,
        b"",
        &hosts,
    );
    assert_eq!(bad_host.status_code, 421);

    // Valid GET renders escaped HTML and CSRF token
    let get = handle_http_request(
        &cfg,
        "GET",
        "/?id=r_web_1",
        Some("127.0.0.1:8765"),
        None,
        None,
        b"",
        &hosts,
    );
    assert_eq!(get.status_code, 200);
    let html = String::from_utf8_lossy(&get.body);
    assert!(html.contains(&cfg.csrf_token));
    assert!(html.contains("測試中文"));
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("&lt;script&gt;"));

    // Cross-origin POST -> 403
    let cross = handle_http_request(
        &cfg,
        "POST",
        "/action",
        Some("127.0.0.1:8765"),
        Some("http://evil.example:8765"),
        None,
        format!("csrf_token={}&action=approve&review_id=r_web_1", cfg.csrf_token).as_bytes(),
        &hosts,
    );
    assert_eq!(cross.status_code, 403);

    // Missing/bad CSRF token -> 403
    let bad_csrf = handle_http_request(
        &cfg,
        "POST",
        "/action",
        Some("127.0.0.1:8765"),
        Some("http://127.0.0.1:8765"),
        None,
        b"csrf_token=wrong&action=approve&review_id=r_web_1",
        &hosts,
    );
    assert_eq!(bad_csrf.status_code, 403);

    // Valid POST approves row -> 303 redirect
    let ok = handle_http_request(
        &cfg,
        "POST",
        "/action",
        Some("127.0.0.1:8765"),
        Some("http://127.0.0.1:8765"),
        None,
        format!(
            "csrf_token={}&action=approve&review_id=r_web_1&durable=on&note=lgtm",
            cfg.csrf_token
        )
        .as_bytes(),
        &hosts,
    );
    assert_eq!(ok.status_code, 303);
    assert_eq!(ok.location.as_deref(), Some("/?id=r_web_1"));

    // POST to wrong path -> 404
    let wrong_path = handle_http_request(
        &cfg,
        "POST",
        "/other",
        Some("127.0.0.1:8765"),
        Some("http://127.0.0.1:8765"),
        None,
        format!("csrf_token={}&action=approve&review_id=r_web_1", cfg.csrf_token).as_bytes(),
        &hosts,
    );
    assert_eq!(wrong_path.status_code, 404);

    // Special chars in review_id must be percent-encoded in Location header
    let encoded_redir = handle_http_request(
        &cfg,
        "POST",
        "/action",
        Some("127.0.0.1:8765"),
        Some("http://127.0.0.1:8765"),
        None,
        format!(
            "csrf_token={}&action=approve&review_id=r%26b%231",
            cfg.csrf_token
        )
        .as_bytes(),
        &hosts,
    );
    assert_eq!(encoded_redir.status_code, 303);
    assert_eq!(encoded_redir.location.as_deref(), Some("/?id=r%26b%231"));

    // Promote via POST -> 303
    let promote = handle_http_request(
        &cfg,
        "POST",
        "/action",
        Some("127.0.0.1:8765"),
        None,
        None,
        format!("csrf_token={}&action=promote", cfg.csrf_token).as_bytes(),
        &hosts,
    );
    assert_eq!(promote.status_code, 303);
}

#[test]
fn review_ui_key_bindings() {
    let tmp = TempDir::new().expect("tempdir");
    let out_dir = tmp.path().join("out");
    let date = "2026-05-22";
    write_review_queue(
        &out_dir,
        date,
        &[
            serde_json::json!({"id": "r_1", "status": "pending", "kind": "decision", "text": "one"}),
            serde_json::json!({"id": "r_2", "status": "pending", "kind": "decision", "text": "two"}),
        ],
    );
    let mut state = ReviewAppState::load(ReviewAppConfig {
        output_dir: out_dir,
        date: date.to_string(),
    })
    .expect("load ui state");
    assert_eq!(state.selected_id(), Some("r_1"));
    state.handle_key(KeyCode::Char('j'));
    assert_eq!(state.selected_id(), Some("r_2"));
    state.handle_key(KeyCode::Char('k'));
    assert_eq!(state.selected_id(), Some("r_1"));
    state.handle_key(KeyCode::Char('a'));
    assert_eq!(state.rows[0]["status"], "approved");
    state.handle_key(KeyCode::Char('j'));
    state.handle_key(KeyCode::Char('r'));
    assert_eq!(state.rows[1]["status"], "rejected");
    state.handle_key(KeyCode::Char('p'));
    state.handle_key(KeyCode::Char('q'));
    assert!(state.should_quit);
}

#[test]
fn auto_dry_run_status_and_console_envelope() {
    let tmp = TempDir::new().expect("tempdir");
    let fake_home = tmp.path().join("home");
    fs::create_dir_all(&fake_home).expect("mkdir home");
    let store = tmp.path().join("auto-store");

    // status on missing store -> exit 1
    let st = run_cli(
        &["auto", "status", "--store", &store.to_string_lossy()],
        &[("HOME", &fake_home)],
    );
    assert_eq!(st.status.code(), Some(1));

    // unknown step -> exit 2
    let bad_step = run_cli(
        &[
            "auto",
            "run",
            "--store",
            &store.to_string_lossy(),
            "--step",
            "nope",
            "--dry-run",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(bad_step.status.code(), Some(2));

    // dry-run creates ZERO store dir or DB AND actually runs scan (not skipped!)
    let dry_codex_ws = tmp.path().join("dry-ws");
    fs::create_dir_all(&dry_codex_ws).expect("mkdir dry-ws");
    let dry_codex_root = fake_home.join(".codex/sessions");
    let dry_rollout = write_codex_fixture(&dry_codex_root, &dry_codex_ws);
    // Ensure mtime is recent so --since-days 30 picks it up (write_codex_fixture creates it now).
    assert!(dry_rollout.is_file());
    let dry = run_cli(
        &[
            "auto",
            "run",
            "--store",
            &store.to_string_lossy(),
            "--step",
            "scan",
            "--no-openclaw",
            "--dry-run",
            "--json",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(
        dry.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_json: Value = serde_json::from_slice(&dry.stdout).expect("dry-run json");
    assert!(
        dry_json["scan"].get("skipped").is_none(),
        "dry-run scan must NOT be skipped: {dry_json}"
    );
    assert!(
        dry_json["scan"]["sessions_new"].as_u64().unwrap_or(0) >= 1,
        "expected sessions_new >= 1: {dry_json}"
    );
    assert!(
        dry_json["scan"]["files_seen"].as_u64().unwrap_or(0) >= 1,
        "expected files_seen >= 1: {dry_json}"
    );
    assert!(
        !store.exists(),
        "auto run --dry-run must NOT create store dir"
    );

    // console on missing store -> exit 1 + JSON envelope on stdout
    let miss_console = run_cli(
        &["auto", "console", "overview", "--store", &store.to_string_lossy()],
        &[("HOME", &fake_home)],
    );
    assert_eq!(miss_console.status.code(), Some(1));
    let miss_env: Value = serde_json::from_slice(&miss_console.stdout).expect("err envelope json");
    assert_eq!(miss_env["ok"], false);
    assert!(miss_env["error"].as_str().is_some());

    // auto optimize on missing store -> exit 1 and store dir not created
    let opt_missing = run_cli(
        &["auto", "optimize", "--store", &store.to_string_lossy()],
        &[("HOME", &fake_home)],
    );
    assert_eq!(opt_missing.status.code(), Some(1));
    assert!(!store.exists(), "auto optimize must not create missing store dir");

    // auto run dry-run accepts --llm-concurrency / --embed-concurrency (incl. 0 clamped to 1)
    let dry_conc = run_cli(
        &[
            "auto",
            "run",
            "--store",
            &store.to_string_lossy(),
            "--step",
            "scan",
            "--no-openclaw",
            "--llm-concurrency",
            "0",
            "--embed-concurrency",
            "2",
            "--dry-run",
            "--json",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(dry_conc.status.code(), Some(0));
    assert!(!store.exists(), "dry-run must still not create store dir");

    // Populate a store and exercise console views
    fs::create_dir_all(&store).expect("mkdir store");
    let auto_store = AutoStore::open(&store.join("session2memory.db")).expect("open auto store");
    let topic_id = auto_store
        .ensure_topic("CLI測試", s2m_auto::Scope::Coding, Some("desc"))
        .expect("ensure topic");
    let (mem_id, _) = auto_store
        .add_memory(&AddMemoryInput {
            project: "/tmp/proj",
            kind: "decision",
            text: "Use constant-time comparison for CSRF tokens.",
            evidence: &[],
            run_id: None,
            scope: s2m_auto::Scope::Coding,
            topic_id: Some(&topic_id),
            supersedes_id: None,
            now: None,
        })
        .expect("add memory");
    drop(auto_store);

    let ov = run_cli(
        &["auto", "console", "overview", "--store", &store.to_string_lossy()],
        &[("HOME", &fake_home)],
    );
    assert_eq!(ov.status.code(), Some(0));
    let ov_json: Value = serde_json::from_slice(&ov.stdout).expect("overview json");
    assert_eq!(ov_json["ok"], true);
    assert!(ov_json["data"]["counts"].is_object());

    // Verify render_project_memory shows topic name (not raw topic_id)
    let rendered = s2m_cli::auto_bridge::render_project_memory(
        &s2m_state::session_start::HookConfig {
            agent: "claude".to_string(),
            session_roots: std::collections::BTreeMap::new(),
            codex_memory_root: tmp.path().to_path_buf(),
            claude_projects_root: tmp.path().to_path_buf(),
            ledger_path: tmp.path().join("ledger.json"),
            max_chars: 3000,
            max_age_hours: 72.0,
            memory_items: 8,
            include_automated: false,
            memory: true,
            handoff: false,
            temp_roots: Vec::new(),
            auto_db: Some(store.join("session2memory.db")),
            project_memory_items: 8,
            openclaw_state_dir: None,
        },
        Path::new("/tmp/proj"),
        2000,
        false,
    )
    .expect("rendered project memory");
    assert!(rendered.contains("CLI測試"), "rendered={rendered}");
    assert!(!rendered.contains(&topic_id), "must not leak raw topic_id: {rendered}");

    // Regression: console memories uses Python's default limit 2000 (not CLI --limit 200)
    let many_store_dir = tmp.path().join("many-store");
    fs::create_dir_all(&many_store_dir).expect("mkdir many store");
    let many_store =
        AutoStore::open(&many_store_dir.join("session2memory.db")).expect("open many store");
    let many_topic = many_store
        .ensure_topic("大量記憶", s2m_auto::Scope::Coding, None)
        .expect("ensure many topic");
    for i in 0..250 {
        let text = format!("Memory entry number {i} verifying no 200-row truncation.");
        many_store
            .add_memory(&AddMemoryInput {
                project: "/tmp/many",
                kind: "fact",
                text: &text,
                evidence: &[],
                run_id: None,
                scope: s2m_auto::Scope::Coding,
                topic_id: Some(&many_topic),
                supersedes_id: None,
                now: None,
            })
            .expect("add many memory");
    }
    drop(many_store);
    let many_out = run_cli(
        &[
            "auto",
            "console",
            "memories",
            "--scope",
            "coding",
            "--store",
            &many_store_dir.to_string_lossy(),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(many_out.status.code(), Some(0));
    let many_json: Value = serde_json::from_slice(&many_out.stdout).expect("many memories json");
    assert_eq!(many_json["ok"], true);
    let many_rows = many_json["data"].as_array().expect("data array");
    assert_eq!(many_rows.len(), 250, "must not truncate at 200");

    let retire = run_cli(
        &[
            "auto",
            "console",
            "retire",
            "--id",
            &mem_id,
            "--reason",
            "test",
            "--store",
            &store.to_string_lossy(),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(retire.status.code(), Some(0));
    let ret_json: Value = serde_json::from_slice(&retire.stdout).expect("retire json");
    assert_eq!(ret_json["ok"], true);
    assert_eq!(ret_json["data"]["status"], "retired");

    // auto optimize --json creates/ensures all 5 performance indexes
    let opt = run_cli(
        &[
            "auto",
            "optimize",
            "--store",
            &store.to_string_lossy(),
            "--json",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(
        opt.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&opt.stderr)
    );
    let opt_json: Value = serde_json::from_slice(&opt.stdout).expect("optimize json");
    assert_eq!(opt_json["indexes_ensured"], 5);
    assert!(opt_json["db_bytes_before"].as_u64().is_some());
    assert!(opt_json["db_bytes_after"].as_u64().is_some());
    assert!(opt_json["elapsed_ms"].as_f64().is_some());

    // Confirm all 5 performance indexes exist in sqlite_master
    let conn = rusqlite::Connection::open_with_flags(
        store.join("session2memory.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open db readonly");
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='index'")
        .expect("prepare index query");
    let index_names: std::collections::HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .expect("query indexes")
        .filter_map(Result::ok)
        .collect();
    for expected in s2m_auto::store::PERF_INDEX_NAMES {
        assert!(
            index_names.contains(*expected),
            "missing index {expected} in {index_names:?}"
        );
    }

    // auto optimize --no-sidecars --json skips building search.s2mi
    let no_sc_dir = tmp.path().join("no-sidecar-store");
    fs::create_dir_all(&no_sc_dir).expect("mkdir no-sc store");
    let _no_sc_db = AutoStore::open(&no_sc_dir.join("session2memory.db")).expect("open no-sc db");
    drop(_no_sc_db);
    let no_sc_out = run_cli(
        &[
            "auto",
            "optimize",
            "--no-sidecars",
            "--store",
            &no_sc_dir.to_string_lossy(),
            "--json",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(no_sc_out.status.code(), Some(0));
    let no_sc_json: Value = serde_json::from_slice(&no_sc_out.stdout).expect("no-sc json");
    assert_eq!(no_sc_json["stats_triggers_installed"], true);
    assert_eq!(no_sc_json["search_index_docs"], 0);
    assert!(!no_sc_dir.join("index/search.s2mi").exists());

    // auto optimize --json also reports Phase 3 sidecars built
    assert_eq!(opt_json["stats_triggers_installed"], true);
    assert!(opt_json["search_index_bytes"].as_u64().is_some());
    assert!(opt_json["vector_indexes"].is_array());
    assert!(store.join("index/search.s2mi").is_file());

    // auto serve NDJSON daemon roundtrip (read, search, malformed JSON, mutation, error, EOF)
    let mut serve_child = Command::new(bin_path())
        .args(["auto", "serve", "--store", &store.to_string_lossy()])
        .env("HOME", &fake_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn auto serve");
    {
        let mut stdin = serve_child.stdin.take().expect("stdin");
        let reqs = [
            serde_json::json!({"id": 1, "args": ["overview"]}).to_string(),
            "{not-json".to_string(),
            serde_json::json!({"id": 2, "args": ["search", "--query", "CSRF", "--status", "all"]}).to_string(),
            serde_json::json!({"id": 3, "args": ["topic-add", "--name", "Serve測試", "--scope", "coding"]}).to_string(),
            serde_json::json!({"id": 4, "args": ["unknown-view"]}).to_string(),
            serde_json::json!({"id": 5, "args": ["topics", "--scope", "coding"]}).to_string(),
        ];
        for r in reqs {
            writeln!(stdin, "{r}").expect("write ndjson");
        }
    }
    let serve_out = serve_child.wait_with_output().expect("wait auto serve");
    assert_eq!(
        serve_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&serve_out.stderr)
    );
    let resp_lines: Vec<Value> = String::from_utf8_lossy(&serve_out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid ndjson response"))
        .collect();
    assert_eq!(resp_lines.len(), 6);
    assert_eq!(resp_lines[0]["id"], 1);
    assert_eq!(resp_lines[0]["ok"], true);
    assert!(resp_lines[0]["data"]["counts"].is_object());
    assert!(resp_lines[1]["id"].is_null());
    assert_eq!(resp_lines[1]["ok"], false);
    assert_eq!(resp_lines[2]["id"], 2);
    assert_eq!(resp_lines[2]["ok"], true);
    assert_eq!(resp_lines[3]["id"], 3);
    assert_eq!(resp_lines[3]["ok"], true);
    assert_eq!(resp_lines[4]["id"], 4);
    assert_eq!(resp_lines[4]["ok"], false);
    assert_eq!(resp_lines[5]["id"], 5);
    assert_eq!(resp_lines[5]["ok"], true);
    let topics_txt = resp_lines[5]["data"].to_string();
    assert!(topics_txt.contains("Serve測試"), "topics={topics_txt}");
}

#[test]
fn phase5_muse_year_boundary_cursor_discovery_and_serve_rpcs() {
    use chrono::TimeZone;
    use s2m_cli::auto_bridge::{
        discover_cursor_cli_recent, discover_cursor_recent, discover_muse_recent,
    };

    let tmp = TempDir::new().expect("tempdir");

    // 1. Muse year-boundary pruning (2026-12-31 kept with 48h safety margin when min_recency=2027-01-01T12:00Z;
    //    2026-12-28 pruned; dotdir .msp-view-g15 ignored).
    let muse_root = tmp.path().join("muse");
    let keep_dir = muse_root.join("2026/12/31/sess-keep");
    let new_year_dir = muse_root.join("2027/01/01/sess-ny");
    let old_dir = muse_root.join("2026/12/28/sess-old");
    let dot_dir = muse_root.join(".msp-view-g15/2027/01/01/sess-dot");
    for d in [&keep_dir, &new_year_dir, &old_dir, &dot_dir] {
        fs::create_dir_all(d).expect("mkdir muse dir");
        fs::write(d.join("session.jsonl"), "{}\n").expect("write session.jsonl");
        let status = Command::new("touch")
            .args(["-t", "202701020000"])
            .arg(d.join("session.jsonl"))
            .status()
            .expect("touch mtime");
        assert!(status.success());
    }
    let min_recency = chrono::Utc
        .with_ymd_and_hms(2027, 1, 1, 12, 0, 0)
        .single()
        .expect("ts")
        .timestamp() as f64;
    let muse_found: Vec<String> = discover_muse_recent(&muse_root, min_recency)
        .into_iter()
        .filter_map(|(p, _, _)| p.parent()?.file_name()?.to_str().map(str::to_string))
        .collect();
    assert!(muse_found.contains(&"sess-keep".to_string()), "found={muse_found:?}");
    assert!(muse_found.contains(&"sess-ny".to_string()), "found={muse_found:?}");
    assert!(
        !muse_found.contains(&"sess-dot".to_string()),
        "dotdir must be skipped: {muse_found:?}"
    );
    assert!(
        !muse_found.contains(&"sess-old".to_string()),
        "2026-12-28 must be pruned by 48h safety margin: {muse_found:?}"
    );

    // 2. Cursor direct 2-level discovery (<root>/<ws_hash>/<sid>/store.db)
    let cursor_root = tmp.path().join("cursor-chats");
    let cur_db = cursor_root.join("ws_hash_1/sid_cur_1/store.db");
    fs::create_dir_all(cur_db.parent().expect("parent")).expect("mkdir cursor");
    fs::write(&cur_db, b"sqlite").expect("write store.db");
    let cur_found = discover_cursor_recent(&cursor_root, 0.0);
    assert_eq!(cur_found.len(), 1);
    assert!(cur_found[0].0.ends_with("sid_cur_1/store.db"));

    // 3. Cursor CLI direct discovery (flat + nested agent-transcripts, ignoring terminals/)
    let cli_root = tmp.path().join("cursor-projects");
    let flat = cli_root.join("proj-a/agent-transcripts/flat.jsonl");
    let nested = cli_root.join("proj-a/agent-transcripts/sid-nested/nested.jsonl");
    let noise = cli_root.join("proj-a/terminals/ignore.jsonl");
    for f in [&flat, &nested, &noise] {
        fs::create_dir_all(f.parent().expect("parent")).expect("mkdir cli");
        fs::write(f, "{}\n").expect("write jsonl");
    }
    let cli_found: Vec<String> = discover_cursor_cli_recent(&cli_root, 0.0)
        .into_iter()
        .filter_map(|(p, _, _)| p.file_name()?.to_str().map(str::to_string))
        .collect();
    assert!(cli_found.contains(&"flat.jsonl".to_string()));
    assert!(cli_found.contains(&"nested.jsonl".to_string()));
    assert!(!cli_found.contains(&"ignore.jsonl".to_string()));

    // 4. auto serve Phase 5 RPCs: unload-reranker + semantic-search dispatch/validation
    let store = tmp.path().join("serve-p5-store");
    fs::create_dir_all(&store).expect("mkdir store");
    let opened = AutoStore::open(&store.join("session2memory.db")).expect("open store");
    opened
        .add_memory(&AddMemoryInput {
            project: "/tmp/p5",
            kind: "fact",
            text: "Rust phase 5 warm reranker cache test.",
            evidence: &[],
            run_id: None,
            scope: s2m_auto::Scope::Coding,
            topic_id: None,
            supersedes_id: None,
            now: None,
        })
        .expect("add mem");
    drop(opened);

    let mut session = s2m_cli::serve::ServeSession::new(&store);
    let unload = session.handle_line(r#"{"id":10,"args":["unload-reranker"]}"#);
    assert_eq!(unload["id"], 10);
    assert_eq!(unload["ok"], true);
    assert_eq!(unload["data"]["unloaded"], true);
    assert_eq!(unload["data"]["was_loaded"], false);

    let missing_q = session.handle_line(r#"{"id":11,"args":["semantic-search"]}"#);
    assert_eq!(missing_q["id"], 11);
    assert_eq!(missing_q["ok"], false);

    let bad_scope = session.handle_line(
        r#"{"id":12,"args":["semantic-search","--query","reranker","--scope","bogus"]}"#,
    );
    assert_eq!(bad_scope["id"], 12);
    assert_eq!(bad_scope["ok"], false);

    let ok_sem = session.handle_line(
        r#"{"id":13,"args":["semantic-search","--query","reranker","--no-rerank"]}"#,
    );
    assert_eq!(ok_sem["id"], 13);
    assert_eq!(ok_sem["ok"], true);
    let hits = ok_sem["data"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert!(hits[0]["text"].as_str().unwrap_or("").contains("reranker"));

    // 5. openclaw-native per-session bad_files quarantine skips unchanged corrupt session
    let oc_agents = tmp.path().join("oc-agents/alpha/agent");
    fs::create_dir_all(&oc_agents).expect("mkdir oc-agents");
    let oc_db = oc_agents.join("openclaw-agent.sqlite");
    let conn = rusqlite::Connection::open(&oc_db).expect("create oc db");
    conn.execute_batch(
        "CREATE TABLE session_windows (session_id TEXT PRIMARY KEY, created_at INTEGER, transcript_updated_at INTEGER);
         CREATE TABLE transcript_events (session_id TEXT, seq INTEGER, role TEXT, event_zstd BLOB, event_utf8_bytes INTEGER);",
    )
    .expect("create oc schema");
    let now_ms = chrono::Utc::now().timestamp_millis();
    conn.execute(
        "INSERT INTO session_windows VALUES ('bad-sess', ?, ?)",
        rusqlite::params![now_ms, now_ms],
    )
    .expect("insert window");
    conn.execute(
        "INSERT INTO transcript_events VALUES ('bad-sess', 1, 'user', X'01020304', 99)",
        [],
    )
    .expect("insert corrupt zstd event");
    drop(conn);

    let sources = s2m_auto::scan::ScanSources {
        openclaw_agents_root: Some(tmp.path().join("oc-agents")),
        ..Default::default()
    };
    let since = chrono::Utc::now() - chrono::Duration::days(1);
    let provider = s2m_cli::auto_bridge::AdapterScanProvider;
    let empty_bad = std::collections::HashMap::new();
    let mut r1 = s2m_auto::scan::ScanReport::default();
    let _ = s2m_auto::scan::ScanProvider::collect_records_with_quarantine(
        &provider, &sources, since, 100_000_000, &empty_bad, &mut r1,
    );
    assert_eq!(r1.read_errors, 1, "expected 1 read_error: {r1:?}");
    assert_eq!(r1.new_bad_files.len(), 1);
    assert!(r1.new_bad_files[0].0.ends_with("#alpha/bad-sess"));

    let mut bad_map = std::collections::HashMap::new();
    for (p, m) in r1.new_bad_files {
        bad_map.insert(p, m);
    }
    let mut r2 = s2m_auto::scan::ScanReport::default();
    let _ = s2m_auto::scan::ScanProvider::collect_records_with_quarantine(
        &provider, &sources, since, 100_000_000, &bad_map, &mut r2,
    );
    assert_eq!(r2.read_errors, 0, "quarantined session must not re-error: {r2:?}");
    assert_eq!(r2.quarantined_errors, 1, "expected 1 quarantined_errors: {r2:?}");
}

#[test]
fn handoff_and_session_start_hook() {
    let tmp = TempDir::new().expect("tempdir");
    let fake_home = tmp.path().join("home");
    let ws = tmp.path().join("ws");
    let codex_root = tmp.path().join("codex");
    fs::create_dir_all(&fake_home).expect("mkdir home");
    fs::create_dir_all(&ws).expect("mkdir ws");
    write_codex_fixture(&codex_root, &ws);

    // bad --max-chars -> exit 2
    let bad = run_cli(
        &[
            "handoff",
            "--workspace",
            &ws.to_string_lossy(),
            "--max-chars",
            "100",
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(bad.status.code(), Some(2));

    // valid handoff
    let ok = run_cli(
        &[
            "handoff",
            "--workspace",
            &ws.to_string_lossy(),
            "--from-tool",
            "codex",
            "--source-root",
            &format!("codex={}", codex_root.display()),
        ],
        &[("HOME", &fake_home)],
    );
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let packet = String::from_utf8_lossy(&ok.stdout);
    assert!(packet.contains("sess-codex-1"), "packet={packet}");

    // handoff-show with bad ref -> exit 2
    let bad_ref = run_cli(
        &["handoff-show", "not-a-ref", "--workspace", &ws.to_string_lossy()],
        &[("HOME", &fake_home)],
    );
    assert_eq!(bad_ref.status.code(), Some(2));

    // session-start-hook via library with malformed JSON returns {}
    let seen = tmp.path().join("seen");
    let ledger = tmp.path().join("ledger.json");
    let out = cmd_session_start(SessionStartArgs {
        agent: "claude",
        event: "SessionStart",
        once: false,
        observe: false,
        seen_dir: &seen,
        max_chars: 2000,
        max_age_hours: 72.0,
        include_automated: false,
        memory: false,
        handoff: false,
        ledger: &ledger,
        codex_memory_root: tmp.path(),
        source_roots: &[],
        explain: false,
        auto_store: tmp.path(),
        openclaw_state_dir: Some(tmp.path()),
        stdin_raw: "{invalid json",
    });
    assert_eq!(out, "{}");

    // session-start alias must exit 2 (strict Python parity)
    let alias_out = run_cli(&["session-start", "--help"], &[("HOME", &fake_home)]);
    assert_eq!(alias_out.status.code(), Some(2));

    // session-start-hook via binary with stdin
    let mut child = Command::new(bin_path())
        .args([
            "session-start-hook",
            "--agent",
            "claude",
            "--no-memory",
            "--no-handoff",
            "--seen-dir",
            &seen.to_string_lossy(),
            "--ledger",
            &ledger.to_string_lossy(),
            "--auto-store",
            &tmp.path().to_string_lossy(),
        ])
        .env("HOME", &fake_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn session-start");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"{}");
    }
    let child_out = child.wait_with_output().expect("wait session-start");
    assert_eq!(child_out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&child_out.stdout).trim(), "{}");
}
