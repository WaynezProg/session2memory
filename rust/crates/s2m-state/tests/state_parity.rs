use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{NaiveDate, TimeZone, Utc};
use s2m_core::models::{
    digest_text, EvidencePointer, MemoryCandidate, MemoryKind, PipelineAdapter, Role,
    SessionMessage, SessionReader, SessionRecord, SourceHome, WorkspaceIdentity,
};
use s2m_state::distill::distill_reviews;
use s2m_state::handoff::{
    build_packet, clip, is_substantive, parse_reference, request_weight, user_request,
    NativeSummary,
};
use s2m_state::handoff_find::{has_conversation, select_session, FoundSession, HandoffFinder};
use s2m_state::hook_install::{is_our_command, update_settings};
use s2m_state::memory_lifecycle::{revoke_memory, supersede_memory};
use s2m_state::opencode_plugin;
use s2m_state::pipeline::{run_pipeline, PipelineParams};
use s2m_state::review::{
    approve_review, inspect_review, list_review_conflicts, list_reviews, promote_reviews,
    reject_review,
};
use s2m_state::review_bulk::{bulk_update_reviews, BulkFilter};
use s2m_state::review_conflicts::ConflictResolve;
use s2m_state::session_start::{
    first_time, hook_output, host_agent, is_resume, release, run_hook, seen_marker, served,
    HookCallbacks, HookConfig, Ledger, PREAMBLE,
};
use s2m_state::setup::{
    cron_line, launchd_plist, nightly_command, parse_plist_summary, runs_the_pipeline,
    written_by_setup,
};
use s2m_state::solidify::solidify_distill;
use s2m_state::store::{StateStore, SCHEMA_SQL};
use s2m_state::sync_back::{
    sync_workspace_memory, MARKER_END, MARKER_START,
};
use s2m_state::timestamps::{parse_timestamp_utc, truncate_dots, truncate_with_ellipsis};
use s2m_state::validate::validate_distill;
use s2m_state::worklog::{
    format_missing_state_db_error, generate_worklog, resolve_worklog_range, WorklogRange,
};
use s2m_state::writer::{write_output, WriteOutputParams};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn read_golden(name: &str) -> String {
    let path = repo_root().join("tests").join("golden").join(name);
    fs::read_to_string(path).expect("golden file exists")
}

fn sample_evidence(
    session_id: &str,
    source_path: &str,
    start: i64,
    end: i64,
    digest: &str,
) -> EvidencePointer {
    EvidencePointer {
        tool: "codex".to_string(),
        session_id: session_id.to_string(),
        source_path: PathBuf::from(source_path),
        message_start: start,
        message_end: end,
        workspace_path: Some(PathBuf::from("/tmp/repo")),
        digest: digest.to_string(),
    }
}

fn sample_workspace(workspace_id: &str) -> WorkspaceIdentity {
    WorkspaceIdentity {
        workspace_id: workspace_id.to_string(),
        canonical_path: PathBuf::from("/tmp/repo"),
        repo_root: Some(PathBuf::from("/tmp/repo")),
        opened_cwd: Some(PathBuf::from("/tmp/repo/sub")),
        tool_workspace_id: Some("tool-ws".to_string()),
    }
}

struct FakeAdapter {
    tool_name: String,
    sessions: Vec<SessionRecord>,
}

impl PipelineAdapter for FakeAdapter {
    fn tool(&self) -> &str {
        &self.tool_name
    }

    fn discover_sessions(&self, _date: &str) -> anyhow::Result<Vec<PathBuf>> {
        Ok(self.sessions.iter().map(|s| s.source_path.clone()).collect())
    }

    fn read_session(
        &self,
        path: &Path,
        _session_id: &str,
    ) -> anyhow::Result<Option<SessionRecord>> {
        Ok(self.sessions.iter().find(|s| s.source_path == path).cloned())
    }

    fn iter_sessions(&self, _date: &str) -> anyhow::Result<Vec<SessionRecord>> {
        Ok(self.sessions.clone())
    }
}

#[test]
fn golden_daily_single_entry_byte_exact() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("session-memory");
    let candidate = MemoryCandidate::new(
        MemoryKind::Decision,
        "P0 不用 LLM 摘要。",
        "repo-123",
        sample_evidence("s1", "/tmp/raw/session.jsonl", 2, 2, "sha256:abc"),
        true,
    );
    let mut workspaces = BTreeMap::new();
    workspaces.insert("repo-123".to_string(), sample_workspace("repo-123"));
    let mut source_roots = BTreeMap::new();
    source_roots.insert("codex".to_string(), PathBuf::from("/tmp/raw"));

    write_output(WriteOutputParams {
        output_dir: &out,
        date: "2026-05-22",
        candidates: Some(&[candidate]),
        stored_candidates: None,
        workspaces: &workspaces,
        scanned_tools: &["codex".to_string()],
        source_roots: &source_roots,
        skipped: &[],
        session_count: 1,
        message_count: 2,
        filtered_count: 0,
        dry_run: false,
        agentic_os_index: None,
        redact_exports: true,
    })
    .unwrap();

    let daily = fs::read_to_string(out.join("daily/2026-05-22.md")).unwrap();
    let golden = read_golden("daily_2026-05-22_single_entry.md");
    assert_eq!(daily, golden);
    assert!(!daily.contains("/tmp/raw/session.jsonl"));

    let review_text = fs::read_to_string(out.join("review/2026-05-22.jsonl")).unwrap();
    assert!(!review_text.contains("/tmp/raw/session.jsonl"));
    let review_row: Value = serde_json::from_str(review_text.trim()).unwrap();
    assert_eq!(review_row["evidence_id"], "e000001");
    assert_eq!(review_row["durable_suggestion"], true);

    let evidence_text = fs::read_to_string(out.join("evidence/index.jsonl")).unwrap();
    let evidence_row: Value = serde_json::from_str(evidence_text.trim()).unwrap();
    assert_eq!(evidence_row["source_path"], "/tmp/raw/session.jsonl");
    assert_eq!(evidence_row["id"], "e000001");
}

#[test]
fn golden_worklog_byte_exact() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("session-memory");
    fs::create_dir_all(&out).unwrap();
    let store = StateStore::open(&out.join("session2memory.db"), Some(&out)).unwrap();

    let make = |kind: MemoryKind, text: &str, sid: &str| {
        MemoryCandidate::new(
            kind,
            text,
            "repo-123",
            sample_evidence(sid, "/tmp/s.jsonl", 2, 2, "sha256:abc"),
            false,
        )
    };
    store
        .upsert_candidate("2026-06-01", &make(MemoryKind::Completed, "Shipped auth fix.", "s-a"))
        .unwrap();
    store
        .upsert_candidate("2026-06-02", &make(MemoryKind::Decision, "Use SQLite for state.", "s-b"))
        .unwrap();
    store
        .upsert_candidate("2026-06-07", &make(MemoryKind::Verification, "pytest green.", "s-c"))
        .unwrap();
    store
        .upsert_candidate(
            "2026-06-08",
            &make(MemoryKind::Pitfall, "Re-import clears daily markdown.", "s-d"),
        )
        .unwrap();

    let range = WorklogRange {
        label: "2026-06-01..2026-06-07".to_string(),
        date_from: NaiveDate::from_ymd_opt(2026, 6, 1).unwrap(),
        date_to: NaiveDate::from_ymd_opt(2026, 6, 7).unwrap(),
        output_name: "2026-06-01_2026-06-07.md".to_string(),
    };
    let result = generate_worklog(&out, &store, &range).unwrap();
    store.close().unwrap();

    let actual = fs::read_to_string(&result.path).unwrap();
    let golden = read_golden("worklog_2026-06-01_2026-06-07.md");
    assert_eq!(actual, golden);
    assert_eq!(result.entry_count, 3);
    assert_eq!(result.workspace_count, 1);

    let y = resolve_worklog_range(
        Some("yesterday"),
        None,
        None,
        Some(NaiveDate::from_ymd_opt(2026, 6, 9).unwrap()),
    )
    .unwrap();
    assert_eq!(y.output_name, "2026-06-08.md");
    let lw = resolve_worklog_range(
        Some("last-week"),
        None,
        None,
        Some(NaiveDate::from_ymd_opt(2026, 6, 9).unwrap()),
    )
    .unwrap();
    assert_eq!(lw.output_name, "2026-06-01_2026-06-07.md");
    let lm = resolve_worklog_range(
        Some("last-month"),
        None,
        None,
        Some(NaiveDate::from_ymd_opt(2026, 6, 9).unwrap()),
    )
    .unwrap();
    assert_eq!(lm.output_name, "2026-05-01_2026-05-31.md");

    let msg = format_missing_state_db_error(&out.join("missing"), None, Some("yesterday"), None, None);
    assert!(msg.contains("session2memory.db"));
}

#[test]
fn schema_sql_matches_python_verbatim_and_readonly_never_creates() {
    let py_schema = fs::read_to_string(
        repo_root()
            .join("src")
            .join("session2memory")
            .join("state")
            .join("schema.sql"),
    )
    .unwrap();
    assert_eq!(SCHEMA_SQL, py_schema);

    let tmp = TempDir::new().unwrap();
    let missing_db = tmp.path().join("does-not-exist/session2memory.db");
    assert!(StateStore::open_read_only(&missing_db).unwrap().is_none());
    assert!(!missing_db.exists());
    assert!(!missing_db.parent().unwrap().exists());

    // Dry-run write_output must never create output directory
    let dry_out = tmp.path().join("dry-out");
    write_output(WriteOutputParams {
        output_dir: &dry_out,
        date: "2026-05-22",
        candidates: Some(&[]),
        stored_candidates: None,
        workspaces: &BTreeMap::new(),
        scanned_tools: &["codex".to_string()],
        source_roots: &BTreeMap::new(),
        skipped: &[],
        session_count: 0,
        message_count: 0,
        filtered_count: 0,
        dry_run: true,
        agentic_os_index: None,
        redact_exports: true,
    })
    .unwrap();
    assert!(!dry_out.exists());

    // Verify all tables exist after open
    let db_path = tmp.path().join("state.db");
    let store = StateStore::open(&db_path, None).unwrap();
    let tables: BTreeSet<String> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .flatten()
            .collect()
    };
    for expected in [
        "workspaces",
        "source_files",
        "candidates",
        "memory_entries",
        "sync_targets",
        "source_homes",
        "sources",
        "source_versions",
        "source_locations",
        "source_messages",
        "candidate_sources",
        "source_refs",
    ] {
        assert!(tables.contains(expected), "missing table {expected}");
    }
    store.close().unwrap();

    // Open read-only succeeds
    let ro = StateStore::open_read_only(&db_path).unwrap().unwrap();
    assert!(ro.is_empty().unwrap());
    ro.close().unwrap();
}

#[test]
fn source_registry_observe_alias_append_rewrite_and_resolve() {
    let tmp = TempDir::new().unwrap();
    let p1 = tmp.path().join("s1.jsonl");
    let p2 = tmp.path().join("s1.jsonl.zst");
    fs::write(&p1, "dummy1").unwrap();
    fs::write(&p2, "dummy2").unwrap();

    let store = StateStore::open(&tmp.path().join("state.db"), None).unwrap();
    let reg = store.sources();

    let home = SourceHome {
        home_id: "home-a".to_string(),
        tool: "codex".to_string(),
        agent: "main".to_string(),
        root: tmp.path().to_path_buf(),
    };
    reg.register_home(&home).unwrap();
    assert_eq!(reg.list_homes().unwrap().len(), 1);

    let msg1 = SessionMessage::new(
        1,
        Role::User,
        "決定: 使用 SQLite WAL 模式。",
        None,
        sample_evidence("sess-1", p1.to_str().unwrap(), 1, 1, &digest_text("m1")),
        Some("ord:1".to_string()),
    );
    let rec1 = SessionRecord {
        tool: "codex".to_string(),
        session_id: "sess-1".to_string(),
        source_path: p1.clone(),
        started_at: None,
        updated_at: None,
        cwd: Some(tmp.path().to_path_buf()),
        repo_root: None,
        tool_workspace_id: None,
        messages: vec![msg1.clone()],
        home_id: Some("home-a".to_string()),
        agent: Some("main".to_string()),
        content_digest: Some("sha256:v1".to_string()),
        record_count: 1,
    };

    let obs1 = reg.observe(&rec1, Some("ws-1")).unwrap();
    assert_eq!(obs1.reason.as_str(), "first-seen");
    assert!(obs1.has_new_content());

    let obs2 = reg.observe(&rec1, Some("ws-1")).unwrap();
    assert_eq!(obs2.reason.as_str(), "unchanged");
    assert!(!obs2.has_new_content());

    let mut rec_alias = rec1.clone();
    rec_alias.source_path = p2.clone();
    let obs3 = reg.observe(&rec_alias, Some("ws-1")).unwrap();
    assert_eq!(obs3.reason.as_str(), "alias");
    assert!(!obs3.has_new_content());

    let msg2 = SessionMessage::new(
        2,
        Role::Assistant,
        "完成: 測試全部通過。",
        None,
        sample_evidence("sess-1", p1.to_str().unwrap(), 2, 2, &digest_text("m2")),
        Some("ord:2".to_string()),
    );
    let mut rec_append = rec1.clone();
    rec_append.messages.push(msg2);
    rec_append.content_digest = Some("sha256:v2".to_string());
    rec_append.record_count = 2;
    let obs4 = reg.observe(&rec_append, Some("ws-1")).unwrap();
    assert_eq!(obs4.reason.as_str(), "append");
    assert_eq!(obs4.version_no, 2);

    reg.link_candidate("c_1", "codex:sess-1", "ord:1", &digest_text("m1"))
        .unwrap();
    reg.add_ref("task", "t1", "codex:sess-1").unwrap();
    assert_eq!(
        reg.refs_for("codex:sess-1").unwrap(),
        vec![("task".to_string(), "t1".to_string())]
    );

    let reader_rec = rec_append.clone();
    let mut readers: HashMap<String, SessionReader> = HashMap::new();
    readers.insert(
        "codex".to_string(),
        Arc::new(move |_path, _sid| Ok(Some(reader_rec.clone()))),
    );
    let resolved = reg.resolve_candidate("c_1", &readers).unwrap();
    assert!(resolved.ok);
    assert_eq!(resolved.text.as_deref(), Some("決定: 使用 SQLite WAL 模式。"));
    assert_eq!(reg.add_copy(&p1, &tmp.path().join("copy.jsonl"), false).unwrap(), 1);
}

#[test]
fn pipeline_review_promote_revoke_supersede_sync_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let raw_dir = tmp.path().join("raw");
    fs::create_dir_all(&raw_dir).unwrap();
    let session_file = raw_dir.join("rollout.jsonl");
    fs::write(
        &session_file,
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"content\":[{\"type\":\"input_text\",\"text\":\"決定: 核心模組全部改用 Rust 實作。\"}]}}\n\
         {\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"content\":[{\"type\":\"input_text\",\"text\":\"限制: 不得洩漏原始 transcript 路徑。\"}]}}\n",
    )
    .unwrap();

    let output = tmp.path().join("out");
    let backup_dir = tmp.path().join("sync-backups");
    std::env::set_var("SESSION2MEMORY_SYNC_BACKUP_DIR", &backup_dir);

    let msg1 = SessionMessage::new(
        1,
        Role::User,
        "決定: 核心模組全部改用 Rust 實作。",
        None,
        EvidencePointer {
            tool: "codex".to_string(),
            session_id: "s1".to_string(),
            source_path: session_file.clone(),
            message_start: 1,
            message_end: 1,
            workspace_path: Some(repo.clone()),
            digest: digest_text("m1"),
        },
        Some("ord:1".to_string()),
    );
    let msg2 = SessionMessage::new(
        2,
        Role::User,
        "限制: 不得洩漏原始 transcript 路徑。",
        None,
        EvidencePointer {
            tool: "codex".to_string(),
            session_id: "s1".to_string(),
            source_path: session_file.clone(),
            message_start: 2,
            message_end: 2,
            workspace_path: Some(repo.clone()),
            digest: digest_text("m2"),
        },
        Some("ord:2".to_string()),
    );
    let record = SessionRecord {
        tool: "codex".to_string(),
        session_id: "s1".to_string(),
        source_path: session_file.clone(),
        started_at: None,
        updated_at: None,
        cwd: Some(repo.clone()),
        repo_root: None,
        tool_workspace_id: None,
        messages: vec![msg1, msg2],
        home_id: None,
        agent: None,
        content_digest: Some("sha256:sess".to_string()),
        record_count: 2,
    };

    let fake = FakeAdapter {
        tool_name: "codex".to_string(),
        sessions: vec![record],
    };
    let mut adapters: BTreeMap<String, &dyn PipelineAdapter> = BTreeMap::new();
    adapters.insert("codex".to_string(), &fake);
    let mut source_roots = BTreeMap::new();
    source_roots.insert("codex".to_string(), raw_dir.clone());

    let store = StateStore::open(&output.join("session2memory.db"), Some(&output)).unwrap();
    let res = run_pipeline(PipelineParams {
        adapters: &adapters,
        output_dir: &output,
        date: "2026-05-22",
        source_roots: &source_roots,
        dry_run: false,
        workspace: None,
        agentic_os_index: None,
        agentic_os_sessions_only: false,
        llm_backend: None,
        state_store: Some(&store),
        agent_metadata_resolver: None,
        adapter_skipped: None,
    })
    .unwrap();
    store.close().unwrap();
    assert_eq!(res.session_count, 1);
    assert_eq!(res.candidate_count, 2);

    // No raw path leak in daily or review
    let daily = fs::read_to_string(output.join("daily/2026-05-22.md")).unwrap();
    assert!(!daily.contains(session_file.to_str().unwrap()));

    let reviews = list_reviews(&output, "2026-05-22", Some("pending")).unwrap();
    assert_eq!(reviews.len(), 2);
    let id1 = reviews[0]["id"].as_str().unwrap().to_string();
    let id2 = reviews[1]["id"].as_str().unwrap().to_string();

    // Inspect review
    let insp = inspect_review(&output, "2026-05-22", &id1, None).unwrap();
    assert!(insp.evidence.is_some());
    assert!(!insp.preview.is_empty());

    // Approve & promote
    approve_review(&output, "2026-05-22", &id1, Some("ok"), true).unwrap();
    approve_review(&output, "2026-05-22", &id2, Some("ok"), true).unwrap();
    let promoted = promote_reviews(&output, "2026-05-22", None).unwrap();
    assert_eq!(promoted.promoted, 2);

    let reviews_after = list_reviews(&output, "2026-05-22", Some("promoted")).unwrap();
    assert_eq!(reviews_after.len(), 2);
    let m1 = reviews_after[0]["memory_entry_id"].as_str().unwrap().to_string();
    let m2 = reviews_after[1]["memory_entry_id"].as_str().unwrap().to_string();

    // Pre-existing AGENTS.md content must be preserved outside managed block
    fs::write(repo.join("AGENTS.md"), "# Existing Rules\n\nKeep me.\n").unwrap();
    let sync = sync_workspace_memory(&output, &repo, None, false, 80, false, false).unwrap();
    assert_eq!(sync.writes.len(), 3);
    let agents_md = fs::read_to_string(repo.join("AGENTS.md")).unwrap();
    assert!(agents_md.contains("Keep me."));
    assert!(agents_md.contains(MARKER_START));
    assert!(agents_md.contains(MARKER_END));
    assert!(repo.join("CLAUDE.md").is_file());
    assert!(repo.join(".cursor/rules/session2memory-memory.mdc").is_file());

    // No raw path leak in memories/*.md
    let mem_path = output.join("memories").join(format!("{}.md", sync.workspace_id));
    let mem_text = fs::read_to_string(&mem_path).unwrap();
    assert!(!mem_text.contains(session_file.to_str().unwrap()));

    // Supersede m1 with m2 -> m1 disappears from synced AGENTS.md
    let sup = supersede_memory(&output, &m1, &m2).unwrap();
    assert_eq!(sup.status, "superseded");
    let mem_after_sup = fs::read_to_string(&mem_path).unwrap();
    assert!(mem_after_sup.contains(&format!("supersedes={m1}")));

    // Revoke m2 -> memory file removed and synced AGENTS.md updated
    let rev = revoke_memory(&output, &m2).unwrap();
    assert_eq!(rev.status, "revoked");
    assert!(!mem_path.exists());
    let agents_after_rev = fs::read_to_string(repo.join("AGENTS.md")).unwrap();
    assert!(agents_after_rev.contains("Keep me."));
    assert!(agents_after_rev.contains("_entries: 0_"));

    std::env::remove_var("SESSION2MEMORY_SYNC_BACKUP_DIR");
}

#[test]
fn distill_validate_solidify_and_timestamps() {
    let z = parse_timestamp_utc("2026-05-22T08:00:00Z").unwrap();
    let plus8 = parse_timestamp_utc("2026-05-22T16:00:00+08:00").unwrap();
    let minus8 = parse_timestamp_utc("2026-05-22T00:00:00-08:00").unwrap();
    let naive = parse_timestamp_utc("2026-05-22T08:00:00").unwrap();
    assert_eq!(z, plus8);
    assert_eq!(z, minus8);
    assert_eq!(z, naive);

    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let src = tmp.path().join("real.jsonl");
    fs::write(&src, "{}\n").unwrap();

    fs::create_dir_all(out.join("review")).unwrap();
    fs::create_dir_all(out.join("evidence")).unwrap();
    fs::write(out.join("manifest.json"), "{}\n").unwrap();

    let ev = json!({
        "id": "e_1",
        "evidence_id": "e_1",
        "import_date": "2026-05-22",
        "source_path": src.to_str().unwrap(),
        "tool": "codex",
        "session_id": "s1",
        "timestamp": "2026-05-22T16:00:00+08:00",
        "actor_roles": ["user"],
        "source_type": "user_correction",
        "evidence_mode": "real",
    });
    fs::write(out.join("evidence/index.jsonl"), format!("{ev}\n")).unwrap();

    let rv = json!({
        "id": "r_1",
        "status": "approved",
        "kind": "decision",
        "text": "採用嚴格型別與 Rust 寫入器。",
        "workspace_id": "ws-1",
        "evidence_id": "e_1",
        "source": {"tool": "codex", "session_id": "s1", "message_start": 1, "message_end": 1},
        "review_note": "verified",
    });
    fs::write(out.join("review/2026-05-22.jsonl"), format!("{rv}\n")).unwrap();

    let d = distill_reviews(&out, "2026-05-22").unwrap();
    assert_eq!(d.approved_reviews, 1);
    assert_eq!(d.candidates, 1);

    let v = validate_distill(&d.distill_dir).unwrap();
    assert_eq!(v.passed, 1);
    assert_eq!(v.blocked, 0);

    let s = solidify_distill(&d.distill_dir).unwrap();
    assert_eq!(s.ready_for_review, 1);
    assert!(s.solidified_dir.join("memory_candidates.md").is_file());
    assert!(s.solidified_dir.join("rule_candidates.md").is_file());
    assert!(s.solidified_dir.join("validator_candidates.md").is_file());
}

#[test]
fn review_bulk_and_conflicts() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(out.join("review")).unwrap();
    let r1 = json!({
        "id": "r1", "status": "pending", "kind": "decision", "text": "Use Rust",
        "workspace_id": "ws", "evidence_id": "e1", "durable_suggestion": true,
        "source": {"tool": "codex", "session_id": "s1", "message_start": 1, "message_end": 1}
    });
    let r2 = json!({
        "id": "r2", "status": "pending", "kind": "decision", "text": "Use Rust",
        "workspace_id": "ws", "evidence_id": "e2", "durable_suggestion": true,
        "source": {"tool": "codex", "session_id": "s2", "message_start": 1, "message_end": 1}
    });
    fs::write(out.join("review/2026-05-22.jsonl"), format!("{r1}\n{r2}\n")).unwrap();

    let conflicts = list_review_conflicts(&out, "2026-05-22").unwrap();
    assert_eq!(conflicts.len(), 1);

    let dry = bulk_update_reviews(&out, "2026-05-22", "approved", &BulkFilter::pending(), None, Some("batch"), true).unwrap();
    assert_eq!(dry.updated, 2);
    assert_eq!(list_reviews(&out, "2026-05-22", Some("pending")).unwrap().len(), 2);

    let applied = bulk_update_reviews(&out, "2026-05-22", "approved", &BulkFilter::pending(), None, Some("batch"), false).unwrap();
    assert_eq!(applied.updated, 2);

    let blocked = promote_reviews(&out, "2026-05-22", None).unwrap();
    assert!(blocked.blocked);
    assert_eq!(blocked.conflicts, 1);

    let resolved = promote_reviews(&out, "2026-05-22", Some(ConflictResolve::KeepNew)).unwrap();
    assert!(!resolved.blocked);
    assert_eq!(resolved.promoted, 1);
    assert_eq!(resolved.skipped_conflict, 1);

    reject_review(&out, "2026-05-22", "r1", Some("dup")).unwrap();
    assert_eq!(list_reviews(&out, "2026-05-22", Some("rejected")).unwrap().len(), 1);
}

#[test]
fn handoff_session_start_and_cjk_safety() {
    assert_eq!(
        user_request("<rules>ignore</rules><user_query>幫我實作 Rust 模組</user_query><runtime_info>x</runtime_info>").as_deref(),
        Some("幫我實作 Rust 模組")
    );
    assert!(is_substantive("全部都升級"));
    assert!(!is_substantive("修正"));
    assert_eq!(request_weight("全部都升級"), 10);

    // Safe CJK truncation never panics
    let cjk = "繁體中文測試字串超過長度限制不會panic";
    assert_eq!(truncate_with_ellipsis(cjk, 5, "…"), "繁體中文…");
    assert_eq!(truncate_dots(cjk, 6), "繁體中...");
    assert!(!clip(&format!("用sk-1234567890123456推 {cjk}"), 20).contains("sk-1234567890123456"));

    let (tool, sid, loc) = parse_reference("[codex:abc#ord:42]").unwrap();
    assert_eq!((tool.as_str(), sid.as_str(), loc.as_str()), ("codex", "abc", "ord:42"));

    let rec = SessionRecord {
        tool: "codex".to_string(),
        session_id: "s-cjk".to_string(),
        source_path: PathBuf::from("/tmp/s.jsonl"),
        started_at: Some(Utc.with_ymd_and_hms(2026, 5, 22, 10, 0, 0).unwrap().fixed_offset()),
        updated_at: None,
        cwd: Some(PathBuf::from("/tmp/repo")),
        repo_root: None,
        tool_workspace_id: None,
        messages: vec![
            SessionMessage::new(
                1,
                Role::User,
                "幫我重寫 session2memory 為 Rust",
                None,
                sample_evidence("s-cjk", "/tmp/s.jsonl", 1, 1, "sha256:1"),
                Some("ord:1".to_string()),
            ),
            SessionMessage::new(
                2,
                Role::Assistant,
                "決定: 使用五個 crate 分層。",
                None,
                sample_evidence("s-cjk", "/tmp/s.jsonl", 2, 2, "sha256:2"),
                Some("ord:2".to_string()),
            ),
        ],
        home_id: None,
        agent: None,
        content_digest: None,
        record_count: 2,
    };
    assert!(has_conversation(&rec));
    let packet = build_packet(
        &rec,
        Some(&NativeSummary {
            title: Some("Rust 改寫".to_string()),
            ..NativeSummary::default()
        }),
        600,
        3,
    )
    .unwrap();
    assert!(packet.chars().count() <= 600);
    assert!(packet.contains("標題: Rust 改寫"));
    assert!(packet.contains("[codex:s-cjk#ord:1]"));

    let tmp = TempDir::new().unwrap();
    let mut finders: BTreeMap<String, HandoffFinder> = BTreeMap::new();
    let rec_clone = rec.clone();
    finders.insert(
        "codex".to_string(),
        Box::new(move |_, _, _| {
            vec![FoundSession {
                record: rec_clone.clone(),
                recency: 100.0,
            }]
        }),
    );
    let mut roots = BTreeMap::new();
    roots.insert("codex".to_string(), tmp.path().to_path_buf());
    let selected = select_session(&roots, tmp.path(), "codex:s-cjk", &finders, 10).unwrap();
    assert_eq!(selected.record.session_id, "s-cjk");

    // SessionStart hook & ledger
    let seen = tmp.path().join("seen");
    let now = Utc.with_ymd_and_hms(2026, 5, 22, 12, 0, 0).unwrap();
    assert!(first_time(&seen, "claude", "sid/1", Some(now)));
    assert!(!first_time(&seen, "claude", "sid/1", Some(now)));
    release(&seen, "claude", "sid/1");
    assert!(!seen_marker(&seen, "claude", "sid/1").exists());
    assert!(first_time(&seen, "claude", "sid/1", Some(now)));
    served(&seen, "claude", "sid/1");
    assert!(!first_time(&seen, "claude", "sid/1", Some(now)));

    let ledger = Ledger::new(tmp.path().join("ledger.json"));
    ledger.record("codex:s1", "10:20", "claude:c1", now);
    assert!(ledger.delivered("codex:s1", "10:20"));

    assert!(hook_output(Some("hello"), "SessionStart", "claude").contains("hookSpecificOutput"));
    assert!(hook_output(Some("hello"), "SessionStart", "cursor").contains("additional_context"));
    assert!(hook_output(Some("hello"), "SessionStart", "opencode").contains("additionalContext"));
    assert!(hook_output(Some("hello"), "SessionStart", "antigravity").contains("injectSteps"));
    assert_eq!(hook_output(None, "SessionStart", "claude"), "{}");

    let mut payload = Map::new();
    payload.insert("source".to_string(), json!("load"));
    assert!(is_resume(&payload));
    payload.insert("cursor_version".to_string(), json!("1.0"));
    assert_eq!(host_agent("claude", &payload, &BTreeMap::new()), "cursor");

    let config = HookConfig {
        agent: "claude".to_string(),
        session_roots: BTreeMap::new(),
        codex_memory_root: tmp.path().join("codex-mem"),
        claude_projects_root: tmp.path().join("claude-proj"),
        ledger_path: tmp.path().join("ledger2.json"),
        max_chars: 3000,
        max_age_hours: 72.0,
        memory_items: 8,
        include_automated: true,
        memory: true,
        handoff: false,
        temp_roots: Vec::new(),
        auto_db: None,
        project_memory_items: 5,
        openclaw_state_dir: None,
    };
    let ws = tmp.path().join("my-proj");
    fs::create_dir_all(&ws).unwrap();
    let mut hook_payload = Map::new();
    hook_payload.insert("cwd".to_string(), json!(ws.to_str().unwrap()));
    hook_payload.insert("source".to_string(), json!("startup"));
    let res = run_hook(
        &config,
        &hook_payload,
        &BTreeMap::new(),
        Some(now),
        &HookCallbacks {
            project_memory_renderer: Some(&|_cfg, _ws, _b, _oc| Some("## 記憶\n- 測試".to_string())),
            ..HookCallbacks::default()
        },
    );
    let ctx = res.context.unwrap();
    assert!(ctx.starts_with(PREAMBLE));
    assert!(ctx.contains("## 記憶"));
}

#[test]
fn hook_install_opencode_and_setup_plist() {
    let tmp = TempDir::new().unwrap();
    let exe = tmp.path().join("session2memory");
    fs::write(&exe, "").unwrap();

    // OpenCode plugin
    let plugin_path = tmp.path().join("session2memory.js");
    let plan = update_settings(
        &plugin_path,
        "opencode",
        Some(&exe),
        "~/.local/share/session2memory/hook-seen",
        None,
        false,
        true,
        None,
    )
    .unwrap();
    assert_eq!(plan.action, "add");
    let src = fs::read_to_string(&plugin_path).unwrap();
    let embedded = opencode_plugin::embedded_command(&src).unwrap();
    assert!(is_our_command(&embedded));

    let rm = update_settings(
        &plugin_path,
        "opencode",
        Some(&exe),
        "~/.local/share/session2memory/hook-seen",
        None,
        true,
        true,
        None,
    )
    .unwrap();
    assert_eq!(rm.action, "remove");
    assert!(!plugin_path.exists());

    // Claude settings.json
    let claude_settings = tmp.path().join("settings.json");
    fs::write(&claude_settings, "{\"theme\":\"dark\"}\n").unwrap();
    let cp = update_settings(
        &claude_settings,
        "claude",
        Some(&exe),
        "~/.local/share/session2memory/hook-seen",
        None,
        false,
        true,
        None,
    )
    .unwrap();
    assert_eq!(cp.action, "add");
    assert!(cp.backup_path.is_some());
    let loaded: Value = serde_json::from_str(&fs::read_to_string(&claude_settings).unwrap()).unwrap();
    assert_eq!(loaded["theme"], "dark");
    assert!(loaded["hooks"]["SessionStart"].is_array());

    // Setup plist & cron
    let cmd = nightly_command(&exe, &tmp.path().join("store"), false);
    let plist_bytes = launchd_plist(&cmd, &tmp.path().join("store"), 5, 30);
    let plist_xml = String::from_utf8(plist_bytes).unwrap();
    assert!(written_by_setup(&plist_xml));
    assert!(runs_the_pipeline(&plist_xml));
    let (label, args) = parse_plist_summary(&plist_xml);
    assert_eq!(label.as_deref(), Some("com.session2memory.nightly"));
    assert_eq!(args, cmd);

    let cron = cron_line(&cmd, &tmp.path().join("store"), 5, 30);
    assert!(cron.starts_with("30 5 * * * "));
}

#[test]
fn migrate_legacy_output_and_multi_date_evidence_merge() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("legacy-out");
    fs::create_dir_all(out.join("evidence")).unwrap();
    fs::create_dir_all(out.join("review")).unwrap();
    fs::create_dir_all(out.join("memories")).unwrap();

    fs::write(
        out.join("evidence/index.jsonl"),
        format!(
            "{}\n",
            json!({
                "id": "e000001",
                "evidence_id": "e000001",
                "tool": "codex",
                "session_id": "s1",
                "source_path": "/tmp/legacy.jsonl",
                "message_start": 2,
                "message_end": 2,
                "digest": "sha256:leg",
                "workspace_path": "/tmp/repo",
            })
        ),
    )
    .unwrap();
    fs::write(
        out.join("review/2026-05-20.jsonl"),
        format!(
            "{}\n",
            json!({
                "id": "r_leg",
                "status": "approved",
                "kind": "decision",
                "text": "舊資料遷移測試。",
                "workspace_id": "ws-legacy",
                "evidence_id": "e000001",
                "durable_suggestion": true,
                "review_note": "from legacy",
            })
        ),
    )
    .unwrap();
    fs::write(
        out.join("memories/ws-legacy.md"),
        "---\nhks_type: workspace_memory\n---\n# ws-legacy\n\n\
         - [decision] 既有記憶 {workspace_id=ws-legacy memory_kind=decision tool=codex session_id=s1 evidence_id=e000001 lines=2-2 review=2026-05-20/p1}\n",
    )
    .unwrap();

    let store = StateStore::open(&out.join("session2memory.db"), Some(&out)).unwrap();
    assert_eq!(store.list_candidates_for_date("2026-05-20").unwrap().len(), 1);
    assert_eq!(store.list_active_memory_entries("ws-legacy").unwrap().len(), 1);
    assert!(out.join("migration_report.json").is_file());
    store.close().unwrap();

    // Multi-date write_output keeps other dates' evidence rows when IDs repeat
    let multi = tmp.path().join("multi");
    let mut workspaces = BTreeMap::new();
    workspaces.insert("repo-123".to_string(), sample_workspace("repo-123"));
    let roots = BTreeMap::new();

    for (date, digest, text) in [
        ("2026-05-21", "sha256:d1", "day one fact"),
        ("2026-05-22", "sha256:d2", "day two fact"),
    ] {
        let cand = MemoryCandidate::new(
            MemoryKind::Decision,
            text,
            "repo-123",
            sample_evidence("s1", "/tmp/s.jsonl", 2, 2, digest),
            true,
        );
        write_output(WriteOutputParams {
            output_dir: &multi,
            date,
            candidates: Some(&[cand]),
            stored_candidates: None,
            workspaces: &workspaces,
            scanned_tools: &["codex".to_string()],
            source_roots: &roots,
            skipped: &[],
            session_count: 1,
            message_count: 1,
            filtered_count: 0,
            dry_run: false,
            agentic_os_index: None,
            redact_exports: true,
        })
        .unwrap();
    }

    let ev_lines: Vec<Value> = fs::read_to_string(multi.join("evidence/index.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(ev_lines.len(), 2);
    assert_eq!(ev_lines[0]["import_date"], "2026-05-21");
    assert_eq!(ev_lines[0]["digest"], "sha256:d1");
    assert_eq!(ev_lines[1]["import_date"], "2026-05-22");
    assert_eq!(ev_lines[1]["digest"], "sha256:d2");
}

#[test]
fn bug_hunter_regressions() {
    let tmp = TempDir::new().unwrap();

    // 1. Malformed plist with </array> before <array> must not panic
    let malformed = "<plist><dict><key>ProgramArguments</key></array><array><string>x</string></array></dict></plist>";
    let (_, args) = parse_plist_summary(malformed);
    assert_eq!(args, vec!["x".to_string()]);

    let malformed_unclosed = "<plist><dict><key>ProgramArguments</key></array><array><string>x</string></dict></plist>";
    let (_, args2) = parse_plist_summary(malformed_unclosed);
    assert!(args2.is_empty());

    // 2. Legacy UNIQUE(evidence_id) migration runs atomically inside a transaction
    let legacy_db = tmp.path().join("legacy_unique.db");
    {
        let conn = rusqlite::Connection::open(&legacy_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE candidates (
                candidate_id TEXT PRIMARY KEY,
                import_date TEXT NOT NULL,
                workspace_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                text TEXT NOT NULL,
                text_normalized TEXT NOT NULL,
                extraction TEXT NOT NULL DEFAULT 'marker',
                confidence REAL,
                evidence_quote TEXT,
                durable INTEGER NOT NULL,
                evidence_id TEXT NOT NULL UNIQUE,
                review_id TEXT NOT NULL UNIQUE,
                review_status TEXT NOT NULL DEFAULT 'pending',
                review_note TEXT NOT NULL DEFAULT '',
                tool TEXT NOT NULL,
                session_id TEXT NOT NULL,
                source_path TEXT NOT NULL,
                message_start INTEGER NOT NULL,
                message_end INTEGER NOT NULL,
                message_digest TEXT NOT NULL,
                workspace_path TEXT
            );
            INSERT INTO candidates VALUES (
                'c1', '2026-05-22', 'ws', 'decision', 'keep me', 'keep me',
                'marker', NULL, NULL, 1, 'e1', 'r1', 'pending', '',
                'codex', 's1', '/tmp/s.jsonl', 1, 1, 'sha256:1', NULL
            );",
        )
        .unwrap();
    }
    let store = StateStore::open(&legacy_db, None).unwrap();
    let rows = store.list_candidates_for_date("2026-05-22").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].candidate.text, "keep me");
    store.close().unwrap();

    // 3. run_pipeline with dry_run=true must not mutate state_store
    let out = tmp.path().join("dry-pipeline-out");
    let dry_db = tmp.path().join("dry-pipeline.db");
    let store = StateStore::open(&dry_db, None).unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let msg = SessionMessage::new(
        1,
        Role::User,
        "決定: dry-run 不寫入資料庫。",
        None,
        sample_evidence("s-dry", "/tmp/dry.jsonl", 1, 1, "sha256:dry"),
        Some("ord:1".to_string()),
    );
    let rec = SessionRecord {
        tool: "codex".to_string(),
        session_id: "s-dry".to_string(),
        source_path: PathBuf::from("/tmp/dry.jsonl"),
        started_at: None,
        updated_at: None,
        cwd: Some(repo.clone()),
        repo_root: None,
        tool_workspace_id: None,
        messages: vec![msg],
        home_id: None,
        agent: None,
        content_digest: Some("sha256:dry-sess".to_string()),
        record_count: 1,
    };
    let fake = FakeAdapter {
        tool_name: "codex".to_string(),
        sessions: vec![rec],
    };
    let mut adapters: BTreeMap<String, &dyn PipelineAdapter> = BTreeMap::new();
    adapters.insert("codex".to_string(), &fake);
    let result = run_pipeline(PipelineParams {
        adapters: &adapters,
        output_dir: &out,
        date: "2026-05-22",
        source_roots: &BTreeMap::new(),
        dry_run: true,
        workspace: None,
        agentic_os_index: None,
        agentic_os_sessions_only: false,
        llm_backend: None,
        state_store: Some(&store),
        agent_metadata_resolver: None,
        adapter_skipped: None,
    })
    .unwrap();
    assert_eq!(result.session_count, 1);
    assert_eq!(result.candidate_count, 1);
    assert!(store.is_empty().unwrap());
    assert!(store.workspaces().unwrap().is_empty());
    assert!(store.sources().source_keys(None, None).unwrap().is_empty());
    assert!(!out.exists());
    store.close().unwrap();

    // 4. latest_codex_state_db ranks numeric state_0 above non-numeric state_foo
    let codex_dir = tmp.path().join("codex-states");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(codex_dir.join("state_0.sqlite"), "").unwrap();
    fs::write(codex_dir.join("state_foo.sqlite"), "").unwrap();
    let best = s2m_state::handoff::latest_codex_state_db(&codex_dir).unwrap();
    assert_eq!(best.file_name().and_then(|n| n.to_str()), Some("state_0.sqlite"));
}

#[test]
fn previous_sessions_parallel_dedup_and_order() {
    use s2m_state::session_start::{claude_project_dir, previous_sessions, Candidate};

    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();

    let claude_root = tmp.path().join("claude");
    let claude_ws = claude_project_dir(&claude_root, &ws);
    fs::create_dir_all(&claude_ws).unwrap();
    fs::write(claude_ws.join("c-old.jsonl"), "{}\n").unwrap();
    fs::write(claude_ws.join("c-cur.jsonl"), "{}\n").unwrap();

    let mut roots = BTreeMap::new();
    roots.insert("claude".to_string(), claude_root);
    roots.insert("grok".to_string(), tmp.path().join("grok"));
    roots.insert("codex".to_string(), tmp.path().join("codex"));

    let extra = |_roots: &BTreeMap<String, PathBuf>, _ws: &Path, _since: f64| -> Vec<Candidate> {
        vec![
            Candidate {
                tool: "cursor".to_string(),
                session_id: "shared-1".to_string(),
                path: PathBuf::from("/tmp/store.db"),
                recency: 5000.0,
                size: 10,
                record: None,
            },
            Candidate {
                tool: "cursor-cli".to_string(),
                session_id: "shared-1".to_string(),
                path: PathBuf::from("/tmp/cli.jsonl"),
                recency: 6000.0,
                size: 10,
                record: None,
            },
            Candidate {
                tool: "cursor-cli".to_string(),
                session_id: "cli-only".to_string(),
                path: PathBuf::from("/tmp/cli2.jsonl"),
                recency: 4000.0,
                size: 10,
                record: None,
            },
            Candidate {
                tool: "muse".to_string(),
                session_id: "muse-1".to_string(),
                path: PathBuf::from("/tmp/session.jsonl"),
                recency: 4000.0,
                size: 10,
                record: None,
            },
        ]
    };

    let found = previous_sessions(&roots, &ws, Some(("claude", "c-cur")), 0.0, Some(&extra));
    let keys: Vec<String> = found.iter().map(Candidate::source_key).collect();

    // `cursor-cli:shared-1` deduped in favor of `cursor:shared-1`; `claude:c-cur` excluded;
    // equal recency preserves stable order (`cursor-cli:cli-only` before `muse:muse-1`).
    assert!(!keys.contains(&"cursor-cli:shared-1".to_string()));
    assert!(!keys.contains(&"claude:c-cur".to_string()));
    assert!(keys.contains(&"cursor:shared-1".to_string()));
    assert!(keys.contains(&"claude:c-old".to_string()));
    let pos_cli = keys.iter().position(|k| k == "cursor-cli:cli-only").unwrap();
    let pos_muse = keys.iter().position(|k| k == "muse:muse-1").unwrap();
    assert!(pos_cli < pos_muse);
    assert!(found.windows(2).all(|w| w[0].recency >= w[1].recency));
}
