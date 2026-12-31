use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use chrono::{TimeZone, Utc};
use s2m_auto::console;
use s2m_auto::curate::{curate, extract_json, parse_cli_output, LlmReply};
use s2m_auto::export::{export, project_slug};
use s2m_auto::files::{
    archive_claude, compress_codex_rollouts, compress_verified, purge_holding, restore_compressed,
    sha256_file, sha256_of_decompressed,
};
use s2m_auto::reconcile::{cross_topic_groups, reconcile};
use s2m_auto::rehome::rehome;
use s2m_auto::retopic::{refile, retopic};
use s2m_auto::run::{run_auto, AutoConfig, RunHooks};
use s2m_auto::scan::{
    build_digest, scan_records, user_request, ScanObservation, ScanRegistry, ScanReport,
    ScanSources,
};
use s2m_auto::scope::{forced_reader, openclaw_roots, plugin_session_owner, within, Reader, Scope};
use s2m_auto::semantic::{
    cosine_dot_blob, decode_f32_le, embed_pending, encode_f32_le, normalise_f32, semantic_search,
    task_prefixes, validate_service_url, Embedder, Reranker, RERANK_POOL,
};
use s2m_auto::store::{
    memory_id_for, normalize, search_tokens, topic_name, AddMemoryInput, AutoStore,
    UpsertSessionInput, ACTIVE,
};
use s2m_auto::time::parse_timestamp_utc;
use s2m_core::models::{EvidencePointer, Role, SessionMessage, SessionRecord, SourceHome};
use tempfile::TempDir;

struct MapRegistry {
    versions: HashMap<String, (String, i64)>,
}

impl MapRegistry {
    fn new() -> Self {
        Self {
            versions: HashMap::new(),
        }
    }
}

impl ScanRegistry for MapRegistry {
    fn register_home(&mut self, _home: &SourceHome) -> Result<()> {
        Ok(())
    }

    fn observe(
        &mut self,
        record: &SessionRecord,
        _workspace_id: Option<&str>,
    ) -> Result<ScanObservation> {
        let key = record.source_key();
        let digest = record.content_digest.clone().unwrap_or_default();
        match self.versions.get(&key).cloned() {
            None => {
                self.versions.insert(key, (digest, 1));
                Ok(ScanObservation {
                    reason: "first-seen".to_string(),
                    has_new_content: true,
                    version_no: 1,
                })
            }
            Some((old_digest, ver)) if old_digest != digest => {
                let next = ver + 1;
                self.versions.insert(key, (digest, next));
                Ok(ScanObservation {
                    reason: "changed".to_string(),
                    has_new_content: true,
                    version_no: next,
                })
            }
            Some((_, ver)) => Ok(ScanObservation {
                reason: "unchanged".to_string(),
                has_new_content: false,
                version_no: ver,
            }),
        }
    }
}

struct FakeEmbedder {
    model_name: String,
    map: HashMap<String, Vec<f32>>,
    default_vec: Vec<f32>,
    calls: AtomicUsize,
}

impl FakeEmbedder {
    fn new(model_name: &str, dim: usize) -> Self {
        let mut default_vec = vec![0.0f32; dim];
        if dim > 0 {
            default_vec[0] = 0.01;
        }
        Self {
            model_name: model_name.to_string(),
            map: HashMap::new(),
            default_vec,
            calls: AtomicUsize::new(0),
        }
    }
}

impl Embedder for FakeEmbedder {
    fn model(&self) -> &str {
        &self.model_name
    }

    fn embed(&self, texts: &[String], _query: bool) -> Result<Vec<Vec<f32>>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(texts
            .iter()
            .map(|t| {
                self.map
                    .iter()
                    .find(|(k, _)| t.contains(k.as_str()))
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| self.default_vec.clone())
            })
            .collect())
    }
}

struct BiasReranker;

impl Reranker for BiasReranker {
    fn score(&self, _query: &str, texts: &[String]) -> Result<Vec<f64>> {
        // Deliberately score session summaries ("｜") higher than short memories
        // to verify commit a1c949c per-kind ordering & interleaving.
        Ok(texts
            .iter()
            .map(|t| if t.contains('｜') { 0.99 } else { 0.10 })
            .collect())
    }
}

fn make_record(tool: &str, id: &str, cwd: &Path, user_text: &str, assistant_text: &str) -> SessionRecord {
    let source_path = cwd.join(format!("{id}.jsonl"));
    let ev = EvidencePointer {
        tool: tool.to_string(),
        session_id: id.to_string(),
        source_path: source_path.clone(),
        message_start: 0,
        message_end: 0,
        workspace_path: Some(cwd.to_path_buf()),
        digest: "d".to_string(),
    };
    let ts = Utc
        .with_ymd_and_hms(2026, 11, 16, 10, 0, 0)
        .single()
        .map(|u| u.fixed_offset());
    SessionRecord {
        tool: tool.to_string(),
        session_id: id.to_string(),
        source_path,
        started_at: ts,
        updated_at: ts,
        cwd: Some(cwd.to_path_buf()),
        repo_root: None,
        tool_workspace_id: None,
        messages: vec![
            SessionMessage::new(0, Role::User, user_text, ts, ev.clone(), Some("ord:0".into())),
            SessionMessage::new(1, Role::Assistant, assistant_text, ts, ev, Some("ord:1".into())),
        ],
        home_id: None,
        agent: None,
        content_digest: Some(format!("sha256:{id}")),
        record_count: 2,
    }
}

#[test]
fn store_schema_and_read_only_never_creates() -> Result<()> {
    let dir = TempDir::new()?;
    let missing = dir.path().join("does-not-exist").join("session2memory.db");
    assert!(AutoStore::open_read_only(&missing)?.is_none());
    assert!(!missing.exists());
    assert!(!missing.parent().unwrap().exists());

    let db_path = dir.path().join("session2memory.db");
    let store = AutoStore::open(&db_path)?;
    let expected_tables = [
        "auto_meta",
        "auto_sessions",
        "auto_memories",
        "auto_topics",
        "auto_memory_events",
        "auto_runs",
        "auto_files",
        "auto_vectors",
    ];
    for table in expected_tables {
        let found: Option<String> = store
            .connection()
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name=?",
                [table],
                |r| r.get(0),
            )
            .ok();
        assert_eq!(found.as_deref(), Some(table), "missing table {table}");
    }
    drop(store);

    let ro = AutoStore::open_read_only(&db_path)?.expect("db should open ro");
    assert!(ro.set_meta("k", "v").is_err(), "read-only store must reject writes");
    assert_eq!(ro.get_meta("k")?, None);
    Ok(())
}

#[test]
fn search_tokens_cjk_bigrams_and_ids() {
    assert_eq!(
        search_tokens("HKS 檢索系統 單字 a x-1"),
        vec!["hks", "x-1", "檢索", "索系", "系統", "單字"]
    );
    assert_eq!(search_tokens("坑"), vec!["坑"]);
    assert_eq!(normalize("  Hello   WORLD \t"), "hello world");

    let long_cjk = "中文主題名稱測試超長字串".repeat(5);
    assert_eq!(topic_name(&long_cjk).chars().count(), 30);

    // Determinism of memory_id_for (matches Python sha256(project\0kind\0normalize(text))[:10]).
    let id1 = memory_id_for("/repo", "decision", "Use  Rust");
    let id2 = memory_id_for("/repo", "decision", "use rust");
    assert_eq!(id1, id2);
    assert!(id1.starts_with("m_"));
    assert_eq!(id1.len(), 12);
}

#[test]
fn f32_blob_roundtrip_and_cosine_1024_dim() {
    let raw: Vec<f32> = (0..1024).map(|i| ((i as f32) * 0.13).sin()).collect();
    let norm = normalise_f32(&raw);
    let blob = encode_f32_le(&norm);
    assert_eq!(blob.len(), 1024 * 4);

    let decoded = decode_f32_le(&blob).expect("valid LE f32 blob");
    assert_eq!(decoded.len(), 1024);
    for (a, b) in norm.iter().zip(decoded.iter()) {
        assert!((a - b).abs() < 1e-7);
    }
    let self_dot = cosine_dot_blob(&norm, &blob).expect("matching dims");
    assert!((self_dot - 1.0).abs() < 1e-5);
    assert!(decode_f32_le(&[1, 2, 3]).is_none());
    assert!(cosine_dot_blob(&norm, &[0u8; 8]).is_none());
}

#[test]
fn semantic_per_kind_interleaving_and_scope_isolation() -> Result<()> {
    let dir = TempDir::new()?;
    let mut store = AutoStore::open(&dir.path().join("s2m.db"))?;
    let ev = vec!["claude:s1".to_string()];

    let (m1, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "decision",
        text: "HKS vector evidence gate keeps unmeasured coverage",
        evidence: &ev,
        run_id: None,
        supersedes_id: None,
        now: None,
        topic_id: None,
    })?;
    let (m2, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Openclaw,
        kind: "fact",
        text: "OpenClaw agent note about scheduling",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: None,
        topic_id: None,
    })?;
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:s1",
        tool: "claude",
        session_id: "s1",
        agent: None,
        scope: Scope::Coding,
        project: Some("/repo"),
        title: Some("Session One"),
        digest: None,
        version_no: 1,
        last_activity: Some("2026-11-16T00:00:00+00:00"),
        native_summary: Some("Discussed HKS vector gate details in depth"),
    })?;
    // Duplicate summary from another tool should be deduplicated.
    store.upsert_session(&UpsertSessionInput {
        source_key: "codex:s1-dup",
        tool: "codex",
        session_id: "s1-dup",
        agent: None,
        scope: Scope::Coding,
        project: Some("/repo"),
        title: Some("Session One"),
        digest: None,
        version_no: 1,
        last_activity: Some("2026-11-16T00:00:01+00:00"),
        native_summary: Some("Discussed HKS vector gate details in depth"),
    })?;

    assert_eq!(task_prefixes("intfloat/multilingual-e5-large"), ("passage: ", "query: "));
    assert_eq!(task_prefixes("nomic-ai/nomic-embed-text"), ("search_document: ", "search_query: "));
    assert!(validate_service_url("https://api.example.com/v1/embeddings", "URL").is_ok());
    assert!(validate_service_url("http://127.0.0.1:8080/embed", "URL").is_ok());
    assert!(validate_service_url("http://evil.example.com/embed", "URL").is_err());

    let mut emb = FakeEmbedder::new("test-embed", 4);
    emb.map.insert("HKS".into(), vec![1.0, 0.0, 0.0, 0.0]);
    emb.map.insert("OpenClaw".into(), vec![0.0, 1.0, 0.0, 0.0]);

    // Before embedding, returns None (keyword fallback trigger).
    assert!(semantic_search(&store, "HKS", &emb, None, None, Reader::Coding, 8, RERANK_POOL)?.is_none());

    let report = embed_pending(&mut store, &mut emb)?;
    assert_eq!(report.embedded, 4);
    let report2 = embed_pending(&mut store, &mut emb)?;
    assert_eq!(report2.embedded, 0);
    assert_eq!(report2.unchanged, 4);

    // Reranker favors sessions (0.99 > 0.10), yet memory must still take slot 0 (commit a1c949c).
    let rr = BiasReranker;
    let hits = semantic_search(&store, "HKS", &emb, Some(&rr), None, Reader::Coding, 6, RERANK_POOL)?
        .expect("should return semantic hits");
    assert_eq!(hits[0].reference, m1);
    assert_eq!(hits[1].kind, "session");
    let session_count = hits.iter().filter(|h| h.kind == "session").count();
    assert_eq!(session_count, 1, "duplicate session summary must be dropped");

    // OpenClaw reader must never see coding memories or sessions.
    let oc_hits = semantic_search(&store, "HKS", &emb, None, None, Reader::Openclaw, 6, RERANK_POOL)?
        .expect("openclaw vector exists");
    assert!(oc_hits.iter().all(|h| h.reference == m2));

    // Fresh unembedded memory sharing query tokens gets embedded on the fly.
    let (m_fresh, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "pitfall",
        text: "HKS fresh pitfall added after embed step",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: None,
        topic_id: None,
    })?;
    let hits_fresh = semantic_search(&store, "HKS fresh pitfall", &emb, None, None, Reader::Coding, 4, RERANK_POOL)?
        .expect("hits");
    assert!(hits_fresh.iter().any(|h| h.reference == m_fresh));
    Ok(())
}

#[test]
fn files_native_zstd_mode_and_holding_lifecycle() -> Result<()> {
    let dir = TempDir::new()?;
    let store = AutoStore::open(&dir.path().join("s2m.db"))?;
    let claude_root = dir.path().join("claude");
    let proj_dir = claude_root.join("proj-a");
    fs::create_dir_all(&proj_dir)?;
    let src = proj_dir.join("abc.jsonl");
    let payload = "hello 中文 session transcript line\n".repeat(200);
    fs::write(&src, &payload)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&src, fs::Permissions::from_mode(0o600))?;
    }

    let target = dir.path().join("out").join("abc.jsonl.zst");
    let (orig_sha, compressed_size) = compress_verified(&src, &target, 3)?;
    assert!(compressed_size > 0);
    assert_eq!(orig_sha, sha256_file(&src)?);
    assert_eq!(orig_sha, sha256_of_decompressed(&target)?);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&target)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "compressed file must preserve owner-only 0o600 mode");
    }

    // Use a future `now` so freshly created files appear older than min_age_days.
    let future_now = Utc::now() + chrono::Duration::days(30);
    let archive_root = dir.path().join("archive");
    let arch_rep = archive_claude(&store, &claude_root, &archive_root, future_now, 10.0, 3, false, None);
    assert_eq!(arch_rep.done, 1);
    assert!(src.exists(), "claude archive must leave original intact");

    // Codex rollout compression + holding + purge + restore.
    let codex_home = dir.path().join("codex-home");
    let sessions_dir = codex_home.join("sessions");
    fs::create_dir_all(&sessions_dir)?;
    let rollout = sessions_dir.join("rollout-2026-01-01-test.jsonl");
    fs::write(&rollout, &payload)?;
    let home = SourceHome {
        home_id: "codex/test".to_string(),
        tool: "codex".to_string(),
        agent: "codex".to_string(),
        root: codex_home.clone(),
    };
    let holding = dir.path().join("holding");
    let comp_rep = compress_codex_rollouts(&store, &[home], &holding, future_now, 14.0, 3, false, None);
    assert_eq!(comp_rep.done, 1);
    assert!(!rollout.exists());
    let zst_path = sessions_dir.join("rollout-2026-01-01-test.jsonl.zst");
    assert!(zst_path.exists());

    // Restore works while held.
    assert!(restore_compressed(&store, &rollout)?);
    assert!(rollout.exists());
    assert!(!zst_path.exists());

    // Re-compress and purge after holding period.
    let home2 = SourceHome {
        home_id: "codex/test".to_string(),
        tool: "codex".to_string(),
        agent: "codex".to_string(),
        root: codex_home,
    };
    let comp_rep2 = compress_codex_rollouts(&store, &[home2], &holding, future_now, 14.0, 3, false, None);
    assert_eq!(comp_rep2.done, 1);
    let too_soon = purge_holding(&store, future_now + chrono::Duration::days(1), 3.0, false);
    assert_eq!(too_soon.purged, 0);
    let purged = purge_holding(&store, future_now + chrono::Duration::days(5), 3.0, false);
    assert_eq!(purged.purged, 1);
    Ok(())
}

#[test]
fn curate_21_day_expiry_timezone_moments_and_by_hand() -> Result<()> {
    let dir = TempDir::new()?;
    // Use an existing non-ephemeral directory (TempDir on macOS is under /var/folders/).
    let proj_str = std::env::current_dir()?.to_string_lossy().into_owned();
    let store = AutoStore::open(&dir.path().join("s2m.db"))?;

    // Reference time: 2026-11-22T00:00:00Z -> 21-day cutoff is 2026-11-01T00:00:00Z.
    let now = Utc.with_ymd_and_hms(2026, 11, 22, 0, 0, 0).unwrap();
    let long_digest = "U: 請幫我重構 session2memory 的向量檢索與主題歸檔模組，確保效能與相容性。\nA: 已完成實作並通過所有測試。".repeat(4);

    // 2026-11-01T07:00:00+08:00 == 2026-10-31T23:00:00Z -> strictly BEFORE cutoff (expired!).
    // Naive string comparison would wrongly keep it because "2026-11-01T07:00" > "2026-11-01T00:00".
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:expired-tz",
        tool: "claude",
        session_id: "expired-tz",
        agent: None,
        scope: Scope::Coding,
        project: Some(&proj_str),
        title: None,
        digest: Some(&long_digest),
        version_no: 1,
        last_activity: Some("2026-11-01T07:00:00+08:00"),
        native_summary: None,
    })?;

    // Same old timestamp, but marked `curate_by_hand` -> MUST be exempted and curated!
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:by-hand",
        tool: "claude",
        session_id: "by-hand",
        agent: None,
        scope: Scope::Coding,
        project: Some(&proj_str),
        title: None,
        digest: Some(&long_digest),
        version_no: 1,
        last_activity: Some("2026-10-01T00:00:00Z"),
        native_summary: None,
    })?;
    let mut by_hand = BTreeSet::new();
    by_hand.insert("claude:by-hand".to_string());
    store.set_curate_by_hand(&by_hand)?;

    // Naive timestamp treated as UTC: 2026-11-01T01:00:00 -> after cutoff (kept).
    assert_eq!(
        parse_timestamp_utc("2026-11-01T01:00:00"),
        Utc.with_ymd_and_hms(2026, 11, 1, 1, 0, 0).single()
    );

    let fake_runner = |_prompt: &str| -> Result<LlmReply> {
        Ok(LlmReply {
            text: r#"{"sessions":[{"ref":"S1","title":"手動重跑","summary":"已整理"}],"memory":[{"op":"add","kind":"decision","topic":"檢索","topic_description":"向量檢索","text":"保留未量測覆蓋率","evidence":["S1"]}]}"#.to_string(),
            input_tokens: 100,
            output_tokens: 50,
            cost_usd: 0.001,
        })
    };

    let rep = curate(&store, &fake_runner, 5, Some("run1"), Some(now), Some(21.0), None)?;
    assert_eq!(rep.sessions_expired, 1);
    assert_eq!(rep.sessions_curated, 1);
    assert_eq!(rep.memories_added, 1);
    assert_eq!(rep.topics_created, 1);
    assert!(store.curate_by_hand()?.is_empty());

    // CLI envelope + fenced JSON extraction parity.
    let cli_reply = parse_cli_output(
        r#"{"result":"```json\n{\"ok\":true}\n```","usage":{"input_tokens":10,"cache_read_input_tokens":5,"output_tokens":3},"total_cost_usd":0.02}"#,
    );
    assert_eq!(cli_reply.input_tokens, 15);
    assert_eq!(cli_reply.output_tokens, 3);
    assert!(extract_json(&cli_reply.text).is_some());
    Ok(())
}

#[test]
fn console_json_shapes_match_swift_models() -> Result<()> {
    let dir = TempDir::new()?;
    let proj_str = std::env::current_dir()?.to_string_lossy().into_owned();
    let store = AutoStore::open(&dir.path().join("s2m.db"))?;

    let topic = console::topic_add(&store, "架構", "coding", Some("系統設計"))?;
    let topic_id = topic["id"].as_str().unwrap();

    let added = console::add(
        &store,
        Some(&proj_str),
        "decision",
        "使用 SQLite WAL 模式",
        "test reason",
        Some(topic_id),
    )?;
    let mem_id = added["id"].as_str().unwrap();
    assert_eq!(added["topic"]["id"], topic_id);
    assert_eq!(added["topic"]["label"], "架構");

    let ov = console::overview(&store, dir.path())?;
    assert!(ov.get("store").is_some());
    assert!(ov.get("counts").is_some());
    assert!(ov.get("last_run").is_some());

    let projs = console::projects(&store)?;
    assert_eq!(projs.len(), 1);
    assert_eq!(projs[0]["active"], 1);
    assert_eq!(projs[0]["sessions_pending"], 0);

    let list = console::memories(&store, Some(&proj_str), None, None, ACTIVE, 100)?;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], mem_id);

    let detail = console::memory(&store, mem_id)?.expect("memory detail");
    assert_eq!(detail["restorable"], false);
    assert!(detail["replaced_by"].is_array());
    assert!(detail["events"].is_array());
    assert!(detail["evidence_sessions"].is_array());

    let retired = console::retire(&store, mem_id, "obsolete")?;
    assert_eq!(retired["status"], "retired");
    assert_eq!(retired["restorable"], true);

    let restored = console::restore(&store, mem_id, "needed again")?;
    assert_eq!(restored["status"], "active");

    let edited = console::edit(&store, mem_id, "使用 SQLite WAL 與 busy_timeout", "clarify")?;
    assert_eq!(edited["supersedes_id"], mem_id);
    assert_ne!(edited["id"], mem_id);

    // Session view & requeue/skip.
    let long_digest = "U: 測試主機與本地端資料庫連線設定是否正確，並驗證所有查詢與索引行為符合預期。\nA: 已經確認完成且沒有錯誤。".repeat(4);
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:s99",
        tool: "claude",
        session_id: "s99",
        agent: None,
        scope: Scope::Coding,
        project: Some(&proj_str),
        title: Some("Title"),
        digest: Some(&long_digest),
        version_no: 2,
        last_activity: Some("2026-10-01T00:00:00Z"),
        native_summary: None,
    })?;
    store.mark_curated("claude:s99", 2, None, None)?;
    let requeued = console::requeue(&store, "claude:s99")?;
    assert_eq!(requeued["pending"], true);
    assert_eq!(requeued["curation"]["by_hand"], true);
    assert_eq!(requeued["curation"]["expires"], false);

    let skipped = console::skip(&store, "claude:s99")?;
    assert_eq!(skipped["pending"], false);
    assert_eq!(skipped["curation"]["by_hand"], false);

    let env = console::ok_envelope(ov);
    assert_eq!(env["ok"], true);
    assert!(env.get("error").is_none());
    let err_env = console::err_envelope("boom");
    assert_eq!(err_env["ok"], false);
    assert_eq!(err_env["error"], "boom");
    assert!(err_env.get("data").is_none());
    Ok(())
}

#[test]
fn run_auto_dry_run_does_not_create_store_or_db() -> Result<()> {
    let dir = TempDir::new()?;
    let store_dir = dir.path().join("never-created-store");
    let mut cfg = AutoConfig::new(store_dir.clone(), ScanSources::default());
    cfg.dry_run = true;

    let report = run_auto(&cfg, RunHooks::default(), None)?;
    assert_eq!(report["dry_run"], true);
    assert!(!store_dir.exists(), "dry-run must NOT create store_dir");
    assert!(!cfg.db_path().exists(), "dry-run must NOT create DB file");
    Ok(())
}

#[test]
fn parallel_scan_is_deterministic_and_digest_safe() -> Result<()> {
    let dir = TempDir::new()?;
    let proj = dir.path().join("workspace");
    fs::create_dir_all(&proj)?;

    let records_a = vec![
        make_record("claude", "s1", &proj, "用 ghp_123456789012345678901234 推程式碼", "已經處理完成"),
        make_record("codex", "s2", &proj, "請幫我建立完整的 SQLite 測試資料夾", "建立完畢"),
        make_record("cursor", "s3", &proj, "檢查所有 CJK 字串截斷安全問題", "無 byte-slice 風險"),
    ];
    let mut records_b = records_a.clone();
    records_b.reverse();

    let s1 = AutoStore::open(&dir.path().join("a.db"))?;
    let s2 = AutoStore::open(&dir.path().join("b.db"))?;
    let mut r1 = MapRegistry::new();
    let mut r2 = MapRegistry::new();
    let sources = ScanSources::default();

    let rep1 = scan_records(&mut r1, &s1, &sources, records_a, ScanReport::default())?;
    let rep2 = scan_records(&mut r2, &s2, &sources, records_b, ScanReport::default())?;

    assert_eq!(rep1.sessions_new, rep2.sessions_new);
    assert_eq!(rep1.by_tool, rep2.by_tool);
    let d1 = s1.get_session("claude:s1")?.unwrap().digest.unwrap();
    let d2 = s2.get_session("claude:s1")?.unwrap().digest.unwrap();
    assert_eq!(d1, d2);
    assert!(!d1.contains("ghp_"), "secret must be scrubbed in digest");
    assert!(d1.contains("[REDACTED]"));

    assert_eq!(
        user_request("<rules>sys</rules><user_query>實際問題</user_query><runtime_info>x</runtime_info>"),
        Some("實際問題".to_string())
    );
    let digest = build_digest(&make_record("claude", "x", &proj, "第一個完整的工作要求中文測試", "第一個回覆"), 200);
    assert!(digest.contains("U: 第一個完整的工作要求中文測試"));
    Ok(())
}

#[test]
fn scope_export_retopic_reconcile_and_rehome() -> Result<()> {
    let dir = TempDir::new()?;
    let state_dir = dir.path().join("state");
    let plugin_session = state_dir.join("plugin-state").join("muse").join("sessions").join("abc");
    let agent_ws = state_dir.join("workspace-bot");
    fs::create_dir_all(&plugin_session)?;
    fs::create_dir_all(&agent_ws)?;
    fs::write(
        plugin_session.join("AGENTS.md"),
        format!("Working directory: {}\n", agent_ws.display()),
    )?;
    let roots = openclaw_roots(&state_dir);
    assert!(within(&plugin_session, &roots));
    assert_eq!(plugin_session_owner(&plugin_session, &roots), Some(agent_ws.clone()));

    let mut env = HashMap::new();
    env.insert("OPENCLAW_SHELL".to_string(), "1".to_string());
    assert_eq!(forced_reader(&env, dir.path(), &state_dir), Some(Reader::Openclaw));

    let store = AutoStore::open(&dir.path().join("s2m.db"))?;
    let plugin_str = plugin_session.to_string_lossy().into_owned();
    store.upsert_session(&UpsertSessionInput {
        source_key: "muse:m1",
        tool: "muse",
        session_id: "m1",
        agent: None,
        scope: Scope::Coding,
        project: Some(&plugin_str),
        title: Some("Bot"),
        digest: Some("d"),
        version_no: 1,
        last_activity: Some("2026-11-16T00:00:00+00:00"),
        native_summary: Some("bot summary"),
    })?;
    let (mid, _) = store.add_memory(&AddMemoryInput {
        project: &plugin_str,
        scope: Scope::Coding,
        kind: "fact",
        text: "機器人專屬筆記",
        evidence: &["muse:m1".to_string()],
        run_id: None,
        supersedes_id: None,
        now: None,
        topic_id: None,
    })?;
    let reh = rehome(&store, &roots, false)?;
    assert_eq!(reh.sessions_moved, 1);
    assert_eq!(reh.memories_handed_over, 1);
    assert_eq!(store.get_memory(&mid)?.unwrap().scope, "openclaw");

    // Retopic + refile + reconcile + export.
    let (c1, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "使用 cargo clippy 檢查所有 Rust 程式碼與警告",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: Some(Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()),
        topic_id: None,
    })?;
    let (c2, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "使用 cargo clippy 檢查所有 Rust 程式碼",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: Some(Utc.with_ymd_and_hms(2026, 11, 10, 0, 0, 0).unwrap()),
        topic_id: None,
    })?;

    let ret_runner = |_p: &str| -> Result<LlmReply> {
        Ok(LlmReply {
            text: format!(
                r#"{{"topics":[{{"name":"Rust","description":"Rust 工具"}}],"assign":[{{"id":"{c1}","topic":"Rust"}},{{"id":"{c2}","topic":"Rust"}}]}}"#
            ),
            ..Default::default()
        })
    };
    let rt = retopic(&store, &ret_runner, 3, None, false)?;
    assert_eq!(rt.filed_by_topic, 2);

    let rf_runner = |_p: &str| -> Result<LlmReply> {
        Ok(LlmReply {
            text: r#"{"topics":[],"move":[]}"#.to_string(),
            ..Default::default()
        })
    };
    let rf = refile(&store, &rf_runner, 2, None, true)?;
    assert_eq!(rf.topics_looked_over, 1);

    let t_other = store.ensure_topic("Other", Scope::Coding, None)?;
    let (c3, _) = store.add_memory(&AddMemoryInput {
        project: "/repo-other",
        scope: Scope::Coding,
        kind: "fact",
        text: "使用 cargo clippy 檢查所有 Rust 程式碼",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: None,
        topic_id: Some(&t_other),
    })?;
    let m1 = store.get_memory(&c1)?.unwrap();
    let m3 = store.get_memory(&c3)?.unwrap();
    assert!(!cross_topic_groups(&[m1, m3]).is_empty());

    let rec_runner = |_p: &str| -> Result<LlmReply> {
        Ok(LlmReply {
            text: format!(
                r#"{{"memory":[{{"op":"retire","id":"{c1}","because":["{c2}"],"reason":"dup"}}]}}"#
            ),
            ..Default::default()
        })
    };
    let rec = reconcile(&store, &rec_runner, 1, None, None, None)?;
    assert_eq!(rec.memories_retired, 1);
    assert_eq!(store.get_memory(&c1)?.unwrap().status, "retired");

    let export_dir = dir.path().join("exported");
    let exp1 = export(&store, &export_dir, Reader::Coding, None)?;
    assert!(exp1.files_written >= 2);
    let exp2 = export(&store, &export_dir, Reader::Coding, None)?;
    assert_eq!(exp2.files_written, 0);
    assert_eq!(exp2.files_unchanged, exp1.files_written);
    assert!(project_slug("/Users/foo/session2memory").contains("session2memory-"));

    let _ = (Duration::from_secs(1), SystemTime::now());
    Ok(())
}

#[test]
fn bug_hunter_regressions() -> Result<()> {
    // 1. Failing embedder must be called strictly ONCE and propagate exact error.
    struct FailingEmbedder(AtomicUsize);
    impl Embedder for FailingEmbedder {
        fn model(&self) -> &str {
            "fail-model"
        }
        fn embed(&self, _texts: &[String], _query: bool) -> Result<Vec<Vec<f32>>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(anyhow::anyhow!("boom api 503"))
        }
    }
    let dir = TempDir::new()?;
    let mut store = AutoStore::open(&dir.path().join("s2m.db"))?;
    store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "alpha beta gamma",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: None,
        topic_id: None,
    })?;
    let v = encode_f32_le(&[1.0, 0.0]);
    store.put_vectors(
        "fail-model",
        &[
            ("ref1".into(), "d1".into(), v.clone()),
            (
                memory_id_for("/repo", "fact", "alpha beta gamma"),
                "d2".into(),
                v,
            ),
        ],
    )?;
    let fail = FailingEmbedder(AtomicUsize::new(0));
    let err = semantic_search(&store, "alpha", &fail, None, None, Reader::Coding, 5, 10)
        .expect_err("must propagate embedder error");
    assert!(err.to_string().contains("boom api 503"));
    assert_eq!(fail.0.load(Ordering::SeqCst), 1, "must NOT retry per row");

    // 2. duration_from_days clamps negative / NaN to zero.
    assert_eq!(
        s2m_auto::time::duration_from_days(-5.0),
        chrono::Duration::zero()
    );
    assert_eq!(
        s2m_auto::time::duration_from_days(f64::NAN),
        chrono::Duration::zero()
    );

    // 3. Keyword search tie-breaker sorts by UTC moment, not raw ISO string.
    // "2026-11-16T07:00:00+08:00" == 2026-11-15T23:00:00Z (OLDER)
    // "2026-11-16T01:00:00+00:00" == 2026-11-16T01:00:00Z (NEWER)
    let (m_older, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "tzprobe token identical wording one",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-16T07:00:00+08:00"),
        topic_id: None,
    })?;
    let (m_newer, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "tzprobe token identical wording two",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-16T01:00:00+00:00"),
        topic_id: None,
    })?;
    // Overwrite raw stored strings with differing offsets directly to exercise parser.
    store.connection().execute(
        "UPDATE auto_memories SET last_confirmed_at='2026-11-16T07:00:00+08:00' WHERE memory_id=?",
        [&m_older],
    )?;
    store.connection().execute(
        "UPDATE auto_memories SET last_confirmed_at='2026-11-16T01:00:00+00:00' WHERE memory_id=?",
        [&m_newer],
    )?;
    let hits = store.search("tzprobe token", Some("/repo"), Reader::Coding, 5)?;
    assert_eq!(hits[0].reference, m_newer);
    assert_eq!(hits[1].reference, m_older);

    // 4. Dry-run clone_sqlite_to_memory copies existing DB transactionally without modifying disk.
    drop(store);
    let mut cfg = AutoConfig::new(dir.path().to_path_buf(), ScanSources::default());
    cfg.dry_run = true;
    cfg.steps = vec!["curate".to_string()];
    let before_bytes = fs::read(dir.path().join("s2m.db"))?;
    let db_path = cfg.db_path();
    fs::copy(dir.path().join("s2m.db"), &db_path)?;
    let rep = run_auto(&cfg, RunHooks::default(), None)?;
    assert_eq!(rep["dry_run"], true);
    assert_eq!(rep["totals"]["memories_active"], 3);
    assert_eq!(fs::read(&db_path)?, before_bytes);

    // 5. Cold streaming search vs warm cached search must return identical results
    // for pure CJK, mixed ASCII case-insensitive, and multi-token queries.
    let s_stream = AutoStore::open(&dir.path().join("stream_eq.db"))?;
    s_stream.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "decision",
        text: "長期記憶系統使用 SQLite WAL 模式",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-16T01:00:00Z"),
        topic_id: None,
    })?;
    s_stream.upsert_session(&UpsertSessionInput {
        source_key: "claude:cjk1",
        tool: "claude",
        session_id: "cjk1",
        agent: None,
        scope: Scope::Coding,
        project: Some("/repo"),
        title: Some("記憶優化"),
        digest: None,
        version_no: 1,
        last_activity: Some("2026-11-16T02:00:00Z"),
        native_summary: Some("測試 SQLite WAL 與純中文檢索效能"),
    })?;
    s_stream.upsert_session(&UpsertSessionInput {
        source_key: "codex:cjk2",
        tool: "codex",
        session_id: "cjk2",
        agent: None,
        scope: Scope::Coding,
        project: Some("/repo"),
        title: None,
        digest: None,
        version_no: 1,
        last_activity: Some("2026-11-16T03:00:00Z"),
        native_summary: Some("只有標題空白但摘要包含記憶關鍵字"),
    })?;

    let s_cached = AutoStore::open_read_only(&dir.path().join("stream_eq.db"))?.expect("exists");
    let _ = s_cached.search_rows(None, Reader::Coding)?;
    for q in ["記憶", "SQLITE wal", "記憶 sqlite", "不存在的詞"] {
        let cold_hits = s_stream.search(q, None, Reader::Coding, 10)?;
        let warm_hits = s_cached.search(q, None, Reader::Coding, 10)?;
        assert_eq!(cold_hits, warm_hits, "cold vs warm mismatch for query `{q}`");
    }
    Ok(())
}

#[test]
fn phase2_optimize_indexes_and_fast_counts() -> Result<()> {
    let dir = TempDir::new()?;
    let db_path = dir.path().join("opt.db");
    let store = AutoStore::open(&db_path)?;

    let rep = store.optimize()?;
    assert_eq!(rep.indexes_ensured, 5);
    assert!(store.has_fast_count_indexes());

    let integrity: String = store
        .connection()
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    assert_eq!(integrity, "ok");

    // Seed mixed rows incl. pending with NULL project and empty digest to verify exact parity.
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:s1",
        tool: "claude",
        session_id: "s1",
        agent: None,
        scope: Scope::Coding,
        project: Some("/repo"),
        title: Some("T1"),
        digest: Some("valid digest"),
        version_no: 2,
        last_activity: Some("2026-11-16T01:00:00Z"),
        native_summary: Some("sum1"),
    })?;
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:s2-null-proj",
        tool: "claude",
        session_id: "s2",
        agent: None,
        scope: Scope::Coding,
        project: None,
        title: None,
        digest: Some("digest without project"),
        version_no: 1,
        last_activity: Some("2026-11-16T02:00:00Z"),
        native_summary: None,
    })?;
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:s3-empty-digest",
        tool: "claude",
        session_id: "s3",
        agent: None,
        scope: Scope::Coding,
        project: Some("/repo"),
        title: None,
        digest: Some(""),
        version_no: 1,
        last_activity: Some("2026-11-16T03:00:00Z"),
        native_summary: None,
    })?;

    let fast_counts = store.counts()?;
    assert_eq!(fast_counts["sessions"], 3);
    assert_eq!(fast_counts["sessions_with_summary"], 1);
    assert_eq!(fast_counts["sessions_pending"], 1);

    // Drop the fast partial indexes and verify fallback counts match identically.
    store
        .connection()
        .execute_batch("DROP INDEX idx_auto_sessions_has_summary; DROP INDEX idx_auto_sessions_pending;")?;
    drop(store);
    let slow_store = AutoStore::open_read_only(&db_path)?.expect("db exists");
    assert!(!slow_store.has_fast_count_indexes());
    assert_eq!(slow_store.counts()?, fast_counts);
    Ok(())
}

#[test]
fn phase2_curate_wave_parallel_parity_and_speedup() -> Result<()> {
    use s2m_auto::curate::curate_with_concurrency;
    use std::sync::Mutex;
    use std::time::Instant;

    let dir = TempDir::new()?;
    let cwd_buf = std::env::current_dir()?;
    // Walk up from rust/crates/s2m-auto to repo root where rust/, src/, tests/, docs/ exist.
    let repo_root = cwd_buf
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .unwrap_or(&cwd_buf)
        .to_string_lossy()
        .into_owned();
    let long_digest = "U: 請幫我優化 session2memory 效能與索引查詢速度，並確保所有測試皆通過。\nA: 已完成優化與驗證。".repeat(4);

    // Build 4 distinct non-ephemeral existing directories.
    let projs = [
        format!("{repo_root}/rust"),
        format!("{repo_root}/src"),
        format!("{repo_root}/tests"),
        format!("{repo_root}/docs"),
    ];
    let seed = |db_name: &str| -> Result<AutoStore> {
        let s = AutoStore::open(&dir.path().join(db_name))?;
        for (i, p) in projs.iter().enumerate() {
            // Put 20 sessions on project 0 (2 batches of 12+8) to verify same-project ordering!
            let count = if i == 0 { 14 } else { 1 };
            for j in 0..count {
                s.upsert_session(&UpsertSessionInput {
                    source_key: &format!("claude:p{i}_s{j}"),
                    tool: "claude",
                    session_id: &format!("p{i}_s{j}"),
                    agent: None,
                    scope: Scope::Coding,
                    project: Some(p),
                    title: None,
                    digest: Some(&long_digest),
                    version_no: 1,
                    last_activity: Some("2026-11-16T10:00:00Z"),
                    native_summary: None,
                })?;
            }
        }
        Ok(s)
    };

    let active_proj = Mutex::new(std::collections::HashSet::<String>::new());
    let overlap_seen = AtomicUsize::new(0);

    let runner_par = |prompt: &str| -> Result<LlmReply> {
        let proj_name = prompt.lines().next().unwrap_or("").to_string();
        {
            let mut set = active_proj.lock().unwrap();
            if !set.insert(proj_name.clone()) {
                overlap_seen.fetch_add(1, Ordering::SeqCst);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
        active_proj.lock().unwrap().remove(&proj_name);
        let session_count = prompt.matches("### S").count();
        let sessions_json: Vec<String> = (1..=session_count)
            .map(|i| format!(r#"{{"ref":"S{i}","title":"標題{i}","summary":"摘要內容{i}"}}"#))
            .collect();
        Ok(LlmReply {
            text: format!(r#"{{"sessions":[{}],"memory":[]}}"#, sessions_json.join(",")),
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: 0.001,
        })
    };

    let s_seq = seed("seq.db")?;
    let s_par = seed("par.db")?;
    let now = Utc.with_ymd_and_hms(2026, 11, 17, 0, 0, 0).unwrap();

    let runner_seq = |prompt: &str| -> Result<LlmReply> {
        std::thread::sleep(Duration::from_millis(50));
        let session_count = prompt.matches("### S").count();
        let sessions_json: Vec<String> = (1..=session_count)
            .map(|i| format!(r#"{{"ref":"S{i}","title":"標題{i}","summary":"摘要內容{i}"}}"#))
            .collect();
        Ok(LlmReply {
            text: format!(r#"{{"sessions":[{}],"memory":[]}}"#, sessions_json.join(",")),
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: 0.001,
        })
    };

    let t0 = Instant::now();
    let rep_seq = curate(&s_seq, &runner_seq, 5, Some("r1"), Some(now), Some(21.0), None)?;
    let seq_ms = t0.elapsed().as_millis();

    let t1 = Instant::now();
    let rep_par = curate_with_concurrency(&s_par, &runner_par, 5, Some("r1"), Some(now), Some(21.0), None, 4)?;
    let par_ms = t1.elapsed().as_millis();

    assert_eq!(rep_par.llm_calls, rep_seq.llm_calls);
    assert_eq!(rep_par.llm_calls, 5);
    assert_eq!(rep_par.sessions_curated, rep_seq.sessions_curated);
    assert_eq!(rep_par.sessions_left, rep_seq.sessions_left);
    assert_eq!(s_par.counts()?, s_seq.counts()?);
    assert_eq!(overlap_seen.load(Ordering::SeqCst), 0, "same project must NEVER run concurrently");
    assert!(
        seq_ms as f64 / par_ms.max(1) as f64 >= 2.0,
        "expected >=2.0x wave speedup, got seq={seq_ms}ms par={par_ms}ms"
    );

    // Budget cap strictly enforced (max_calls = 2).
    let s_cap = seed("cap.db")?;
    let rep_cap = curate_with_concurrency(&s_cap, &runner_seq, 2, Some("r2"), Some(now), Some(21.0), None, 4)?;
    assert_eq!(rep_cap.llm_calls, 2);
    assert!(rep_cap.sessions_left > 0);
    Ok(())
}

#[test]
fn phase2_reconcile_and_retopic_wave_parallel() -> Result<()> {
    use s2m_auto::reconcile::reconcile_with_concurrency;
    use s2m_auto::retopic::{refile_with_concurrency, retopic_with_concurrency};

    let dir = TempDir::new()?;
    let store = AutoStore::open(&dir.path().join("rt.db"))?;
    for i in 0..130 {
        store.add_memory(&AddMemoryInput {
            project: "/repo",
            scope: Scope::Coding,
            kind: "fact",
            text: &format!("獨立的記憶條目編號 {i}"),
            evidence: &[],
            run_id: None,
            supersedes_id: None,
            now: None,
            topic_id: None,
        })?;
    }

    let calls = AtomicUsize::new(0);
    let rt_runner = |prompt: &str| -> Result<LlmReply> {
        calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        let mut assigns = Vec::new();
        for line in prompt.lines() {
            if let Some(rest) = line.strip_prefix("- m_") {
                if let Some((hex, _)) = rest.split_once('｜') {
                    assigns.push(format!(r#"{{"id":"m_{hex}","topic":"系統"}}"#));
                }
            }
        }
        Ok(LlmReply {
            text: format!(
                r#"{{"topics":[{{"name":"系統","description":"系統記憶"}}],"assign":[{}]}}"#,
                assigns.join(",")
            ),
            ..Default::default()
        })
    };

    let rep_rt = retopic_with_concurrency(&store, &rt_runner, 3, None, false, 4)?;
    assert_eq!(rep_rt.llm_calls, 3);
    assert_eq!(rep_rt.filed_by_topic, 130);
    assert_eq!(rep_rt.left_unfiled, 0);

    // Refile + Reconcile wave-parallel across 4 topics.
    for tname in ["主題A", "主題B", "主題C", "主題D"] {
        let tid = store.ensure_topic(tname, Scope::Coding, None)?;
        for j in 0..2 {
            store.add_memory(&AddMemoryInput {
                project: "/repo",
                scope: Scope::Coding,
                kind: "fact",
                text: &format!("{tname} 專屬規則與設定項目 {j}"),
                evidence: &[],
                run_id: None,
                supersedes_id: None,
                now: None,
                topic_id: Some(&tid),
            })?;
        }
    }

    let noop_refile = |_p: &str| -> Result<LlmReply> {
        std::thread::sleep(Duration::from_millis(30));
        Ok(LlmReply {
            text: r#"{"topics":[],"move":[]}"#.to_string(),
            ..Default::default()
        })
    };
    let rf_rep = refile_with_concurrency(&store, &noop_refile, 3, None, true, 4)?;
    assert_eq!(rf_rep.llm_calls, 3);
    assert_eq!(rf_rep.topics_looked_over, 3);
    assert_eq!(rf_rep.topics_left, 2);

    let noop_rec = |_p: &str| -> Result<LlmReply> {
        std::thread::sleep(Duration::from_millis(30));
        Ok(LlmReply {
            text: r#"{"memory":[]}"#.to_string(),
            ..Default::default()
        })
    };
    let rec_rep = reconcile_with_concurrency(&store, &noop_rec, 3, None, None, None, 4)?;
    assert_eq!(rec_rep.llm_calls, 3);
    assert_eq!(rec_rep.projects_checked, 3);
    // 2 remaining topic groups + 1 cross-topic batch (shared template text across 主題A..D).
    assert_eq!(rec_rep.projects_left, 3);
    Ok(())
}

#[test]
fn phase2_embed_pending_concurrent_matches_sequential() -> Result<()> {
    use s2m_auto::semantic::embed_pending_with_concurrency;

    struct BatchFakeEmbedder {
        model: String,
        conc: usize,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }
    impl Embedder for BatchFakeEmbedder {
        fn model(&self) -> &str {
            &self.model
        }
        fn batch_size(&self) -> usize {
            2
        }
        fn max_concurrency(&self) -> usize {
            self.conc
        }
        fn embed(&self, texts: &[String], _query: bool) -> Result<Vec<Vec<f32>>> {
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(texts
                .iter()
                .map(|t| {
                    let b = t.bytes().fold(0u32, |acc, x| acc.wrapping_add(x as u32));
                    vec![(b % 17) as f32 + 1.0, (b % 31) as f32 + 1.0, 1.0, 0.5]
                })
                .collect())
        }
    }

    let dir = TempDir::new()?;
    let mut s_seq = AutoStore::open(&dir.path().join("es.db"))?;
    let mut s_par = AutoStore::open(&dir.path().join("ep.db"))?;
    let mut s_clamped = AutoStore::open(&dir.path().join("ec.db"))?;
    for i in 0..8 {
        let text = format!("embedding parity item number {i}");
        for s in [&s_seq, &s_par, &s_clamped] {
            s.add_memory(&AddMemoryInput {
                project: "/repo",
                scope: Scope::Coding,
                kind: "fact",
                text: &text,
                evidence: &[],
                run_id: None,
                supersedes_id: None,
                now: None,
                topic_id: None,
            })?;
        }
    }
    let mut e1 = BatchFakeEmbedder {
        model: "m".into(),
        conc: 1,
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
    };
    let mut e2 = BatchFakeEmbedder {
        model: "m".into(),
        conc: 4,
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
    };
    let mut e3 = BatchFakeEmbedder {
        model: "m".into(),
        conc: 1,
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
    };
    let r_seq = embed_pending(&mut s_seq, &mut e1)?;
    let r_par = embed_pending_with_concurrency(&mut s_par, &mut e2, 4)?;
    let r_clamped = embed_pending_with_concurrency(&mut s_clamped, &mut e3, 4)?;
    assert_eq!(r_seq.embedded, 8);
    assert_eq!(r_par.embedded, 8);
    assert_eq!(r_clamped.embedded, 8);
    assert_eq!(r_par.unchanged, 0);
    assert_eq!(
        e3.max_in_flight.load(Ordering::SeqCst),
        1,
        "embedder with max_concurrency() == 1 must never be called concurrently"
    );

    let refs: std::collections::HashSet<String> = s_seq.vector_digests("m")?.into_keys().collect();
    let v_seq = s_seq.vectors("m", &refs)?;
    let v_par = s_par.vectors("m", &refs)?;
    assert_eq!(v_seq, v_par);
    Ok(())
}

#[test]
fn phase2_parallel_export_counts() -> Result<()> {
    let dir = TempDir::new()?;
    let store = AutoStore::open(&dir.path().join("exp.db"))?;
    store.add_memory(&AddMemoryInput {
        project: "/repo-a",
        scope: Scope::Coding,
        kind: "decision",
        text: "決策一：採用 Rust",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: None,
        topic_id: None,
    })?;
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:e1",
        tool: "claude",
        session_id: "e1",
        agent: None,
        scope: Scope::Coding,
        project: Some("/repo-a"),
        title: Some("Title"),
        digest: None,
        version_no: 1,
        last_activity: Some("2026-11-16T00:00:00Z"),
        native_summary: Some("Summary v1"),
    })?;

    let out = dir.path().join("exported");
    let r1 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(r1.projects, 1);
    assert_eq!(r1.sessions, 1);
    assert_eq!(r1.files_written, 2);
    assert_eq!(r1.files_unchanged, 0);
    assert_eq!(r1.files_removed, 0);

    let r2 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(r2.files_written, 0);
    assert_eq!(r2.files_unchanged, 2);
    assert_eq!(r2.files_removed, 0);

    // Same byte length modification must still be detected and overwritten.
    store.apply_native_summary("claude:e1", Some("Title"), "Summary v2")?;
    let stale_file = out.join("projects").join("stale.md");
    fs::write(&stale_file, "old")?;
    let r3 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(r3.files_written, 1);
    assert_eq!(r3.files_unchanged, 1);
    assert_eq!(r3.files_removed, 1);
    assert!(!stale_file.exists());
    Ok(())
}

#[test]
fn phase3_stats_s2mi_s2mv_and_manifest_export() -> Result<()> {
    let dir = TempDir::new()?;
    let db_path = dir.path().join("session2memory.db");
    let mut store = AutoStore::open(&db_path)?;

    store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "decision",
        text: "HKS vector evidence gate keeps unmeasured coverage",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-16T01:00:00Z"),
        topic_id: None,
    })?;
    store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "pitfall",
        text: "記憶系統要避免直接 byte-slice 中文",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-16T02:00:00Z"),
        topic_id: None,
    })?;
    store.upsert_session(&UpsertSessionInput {
        source_key: "claude:p3_s1",
        tool: "claude",
        session_id: "p3_s1",
        agent: None,
        scope: Scope::Coding,
        project: Some("/repo"),
        title: Some("記憶與 HKS"),
        digest: Some("valid digest body"),
        version_no: 1,
        last_activity: Some("2026-11-16T03:00:00Z"),
        native_summary: Some("Discussed my_hks_tool and 記憶系統"),
    })?;

    let mut emb = FakeEmbedder::new("p3-embed", 4);
    emb.map.insert("HKS".into(), vec![1.0, 0.0, 0.0, 0.0]);
    emb.map.insert("記憶".into(), vec![0.0, 1.0, 0.0, 0.0]);
    embed_pending(&mut store, &mut emb)?;

    // Optimize installs auto_stats triggers, pending_v2 index, search.s2mi, and vectors.*.s2mv.
    let rep = store.optimize()?;
    assert!(rep.stats_triggers_installed);
    assert_eq!(rep.indexes_ensured, 5);
    assert_eq!(rep.search_index_docs, 3);
    assert!(rep.search_index_bytes > 0);
    assert_eq!(rep.vector_indexes.len(), 1);
    assert!(rep.sidecar_bytes > 0);

    // Fast O(1) counts match expected.
    let c0 = store.counts()?;
    assert_eq!(c0["sessions"], 1);
    assert_eq!(c0["sessions_with_summary"], 1);
    assert_eq!(c0["sessions_pending"], 1);
    assert_eq!(c0["memories_active"], 2);

    // Search via fresh search.s2mi matches exact tokens (ASCII substring + CJK).
    let hits_sub = store.search("hks", None, Reader::Coding, 10)?;
    assert!(hits_sub.iter().any(|h| h.reference == "claude:p3_s1"));
    let hits_cjk = store.search("記憶系統", None, Reader::Coding, 10)?;
    assert_eq!(hits_cjk.len(), 2);

    // Semantic search via s2mv matches unoptimized streaming SQLite top-K.
    let sem_s2mv = semantic_search(&store, "HKS", &emb, None, None, Reader::Coding, 5, RERANK_POOL)?
        .expect("s2mv hits");
    assert!(!sem_s2mv.is_empty());

    // Regression (#81): if s2mv falls through (e.g. project filter with no vectors),
    // embed() must be called at most ONCE (never double-embed).
    emb.calls.store(0, Ordering::SeqCst);
    let empty_proj =
        semantic_search(&store, "HKS", &emb, None, Some("/no-such-proj"), Reader::Coding, 5, RERANK_POOL)?;
    assert!(empty_proj.is_none());
    assert_eq!(emb.calls.load(Ordering::SeqCst), 1, "must NOT double-embed on s2mv fallthrough");

    // Simulate Python-style raw SQLite write bumping search_rev -> stale s2mi must auto-fallback!
    let before_rev: i64 = store
        .connection()
        .query_row("SELECT val FROM auto_stats WHERE key='search_rev'", [], |r| r.get(0))?;
    store.connection().execute(
        "INSERT INTO auto_memories (memory_id, project, scope, kind, text, text_norm, status, \
         created_at, updated_at, last_confirmed_at, supersedes_id, evidence_json, topic_id) \
         VALUES ('m_py_raw', '/repo', 'coding', 'fact', '全新的關鍵字 zqvx', '全新的關鍵字 zqvx', \
         'active', '2026-11-16T04:00:00Z', '2026-11-16T04:00:00Z', '2026-11-16T04:00:00Z', \
         NULL, '[]', NULL)",
        [],
    )?;
    let after_rev: i64 = store
        .connection()
        .query_row("SELECT val FROM auto_stats WHERE key='search_rev'", [], |r| r.get(0))?;
    assert!(after_rev > before_rev);
    let c1 = store.counts()?;
    assert_eq!(c1["memories_active"], 3);
    let raw_hits = store.search("zqvx", None, Reader::Coding, 5)?;
    assert_eq!(raw_hits.len(), 1);
    assert_eq!(raw_hits[0].reference, "m_py_raw");

    // Verify stale s2mv fallback: delete a vector row (bumps vectors_rev) and also insert
    // a new non-keyword memory + vector row that does NOT exist in the old .s2mv file.
    let v_rev_before: i64 = store
        .connection()
        .query_row("SELECT val FROM auto_stats WHERE key='vectors_rev'", [], |r| r.get(0))?;
    let (m_new_vec, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "unrelated phrasing completely orthogonal",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-16T05:00:00Z"),
        topic_id: None,
    })?;
    let hks_vec = encode_f32_le(&[1.0, 0.0, 0.0, 0.0]);
    store.put_vectors("p3-embed", &[(m_new_vec.clone(), "d_new".into(), hks_vec)])?;
    let v_rev_after: i64 = store
        .connection()
        .query_row("SELECT val FROM auto_stats WHERE key='vectors_rev'", [], |r| r.get(0))?;
    assert!(v_rev_after > v_rev_before);
    let sem_fallback =
        semantic_search(&store, "HKS", &emb, None, None, Reader::Coding, 5, RERANK_POOL)?
            .expect("fallback hits");
    assert!(
        sem_fallback.iter().any(|h| h.reference == m_new_vec),
        "stale .s2mv must fall back to SQLite and find newly embedded row"
    );

    // Manifest-driven export: create, unchanged, external delete, same-length external edit, stray .md.
    let out = dir.path().join("manifest-export");
    let e1 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(e1.files_written, 2);
    assert!(out.join(s2m_auto::EXPORT_MANIFEST_FILE).is_file());

    let e2 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(e2.files_written, 0);
    assert_eq!(e2.files_unchanged, 2);

    // Externally delete one file and tamper with the other (same byte length + touched mtime).
    let sess_file = s2m_auto::session_path(&out, &store.get_session("claude:p3_s1")?.unwrap());
    fs::remove_file(&sess_file)?;
    let proj_file = out
        .join("projects")
        .join(format!("{}.md", project_slug("/repo")));
    let orig = fs::read_to_string(&proj_file)?;
    let tampered = orig.replacen("HKS", "XXX", 1);
    assert_eq!(orig.len(), tampered.len());
    // Ensure mtime moves forward so manifest detects external edit.
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&proj_file, &tampered)?;

    let stray = out.join("projects").join("stray.md");
    fs::write(&stray, "stray")?;

    let e3 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(e3.files_written, 2);
    assert_eq!(e3.files_unchanged, 0);
    assert_eq!(e3.files_removed, 1);
    assert!(sess_file.is_file());
    assert!(!stray.exists());
    assert_eq!(fs::read_to_string(&proj_file)?, orig);
    Ok(())
}

#[test]
fn phase4_local_onnx_reranker_missing_and_live_sanity() -> Result<()> {
    use s2m_auto::local_rerank::{resolve_reranker_model_files, LocalOnnxReranker};

    let dir = TempDir::new()?;
    let missing_res = LocalOnnxReranker::try_load_from(
        &dir.path().join("nope.dylib"),
        &dir.path().join("nope.onnx"),
        &dir.path().join("nope.json"),
        "BAAI/bge-reranker-v2-m3-int8",
    )?;
    assert!(missing_res.is_none());
    assert!(resolve_reranker_model_files(dir.path(), "BAAI/bge-reranker-v2-m3-int8").is_none());

    // Live sanity check when local dylib + cached bge-reranker-v2-m3-int8 model exist.
    if let Some(reranker) = LocalOnnxReranker::try_load(None)? {
        assert!(reranker.score("query", &[])?.is_empty());
        let docs = vec![
            "SQLite WAL 模式與 bus_timeout 優化本機記憶資料庫查詢效能。".to_string(),
            "今天台北天氣晴朗，適合去陽明山走步道吃野菜。".to_string(),
        ];
        let scores = reranker.score("如何優化 SQLite 記憶資料庫？", &docs)?;
        assert_eq!(scores.len(), 2);
        assert!(scores.iter().all(|s| s.is_finite()));
        assert!(
            scores[0] > scores[1],
            "relevant CJK doc should outscore irrelevant doc: {scores:?}"
        );
    }
    Ok(())
}

#[test]
fn phase5_scan_bad_file_quarantine() -> Result<()> {
    use s2m_auto::{
        load_bad_files, merge_bad_files, ScanObservation, ScanProvider, ScanRegistry,
        LAST_SCAN_KEY, MAX_BAD_FILES, SCAN_BAD_FILES_KEY,
    };
    use s2m_core::models::SourceHome;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use chrono::DateTime;

    struct NoopRegistry;
    impl ScanRegistry for NoopRegistry {
        fn register_home(&mut self, _home: &SourceHome) -> Result<()> {
            Ok(())
        }
        fn observe(
            &mut self,
            _record: &SessionRecord,
            _workspace_id: Option<&str>,
        ) -> Result<ScanObservation> {
            Ok(ScanObservation {
                reason: "first-seen".into(),
                has_new_content: true,
                version_no: 1,
            })
        }
    }

    struct MockQuarantineProvider {
        // (path, mtime_ns, should_fail)
        files: Mutex<Vec<(PathBuf, i64, bool)>>,
    }

    impl ScanProvider for MockQuarantineProvider {
        fn collect_records(
            &self,
            _sources: &ScanSources,
            _since: DateTime<Utc>,
            _max_bytes: u64,
            _report: &mut s2m_auto::ScanReport,
        ) -> Vec<SessionRecord> {
            Vec::new()
        }

        fn collect_records_with_quarantine(
            &self,
            _sources: &ScanSources,
            _since: DateTime<Utc>,
            _max_bytes: u64,
            bad_files: &std::collections::HashMap<String, i64>,
            report: &mut s2m_auto::ScanReport,
        ) -> Vec<SessionRecord> {
            let files = self.files.lock().unwrap();
            for (path, mtime_ns, should_fail) in files.iter() {
                report.files_seen += 1;
                let key = path.to_string_lossy().into_owned();
                if let Some(&bad_mtime) = bad_files.get(&key) {
                    if bad_mtime == *mtime_ns {
                        report.record_quarantined();
                        continue;
                    }
                }
                if *should_fail {
                    report.record_read_error(path, *mtime_ns, "corrupt jsonl line");
                } else if bad_files.contains_key(&key) {
                    report.record_recovered(path);
                }
            }
            Vec::new()
        }
    }

    let dir = TempDir::new()?;
    let store_dir = dir.path().join("store");
    let bad_path = dir.path().join("bad-a.jsonl");
    let bad_key = bad_path.to_string_lossy().into_owned();

    let mut cfg = AutoConfig::new(store_dir.clone(), ScanSources::default());
    cfg.steps = vec!["scan".to_string()];

    // Run 1: file A fails -> read_errors=1, error_paths has A, bad_files persists, LAST_SCAN_KEY NOT set.
    let provider = MockQuarantineProvider {
        files: Mutex::new(vec![(bad_path.clone(), 1000, true)]),
    };
    let mut reg = NoopRegistry;
    let t1 = Utc.with_ymd_and_hms(2026, 11, 17, 1, 0, 0).unwrap();
    let rep1 = run_auto(
        &cfg,
        RunHooks {
            provider: Some(&provider),
            registry: Some(&mut reg),
            ..Default::default()
        },
        Some(t1),
    )?;
    assert_eq!(rep1["scan"]["read_errors"], 1);
    assert!(rep1["scan"].get("quarantined_errors").is_none());
    let err_paths = rep1["scan"]["error_paths"].as_array().expect("error_paths");
    assert_eq!(err_paths.len(), 1);
    assert!(err_paths[0].as_str().unwrap().contains("bad-a.jsonl"));
    assert!(err_paths[0].as_str().unwrap().contains("corrupt jsonl line"));
    {
        let s = AutoStore::open_read_only(&cfg.db_path())?.expect("db");
        assert_eq!(load_bad_files(&s).get(&bad_key), Some(&1000));
        assert!(s.get_meta(LAST_SCAN_KEY)?.is_none());
    }

    // Run 2: same mtime_ns -> quarantined_errors=1, read_errors=0, LAST_SCAN_KEY advances!
    let t2 = Utc.with_ymd_and_hms(2026, 11, 17, 2, 0, 0).unwrap();
    let rep2 = run_auto(
        &cfg,
        RunHooks {
            provider: Some(&provider),
            registry: Some(&mut reg),
            ..Default::default()
        },
        Some(t2),
    )?;
    assert_eq!(rep2["scan"]["read_errors"], 0);
    assert_eq!(rep2["scan"]["quarantined_errors"], 1);
    assert!(rep2["scan"].get("error_paths").is_none());
    let last_scan_after_r2 = {
        let s = AutoStore::open_read_only(&cfg.db_path())?.expect("db");
        assert_eq!(load_bad_files(&s).get(&bad_key), Some(&1000));
        s.get_meta(LAST_SCAN_KEY)?.expect("LAST_SCAN_KEY must advance")
    };
    assert!(last_scan_after_r2.starts_with("2026-11-17T02:00:00"));

    // Run 3: mtime_ns changed and file now succeeds -> cleared from quarantine map!
    *provider.files.lock().unwrap() = vec![(bad_path.clone(), 2000, false)];
    let t3 = Utc.with_ymd_and_hms(2026, 11, 17, 3, 0, 0).unwrap();
    let rep3 = run_auto(
        &cfg,
        RunHooks {
            provider: Some(&provider),
            registry: Some(&mut reg),
            ..Default::default()
        },
        Some(t3),
    )?;
    assert_eq!(rep3["scan"]["read_errors"], 0);
    assert!(rep3["scan"].get("quarantined_errors").is_none());
    let bad_json_after_r3 = {
        let s = AutoStore::open_read_only(&cfg.db_path())?.expect("db");
        assert!(load_bad_files(&s).is_empty());
        s.get_meta(SCAN_BAD_FILES_KEY)?
    };
    assert_eq!(bad_json_after_r3.as_deref(), Some("{}"));

    // Run 4: dry_run emits error_paths & quarantined_errors without mutating DB meta on disk.
    let bad_b = dir.path().join("bad-b.jsonl");
    *provider.files.lock().unwrap() = vec![(bad_b, 3000, true)];
    let mut dry_cfg = AutoConfig::new(store_dir.clone(), ScanSources::default());
    dry_cfg.steps = vec!["scan".to_string()];
    dry_cfg.dry_run = true;
    let t4 = Utc.with_ymd_and_hms(2026, 11, 17, 4, 0, 0).unwrap();
    let rep4 = run_auto(
        &dry_cfg,
        RunHooks {
            provider: Some(&provider),
            registry: Some(&mut reg),
            ..Default::default()
        },
        Some(t4),
    )?;
    assert_eq!(rep4["scan"]["read_errors"], 1);
    assert!(rep4["scan"]["error_paths"][0]
        .as_str()
        .unwrap()
        .contains("bad-b.jsonl"));
    {
        let s = AutoStore::open_read_only(&cfg.db_path())?.expect("db");
        assert!(load_bad_files(&s).is_empty(), "dry_run must NOT persist bad_files");
        assert!(
            s.get_meta(LAST_SCAN_KEY)?.unwrap().starts_with("2026-11-17T03:00:00"),
            "dry_run must NOT mutate LAST_SCAN_KEY"
        );
    }

    // Also verify merge_bad_files caps at MAX_BAD_FILES (500) keeping newest by mtime_ns.
    let existing = std::collections::HashMap::new();
    let batch: Vec<(String, i64)> = (0..(MAX_BAD_FILES + 25))
        .map(|i| (format!("/f/{i:04}.jsonl"), i as i64))
        .collect();
    let capped = merge_bad_files(&existing, &batch, &[]);
    assert_eq!(capped.len(), MAX_BAD_FILES);
    assert!(!capped.contains_key("/f/0000.jsonl"));
    assert!(!capped.contains_key("/f/0024.jsonl"));
    assert_eq!(capped.get("/f/0025.jsonl"), Some(&25));
    assert_eq!(capped.get("/f/0524.jsonl"), Some(&524));
    Ok(())
}

#[test]
fn phase5_export_new_vs_overwrite_and_no_leftover_tmp() -> Result<()> {
    let dir = TempDir::new()?;
    let store = AutoStore::open(&dir.path().join("exp5.db"))?;
    let (m_id, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "original token alpha",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-17T01:00:00Z"),
        topic_id: None,
    })?;
    let out = dir.path().join("out");
    let assert_no_tmp = |root: &Path| {
        for entry in walkdir::WalkDir::new(root).into_iter().flatten() {
            let name = entry.file_name().to_string_lossy();
            assert!(!name.contains(".s2m-tmp"), "leftover tmp file: {name}");
        }
    };

    // 1. Brand-new files (direct write path).
    let r1 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(r1.files_written, 1);
    assert_no_tmp(&out);
    let proj_file = out
        .join("projects")
        .join(format!("{}.md", project_slug("/repo")));
    let v1 = fs::read_to_string(&proj_file)?;
    assert!(v1.contains("original token alpha"));

    // 2. Same-length overwrite (atomic temp+rename path).
    store.connection().execute(
        "UPDATE auto_memories SET text='original token brava' WHERE memory_id=?",
        [&m_id],
    )?;
    let r2 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(r2.files_written, 1);
    assert_no_tmp(&out);
    let v2 = fs::read_to_string(&proj_file)?;
    assert_eq!(v2.len(), v1.len());
    assert!(v2.contains("original token brava"));

    // 3. Different-length overwrite (atomic temp+rename path).
    store.connection().execute(
        "UPDATE auto_memories SET text='updated much longer text for overwrite check' WHERE memory_id=?",
        [&m_id],
    )?;
    let r3 = export(&store, &out, Reader::Coding, None)?;
    assert_eq!(r3.files_written, 1);
    assert_no_tmp(&out);
    assert!(fs::read_to_string(&proj_file)?.contains("updated much longer text"));
    Ok(())
}

#[test]
fn phase5_semantic_search_with_engines_cached_reranker() -> Result<()> {
    use s2m_auto::semantic_search_with_engines;

    struct StaticEmbedder;
    impl Embedder for StaticEmbedder {
        fn model(&self) -> &str {
            "p5-emb"
        }
        fn embed(&self, texts: &[String], _query: bool) -> Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    struct CountingReranker {
        calls: AtomicUsize,
        reverse: bool,
    }
    impl Reranker for CountingReranker {
        fn score(&self, _query: &str, docs: &[String]) -> Result<Vec<f64>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(docs
                .iter()
                .enumerate()
                .map(|(i, _)| if self.reverse { -(i as f64) } else { i as f64 })
                .collect())
        }
    }

    let dir = TempDir::new()?;
    let mut store = AutoStore::open(&dir.path().join("eng.db"))?;
    let (m1, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "first memory item",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-17T01:00:00Z"),
        topic_id: None,
    })?;
    let (m2, _) = store.add_memory(&AddMemoryInput {
        project: "/repo",
        scope: Scope::Coding,
        kind: "fact",
        text: "second memory item",
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: parse_timestamp_utc("2026-11-17T02:00:00Z"),
        topic_id: None,
    })?;
    let vec_blob = encode_f32_le(&[1.0, 0.0]);
    store.put_vectors(
        "p5-emb",
        &[
            (m1, "d1".into(), vec_blob.clone()),
            (m2, "d2".into(), vec_blob),
        ],
    )?;

    let emb = StaticEmbedder;
    let cached = CountingReranker {
        calls: AtomicUsize::new(0),
        reverse: false,
    };
    let explicit = CountingReranker {
        calls: AtomicUsize::new(0),
        reverse: true,
    };

    // reranker = None -> cached_reranker is used.
    let res1 = semantic_search_with_engines(
        &store,
        "memory",
        &emb,
        None,
        None,
        Reader::Coding,
        5,
        RERANK_POOL,
        None,
        Some(&cached),
    )?
    .expect("hits");
    assert_eq!(res1.len(), 2);
    assert_eq!(cached.calls.load(Ordering::SeqCst), 1);

    // reranker = Some -> explicit overrides cached_reranker.
    let res2 = semantic_search_with_engines(
        &store,
        "memory",
        &emb,
        Some(&explicit),
        None,
        Reader::Coding,
        5,
        RERANK_POOL,
        None,
        Some(&cached),
    )?
    .expect("hits");
    assert_eq!(res2.len(), 2);
    assert_eq!(explicit.calls.load(Ordering::SeqCst), 1);
    assert_eq!(cached.calls.load(Ordering::SeqCst), 1, "explicit must override cached");
    Ok(())
}
