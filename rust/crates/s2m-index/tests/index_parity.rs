use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use rusqlite::{params, Connection};
use s2m_index::{
    build_search_index, build_vector_index, drop_stats_sql, install_and_rebuild_stats, model_slug,
    read_fast_counts, read_rev, search_index_path, search_tokens, vector_index_path,
    MmapSearchIndex, MmapVectorIndex, SearchIndexHit, SEARCH_REV_KEY, VECTORS_REV_KEY,
};
use tempfile::TempDir;

const TEST_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS auto_sessions (
    source_key TEXT PRIMARY KEY,
    tool TEXT NOT NULL,
    session_id TEXT NOT NULL,
    agent TEXT,
    scope TEXT NOT NULL,
    project TEXT,
    title TEXT,
    summary TEXT,
    summary_origin TEXT,
    digest TEXT,
    digest_version INTEGER NOT NULL DEFAULT 0,
    curated_version INTEGER NOT NULL DEFAULT 0,
    last_activity TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS auto_memories (
    memory_id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    scope TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    text_norm TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_confirmed_at TEXT NOT NULL,
    supersedes_id TEXT,
    evidence_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS auto_vectors (
    ref TEXT NOT NULL,
    model TEXT NOT NULL,
    text_digest TEXT NOT NULL,
    vector BLOB NOT NULL,
    PRIMARY KEY (ref, model)
);
"#;

fn exact_counts(conn: &Connection) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    for (k, sql) in [
        ("sessions", "SELECT count(*) FROM auto_sessions"),
        (
            "sessions_with_summary",
            "SELECT count(*) FROM auto_sessions WHERE summary IS NOT NULL",
        ),
        (
            "sessions_pending",
            "SELECT count(*) FROM auto_sessions WHERE digest_version > curated_version \
             AND digest IS NOT NULL AND digest != '' AND project IS NOT NULL",
        ),
        (
            "memories_active",
            "SELECT count(*) FROM auto_memories WHERE status='active'",
        ),
        (
            "memories_superseded",
            "SELECT count(*) FROM auto_memories WHERE status='superseded'",
        ),
        (
            "memories_retired",
            "SELECT count(*) FROM auto_memories WHERE status='retired'",
        ),
        (
            "memories_stale",
            "SELECT count(*) FROM auto_memories WHERE status='stale'",
        ),
    ] {
        let v: i64 = conn.query_row(sql, [], |r| r.get(0)).unwrap();
        out.insert(k.to_string(), v);
    }
    out
}

fn encode_f32_le(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

fn normalise(v: &[f32]) -> Vec<f32> {
    let norm = v.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>().sqrt();
    let d = if norm == 0.0 { 1.0 } else { norm };
    v.iter().map(|&x| (x as f64 / d) as f32).collect()
}

/// Deterministic xorshift64 PRNG so tests need zero extra dev-dependencies.
struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn next_f32_signed(&mut self) -> f32 {
        let u = (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32;
        u * 2.0 - 1.0
    }
    fn unit_vec(&mut self, dims: usize) -> Vec<f32> {
        let raw: Vec<f32> = (0..dims).map(|_| self.next_f32_signed()).collect();
        normalise(&raw)
    }
}

#[test]
fn stats_triggers_exact_and_rollback() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(TEST_SCHEMA).unwrap();

    // Before install: None.
    assert_eq!(read_fast_counts(&conn).unwrap(), None);
    assert_eq!(read_rev(&conn, SEARCH_REV_KEY).unwrap(), None);
    assert_eq!(read_rev(&conn, VECTORS_REV_KEY).unwrap(), None);

    // Seed initial rows BEFORE installing stats.
    conn.execute(
        "INSERT INTO auto_sessions VALUES ('s0','codex','id0',NULL,'coding','/p1','t0','sum0','llm','d0',2,1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO auto_sessions VALUES ('s_empty_dig','codex','id1',NULL,'openclaw','/p1',NULL,NULL,NULL,'',2,1,NULL,'2026-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO auto_sessions VALUES ('s_null_proj','codex','id2',NULL,'coding',NULL,NULL,NULL,NULL,'d2',2,1,NULL,'2026-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO auto_memories VALUES ('m0','/p1','coding','fact','hello','hello','active','t','t','t',NULL,'[]')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO auto_memories VALUES ('m1','/p1','openclaw','pitfall','oops','oops','retired','t','t','t',NULL,'[]')",
        [],
    ).unwrap();

    let snap = install_and_rebuild_stats(&conn).unwrap();
    assert_eq!(snap.sessions_total, 3);
    assert_eq!(snap.sessions_with_summary, 1);
    assert_eq!(snap.sessions_pending, 1);
    assert_eq!(snap.memories_active, 1);
    assert_eq!(snap.memories_retired, 1);
    assert_eq!(snap.memories_superseded, 0);
    assert_eq!(snap.memories_stale, 0);
    assert_eq!(snap.search_rev, 1);
    assert_eq!(snap.vectors_rev, 1);
    assert_eq!(read_fast_counts(&conn).unwrap().unwrap(), exact_counts(&conn));

    let mut last_srev = snap.search_rev;
    let mut last_vrev = snap.vectors_rev;
    let check = |c: &Connection, prev_s: &mut i64, prev_v: &mut i64, bump_s: bool, bump_v: bool| {
        assert_eq!(read_fast_counts(c).unwrap().unwrap(), exact_counts(c));
        let sr = read_rev(c, SEARCH_REV_KEY).unwrap().unwrap();
        let vr = read_rev(c, VECTORS_REV_KEY).unwrap().unwrap();
        if bump_s {
            assert!(sr > *prev_s, "expected search_rev > {}, got {}", *prev_s, sr);
        } else {
            assert_eq!(sr, *prev_s);
        }
        if bump_v {
            assert!(vr > *prev_v, "expected vectors_rev > {}, got {}", *prev_v, vr);
        } else {
            assert_eq!(vr, *prev_v);
        }
        *prev_s = sr;
        *prev_v = vr;
    };

    // INSERT session (pending + summary NULL).
    conn.execute(
        "INSERT INTO auto_sessions VALUES ('s1','claude','id3',NULL,'coding','/p2','t1',NULL,NULL,'dig',3,1,NULL,'t')",
        [],
    ).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // UPDATE summary NULL -> non-NULL.
    conn.execute("UPDATE auto_sessions SET summary='now summarized' WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // UPDATE summary non-NULL -> NULL.
    conn.execute("UPDATE auto_sessions SET summary=NULL WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // UPDATE digest non-empty -> empty (leaves pending).
    conn.execute("UPDATE auto_sessions SET digest='' WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // UPDATE digest empty -> valid (re-enters pending).
    conn.execute("UPDATE auto_sessions SET digest='dig2' WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // UPDATE project non-NULL -> NULL (leaves pending).
    conn.execute("UPDATE auto_sessions SET project=NULL WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // UPDATE project NULL -> non-NULL (re-enters pending).
    conn.execute("UPDATE auto_sessions SET project='/p2' WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // UPDATE curated_version == digest_version (leaves pending).
    conn.execute("UPDATE auto_sessions SET curated_version=3 WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // UPDATE digest_version > curated_version (re-enters pending).
    conn.execute("UPDATE auto_sessions SET digest_version=4 WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // INSERT ... ON CONFLICT DO UPDATE (upsert matching store.py / store.rs).
    conn.execute(
        "INSERT INTO auto_sessions VALUES ('s1','claude','id3',NULL,'coding','/p2','t1','sum','llm','dig3',5,5,NULL,'t') \
         ON CONFLICT(source_key) DO UPDATE SET summary=excluded.summary, digest=excluded.digest, \
         digest_version=excluded.digest_version, curated_version=excluded.curated_version",
        [],
    ).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // INSERT OR IGNORE must not corrupt counts.
    conn.execute(
        "INSERT OR IGNORE INTO auto_sessions VALUES ('s1','claude','id3',NULL,'coding','/p2','ignored',NULL,NULL,'x',9,0,NULL,'t')",
        [],
    ).unwrap();
    assert_eq!(read_fast_counts(&conn).unwrap().unwrap(), exact_counts(&conn));

    // INSERT OR REPLACE with recursive_triggers = ON.
    conn.execute_batch("PRAGMA recursive_triggers = ON;").unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO auto_sessions VALUES ('s1','claude','id3',NULL,'coding','/p2','replaced',NULL,NULL,'d',6,1,NULL,'t')",
        [],
    ).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // Memory status transitions across active -> superseded -> stale -> retired -> DELETE.
    conn.execute("UPDATE auto_memories SET status='superseded' WHERE memory_id='m0'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);
    conn.execute("UPDATE auto_memories SET status='stale' WHERE memory_id='m0'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);
    conn.execute("UPDATE auto_memories SET status='retired' WHERE memory_id='m0'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);
    conn.execute(
        "INSERT OR REPLACE INTO auto_memories VALUES ('m0','/p1','coding','fact','hello2','hello2','active','t','t','t',NULL,'[]')",
        [],
    ).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);
    conn.execute("DELETE FROM auto_memories WHERE memory_id='m0'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);
    conn.execute("DELETE FROM auto_sessions WHERE source_key='s1'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, true, false);

    // Vectors triggers bump vectors_rev only.
    conn.execute(
        "INSERT INTO auto_vectors VALUES ('s0','m','d',?)",
        params![encode_f32_le(&[1.0, 0.0])],
    ).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, false, true);
    conn.execute(
        "UPDATE auto_vectors SET text_digest='d2' WHERE ref='s0' AND model='m'",
        [],
    ).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, false, true);
    conn.execute("DELETE FROM auto_vectors WHERE ref='s0' AND model='m'", []).unwrap();
    check(&conn, &mut last_srev, &mut last_vrev, false, true);

    // Rebuild preserves & increments revisions monotonically.
    let snap2 = install_and_rebuild_stats(&conn).unwrap();
    assert!(snap2.search_rev > last_srev);
    assert!(snap2.vectors_rev > last_vrev);
    assert_eq!(read_fast_counts(&conn).unwrap().unwrap(), exact_counts(&conn));

    // Rollback DDL cleanly removes everything.
    conn.execute_batch(drop_stats_sql()).unwrap();
    assert_eq!(read_fast_counts(&conn).unwrap(), None);
    assert_eq!(read_rev(&conn, SEARCH_REV_KEY).unwrap(), None);
    let idx_exists: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_auto_sessions_pending_v2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx_exists, 0);
    let trg_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='trigger' AND name LIKE 'trg_auto_stats_%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(trg_count, 0);
}

#[test]
fn stats_install_without_auto_vectors() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE auto_sessions (source_key TEXT PRIMARY KEY, tool TEXT, session_id TEXT, \
         agent TEXT, scope TEXT, project TEXT, title TEXT, summary TEXT, summary_origin TEXT, \
         digest TEXT, digest_version INTEGER NOT NULL DEFAULT 0, curated_version INTEGER NOT NULL DEFAULT 0, \
         last_activity TEXT, updated_at TEXT); \
         CREATE TABLE auto_memories (memory_id TEXT PRIMARY KEY, project TEXT, scope TEXT, \
         kind TEXT, text TEXT, text_norm TEXT, status TEXT, created_at TEXT, updated_at TEXT, \
         last_confirmed_at TEXT, supersedes_id TEXT, evidence_json TEXT);",
    )
    .unwrap();
    let snap = install_and_rebuild_stats(&conn).unwrap();
    assert_eq!(snap.sessions_total, 0);
    assert_eq!(snap.vectors_rev, 1);
    assert_eq!(snap.search_rev, 1);
}

#[test]
fn s2mv_recall_filtering_and_corruption_guards() {
    let tmp = TempDir::new().unwrap();
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(TEST_SCHEMA).unwrap();

    let model = "intfloat/multilingual-e5-large";
    assert_ne!(model_slug("vendor/model-a"), model_slug("vendor/model-b"));
    assert!(model_slug(model)
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));

    let dims = 256usize;
    let total_per_kind = 1000usize; // 2,000 total 256d vectors
    let mut rng = Rng(0xDEADBEEF_CAFEBABE);

    let mut mem_vecs: Vec<(String, String, String, Vec<f32>)> = Vec::new();
    let mut ses_vecs: Vec<(String, String, String, Vec<f32>)> = Vec::new();

    for i in 0..total_per_kind {
        let proj = if i % 2 == 0 { "/proj/a" } else { "/proj/b" };
        let scope = if i % 3 == 0 { "openclaw" } else { "coding" };
        let mref = format!("m_{i:04}");
        let sref = format!("codex:s_{i:04}");
        let mv = rng.unit_vec(dims);
        let sv = rng.unit_vec(dims);

        conn.execute(
            "INSERT INTO auto_memories VALUES (?, ?, ?, 'fact', 'txt', 'txt', 'active', 't', 't', 't', NULL, '[]')",
            params![mref, proj, scope],
        ).unwrap();
        conn.execute(
            "INSERT INTO auto_vectors VALUES (?, ?, 'd', ?)",
            params![mref, model, encode_f32_le(&mv)],
        ).unwrap();
        mem_vecs.push((mref, proj.to_string(), scope.to_string(), mv));

        conn.execute(
            "INSERT INTO auto_sessions VALUES (?, 'codex', ?, NULL, ?, ?, 't', 'sum', 'llm', 'd', 1, 1, '2026-01-01T00:00:00Z', 't')",
            params![sref, format!("sid_{i}"), scope, proj],
        ).unwrap();
        conn.execute(
            "INSERT INTO auto_vectors VALUES (?, ?, 'd', ?)",
            params![sref, model, encode_f32_le(&sv)],
        ).unwrap();
        ses_vecs.push((sref, proj.to_string(), scope.to_string(), sv));
    }

    // Add invalid blobs that must be skipped cleanly.
    conn.execute(
        "INSERT INTO auto_memories VALUES ('m_bad_len', '/proj/a', 'coding', 'fact', 'x', 'x', 'active', 't', 't', 't', NULL, '[]')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO auto_vectors VALUES ('m_bad_len', ?, 'd', ?)",
        params![model, vec![1u8, 2, 3]],
    ).unwrap();
    conn.execute(
        "INSERT INTO auto_memories VALUES ('m_bad_nan', '/proj/a', 'coding', 'fact', 'x', 'x', 'active', 't', 't', 't', NULL, '[]')",
        [],
    ).unwrap();
    let mut nan_vec = vec![0.0f32; dims];
    nan_vec[0] = f32::NAN;
    conn.execute(
        "INSERT INTO auto_vectors VALUES ('m_bad_nan', ?, 'd', ?)",
        params![model, encode_f32_le(&nan_vec)],
    ).unwrap();

    let info = build_vector_index(&conn, tmp.path(), model, 42).unwrap();
    assert_eq!(info.dims, dims);
    assert_eq!(info.count, total_per_kind * 2);
    assert_eq!(info.skipped, 2);
    assert_eq!(info.vectors_rev, 42);
    assert_eq!(info.path, vector_index_path(tmp.path(), model));

    let idx = MmapVectorIndex::open_if_fresh(&info.path, 42).expect("valid s2mv must open");
    assert!(idx.verify_integrity());

    // Stale revision must return None.
    assert!(MmapVectorIndex::open_if_fresh(&info.path, 41).is_none());

    // Check top-20 recall with per_kind_k = 64 rerank across 5 random queries.
    for q_idx in 0..5 {
        let q = rng.unit_vec(dims);
        let dot = |a: &[f32], b: &[f32]| a.iter().zip(b.iter()).map(|(x, y)| x * y).sum::<f32>();

        let mut exact_mem: Vec<(f32, &str)> =
            mem_vecs.iter().map(|(r, _, _, v)| (dot(&q, v), r.as_str())).collect();
        exact_mem.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        let exact_mem_top20: HashSet<&str> = exact_mem.iter().take(20).map(|x| x.1).collect();

        let mut exact_ses: Vec<(f32, &str)> =
            ses_vecs.iter().map(|(r, _, _, v)| (dot(&q, v), r.as_str())).collect();
        exact_ses.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        let exact_ses_top20: HashSet<&str> = exact_ses.iter().take(20).map(|x| x.1).collect();

        let (cand_mem, cand_ses) = idx.search_top_k(&q, None, false, 64);
        assert_eq!(cand_mem.len(), 64);
        assert_eq!(cand_ses.len(), 64);
        assert!(cand_mem.iter().all(|c| c.is_memory));
        assert!(cand_ses.iter().all(|c| !c.is_memory));

        let cand_mem_set: HashSet<&str> = cand_mem.iter().map(|c| c.reference.as_str()).collect();
        let cand_ses_set: HashSet<&str> = cand_ses.iter().map(|c| c.reference.as_str()).collect();
        let mem_hits = exact_mem_top20.iter().filter(|r| cand_mem_set.contains(**r)).count();
        let ses_hits = exact_ses_top20.iter().filter(|r| cand_ses_set.contains(**r)).count();
        assert_eq!(
            mem_hits, 20,
            "query {q_idx}: expected 20/20 memory top-20 recall inside top-64, got {mem_hits}/20"
        );
        assert_eq!(
            ses_hits, 20,
            "query {q_idx}: expected 20/20 session top-20 recall inside top-64, got {ses_hits}/20"
        );
    }

    // Project + openclaw_only filtering.
    let q = rng.unit_vec(dims);
    let (fm, fs) = idx.search_top_k(&q, Some("/proj/a"), true, 50);
    let allowed_mem: HashSet<&str> = mem_vecs
        .iter()
        .filter(|(_, p, s, _)| p == "/proj/a" && s == "openclaw")
        .map(|(r, _, _, _)| r.as_str())
        .collect();
    let allowed_ses: HashSet<&str> = ses_vecs
        .iter()
        .filter(|(_, p, s, _)| p == "/proj/a" && s == "openclaw")
        .map(|(r, _, _, _)| r.as_str())
        .collect();
    assert!(!fm.is_empty());
    assert!(!fs.is_empty());
    assert!(fm.iter().all(|c| allowed_mem.contains(c.reference.as_str())));
    assert!(fs.iter().all(|c| allowed_ses.contains(c.reference.as_str())));

    // Dimension mismatch gracefully returns empty.
    let (em, es) = idx.search_top_k(&[1.0f32; 16], None, false, 10);
    assert!(em.is_empty() && es.is_empty());

    // Unknown project gracefully returns empty.
    let (um, us) = idx.search_top_k(&q, Some("/nonexistent"), false, 10);
    assert!(um.is_empty() && us.is_empty());

    // Truncated file returns None.
    let trunc_path = tmp.path().join("trunc.s2mv");
    let full_bytes = fs::read(&info.path).unwrap();
    fs::write(&trunc_path, &full_bytes[..full_bytes.len() - 1]).unwrap();
    assert!(MmapVectorIndex::open_if_fresh(&trunc_path, 42).is_none());

    // Corrupt header byte returns None.
    let bad_hdr_path = tmp.path().join("bad_hdr.s2mv");
    fs::write(&bad_hdr_path, &full_bytes).unwrap();
    {
        let mut f = OpenOptions::new().write(true).open(&bad_hdr_path).unwrap();
        f.seek(SeekFrom::Start(16)).unwrap();
        f.write_all(&[0xFF]).unwrap();
    }
    assert!(MmapVectorIndex::open_if_fresh(&bad_hdr_path, 42).is_none());

    // Corrupt metadata byte fails verify_integrity().
    let bad_meta_path = tmp.path().join("bad_meta.s2mv");
    fs::write(&bad_meta_path, &full_bytes).unwrap();
    {
        let mut f = OpenOptions::new().write(true).open(&bad_meta_path).unwrap();
        f.seek(SeekFrom::Start(130)).unwrap();
        let orig = full_bytes[130];
        f.write_all(&[orig ^ 0x01]).unwrap();
    }
    let idx_bad = MmapVectorIndex::open_if_fresh(&bad_meta_path, 42).unwrap();
    assert!(!idx_bad.verify_integrity());

    // Mid-scan truncation (after open_if_fresh) must abort and return empty instead of partial top-K.
    let live_trunc_path = tmp.path().join("live_trunc.s2mv");
    fs::write(&live_trunc_path, &full_bytes).unwrap();
    let idx_live = MmapVectorIndex::open_if_fresh(&live_trunc_path, 42).unwrap();
    {
        let f = OpenOptions::new().write(true).open(&live_trunc_path).unwrap();
        f.set_len(200).unwrap();
    }
    let (lm, ls) = idx_live.search_top_k(&q, None, false, 10);
    assert!(lm.is_empty() && ls.is_empty(), "mid-scan truncation must not return partial results");
}

/// Reference brute-force search mirroring `AutoStore::search` for differential parity checks.
fn reference_search(
    conn: &Connection,
    query: &str,
    project: Option<&str>,
    openclaw_only: bool,
    limit: usize,
) -> Vec<SearchIndexHit> {
    let tokens = search_tokens(query);
    if tokens.is_empty() || limit == 0 {
        return Vec::new();
    }
    let parse_ts = |raw: &str| -> Option<DateTime<Utc>> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.with_timezone(&Utc));
        }
        for fmt in [
            "%Y-%m-%dT%H:%M:%S%.f",
            "%Y-%m-%dT%H:%M:%S",
            "%Y-%m-%d %H:%M:%S%.f",
            "%Y-%m-%d %H:%M:%S",
        ] {
            if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
                return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
            }
        }
        if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(
                date.and_hms_opt(0, 0, 0)?,
                Utc,
            ));
        }
        None
    };

    struct Row {
        order: i64,
        recency_raw: String,
        recency_utc: Option<DateTime<Utc>>,
        hit: SearchIndexHit,
        title: String,
        summary_or_text: String,
    }
    let mut rows = Vec::new();
    let scopes: &[&str] = if openclaw_only {
        &["openclaw"]
    } else {
        &["coding", "openclaw"]
    };
    {
        let mut stmt = conn
            .prepare(
                "SELECT 'memory:' || kind, memory_id, project, scope, text, last_confirmed_at \
                 FROM auto_memories WHERE status = 'active'",
            )
            .unwrap();
        let mut qrows = stmt.query([]).unwrap();
        while let Some(r) = qrows.next().unwrap() {
            let scope: String = r.get(3).unwrap();
            if !scopes.contains(&scope.as_str()) {
                continue;
            }
            let proj: Option<String> = r.get::<_, Option<String>>(2).unwrap().filter(|p| !p.is_empty());
            if let Some(wp) = project {
                if proj.as_deref() != Some(wp) {
                    continue;
                }
            }
            let text: String = r.get(4).unwrap();
            let rec: String = r.get::<_, Option<String>>(5).unwrap().unwrap_or_default();
            rows.push(Row {
                order: 0,
                recency_utc: parse_ts(&rec),
                recency_raw: rec,
                hit: SearchIndexHit {
                    kind: r.get(0).unwrap(),
                    reference: r.get(1).unwrap(),
                    project: proj,
                    text: text.clone(),
                },
                title: String::new(),
                summary_or_text: text,
            });
        }
    }
    {
        let mut stmt = conn
            .prepare(
                "SELECT source_key, project, scope, COALESCE(title, ''), summary, \
                 COALESCE(last_activity, '') FROM auto_sessions WHERE summary IS NOT NULL",
            )
            .unwrap();
        let mut qrows = stmt.query([]).unwrap();
        while let Some(r) = qrows.next().unwrap() {
            let scope: String = r.get(2).unwrap();
            if !scopes.contains(&scope.as_str()) {
                continue;
            }
            let proj: Option<String> = r.get::<_, Option<String>>(1).unwrap().filter(|p| !p.is_empty());
            if let Some(wp) = project {
                if proj.as_deref() != Some(wp) {
                    continue;
                }
            }
            let title: String = r.get(3).unwrap();
            let summary: String = r.get(4).unwrap();
            let rec: String = r.get(5).unwrap();
            rows.push(Row {
                order: 1,
                recency_utc: parse_ts(&rec),
                recency_raw: rec,
                hit: SearchIndexHit {
                    kind: "session".to_string(),
                    reference: r.get(0).unwrap(),
                    project: proj,
                    text: format!("{title}｜{summary}"),
                },
                title,
                summary_or_text: summary,
            });
        }
    }

    let total = rows.len();
    let mut freq = vec![0usize; tokens.len()];
    let mut cands = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        let mut hits = Vec::new();
        for (ti, tok) in tokens.iter().enumerate() {
            let ok = if tok.is_ascii() {
                row.summary_or_text.to_ascii_lowercase().contains(tok)
                    || (!row.title.is_empty() && row.title.to_ascii_lowercase().contains(tok))
            } else {
                row.summary_or_text.contains(tok.as_str())
                    || (!row.title.is_empty() && row.title.contains(tok.as_str()))
            };
            if ok {
                freq[ti] += 1;
                hits.push(ti);
            }
        }
        if !hits.is_empty() {
            cands.push((ri, hits));
        }
    }
    let known = freq.iter().filter(|&&f| f > 0).count();
    if known == 0 {
        return Vec::new();
    }
    let weights: Vec<f64> = freq
        .iter()
        .map(|&f| {
            if f > 0 {
                (1.0 + total as f64 / f as f64).ln()
            } else {
                0.0
            }
        })
        .collect();
    let needed = known.min(2);
    let mut scored = Vec::new();
    for (ri, hits) in cands {
        if hits.len() < needed {
            continue;
        }
        let score: f64 = hits.iter().map(|&ti| weights[ti]).sum();
        scored.push(((score * 1_000_000.0).round() as i64, ri));
    }
    scored.sort_by(|a, b| {
        let ra = &rows[a.1];
        let rb = &rows[b.1];
        b.0.cmp(&a.0)
            .then_with(|| ra.order.cmp(&rb.order))
            .then_with(|| match (ra.recency_utc, rb.recency_utc) {
                (Some(ta), Some(tb)) => tb.cmp(&ta),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => rb.recency_raw.cmp(&ra.recency_raw),
            })
            .then_with(|| a.1.cmp(&b.1))
    });
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (_, ri) in scored {
        let r = &rows[ri];
        if r.order != 0 && !seen.insert(r.hit.text.clone()) {
            continue;
        }
        out.push(r.hit.clone());
    }
    let top_len = limit.min(out.len());
    let top = out[..top_len].to_vec();
    let mem_in_top = top.iter().filter(|h| h.kind.starts_with("memory")).count();
    let wanted = (limit / 2).saturating_sub(mem_in_top);
    let extra: Vec<SearchIndexHit> = out[top_len..]
        .iter()
        .filter(|h| h.kind.starts_with("memory"))
        .take(wanted)
        .cloned()
        .collect();
    if extra.is_empty() {
        return top;
    }
    let sessions: Vec<&SearchIndexHit> =
        top.iter().filter(|h| !h.kind.starts_with("memory")).collect();
    let drop_from = sessions.len().saturating_sub(extra.len());
    let dropped: HashSet<String> = sessions[drop_from..]
        .iter()
        .map(|h| h.reference.clone())
        .collect();
    let mut res: Vec<SearchIndexHit> = top
        .into_iter()
        .filter(|h| !dropped.contains(&h.reference))
        .collect();
    res.extend(extra);
    res
}

#[test]
fn s2mi_exact_substring_cjk_parity_and_corruption_guards() {
    let tmp = TempDir::new().unwrap();
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(TEST_SCHEMA).unwrap();

    // Verify search_tokens parity.
    assert_eq!(search_tokens("my_hks_tool DB"), vec!["my_hks_tool", "db"]);
    assert_eq!(search_tokens("坑"), vec!["坑"]);
    assert_eq!(search_tokens("記憶系統"), vec!["記憶", "憶系", "系統"]);
    assert_eq!(search_tokens("SQLite 坑 記憶系統 sqlite"), vec!["sqlite", "坑", "記憶", "憶系", "系統"]);

    let memories = [
        ("m1", "/proj/a", "coding", "decision", "使用 my_hks_tool 處理向量檢索", "2026-05-01T10:00:00Z"),
        ("m2", "/proj/a", "openclaw", "pitfall", "掃描紀錄的坑：要先解壓 .zst", "2026-05-02T10:00:00+08:00"),
        ("m3", "/proj/b", "coding", "fact", "SQLite DB index accelerates count queries", "2026-05-03T10:00:00Z"),
        ("m4", "/proj/a", "openclaw", "preference", "偏好繁體中文記憶系統，HKS 與 DB 對齊", "2026-04-01T00:00:00Z"),
        ("m5", "/proj/a", "coding", "procedure", "Run cargo clippy and sqlite db migrate", "2026-05-04T00:00:00Z"),
        ("m6", "/proj/a", "coding", "fact", "retired should never appear in hks", "2026-05-05T00:00:00Z"),
    ];
    for (id, proj, scope, kind, text, ts) in memories {
        let status = if id == "m6" { "retired" } else { "active" };
        conn.execute(
            "INSERT INTO auto_memories VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, '[]')",
            params![id, proj, scope, kind, text, text.to_lowercase(), status, ts, ts, ts],
        ).unwrap();
    }

    let sessions = [
        ("codex:s1", "/proj/a", "coding", Some("my_hks_tool refactor"), "Optimize DB query speed with sqlite", Some("2026-05-10T10:00:00Z")),
        ("codex:s2", "/proj/a", "coding", Some("my_hks_tool refactor"), "Optimize DB query speed with sqlite", Some("2026-05-09T10:00:00Z")), // duplicate text!
        ("openclaw:s3", "/proj/a", "openclaw", Some("記憶系統調校"), "解決 OpenClaw 記憶系統與 HKS 同步的坑", Some("2026-05-08T10:00:00Z")),
        ("claude:s4", "/proj/b", "coding", Some("abc"), "def summary only", Some("2026-05-07T10:00:00Z")), // tests no match across `｜`
        ("claude:s5", "/proj/a", "coding", None, "Fallback raw timestamp session for db", None),
        ("claude:s6", "/proj/a", "openclaw", Some("session only"), "記憶系統測試", Some("2026-05-11T00:00:00Z")),
        ("claude:s7", "/proj/a", "openclaw", Some("session 2"), "記憶系統驗證", Some("2026-05-12T00:00:00Z")),
        ("claude:s8", "/proj/a", "openclaw", Some("session 3"), "記憶系統對照", Some("2026-05-13T00:00:00Z")),
        ("claude:s9", "/proj/a", "openclaw", Some("session 4"), "記憶系統基準", Some("2026-05-14T00:00:00Z")),
    ];
    for (sk, proj, scope, title, summary, ts) in sessions {
        conn.execute(
            "INSERT INTO auto_sessions VALUES (?, 'codex', ?, NULL, ?, ?, ?, ?, 'llm', 'd', 1, 1, ?, 't')",
            params![sk, sk, scope, proj, title, summary, ts],
        ).unwrap();
    }

    // Add a session with NULL summary (must be excluded).
    conn.execute(
        "INSERT INTO auto_sessions VALUES ('codex:nosum', 'codex', 'nosum', NULL, 'coding', '/proj/a', 'hks', NULL, NULL, 'd', 1, 0, NULL, 't')",
        [],
    ).unwrap();

    let info = build_search_index(&conn, tmp.path(), 7).unwrap();
    assert_eq!(info.memories, 5);
    assert_eq!(info.sessions, 9);
    assert_eq!(info.docs, 14);
    assert_eq!(info.search_rev, 7);
    assert_eq!(info.path, search_index_path(tmp.path()));

    let idx = MmapSearchIndex::open_if_fresh(&info.path, 7).expect("valid s2mi must open");
    assert!(idx.verify_integrity());
    assert!(MmapSearchIndex::open_if_fresh(&info.path, 6).is_none());

    let queries = [
        ("hks", None, false, 10),
        ("my_hks_tool", None, false, 10),
        ("db", None, false, 10),
        ("DB", Some("/proj/a"), false, 10),
        ("sqlite", None, false, 10),
        ("坑", None, false, 10),
        ("坑", None, true, 10),
        ("記憶系統", None, false, 4), // triggers memory reservation (limit/2)
        ("記憶系統", Some("/proj/a"), true, 4),
        ("HKS 記憶系統", None, false, 10),
        ("hks nonexistent_token_xyz", None, false, 10),
        ("nonexistent_token_xyz", None, false, 10),
        ("def", Some("/proj/b"), false, 10),
        ("cd", Some("/proj/b"), false, 10), // must NOT match across `abc｜def`
        ("zst", None, true, 10),
        ("db", Some("/unknown"), false, 10),
        ("   ", None, false, 10),
    ];

    for (q, proj, openclaw_only, limit) in queries {
        let got = idx.search_candidates(q, proj, openclaw_only, limit);
        let exp = reference_search(&conn, q, proj, openclaw_only, limit);
        assert_eq!(
            got, exp,
            "mismatch for query={q:?} project={proj:?} openclaw_only={openclaw_only} limit={limit}"
        );
    }

    // Specifically verify substring match `hks` inside `my_hks_tool`.
    let hks_hits = idx.search_candidates("hks", None, false, 10);
    assert!(hks_hits.iter().any(|h| h.reference == "m1"));
    assert!(hks_hits.iter().any(|h| h.reference == "codex:s1"));
    // Duplicate text session codex:s2 must be deduplicated away.
    assert!(!hks_hits.iter().any(|h| h.reference == "codex:s2"));
    // Retired memory m6 must never appear.
    assert!(!hks_hits.iter().any(|h| h.reference == "m6"));
    // Exact 1-char CJK.
    let pit_hits = idx.search_candidates("坑", None, false, 10);
    assert!(pit_hits.iter().any(|h| h.reference == "m2"));
    assert!(pit_hits.iter().any(|h| h.reference == "openclaw:s3"));
    // Memory reservation for 記憶系統 limit=4: at least 2 memories if >=2 match.
    let mem_res = idx.search_candidates("記憶系統", Some("/proj/a"), true, 4);
    assert!(mem_res.iter().filter(|h| h.kind.starts_with("memory")).count() >= 1);

    // Truncated & corrupt header files return None.
    let full_bytes = fs::read(&info.path).unwrap();
    let trunc_path = tmp.path().join("trunc.s2mi");
    fs::write(&trunc_path, &full_bytes[..full_bytes.len() - 1]).unwrap();
    assert!(MmapSearchIndex::open_if_fresh(&trunc_path, 7).is_none());

    let bad_path = tmp.path().join("bad.s2mi");
    fs::write(&bad_path, &full_bytes).unwrap();
    {
        let mut f = OpenOptions::new().write(true).open(&bad_path).unwrap();
        f.seek(SeekFrom::Start(12)).unwrap();
        f.write_all(&[0xFF]).unwrap();
    }
    assert!(MmapSearchIndex::open_if_fresh(&bad_path, 7).is_none());
}
