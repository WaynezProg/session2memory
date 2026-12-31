use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::DateTime;
use rusqlite::Connection;
use s2m_core::agent_metadata::{
    load_agent_metadata, load_agent_metadata_resolver, sanitize_agent_metadata,
};
use s2m_core::agentic_os_index::AgenticOsIndex;
use s2m_core::envfile::{load_env_file, parse_env, ENV_FILE_ENV};
use s2m_core::evidence_index::{evidence_rows_for_date, EVIDENCE_DATE_FIELD};
use s2m_core::extraction::extract_candidates;
use s2m_core::filtering::is_noise;
use s2m_core::fingerprint::source_file_fingerprint;
use s2m_core::ids::{candidate_id_for, evidence_id_for, memory_entry_id_for, review_id_for};
use s2m_core::llm_extract::{
    extract_json_array, items_to_candidates, merge_llm_candidates, parse_llm_extract_payload,
    render_prompt, shlex_split, LlmExtractBackend, LlmExtractItem, LlmInputMode,
    SubprocessLlmExtractBackend, PROMPT_TEMPLATE,
};
use s2m_core::llm_extract_mock::MockLlmExtractBackend;
use s2m_core::models::{
    digest_text, truncate_bytes_safe, truncate_chars, EvidencePointer, ExtractionSource,
    MemoryCandidate, MemoryKind, Role, SessionMessage, SessionRecord,
};
use s2m_core::redaction::redact_text;
use s2m_core::review_normalize::normalize_review_text;
use s2m_core::secrets::scrub_secrets;
use s2m_core::workspace::{resolve_workspace, workspace_id_for};
use serde_json::{json, Map, Value};
use tempfile::tempdir;

fn ptr(session_id: &str, index: i64) -> EvidencePointer {
    EvidencePointer {
        tool: "codex".to_string(),
        session_id: session_id.to_string(),
        source_path: PathBuf::from("/tmp/session.jsonl"),
        message_start: index,
        message_end: index,
        workspace_path: Some(PathBuf::from("/tmp/repo")),
        digest: "sha256:test".to_string(),
    }
}

fn msg(index: i64, role: Role, text: &str) -> SessionMessage {
    SessionMessage::new(index, role, text, None, ptr("s1", index), None)
}

fn rec(
    cwd: Option<PathBuf>,
    source_path: PathBuf,
    tool_workspace_id: Option<&str>,
    messages: Vec<SessionMessage>,
) -> SessionRecord {
    SessionRecord {
        tool: "codex".to_string(),
        session_id: "s1".to_string(),
        source_path,
        started_at: None,
        updated_at: None,
        cwd,
        repo_root: None,
        tool_workspace_id: tool_workspace_id.map(str::to_string),
        messages,
        home_id: None,
        agent: None,
        content_digest: None,
        record_count: 0,
    }
}

#[test]
fn models_digest_pointer_and_trimming() {
    assert_eq!(
        digest_text("accepted decision\n"),
        "sha256:0488779cd2495114702c2aba1e615dae014ccc33618061b2b876eef3941c8e57"
    );

    let p = EvidencePointer {
        tool: "codex".to_string(),
        session_id: "s1".to_string(),
        source_path: PathBuf::from("/tmp/session.jsonl"),
        message_start: 2,
        message_end: 4,
        workspace_path: Some(PathBuf::from("/tmp/repo")),
        digest: "sha256:abc".to_string(),
    };
    assert_eq!(
        p.to_json(),
        json!({
            "tool": "codex",
            "session_id": "s1",
            "source_path": "/tmp/session.jsonl",
            "message_start": 2,
            "message_end": 4,
            "workspace_path": "/tmp/repo",
            "digest": "sha256:abc",
        })
    );

    let p_none = EvidencePointer {
        workspace_path: None,
        ..p.clone()
    };
    assert_eq!(p_none.to_json()["workspace_path"], Value::Null);

    let m = SessionMessage::new(1, Role::User, "  hello 中文  \n", None, p, None);
    assert_eq!(m.text, "hello 中文");

    let r = rec(None, PathBuf::from("/tmp/s.jsonl"), None, vec![m]);
    assert_eq!(r.source_key(), "codex:s1");

    let mut cand = MemoryCandidate::new(
        MemoryKind::Decision,
        "Prefer uv over pip",
        "repo-123",
        ptr("s1", 1),
        false,
    );
    cand.extraction = ExtractionSource::Llm;
    cand.confidence = Some(0.82);
    cand.evidence_quote = Some("we should use uv".to_string());
    assert_eq!(cand.extraction, ExtractionSource::Llm);
    assert_eq!(cand.confidence, Some(0.82));
}

#[test]
fn cjk_safe_truncation_helpers() {
    let text = "繁體中文測試abc🚀end";
    assert_eq!(truncate_chars(text, 0), "");
    assert_eq!(truncate_chars(text, 4), "繁體中文");
    assert_eq!(truncate_chars(text, 100), text);
    assert_eq!(truncate_bytes_safe(text, 0), "");
    assert_eq!(truncate_bytes_safe(text, 5), "繁"); // each CJK char is 3 bytes
    assert_eq!(truncate_bytes_safe(text, 6), "繁體");
    assert_eq!(truncate_bytes_safe(text, 100), text);
}

#[test]
fn noise_filter_parity() {
    assert!(is_noise(&msg(
        1,
        Role::System,
        "You are Codex, a coding agent based on GPT-5."
    )));
    assert!(is_noise(&msg(
        2,
        Role::User,
        "# AGENTS.md instructions for /tmp/repo\n<INSTRUCTIONS>"
    )));
    assert!(is_noise(&msg(3, Role::Tool, &"line\n".repeat(401))));
    assert!(is_noise(&msg(4, Role::Tool, &"x".repeat(20_001))));
    // 20,001 CJK characters (60,003 bytes) is noise; 10,000 CJK chars (30,000 bytes) is NOT.
    assert!(is_noise(&msg(5, Role::Tool, &"中".repeat(20_001))));
    assert!(!is_noise(&msg(6, Role::Tool, &"中".repeat(10_000))));
    assert!(is_noise(&msg(
        7,
        Role::Assistant,
        "Traceback (most recent call last):\nValueError: bad"
    )));
    assert!(!is_noise(&msg(8, Role::Assistant, "驗證：uv run pytest -q passed。")));
    assert!(is_noise(&msg(
        9,
        Role::User,
        "wrapper header\n\nSome context.\n<INSTRUCTIONS>\nRules..."
    )));
    assert!(is_noise(&msg(
        10,
        Role::User,
        "wrapper header\n\nAGENTS.md instructions for /tmp/repo\nRules..."
    )));
    assert!(is_noise(&msg(
        11,
        Role::User,
        "wrapper header\n\nCLAUDE.md instructions for /tmp/repo\nRules..."
    )));
    assert!(is_noise(&msg(
        12,
        Role::User,
        "wrapper header\n\nGEMINI.md instructions for /tmp/repo\nRules..."
    )));
    assert!(is_noise(&msg(13, Role::User, "### CLAUDE.md instructions")));
    assert!(!is_noise(&msg(14, Role::Assistant, "完成：更新 CLAUDE.md 的使用說明")));
    assert!(!is_noise(&msg(
        15,
        Role::Assistant,
        "CLAUDE.md instructions 區段需要更新"
    )));
    assert!(!is_noise(&msg(
        16,
        Role::Assistant,
        "CLAUDE.md instructions for contributors need update"
    )));
    assert!(is_noise(&msg(17, Role::Assistant, "cached_content_token_count=42")));
}

#[test]
fn extraction_parity() {
    let session = rec(
        Some(PathBuf::from("/tmp/repo")),
        PathBuf::from("/tmp/session.jsonl"),
        None,
        vec![
            msg(1, Role::User, "決定：P0 不用 LLM 摘要。"),
            msg(2, Role::Assistant, "完成：writer contract 已更新。"),
            msg(3, Role::Assistant, "坑：SQLite WAL 鎖住。"),
            msg(4, Role::Assistant, "限制：禁止直接寫入正式 DB。"),
            msg(5, Role::Assistant, "驗證：uv run pytest -q passed。"),
            msg(6, Role::Assistant, "這裡只是一般聊天，沒有穩定記憶。"),
            msg(7, Role::User, "這不是決定：先別記"),
            msg(
                8,
                Role::Assistant,
                "驗證：ruff pass、mypy pass。<oai-mem-citation>\n<citation_entries>\nMEMORY.md:1-2\n</citation_entries>\n</oai-mem-citation>",
            ),
        ],
    );
    let ws = resolve_workspace(&session);
    let candidates = extract_candidates(&session, &ws);
    let kinds: Vec<MemoryKind> = candidates.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        vec![
            MemoryKind::Decision,
            MemoryKind::Completed,
            MemoryKind::Pitfall,
            MemoryKind::Constraint,
            MemoryKind::Verification,
            MemoryKind::Verification,
        ]
    );
    assert!(candidates[0].durable);
    assert!(!candidates[1].durable);
    assert!(candidates[2].durable);
    assert!(candidates[3].durable);
    assert!(!candidates[4].durable);
    assert_eq!(candidates[0].text, "P0 不用 LLM 摘要。");
    assert_eq!(candidates[5].text, "ruff pass、mypy pass。");
}

#[test]
fn secrets_and_redaction_parity() {
    // CJK adjacent token must be scrubbed.
    let cjk_tok = "用ghp_1234567890abcdefghij推上線";
    assert_eq!(scrub_secrets(cjk_tok, "[REDACTED]"), "用[REDACTED]推上線");

    // ASCII identifier prefix must NOT be scrubbed.
    assert_eq!(
        scrub_secrets("Ask-1234567890", "[REDACTED]"),
        "Ask-1234567890"
    );

    let out = redact_text(
        "key=sk-abcdefghijklmnopqrst path=/Users/me/proj",
        Some(Path::new("/Users/me")),
    );
    assert!(!out.contains("sk-abc"));
    assert!(!out.contains("/Users/me"));
    assert!(out.contains("[REDACTED:token]"));
    assert!(out.contains("[REDACTED:home]"));

    assert_eq!(
        redact_text("compare input / output and approve/reject", None),
        "compare input / output and approve/reject"
    );
    assert_eq!(
        redact_text("see /etc/hosts here", None),
        "see [REDACTED:path] here"
    );
    assert_eq!(
        redact_text("中文/~notes 結束", None),
        "中文/~notes 結束"
    );
    assert_eq!(
        redact_text("path /~notes 結束", None),
        "path [REDACTED:home]notes 結束"
    );
    assert_eq!(
        redact_text("中文 /etc/hosts 結束", None),
        "中文 [REDACTED:path] 結束"
    );
    assert_eq!(
        redact_text("中文/etc/hosts 結束", None),
        "中文/etc/hosts 結束"
    );
    assert_eq!(
        redact_text(r"win=C:\Users\me\secret.txt ok", None),
        "win=[REDACTED:path] ok"
    );

    let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk/abc+def\n-----END OPENSSH PRIVATE KEY-----";
    let combined = format!("token Bearer abcdefghijklmnopqrstuvwxyz/0123 then\n{key}\nend");
    let redacted = redact_text(&combined, None);
    assert_eq!(
        redacted,
        "token [REDACTED:token] then\n[REDACTED:token]\nend"
    );

    let env_text = "API_KEY=secretvalue\nQUOTED='abc123'\nSHORT=ab\nMISMATCH='abc123\"\n";
    assert_eq!(
        redact_text(env_text, None),
        "API_KEY=[REDACTED:env]\nQUOTED=[REDACTED:env]\nSHORT=ab\nMISMATCH='abc123\"\n"
    );

    // Truncated private key runs to end.
    assert_eq!(
        scrub_secrets("x -----BEGIN RSA PRIVATE KEY-----\nAAAA", "[R]"),
        "x [R]"
    );
}

#[test]
fn workspace_resolution_parity() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let nested = repo.join("packages").join("api");
    fs::create_dir_all(&nested).unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(status.success());

    let ws_git = resolve_workspace(&rec(Some(nested), PathBuf::from("/tmp/s.jsonl"), None, vec![]));
    let expected_repo = fs::canonicalize(&repo).unwrap();
    assert_eq!(ws_git.canonical_path, expected_repo);
    assert_eq!(ws_git.repo_root, Some(expected_repo.clone()));
    assert!(ws_git.workspace_id.starts_with("repo-"));
    assert_eq!(ws_git.workspace_id, workspace_id_for(&expected_repo));

    let notes = tmp.path().join("notes");
    fs::create_dir_all(&notes).unwrap();
    let ws_notes = resolve_workspace(&rec(
        Some(notes.clone()),
        PathBuf::from("/tmp/s.jsonl"),
        Some("tool-ws"),
        vec![],
    ));
    assert_eq!(ws_notes.canonical_path, fs::canonicalize(&notes).unwrap());
    assert!(ws_notes.repo_root.is_none());
    assert_eq!(ws_notes.tool_workspace_id.as_deref(), Some("tool-ws"));

    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let missing_a = tmp.path().join("deleted").join("alpha");
    let missing_b = tmp.path().join("deleted").join("beta");
    let ws_a = resolve_workspace(&rec(Some(missing_a), sessions.join("a.jsonl"), None, vec![]));
    let ws_b = resolve_workspace(&rec(Some(missing_b), sessions.join("b.jsonl"), None, vec![]));
    assert_ne!(ws_a.workspace_id, ws_b.workspace_id);
    assert!(ws_a.repo_root.is_none());

    let ws_none = resolve_workspace(&rec(None, sessions.join("s.jsonl"), None, vec![]));
    assert_eq!(ws_none.canonical_path, fs::canonicalize(&sessions).unwrap());
    assert!(ws_none.opened_cwd.is_none());
}

#[test]
fn envfile_permissions_and_precedence() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("env");
    fs::write(
        &path,
        "# search settings\n\
         export SESSION2MEMORY_EMBED_API_URL=https://embed.test/v1/embeddings\n\
         SESSION2MEMORY_EMBED_API_KEY='k-3'\n\
         SESSION2MEMORY_EMBED_API_MODEL=\"text-embedding-3-large\"\n\
         SESSION2MEMORY_CJK='繁體'\n\
         PATH=/somewhere/else\n\
         a line that is not a setting\n",
    )
    .unwrap();
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let mut environ = HashMap::new();
    environ.insert(ENV_FILE_ENV.to_string(), path.to_string_lossy().into_owned());
    environ.insert(
        "SESSION2MEMORY_EMBED_API_MODEL".to_string(),
        "set-by-hand".to_string(),
    );

    assert_eq!(load_env_file(&mut environ), None);
    assert_eq!(
        environ.get("SESSION2MEMORY_EMBED_API_URL").map(String::as_str),
        Some("https://embed.test/v1/embeddings")
    );
    assert_eq!(
        environ.get("SESSION2MEMORY_EMBED_API_KEY").map(String::as_str),
        Some("k-3")
    );
    assert_eq!(
        environ.get("SESSION2MEMORY_EMBED_API_MODEL").map(String::as_str),
        Some("set-by-hand")
    );
    assert_eq!(
        environ.get("SESSION2MEMORY_CJK").map(String::as_str),
        Some("繁體")
    );
    assert!(!environ.contains_key("PATH"));
    assert!(parse_env("sk-a-bare-key\n").is_empty());

    #[cfg(unix)]
    {
        let open_path = tmp.path().join("env-open");
        fs::write(&open_path, "SESSION2MEMORY_EMBED_API_KEY=k-3\n").unwrap();
        fs::set_permissions(&open_path, fs::Permissions::from_mode(0o644)).unwrap();
        let mut env2 = HashMap::new();
        env2.insert(
            ENV_FILE_ENV.to_string(),
            open_path.to_string_lossy().into_owned(),
        );
        let note = load_env_file(&mut env2).expect("world-readable file should be rejected");
        assert!(note.contains("chmod 600"));
        assert!(!note.contains("k-3"));
        assert!(!env2.contains_key("SESSION2MEMORY_EMBED_API_KEY"));
    }

    let mut env3 = HashMap::new();
    env3.insert(
        ENV_FILE_ENV.to_string(),
        tmp.path().join("missing").to_string_lossy().into_owned(),
    );
    assert_eq!(load_env_file(&mut env3), None);
}

#[test]
fn evidence_index_orders_untagged_before_matching_date() {
    let make_row = |id: &str, date: Option<&str>| -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("id".to_string(), Value::String(id.to_string()));
        if let Some(d) = date {
            m.insert(EVIDENCE_DATE_FIELD.to_string(), Value::String(d.to_string()));
        }
        m
    };
    let rows = vec![
        make_row("e1", Some("2026-05-21")),
        make_row("e2", Some("2026-05-22")),
        make_row("e3", None),
    ];
    let filtered = evidence_rows_for_date(&rows, "2026-05-22");
    let ids: Vec<&str> = filtered
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["e3", "e2"]);
}

#[test]
fn agent_metadata_resolver_and_sanitization() {
    let tmp = tempdir().unwrap();
    let marker = tmp.path().join("active.json");
    let log = tmp.path().join("events.jsonl");

    fs::write(
        &marker,
        r#"{"agent_runtime":"codex","extra":"ignored","model":""}"#,
    )
    .unwrap();
    let (loaded, warn) = load_agent_metadata(&marker);
    assert!(warn.is_none());
    assert_eq!(loaded.unwrap().get("agent_runtime").map(String::as_str), Some("codex"));

    fs::write(
        &log,
        concat!(
            r#"{"timestamp":"2026-05-22T12:00:00Z","agent_runtime":"claude","model":"opus"}"#,
            "\n",
            "not-json\n",
            r#"{"timestamp":"2026-05-22T10:00:00Z","agent_runtime":"codex","model":"gpt-5"}"#,
            "\n",
        ),
    )
    .unwrap();

    let (resolver, warnings) = load_agent_metadata_resolver(&marker, &log);
    assert_eq!(warnings.len(), 1);
    let resolver = resolver.unwrap();
    let t_before = DateTime::parse_from_rfc3339("2026-05-22T09:00:00+00:00").unwrap();
    let t_mid = DateTime::parse_from_rfc3339("2026-05-22T11:00:00+00:00").unwrap();
    let t_after = DateTime::parse_from_rfc3339("2026-05-22T13:00:00+00:00").unwrap();
    assert!(resolver.metadata_for(Some(t_before)).is_none());
    assert_eq!(
        resolver.metadata_for(Some(t_mid)).unwrap().get("agent_runtime").map(String::as_str),
        Some("codex")
    );
    assert_eq!(
        resolver.metadata_for(Some(t_after)).unwrap().get("agent_runtime").map(String::as_str),
        Some("claude")
    );

    let mut raw = Map::new();
    raw.insert("agent_id".to_string(), json!("a1"));
    raw.insert("unknown".to_string(), json!("x"));
    assert_eq!(sanitize_agent_metadata(&raw).unwrap().len(), 1);

    // Lowercase 'z', space separator, naive-as-UTC, and nanosecond ordering.
    let ns_log = tmp.path().join("ns-events.jsonl");
    fs::write(
        &ns_log,
        concat!(
            r#"{"timestamp":"2026-05-22T10:00:00.000000002z","agent_runtime":"second"}"#,
            "\n",
            r#"{"timestamp":"2026-05-22 10:00:00.000000001","agent_runtime":"first"}"#,
            "\n",
        ),
    )
    .unwrap();
    let (ns_resolver, ns_warnings) = load_agent_metadata_resolver(&tmp.path().join("none.json"), &ns_log);
    assert!(ns_warnings.is_empty());
    let ns_resolver = ns_resolver.unwrap();
    assert_eq!(ns_resolver.events[0].metadata["agent_runtime"], "first");
    assert_eq!(ns_resolver.events[1].metadata["agent_runtime"], "second");
    let t_one_ns = DateTime::parse_from_rfc3339("2026-05-22T10:00:00.000000001+00:00").unwrap();
    let t_two_ns = DateTime::parse_from_rfc3339("2026-05-22T10:00:00.000000002+00:00").unwrap();
    assert_eq!(
        ns_resolver.metadata_for(Some(t_one_ns)).unwrap()["agent_runtime"],
        "first"
    );
    assert_eq!(
        ns_resolver.metadata_for(Some(t_two_ns)).unwrap()["agent_runtime"],
        "second"
    );
}

#[test]
fn agentic_os_index_lookup_and_enrich() {
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("agentic-os.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (
          id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, cwd TEXT NOT NULL,
          argv_json TEXT NOT NULL, env_json TEXT NOT NULL DEFAULT '{}',
          status TEXT NOT NULL, artifact_dir TEXT NOT NULL,
          stdout_log TEXT NOT NULL, stderr_log TEXT NOT NULL,
          started_at TEXT, updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );
        CREATE TABLE audit_events (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          domain TEXT NOT NULL, entity_id TEXT NOT NULL,
          event_type TEXT NOT NULL, message TEXT NOT NULL,
          metadata_json TEXT NOT NULL DEFAULT '{}',
          created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );
        INSERT INTO sessions VALUES (
          'aos-1','codex','/tmp/repo','[]','{}','stopped',
          '/tmp/a','/tmp/out.log','/tmp/err.log',
          '2026-05-22T10:00:00+00:00','2026-05-22T10:05:00+00:00'
        );
        INSERT INTO audit_events (domain, entity_id, event_type, message)
        VALUES ('session','aos-1','started','ok');",
    )
    .unwrap();
    drop(conn);

    let index = AgenticOsIndex::open(&db).unwrap();
    let meta = index.lookup_log_path(Path::new("/tmp/out.log")).unwrap();
    assert_eq!(meta.session_id, "aos-1");
    assert_eq!(meta.agent_id, "codex");
    assert_eq!(meta.audit_ids, vec![1]);

    // Missing DB path must fail read-only without creating a 0-byte file.
    let missing_db = tmp.path().join("does-not-exist.db");
    assert!(AgenticOsIndex::open(&missing_db).is_err());
    assert!(!missing_db.exists());

    let dates = index.registered_log_paths_for_date("2026-05-22").unwrap();
    assert_eq!(dates.len(), 2);

    let mut base = Map::new();
    base.insert("source_path".to_string(), json!("/tmp/out.log"));
    let enriched = index.enrich_evidence_record(&base, Path::new("/tmp/out.log"));
    assert_eq!(enriched["agentic_os_session_id"], json!("aos-1"));
    assert_eq!(enriched["agentic_os_audit_ids"], json!([1]));
}

#[test]
fn llm_extract_mock_merge_prompt_and_subprocess() {
    assert!(PROMPT_TEMPLATE.contains("workspace_id={workspace_id}"));
    let rendered = render_prompt(&[msg(1, Role::User, "use uv")], "repo-123");
    assert!(rendered.contains("workspace_id=repo-123"));
    assert!(rendered.contains("[1] user: use uv"));
    assert_eq!(
        extract_json_array("note before\n[{\"kind\":\"decision\"}]\nnote after"),
        "[{\"kind\":\"decision\"}]"
    );

    let backend = MockLlmExtractBackend::new(vec![json!({
        "kind": "decision",
        "text": "Use uv",
        "evidence_quote": "use uv for python",
        "confidence": 0.9,
        "durable_suggestion": false,
        "message_index": 1
    })]);
    let items = backend
        .extract(&[msg(1, Role::Assistant, "use uv for python")], "repo-123")
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].text, "Use uv");

    let parsed = parse_llm_extract_payload(
        r#"[{"kind":"decision","text":"ok","message_index":1,"confidence":2},{"kind":"decision","text":"nan","message_index":1,"confidence":"NaN"},{"kind":"decision","text":"inf","message_index":1,"confidence":"inf"},{"kind":"bad","text":"skip"}]"#,
    )
    .unwrap();
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].confidence, 1.0);
    assert_eq!(parsed[1].confidence, 0.0);
    assert_eq!(parsed[2].confidence, 0.0);

    let messages = vec![msg(2, Role::Assistant, "hello world")];
    let mapped = items_to_candidates(
        &[LlmExtractItem {
            kind: MemoryKind::Decision,
            text: "Greet".to_string(),
            evidence_quote: "hello".to_string(),
            confidence: 0.8,
            durable_suggestion: false,
            message_index: 2,
        }],
        &messages,
        "repo-123",
    );
    assert_eq!(mapped.len(), 1);
    assert_eq!(mapped[0].extraction, ExtractionSource::Llm);
    assert_eq!(mapped[0].evidence.message_start, 2);

    let marker = MemoryCandidate::new(
        MemoryKind::Decision,
        "use pip",
        "repo-123",
        ptr("s1", 1),
        true,
    );
    let mut llm_dup = marker.clone();
    llm_dup.extraction = ExtractionSource::Llm;
    llm_dup.text = "  use   pip ".to_string();
    assert!(merge_llm_candidates(&[marker], &[llm_dup]).is_empty());

    assert_eq!(
        shlex_split("cmd --arg 'a b' \"c\\\"d\"").unwrap(),
        vec!["cmd", "--arg", "a b", "c\"d"]
    );

    let sub_ok = SubprocessLlmExtractBackend::new(
        Some(r#"python3 -c "import json,sys; p=sys.stdin.read(); assert 'workspace_id' in p; print(json.dumps([{'kind':'decision','text':'Use stdin','evidence_quote':'ok','confidence':0.74,'durable_suggestion':True,'message_index':1}]))""#.to_string()),
        10,
        LlmInputMode::Stdin,
        true,
    );
    let sub_items = sub_ok
        .extract(&[msg(1, Role::Assistant, "Decision: use stdin")], "repo-123")
        .unwrap();
    assert_eq!(sub_items.len(), 1);
    assert_eq!(sub_items[0].text, "Use stdin");
    assert!(sub_ok.last_error().is_none());

    let sub_fail = SubprocessLlmExtractBackend::new(
        Some(r#"python3 -c "import sys; sys.stderr.write('boom'); sys.exit(7)""#.to_string()),
        10,
        LlmInputMode::Argument,
        true,
    );
    let err = sub_fail
        .extract(&[msg(1, Role::Assistant, "hello")], "repo-123")
        .unwrap_err();
    assert!(err.message.contains("exit code 7"));
    assert!(err.message.contains("boom"));
}

#[test]
fn review_normalize_fingerprint_and_ids() {
    assert_eq!(normalize_review_text("  foo \n  bar  "), "foo bar");

    let tmp = tempdir().unwrap();
    let file = tmp.path().join("sample.txt");
    fs::write(&file, "accepted decision\n").unwrap();
    let (digest, mtime_ns) = source_file_fingerprint(&file);
    assert_eq!(
        digest,
        "sha256:0488779cd2495114702c2aba1e615dae014ccc33618061b2b876eef3941c8e57"
    );
    assert!(mtime_ns > 0);
    assert_eq!(
        source_file_fingerprint(&tmp.path().join("missing")),
        (String::new(), 0)
    );

    let e = evidence_id_for("codex", "s1", 1, 2, "sha256:abc");
    let c = candidate_id_for("ws-1", "decision", "use uv", "sha256:abc");
    let r = review_id_for(&c);
    let m = memory_entry_id_for("ws-1", &e, &r);
    assert_eq!(e, "e_e0e960778445");
    assert_eq!(c, "c_4322ed5ba4a7");
    assert_eq!(r, "r_33f67ebba228822a");
    assert_eq!(m, "m_cf4666c21bea");
}
