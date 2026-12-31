use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Local, TimeZone, Utc};
use rusqlite::{params, Connection};
use s2m_adapters::base::ContentDigest;
use s2m_adapters::{
    conversation_info, conversations_of, cursor_clean_text, default_readers, discover_codex_homes,
    latest_state_db, load_plugin_adapters, register_adapter, session_title, touch_file_mtime,
    transcript_path, AntigravityAdapter, ClaudeAdapter, ClaudeDesktopAdapter, CodexAdapter,
    CursorAdapter, CursorCliAdapter, GrokAdapter, HermesAdapter, MuseAdapter, OpenClawAdapter,
    OpenClawNativeAdapter, OpenCodeAdapter, PipelineAdapter, QwenAdapter,
};
use s2m_core::extraction::extract_candidates;
use s2m_core::models::Role;
use s2m_core::workspace::resolve_workspace;
use serde_json::json;
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("repo root exists")
}

fn fixture(rel: &str) -> PathBuf {
    repo_root().join("tests/fixtures").join(rel)
}

fn set_mtime_utc(path: &Path, dt: DateTime<Utc>) {
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(dt.into()).unwrap();
}

fn set_mtime_local(path: &Path, year: i32, month: u32, day: u32, hour: u32, min: u32) {
    let dt = Local
        .with_ymd_and_hms(year, month, day, hour, min, 0)
        .single()
        .unwrap();
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(dt.into()).unwrap();
}

fn zstd_compress(data: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

// ---- Codex -----------------------------------------------------------------------------

#[test]
fn codex_reads_fixture_and_preserves_pointers() {
    let adapter = CodexAdapter::new(fixture("codex"));
    let records = adapter.iter_sessions("2026-05-22").unwrap();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.tool, "codex");
    assert_eq!(r.session_id, "codex-1");
    assert_eq!(r.source_key(), "codex:codex-1");
    assert_eq!(r.cwd.as_deref(), Some(Path::new("/tmp/repo/sub")));
    assert_eq!(
        r.messages.iter().map(|m| m.role).collect::<Vec<_>>(),
        vec![Role::User, Role::Assistant]
    );
    assert_eq!(r.messages[0].raw_pointer.message_start, 2);
    assert_eq!(r.home_id.as_deref(), Some("codex@main"));
    assert_eq!(r.agent.as_deref(), Some("codex"));
    assert!(r.content_digest.as_deref().unwrap().starts_with("sha256:"));
    assert!(r.record_count >= 2);
    assert!(adapter.skipped().is_empty());
}

#[test]
fn codex_reads_zstd_and_matches_plain_digest_and_ord_locator() {
    let tmp = TempDir::new().unwrap();
    let plain_root = tmp.path().join("plain");
    let zst_root = tmp.path().join("zst");
    let plain_file = plain_root.join("2026/05/22/rollout-1.jsonl");
    let zst_file = zst_root.join("2026/05/22/rollout-1.jsonl.zst");
    fs::create_dir_all(plain_file.parent().unwrap()).unwrap();
    fs::create_dir_all(zst_file.parent().unwrap()).unwrap();

    let lines = [
        json!({
            "type": "response_item",
            "ordinal": 42,
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "決定：支援原生 zstd 串流，免外部二進位。"}]
            }
        }),
        json!({
            "type": "session_meta",
            "payload": {
                "id": "codex-zst-1",
                "timestamp": "2026-05-22T01:00:00Z",
                "cwd": "/tmp/專案"
            }
        }),
    ];
    let body = lines
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&plain_file, body.as_bytes()).unwrap();
    fs::write(&zst_file, zstd_compress(body.as_bytes())).unwrap();

    let plain = CodexAdapter::new(&plain_root)
        .iter_sessions("2026-05-22")
        .unwrap();
    let packed = CodexAdapter::new(&zst_root)
        .iter_sessions("2026-05-22")
        .unwrap();

    assert_eq!(plain.len(), 1);
    assert_eq!(packed.len(), 1);
    assert_eq!(packed[0].session_id, "codex-zst-1");
    assert_eq!(packed[0].cwd.as_deref(), Some(Path::new("/tmp/專案")));
    assert_eq!(packed[0].content_digest, plain[0].content_digest);
    assert_eq!(packed[0].record_count, plain[0].record_count);
    assert_eq!(packed[0].messages[0].locator.as_deref(), Some("ord:42"));
    assert_eq!(
        packed[0].messages[0].raw_pointer.session_id,
        "codex-zst-1"
    );
    assert_eq!(
        packed[0].messages[0].raw_pointer.workspace_path.as_deref(),
        Some(Path::new("/tmp/專案"))
    );
}

#[test]
fn codex_skips_malformed_jsonl_and_corrupt_zst_and_keeps_valid() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("2026/05/22");
    fs::create_dir_all(&dir).unwrap();
    let valid = dir.join("valid.jsonl");
    let bad_json = dir.join("bad.jsonl");
    let bad_zst = dir.join("corrupt.jsonl.zst");

    fs::write(
        &valid,
        format!(
            "{}\n{}\n",
            json!({"type": "session_meta", "payload": {"id": "valid-1", "timestamp": "2026-05-22T01:00:00Z", "cwd": "/tmp/repo"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"text": "Decision: keep valid."}]}})
        ),
    )
    .unwrap();
    fs::write(&bad_json, "{not valid json\n").unwrap();
    fs::write(&bad_zst, b"not a zstd stream at all").unwrap();

    let adapter = CodexAdapter::new(tmp.path());
    let records = adapter.iter_sessions("2026-05-22").unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].session_id, "valid-1");
    let skipped = adapter.skipped();
    assert!(skipped.iter().any(|s| s.contains("malformed JSON")));
    assert!(skipped.iter().any(|s| s.contains("corrupt.jsonl.zst")));
}

#[test]
fn codex_discovers_homes_and_ranks_state_db_numerically() {
    let tmp = TempDir::new().unwrap();
    let main_sessions = tmp.path().join("codex/sessions");
    let state_dir = tmp.path().join("openclaw");
    let agent_a = state_dir.join("agents/alpha/agent/codex-home/sessions");
    let agent_b = state_dir.join("agents/beta/agent/codex-home/sessions");
    fs::create_dir_all(&agent_b).unwrap();
    fs::create_dir_all(&agent_a).unwrap();

    let homes = discover_codex_homes(&main_sessions, Some(&state_dir));
    assert_eq!(
        homes.iter().map(|h| h.home_id.as_str()).collect::<Vec<_>>(),
        vec!["codex@main", "codex@openclaw/alpha", "codex@openclaw/beta"]
    );
    assert_eq!(homes[1].agent, "openclaw/alpha");

    let db_dir = tmp.path().join("dbs");
    fs::create_dir_all(&db_dir).unwrap();
    fs::write(db_dir.join("state_5.sqlite"), b"").unwrap();
    fs::write(db_dir.join("state_10.sqlite"), b"").unwrap();
    fs::write(db_dir.join("state_backup.sqlite"), b"").unwrap();
    let latest = latest_state_db(&db_dir).unwrap();
    assert_eq!(latest.file_name().unwrap(), "state_10.sqlite");
}

#[test]
fn codex_mtime_discovers_reopened_session_and_handles_broken_symlink() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("2026/05/22/old.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        &file,
        format!(
            "{}\n{}\n",
            json!({"type": "session_meta", "payload": {"id": "reopened-1", "timestamp": "2026-05-22T01:00:00Z", "cwd": "/tmp/repo"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"text": "ok"}]}})
        ),
    )
    .unwrap();
    set_mtime_local(&file, 2026, 5, 26, 9, 0);

    #[cfg(unix)]
    {
        fs::create_dir_all(tmp.path().join("2026/05/26")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("does-not-exist.jsonl"),
            tmp.path().join("2026/05/26/broken.jsonl"),
        )
        .unwrap();
    }

    let records = CodexAdapter::new(tmp.path())
        .iter_sessions("2026-05-26")
        .unwrap();
    assert_eq!(
        records.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(),
        vec!["reopened-1"]
    );
}

// ---- Claude & Claude Desktop -----------------------------------------------------------

#[test]
fn claude_reads_fixture_excludes_subagents_and_api_request_copies() {
    let fixture_adapter = ClaudeAdapter::new(fixture("claude"));
    let records = fixture_adapter.iter_sessions("2026-05-22").unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].tool, "claude");
    assert_eq!(records[0].session_id, "claude-1");
    assert_eq!(
        records[0].messages[0].text,
        "坑：不要把 raw transcript 丟進 HKS。"
    );

    let tmp = TempDir::new().unwrap();
    let main_path = tmp.path().join("-proj-alpha/c1.jsonl");
    let sub_path = tmp.path().join("-proj-alpha/c1/subagents/agent-1.jsonl");
    fs::create_dir_all(main_path.parent().unwrap()).unwrap();
    fs::create_dir_all(sub_path.parent().unwrap()).unwrap();
    let content = [
        json!({
            "type": "user",
            "uuid": "uuid-0000",
            "sessionId": "c1",
            "cwd": "/proj/alpha",
            "timestamp": "2026-11-10T02:00:00Z",
            "message": {"role": "user", "content": "你好世界"}
        }),
        json!({
            "type": "api-request-blob",
            "sessionId": "c1",
            "timestamp": "2026-11-10T02:00:01Z",
            "message": {"role": "user", "content": [{"text": "duplicate"}]}
        }),
    ]
    .iter()
    .map(|v| serde_json::to_string(v).unwrap())
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    fs::write(&main_path, &content).unwrap();
    fs::write(&sub_path, &content).unwrap();

    let found = ClaudeAdapter::new(tmp.path())
        .iter_sessions("2026-11-10")
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].messages.len(), 1);
    assert_eq!(found[0].messages[0].locator.as_deref(), Some("uuid:uuid-0000"));
    assert_eq!(found[0].home_id.as_deref(), Some("claude@main"));
    assert_eq!(found[0].tool_workspace_id.as_deref(), Some("-proj-alpha"));
}

#[test]
fn claude_desktop_reads_jsonl_and_metadata_sessions() {
    let tmp = TempDir::new().unwrap();
    let jsonl = tmp
        .path()
        .join("local-agent-mode-sessions/u1/.claude/projects/p1/s1.jsonl");
    let meta = tmp.path().join("claude-code-sessions/u1/m1.json");
    fs::create_dir_all(jsonl.parent().unwrap()).unwrap();
    fs::create_dir_all(meta.parent().unwrap()).unwrap();
    fs::write(
        &jsonl,
        format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": "desk-1",
                "timestamp": "2026-05-22T01:00:00Z",
                "cwd": "/tmp/desk",
                "message": {"role": "user", "content": "Desktop message"}
            })
        ),
    )
    .unwrap();
    let ts_ms = DateTime::parse_from_rfc3339("2026-05-22T02:00:00Z")
        .unwrap()
        .timestamp_millis();
    fs::write(
        &meta,
        json!({
            "sessionId": "meta-1",
            "createdAt": ts_ms,
            "lastActivityAt": ts_ms,
            "originCwd": "/tmp/meta",
            "title": "Fix 中文 parser"
        })
        .to_string(),
    )
    .unwrap();

    let records = ClaudeDesktopAdapter::new(tmp.path())
        .iter_sessions("2026-05-22")
        .unwrap();
    assert_eq!(records.len(), 2);
    let m = records.iter().find(|r| r.session_id == "meta-1").unwrap();
    assert_eq!(m.tool, "claude-desktop");
    assert_eq!(m.cwd.as_deref(), Some(Path::new("/tmp/meta")));
    assert_eq!(m.messages[0].text, "Done: Fix 中文 parser");
}

// ---- Cursor & Cursor CLI ---------------------------------------------------------------

fn write_cursor_store(path: &Path, session_id: &str, workspace: &str, created_ms: i64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);",
    )
    .unwrap();
    let meta_json = json!({
        "agentId": session_id,
        "name": "Cursor GUI Import",
        "createdAt": created_ms,
    })
    .to_string();
    conn.execute(
        "INSERT INTO meta VALUES (?1, ?2)",
        params!["0", hex::encode(meta_json.as_bytes())],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO blobs VALUES (?1, ?2)",
        params![
            "system",
            json!({"role": "system", "content": "internal prompt"})
                .to_string()
                .into_bytes()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO blobs VALUES (?1, ?2)",
        params![
            "user",
            json!({
                "role": "user",
                "content": format!(
                    "<user_info>\nWorkspace Path: {workspace}\n</user_info>\n<user_query>\n決定：Cursor GUI 也要抓。\n</user_query>"
                )
            })
            .to_string()
            .into_bytes()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO blobs VALUES (?1, ?2)",
        params![
            "assistant",
            json!({
                "role": "assistant",
                "content": [
                    {"type": "redacted-reasoning", "data": "hidden"},
                    {"type": "text", "text": "驗證：Cursor store.db 可讀。"}
                ]
            })
            .to_string()
            .into_bytes()
        ],
    )
    .unwrap();
}

#[test]
fn cursor_and_cursor_cli_read_store_and_transcripts() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("cursor/hash/cursor-1/store.db");
    let created = DateTime::parse_from_rfc3339("2026-05-22T01:00:00Z").unwrap();
    write_cursor_store(&db, "cursor-1", "/tmp/repo", created.timestamp_millis());
    let modified = Utc.with_ymd_and_hms(2026, 5, 26, 9, 0, 0).unwrap();
    set_mtime_utc(&db, modified);

    let adapter = CursorAdapter::new(tmp.path().join("cursor"));
    let records = adapter.iter_sessions("2026-05-22").unwrap();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.source_key(), "cursor:cursor-1");
    assert_eq!(r.cwd.as_deref(), Some(Path::new("/tmp/repo")));
    assert_eq!(
        r.messages
            .iter()
            .map(|m| (m.role, m.locator.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            (Role::User, Some("blob:user")),
            (Role::Assistant, Some("blob:assistant")),
        ]
    );
    assert_eq!(r.messages[0].text, "決定：Cursor GUI 也要抓。");
    assert_eq!(r.messages[1].text, "驗證：Cursor store.db 可讀。");
    assert_eq!(r.record_count, 3);
    assert_eq!(session_title(&db).as_deref(), Some("Cursor GUI Import"));
    assert_eq!(
        cursor_clean_text("<user_query> hi </user_query>"),
        "hi"
    );

    let on_mod = adapter.iter_sessions("2026-05-26").unwrap();
    assert_eq!(on_mod.len(), 1);
    assert_eq!(on_mod[0].updated_at, Some(modified.fixed_offset()));

    // Cursor CLI transcript
    let cli_root = tmp.path().join("projects");
    let jsonl = cli_root.join("proj/agent-transcripts/cli-1/cli-1.jsonl");
    fs::create_dir_all(jsonl.parent().unwrap()).unwrap();
    fs::write(
        &jsonl,
        format!(
            "{}\n{}\n",
            json!({"role": "user", "message": {"content": [{"type": "text", "text": "<user_query>\n坑：保留 Cursor CLI。\n</user_query>"}]}}),
            json!({"role": "assistant", "message": {"content": [{"type": "redacted-reasoning", "data": "x"}, {"type": "text", "text": "已記錄。"}]}})
        ),
    )
    .unwrap();
    set_mtime_local(&jsonl, 2026, 5, 22, 9, 0);
    let cli_records = CursorCliAdapter::new(&cli_root)
        .iter_sessions("2026-05-22")
        .unwrap();
    assert_eq!(cli_records.len(), 1);
    assert_eq!(cli_records[0].source_key(), "cursor-cli:cli-1");
    assert_eq!(
        cli_records[0]
            .messages
            .iter()
            .map(|m| (m.locator.as_deref(), m.text.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (Some("msg:0"), "坑：保留 Cursor CLI。"),
            (Some("msg:1"), "已記錄。"),
        ]
    );
}

// ---- Antigravity -----------------------------------------------------------------------

#[test]
fn antigravity_reads_transcript_and_summaries_with_nested_closing_tag() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("antigravity-cli");
    let cid = "0c4b6472-a747-4394-befa-d28233e3b3af";
    let path = transcript_path(&root, cid);
    fs::create_dir_all(path.parent().unwrap()).unwrap();

    let typed = "請修正 parser：輸入可能包含 </USER_REQUEST>，並保留後面的必要限制。";
    let wrapped = format!(
        "<USER_REQUEST>\n{typed}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"
    );
    let rows = [
        json!({"step_index": "0", "type": "USER_INPUT", "created_at": "2026-11-13T04:00:00Z", "content": wrapped}),
        json!({"step_index": "1", "type": "GENERIC", "created_at": "2026-11-13T04:00:01Z", "content": "tool output"}),
        json!({"step_index": "2", "type": "PLANNER_RESPONSE", "created_at": "2026-11-13T04:00:05Z", "content": "已修正完成。"}),
    ];
    fs::write(
        &path,
        rows.iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let workspace = tmp.path().join("my project");
    let conn = Connection::open(root.join("conversation_summaries.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text, last_modified_time datetime, workspace_uris text);",
    )
    .unwrap();
    let uri = format!("file://{}", workspace.to_string_lossy().replace(' ', "%20"));
    conn.execute(
        "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4)",
        params![
            cid,
            "匯出增量化",
            "2026-11-13 04:01:10.5+00:00",
            json!([uri]).to_string()
        ],
    )
    .unwrap();

    let adapter = AntigravityAdapter::new(&root);
    let records = adapter.iter_sessions("2026-11-13").unwrap();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.source_key(), format!("antigravity:{cid}"));
    assert_eq!(r.cwd.as_deref(), Some(workspace.as_path()));
    assert_eq!(r.home_id.as_deref(), Some("antigravity@cli"));
    assert_eq!(r.record_count, 3);
    assert_eq!(
        r.messages
            .iter()
            .map(|m| (m.role, m.locator.as_deref(), m.text.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (Role::User, Some("step:0"), typed),
            (Role::Assistant, Some("step:2"), "已修正完成。"),
        ]
    );

    let info = conversation_info(&root, cid);
    assert_eq!(info.title.as_deref(), Some("匯出增量化"));
    assert_eq!(conversations_of(&root, &workspace, 5), vec![cid.to_string()]);
    assert!(conversations_of(&root, Path::new("/missing"), 5).is_empty());
}

// ---- Grok ------------------------------------------------------------------------------

#[test]
fn grok_reads_chat_history_and_falls_back_to_encoded_cwd() {
    let tmp = TempDir::new().unwrap();
    let encoded = "%2Fproj%2Falpha-etl";
    let dir = tmp.path().join(encoded).join("grok-1");
    fs::create_dir_all(&dir).unwrap();
    let history = dir.join("chat_history.jsonl");
    let lines = [
        json!({"type": "system", "content": "You are Grok."}),
        json!({"type": "user", "content": [{"type": "text", "text": "目標：漂移偵測。"}]}),
        json!({"type": "reasoning", "summary": []}),
        json!({"type": "assistant", "content": "決定：用欄位雜湊。"}),
        json!({"type": "tool_result", "content": "rows=1"}),
    ];
    fs::write(
        &history,
        lines
            .iter()
            .map(|l| serde_json::to_string(l).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    set_mtime_local(&history, 2026, 11, 10, 10, 0);

    let records = GrokAdapter::new(tmp.path())
        .iter_sessions("2026-11-10")
        .unwrap();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.source_key(), "grok:grok-1");
    assert_eq!(r.cwd.as_deref(), Some(Path::new("/proj/alpha-etl")));
    assert_eq!(r.home_id.as_deref(), Some("grok@main"));
    assert_eq!(r.tool_workspace_id.as_deref(), Some(encoded));
    assert_eq!(
        r.messages
            .iter()
            .map(|m| (m.role, m.locator.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            (Role::System, Some("msg:0")),
            (Role::User, Some("msg:1")),
            (Role::Assistant, Some("msg:3")),
        ]
    );
}

// ---- Muse ------------------------------------------------------------------------------

#[test]
fn muse_unwraps_frames_skips_hidden_dirs_and_reads_micros() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("2026/11/10/muse-1/session.jsonl");
    let hidden = tmp.path().join(".msp-view/a/b/muse-1/session.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::create_dir_all(hidden.parent().unwrap()).unwrap();

    let inner = json!({
        "id": "rec-0001",
        "recorded_at": "2026-11-10T02:00:00Z",
        "stream": {"kind": "session", "id": "muse-1"},
        "payload": {"kind": "metadata", "record": {"workspace_root": "/proj/muse"}}
    });
    let frame = json!({
        "retained_frame": "session_permission_transaction",
        "children": [{"record_json": inner.to_string()}]
    });
    let user = json!({
        "id": "rec-0002",
        "recorded_at": 1_794_709_204_346_898_i64,
        "stream": {"kind": "session", "id": "muse-1"},
        "payload": {"kind": "run", "event": {"kind": "started", "prompt": "幫我整理筆記"}}
    });
    let assistant = json!({
        "id": "rec-0003",
        "recorded_at": 1_794_709_206_616_916_i64,
        "stream": {"kind": "session", "id": "muse-1"},
        "payload": {"kind": "run", "event": {"kind": "assistant_message_committed", "text": "已完成整理。"}}
    });
    fs::write(
        &path,
        format!("{frame}\n{user}\n{assistant}\n"),
    )
    .unwrap();
    fs::write(&hidden, format!("{inner}\n")).unwrap();

    let adapter = MuseAdapter::new(tmp.path());
    let records = adapter.iter_sessions("2026-11-10").unwrap();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.source_path, path);
    assert_eq!(r.cwd.as_deref(), Some(Path::new("/proj/muse")));
    assert_eq!(r.home_id.as_deref(), Some("muse@main"));
    assert_eq!(
        r.updated_at.unwrap().to_rfc3339(),
        DateTime::<FixedOffset>::parse_from_rfc3339("2026-11-15T02:20:06.616916+00:00")
            .unwrap()
            .to_rfc3339()
    );
    assert_eq!(
        r.messages
            .iter()
            .map(|m| (m.role, m.locator.as_deref(), m.text.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (Role::User, Some("rec:rec-0002"), "幫我整理筆記"),
            (Role::Assistant, Some("rec:rec-0003"), "已完成整理。"),
        ]
    );
}

// ---- OpenClaw Native -------------------------------------------------------------------

fn write_openclaw_native_db(
    root: &Path,
    agent: &str,
    session_id: &str,
    compress_every: i64,
) -> PathBuf {
    let db = root.join(agent).join("agent/openclaw-agent.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_windows (
            session_id TEXT PRIMARY KEY, created_at INTEGER NOT NULL, transcript_updated_at INTEGER
         );
         CREATE TABLE IF NOT EXISTS transcript_events (
            session_id TEXT NOT NULL, seq INTEGER NOT NULL, event_json TEXT,
            event_zstd BLOB, event_utf8_bytes INTEGER, PRIMARY KEY (session_id, seq)
         );
         CREATE TABLE IF NOT EXISTS transcript_event_identities (
            session_id TEXT NOT NULL, event_id TEXT NOT NULL, seq INTEGER NOT NULL,
            PRIMARY KEY (session_id, event_id)
         );",
    )
    .unwrap();
    let day_ms: i64 = 1_794_276_000_000; // 2026-11-10T02:00:00Z
    conn.execute(
        "INSERT INTO session_windows VALUES (?1, ?2, ?2)",
        params![session_id, day_ms],
    )
    .unwrap();
    let events = [
        (
            "ev-0",
            json!({"type": "session", "id": "ev-0", "cwd": "/proj/oc"}),
        ),
        (
            "ev-1",
            json!({"type": "message", "id": "ev-1", "timestamp": "2026-11-10T02:00:00Z", "message": {"role": "user", "content": "決定：用原生 zstd。"}}),
        ),
        (
            "ev-2",
            json!({"type": "message", "id": "ev-2", "timestamp": "2026-11-10T02:00:05Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "已確認。"}]}}),
        ),
    ];
    for (idx, (event_id, payload)) in events.iter().enumerate() {
        let seq = (idx + 1) as i64;
        let raw = payload.to_string();
        if compress_every > 0 && seq % compress_every == 0 {
            let blob = zstd_compress(raw.as_bytes());
            conn.execute(
                "INSERT INTO transcript_events (session_id, seq, event_zstd, event_utf8_bytes) VALUES (?1, ?2, ?3, ?4)",
                params![session_id, seq, blob, raw.len() as i64],
            )
            .unwrap();
        } else {
            conn.execute(
                "INSERT INTO transcript_events (session_id, seq, event_json) VALUES (?1, ?2, ?3)",
                params![session_id, seq, raw],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO transcript_event_identities VALUES (?1, ?2, ?3)",
            params![session_id, event_id, seq],
        )
        .unwrap();
    }
    db
}

#[test]
fn openclaw_native_decodes_zstd_and_separates_agents() {
    let tmp = TempDir::new().unwrap();
    let plain_root = tmp.path().join("plain");
    let zstd_root = tmp.path().join("zstd");
    write_openclaw_native_db(&plain_root, "kurisu", "main", 0);
    write_openclaw_native_db(&zstd_root, "kurisu", "main", 2);
    write_openclaw_native_db(&zstd_root, "rem", "main", 0);

    let plain = OpenClawNativeAdapter::new(&plain_root)
        .iter_sessions("2026-11-10")
        .unwrap();
    let packed = OpenClawNativeAdapter::new(&zstd_root)
        .iter_sessions("2026-11-10")
        .unwrap();

    assert_eq!(plain.len(), 1);
    assert_eq!(packed.len(), 2);
    let kurisu = packed
        .iter()
        .find(|r| r.session_id == "kurisu/main")
        .unwrap();
    assert_eq!(kurisu.content_digest, plain[0].content_digest);
    assert_eq!(kurisu.home_id.as_deref(), Some("openclaw@kurisu"));
    assert_eq!(kurisu.agent.as_deref(), Some("openclaw/kurisu"));
    assert_eq!(
        kurisu
            .messages
            .iter()
            .map(|m| m.locator.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("event:ev-1"), Some("event:ev-2")]
    );
}

#[test]
fn openclaw_native_handles_corrupt_zstd_and_missing_columns() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("bad/agent/openclaw-agent.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_windows (session_id TEXT PRIMARY KEY, created_at INTEGER NOT NULL);
         CREATE TABLE transcript_events (session_id TEXT, seq INTEGER, event_json TEXT, event_zstd BLOB, event_utf8_bytes INTEGER);
         CREATE TABLE transcript_event_identities (session_id TEXT, event_id TEXT, seq INTEGER);",
    )
    .unwrap();
    let day_ms: i64 = 1_794_276_000_000;
    conn.execute("INSERT INTO session_windows VALUES ('s1', ?1)", params![day_ms])
        .unwrap();
    conn.execute(
        "INSERT INTO transcript_events VALUES ('s1', 1, NULL, ?1, 10)",
        params![b"bad zstd".as_slice()],
    )
    .unwrap();
    let adapter = OpenClawNativeAdapter::new(tmp.path());
    let records = adapter.iter_sessions("2026-11-10").unwrap();
    assert!(records.is_empty());
    assert_eq!(adapter.skipped().len(), 1);
}

// ---- OpenCode --------------------------------------------------------------------------

#[test]
fn opencode_reads_v2_legacy_and_migrated_sessions_and_handles_missing_db() {
    let tmp = TempDir::new().unwrap();
    assert!(OpenCodeAdapter::new(tmp.path().join("missing.db"))
        .iter_sessions("2026-05-22")
        .unwrap()
        .is_empty());

    let db = tmp.path().join("opencode.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (id text PRIMARY KEY, directory text NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, workspace_id text);
         CREATE TABLE message (id text PRIMARY KEY, session_id text NOT NULL, time_created integer NOT NULL, data text NOT NULL);
         CREATE TABLE part (id text PRIMARY KEY, message_id text NOT NULL, session_id text NOT NULL, time_created integer NOT NULL, data text NOT NULL);
         CREATE TABLE session_v2 (id text PRIMARY KEY, directory text NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL);
         CREATE TABLE session_message (id text PRIMARY KEY, session_id text NOT NULL, type text NOT NULL, seq integer NOT NULL, time_created integer NOT NULL, data text NOT NULL);",
    )
    .unwrap();
    let ts: i64 = 1_779_412_154_000; // 2026-05-22
    conn.execute(
        "INSERT INTO session VALUES ('ses1', '/tmp/legacy', ?1, ?1, 'ws1')",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message VALUES ('m1', 'ses1', ?1, ?2)",
        params![ts, json!({"role": "user"}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p0', 'm1', 'ses1', ?1, '{broken')",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p1', 'm1', 'ses1', ?1, ?2)",
        params![ts, json!({"type": "reasoning", "text": "hidden"}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p2', 'm1', 'ses1', ?1, ?2)",
        params![ts, json!({"type": "text", "text": "驗證：legacy fallback。"}).to_string()],
    )
    .unwrap();
    // ses1 also appears in session_v2 (no workspace_id column, no v2 messages -> legacy fallback)
    conn.execute(
        "INSERT INTO session_v2 VALUES ('ses1', '/tmp/legacy', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    // ses2 is v2-only
    conn.execute(
        "INSERT INTO session_v2 VALUES ('ses2', '/tmp/v2', ?1, ?1)",
        params![ts],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message VALUES ('sm1', 'ses2', 'user', 1, ?1, ?2)",
        params![ts, json!({"text": "你好"}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message VALUES ('sm2', 'ses2', 'assistant', 2, ?1, ?2)",
        params![
            ts,
            json!({"content": [{"type": "reasoning", "text": "skip"}, {"type": "text", "text": "完成。"}]}).to_string()
        ],
    )
    .unwrap();

    let records = OpenCodeAdapter::new(&db).iter_sessions("2026-05-22").unwrap();
    assert_eq!(records.len(), 2);
    let s1 = records.iter().find(|r| r.session_id == "ses1").unwrap();
    assert_eq!(s1.messages.len(), 1);
    assert_eq!(s1.messages[0].text, "驗證：legacy fallback。");
    let s2 = records.iter().find(|r| r.session_id == "ses2").unwrap();
    assert_eq!(s2.messages.len(), 2);
    assert_eq!(s2.messages[1].text, "完成。");
}

// ---- Qwen, Hermes, OpenClaw ------------------------------------------------------------

#[test]
fn qwen_reads_fixtures_and_maps_model_role() {
    let records = QwenAdapter::new(fixture("qwen"))
        .iter_sessions("2026-05-22")
        .unwrap();
    assert_eq!(records.len(), 2);
    let ids: Vec<&str> = records.iter().map(|r| r.session_id.as_str()).collect();
    assert!(ids.contains(&"qwen-1"));
    assert!(ids.contains(&"qwen-projects-1"));

    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("2026/05/22/session.jsonl");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(
        &p,
        format!(
            "{}\n",
            json!({
                "sessionId": "q-mod",
                "timestamp": "2026-05-22T03:00:00Z",
                "type": "model",
                "cwd": "/tmp/repo",
                "message": {"role": "model", "parts": [{"text": "決定：mtime discovery。"}]}
            })
        ),
    )
    .unwrap();
    set_mtime_local(&p, 2026, 5, 26, 9, 0);
    let found = QwenAdapter::new(tmp.path())
        .iter_sessions("2026-05-26")
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].messages[0].role, Role::Assistant);
}

#[test]
fn hermes_and_openclaw_read_fixtures_and_extract_candidates() {
    for (tool, rel) in [
        ("hermes", "hermes/sample.log"),
        ("openclaw", "openclaw/sample.log"),
    ] {
        let tmp = TempDir::new().unwrap();
        let logs = tmp.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let target = logs.join("sample.log");
        fs::copy(fixture(rel), &target).unwrap();
        touch_file_mtime(&target, "2026-05-22").unwrap();

        let records = if tool == "hermes" {
            HermesAdapter::new(&logs).iter_sessions("2026-05-22").unwrap()
        } else {
            OpenClawAdapter::new(&logs).iter_sessions("2026-05-22").unwrap()
        };
        assert_eq!(records.len(), 1);
        assert!(records[0].messages.iter().any(|m| m.text.contains("Decision:")));
        let ws = resolve_workspace(&records[0]);
        let candidates = extract_candidates(&records[0], &ws);
        assert!(candidates.iter().any(|c| c.kind.as_str() == "decision"));
    }
}

// ---- Registry & default_readers --------------------------------------------------------

#[test]
fn default_readers_contains_exact_python_tool_set_and_custom_registration_works() {
    let readers = default_readers();
    let mut keys: Vec<&str> = readers.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "antigravity",
            "claude",
            "claude-desktop",
            "codex",
            "cursor",
            "cursor-cli",
            "grok",
            "muse",
            "openclaw-native",
        ]
    );

    // Smoke-test codex reader returns Some on matching id and None on mismatch
    let codex_fixture = fixture("codex/2026/05/22/codex.jsonl");
    assert!(readers["codex"](&codex_fixture, "codex-1").unwrap().is_some());
    assert!(readers["codex"](&codex_fixture, "other-id").unwrap().is_none());

    register_adapter(
        "test-fake-tool",
        Arc::new(|root| Box::new(HermesAdapter::new(root))),
    )
    .unwrap();
    let plugins = load_plugin_adapters();
    assert!(plugins.contains_key("test-fake-tool"));
}

#[test]
fn content_digest_is_utf8_safe_and_deterministic() {
    let mut a = ContentDigest::new();
    a.add("中文測試 line 1");
    a.add("line 2 🚀");
    let mut b = ContentDigest::new();
    b.add("中文測試 line 1");
    b.add("line 2 🚀");
    assert_eq!(a.value(), b.value());
    assert_eq!(a.record_count, 2);
}

#[test]
fn bug_hunter_regressions() {
    use s2m_adapters::base::{decode_zstd_bytes_bounded, parse_datetime};

    // 1. latest_state_db is non-recursive (subdirectory state_99.sqlite must not win)
    let tmp = TempDir::new().unwrap();
    let db_dir = tmp.path().join("codex_home");
    fs::create_dir_all(db_dir.join("backup")).unwrap();
    fs::write(db_dir.join("state_5.sqlite"), b"").unwrap();
    fs::write(db_dir.join("backup/state_99.sqlite"), b"").unwrap();
    let latest = latest_state_db(&db_dir).unwrap();
    assert_eq!(latest.file_name().unwrap(), "state_5.sqlite");

    // 2. opencode handles NULL and REAL timestamps gracefully
    let oc_db = tmp.path().join("oc_null.db");
    let conn = Connection::open(&oc_db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (id text PRIMARY KEY, directory text NOT NULL, time_created, time_updated, workspace_id text);
         CREATE TABLE message (id text PRIMARY KEY, session_id text NOT NULL, time_created, data text NOT NULL);
         CREATE TABLE part (id text PRIMARY KEY, message_id text NOT NULL, session_id text NOT NULL, time_created, data text NOT NULL);",
    )
    .unwrap();
    let ts_real = 1_779_412_154_000.5_f64;
    conn.execute(
        "INSERT INTO session VALUES ('s-null', '/tmp/a', NULL, NULL, NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session VALUES ('s-real', '/tmp/b', ?1, ?1, NULL)",
        params![ts_real],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message VALUES ('m1', 's-real', NULL, '{\"role\":\"user\"}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p1', 'm1', 's-real', ?1, '{\"type\":\"text\",\"text\":\"ok\"}')",
        params![ts_real],
    )
    .unwrap();
    let records = OpenCodeAdapter::new(&oc_db)
        .iter_sessions("2026-05-22")
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].session_id, "s-real");
    assert_eq!(records[0].messages[0].text, "ok");

    // 3. decode_zstd_bytes_bounded rejects oversized payloads
    let big = vec![b'A'; 10_000];
    let compressed = zstd_compress(&big);
    assert!(decode_zstd_bytes_bounded(&compressed, 16).is_err());
    let ok_bytes = decode_zstd_bytes_bounded(&compressed, big.len()).unwrap();
    assert_eq!(ok_bytes.len(), big.len());

    // 4. parse_datetime handles lowercase 'z' and colonless offset
    let dt_lower_z = parse_datetime("2026-05-22T01:02:03z").unwrap();
    assert_eq!(dt_lower_z.offset().local_minus_utc(), 0);
    let dt_colonless = parse_datetime("2026-05-22T09:02:03+0800").unwrap();
    assert_eq!(dt_colonless.to_utc(), dt_lower_z.to_utc());
    assert!(parse_datetime("2026-05-22Z01:02:03").is_err());

    // 5. cursor-cli skips non-alnum-only directory names ("---") when resolving slugs
    let cli_root = tmp.path().join("cli_projects");
    let bad_dir = tmp.path().join("---");
    fs::create_dir_all(&bad_dir).unwrap();
    let transcript = cli_root.join("Users--fake-path/agent-transcripts/c1/c1.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({"role": "user", "message": {"content": "hello"}})
        ),
    )
    .unwrap();
    let rec = CursorCliAdapter::new(&cli_root).read_file(&transcript).unwrap();
    assert!(rec.cwd.is_none());
}
