//! SQLite trigger-maintained O(1) counters and revision clocks for `auto_sessions`,
//! `auto_memories`, and `auto_vectors`, plus the exact-predicate pending index.
//!
//! Note on `INSERT OR REPLACE`: SQLite suppresses `AFTER DELETE` triggers during
//! `REPLACE` conflict resolution unless `PRAGMA recursive_triggers = ON` is active
//! on the writing connection. We intentionally do not install a `BEFORE INSERT`
//! decrement trigger because SQLite also fires `BEFORE INSERT` on `ON CONFLICT DO UPDATE`
//! and `INSERT OR IGNORE`, which would under-count. All standard `INSERT`, `UPDATE`,
//! `DELETE`, `INSERT ... ON CONFLICT DO UPDATE`, `INSERT OR IGNORE`, and
//! `INSERT OR REPLACE` (with `recursive_triggers = ON`) remain exact.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

pub const AUTO_STATS_TABLE_SQL: &str =
    "CREATE TABLE IF NOT EXISTS auto_stats (key TEXT PRIMARY KEY, val INTEGER NOT NULL);";

pub const PENDING_V2_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_auto_sessions_pending_v2 \
     ON auto_sessions (last_activity DESC, source_key) \
     WHERE digest_version > curated_version AND digest IS NOT NULL AND digest != '' AND project IS NOT NULL;";

/// The 7 count keys maintained in `auto_stats`.
pub const STATS_KEYS: &[&str] = &[
    "sessions_total",
    "sessions_with_summary",
    "sessions_pending",
    "memories_active",
    "memories_superseded",
    "memories_retired",
    "memories_stale",
];

pub const VECTORS_REV_KEY: &str = "vectors_rev";
pub const SEARCH_REV_KEY: &str = "search_rev";

const DROP_TRIGGERS_SQL: &str = r#"
DROP TRIGGER IF EXISTS trg_auto_stats_sess_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_sess_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_sess_del;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_del;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_del;
"#;

const SESSION_TRIGGERS_SQL: &str = r#"
CREATE TRIGGER trg_auto_stats_sess_ins AFTER INSERT ON auto_sessions
BEGIN
    UPDATE auto_stats SET val = val + 1 WHERE key = 'sessions_total';
    UPDATE auto_stats SET val = val + 1
        WHERE key = 'sessions_with_summary' AND NEW.summary IS NOT NULL;
    UPDATE auto_stats SET val = val + 1
        WHERE key = 'sessions_pending'
          AND NEW.digest_version > NEW.curated_version
          AND NEW.digest IS NOT NULL AND NEW.digest != '' AND NEW.project IS NOT NULL;
    INSERT INTO auto_stats (key, val) VALUES ('search_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;

CREATE TRIGGER trg_auto_stats_sess_upd AFTER UPDATE ON auto_sessions
BEGIN
    UPDATE auto_stats
        SET val = val + (CASE WHEN NEW.summary IS NOT NULL THEN 1 ELSE 0 END)
                      - (CASE WHEN OLD.summary IS NOT NULL THEN 1 ELSE 0 END)
        WHERE key = 'sessions_with_summary'
          AND (NEW.summary IS NOT NULL) != (OLD.summary IS NOT NULL);
    UPDATE auto_stats
        SET val = val + (CASE WHEN NEW.digest_version > NEW.curated_version
                               AND NEW.digest IS NOT NULL AND NEW.digest != ''
                               AND NEW.project IS NOT NULL THEN 1 ELSE 0 END)
                      - (CASE WHEN OLD.digest_version > OLD.curated_version
                               AND OLD.digest IS NOT NULL AND OLD.digest != ''
                               AND OLD.project IS NOT NULL THEN 1 ELSE 0 END)
        WHERE key = 'sessions_pending'
          AND (CASE WHEN NEW.digest_version > NEW.curated_version
                     AND NEW.digest IS NOT NULL AND NEW.digest != ''
                     AND NEW.project IS NOT NULL THEN 1 ELSE 0 END)
           != (CASE WHEN OLD.digest_version > OLD.curated_version
                     AND OLD.digest IS NOT NULL AND OLD.digest != ''
                     AND OLD.project IS NOT NULL THEN 1 ELSE 0 END);
    INSERT INTO auto_stats (key, val) VALUES ('search_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;

CREATE TRIGGER trg_auto_stats_sess_del AFTER DELETE ON auto_sessions
BEGIN
    UPDATE auto_stats SET val = val - 1 WHERE key = 'sessions_total';
    UPDATE auto_stats SET val = val - 1
        WHERE key = 'sessions_with_summary' AND OLD.summary IS NOT NULL;
    UPDATE auto_stats SET val = val - 1
        WHERE key = 'sessions_pending'
          AND OLD.digest_version > OLD.curated_version
          AND OLD.digest IS NOT NULL AND OLD.digest != '' AND OLD.project IS NOT NULL;
    INSERT INTO auto_stats (key, val) VALUES ('search_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;
"#;

const MEMORY_TRIGGERS_SQL: &str = r#"
CREATE TRIGGER trg_auto_stats_mem_ins AFTER INSERT ON auto_memories
BEGIN
    UPDATE auto_stats SET val = val + 1 WHERE key = 'memories_active' AND NEW.status = 'active';
    UPDATE auto_stats SET val = val + 1 WHERE key = 'memories_superseded' AND NEW.status = 'superseded';
    UPDATE auto_stats SET val = val + 1 WHERE key = 'memories_retired' AND NEW.status = 'retired';
    UPDATE auto_stats SET val = val + 1 WHERE key = 'memories_stale' AND NEW.status = 'stale';
    INSERT INTO auto_stats (key, val) VALUES ('search_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;

CREATE TRIGGER trg_auto_stats_mem_upd AFTER UPDATE ON auto_memories
BEGIN
    UPDATE auto_stats
        SET val = val + (CASE WHEN NEW.status = 'active' THEN 1 ELSE 0 END)
                      - (CASE WHEN OLD.status = 'active' THEN 1 ELSE 0 END)
        WHERE key = 'memories_active' AND NEW.status != OLD.status
          AND (NEW.status = 'active' OR OLD.status = 'active');
    UPDATE auto_stats
        SET val = val + (CASE WHEN NEW.status = 'superseded' THEN 1 ELSE 0 END)
                      - (CASE WHEN OLD.status = 'superseded' THEN 1 ELSE 0 END)
        WHERE key = 'memories_superseded' AND NEW.status != OLD.status
          AND (NEW.status = 'superseded' OR OLD.status = 'superseded');
    UPDATE auto_stats
        SET val = val + (CASE WHEN NEW.status = 'retired' THEN 1 ELSE 0 END)
                      - (CASE WHEN OLD.status = 'retired' THEN 1 ELSE 0 END)
        WHERE key = 'memories_retired' AND NEW.status != OLD.status
          AND (NEW.status = 'retired' OR OLD.status = 'retired');
    UPDATE auto_stats
        SET val = val + (CASE WHEN NEW.status = 'stale' THEN 1 ELSE 0 END)
                      - (CASE WHEN OLD.status = 'stale' THEN 1 ELSE 0 END)
        WHERE key = 'memories_stale' AND NEW.status != OLD.status
          AND (NEW.status = 'stale' OR OLD.status = 'stale');
    INSERT INTO auto_stats (key, val) VALUES ('search_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;

CREATE TRIGGER trg_auto_stats_mem_del AFTER DELETE ON auto_memories
BEGIN
    UPDATE auto_stats SET val = val - 1 WHERE key = 'memories_active' AND OLD.status = 'active';
    UPDATE auto_stats SET val = val - 1 WHERE key = 'memories_superseded' AND OLD.status = 'superseded';
    UPDATE auto_stats SET val = val - 1 WHERE key = 'memories_retired' AND OLD.status = 'retired';
    UPDATE auto_stats SET val = val - 1 WHERE key = 'memories_stale' AND OLD.status = 'stale';
    INSERT INTO auto_stats (key, val) VALUES ('search_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;
"#;

const VECTOR_TRIGGERS_SQL: &str = r#"
CREATE TRIGGER trg_auto_stats_vec_ins AFTER INSERT ON auto_vectors
BEGIN
    INSERT INTO auto_stats (key, val) VALUES ('vectors_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;

CREATE TRIGGER trg_auto_stats_vec_upd AFTER UPDATE ON auto_vectors
BEGIN
    INSERT INTO auto_stats (key, val) VALUES ('vectors_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;

CREATE TRIGGER trg_auto_stats_vec_del AFTER DELETE ON auto_vectors
BEGIN
    INSERT INTO auto_stats (key, val) VALUES ('vectors_rev', 1)
        ON CONFLICT(key) DO UPDATE SET val = val + 1;
END;
"#;

const DROP_STATS_ALL_SQL: &str = r#"
DROP TRIGGER IF EXISTS trg_auto_stats_sess_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_sess_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_sess_del;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_del;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_del;
DROP TABLE IF EXISTS auto_stats;
DROP INDEX IF EXISTS idx_auto_sessions_pending_v2;
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub sessions_total: i64,
    pub sessions_with_summary: i64,
    pub sessions_pending: i64,
    pub memories_active: i64,
    pub memories_superseded: i64,
    pub memories_retired: i64,
    pub memories_stale: i64,
    pub vectors_rev: i64,
    pub search_rev: i64,
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=? LIMIT 1",
            params![name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn query_count(conn: &Connection, sql: &str) -> Result<i64> {
    conn.query_row(sql, [], |row| row.get(0))
        .with_context(|| format!("query count: {sql}"))
}

fn read_existing_val(conn: &Connection, key: &str) -> i64 {
    conn.query_row(
        "SELECT val FROM auto_stats WHERE key=?",
        params![key],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or(0)
}

/// Atomically drop old triggers, ensure `auto_stats` and `idx_auto_sessions_pending_v2`,
/// recompute all 7 exact counters, increment `vectors_rev` and `search_rev` monotonically,
/// and install the maintenance triggers.
pub fn install_and_rebuild_stats(conn: &Connection) -> Result<StatsSnapshot> {
    let tx = conn
        .unchecked_transaction()
        .context("begin auto_stats rebuild transaction")?;

    tx.execute_batch(DROP_TRIGGERS_SQL)
        .context("drop old auto_stats triggers")?;
    tx.execute_batch(AUTO_STATS_TABLE_SQL)
        .context("create auto_stats table")?;
    tx.execute_batch(PENDING_V2_INDEX_SQL)
        .context("create idx_auto_sessions_pending_v2")?;

    let prev_vectors_rev = read_existing_val(&tx, VECTORS_REV_KEY);
    let prev_search_rev = read_existing_val(&tx, SEARCH_REV_KEY);
    let vectors_rev = prev_vectors_rev.saturating_add(1);
    let search_rev = prev_search_rev.saturating_add(1);

    let sessions_total = query_count(&tx, "SELECT count(*) FROM auto_sessions")?;
    let sessions_with_summary = query_count(
        &tx,
        "SELECT count(*) FROM auto_sessions WHERE summary IS NOT NULL",
    )?;
    let sessions_pending = query_count(
        &tx,
        "SELECT count(*) FROM auto_sessions \
         WHERE digest_version > curated_version \
           AND digest IS NOT NULL AND digest != '' AND project IS NOT NULL",
    )?;
    let memories_active = query_count(
        &tx,
        "SELECT count(*) FROM auto_memories WHERE status = 'active'",
    )?;
    let memories_superseded = query_count(
        &tx,
        "SELECT count(*) FROM auto_memories WHERE status = 'superseded'",
    )?;
    let memories_retired = query_count(
        &tx,
        "SELECT count(*) FROM auto_memories WHERE status = 'retired'",
    )?;
    let memories_stale = query_count(
        &tx,
        "SELECT count(*) FROM auto_memories WHERE status = 'stale'",
    )?;

    let seeds = [
        ("sessions_total", sessions_total),
        ("sessions_with_summary", sessions_with_summary),
        ("sessions_pending", sessions_pending),
        ("memories_active", memories_active),
        ("memories_superseded", memories_superseded),
        ("memories_retired", memories_retired),
        ("memories_stale", memories_stale),
        (VECTORS_REV_KEY, vectors_rev),
        (SEARCH_REV_KEY, search_rev),
    ];
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO auto_stats (key, val) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET val = excluded.val",
            )
            .context("prepare auto_stats seed")?;
        for (k, v) in seeds {
            stmt.execute(params![k, v])
                .with_context(|| format!("seed auto_stats key {k}"))?;
        }
    }

    tx.execute_batch(SESSION_TRIGGERS_SQL)
        .context("install auto_sessions stats triggers")?;
    tx.execute_batch(MEMORY_TRIGGERS_SQL)
        .context("install auto_memories stats triggers")?;
    if table_exists(&tx, "auto_vectors")? {
        tx.execute_batch(VECTOR_TRIGGERS_SQL)
            .context("install auto_vectors stats triggers")?;
    }

    tx.commit().context("commit auto_stats rebuild")?;

    Ok(StatsSnapshot {
        sessions_total,
        sessions_with_summary,
        sessions_pending,
        memories_active,
        memories_superseded,
        memories_retired,
        memories_stale,
        vectors_rev,
        search_rev,
    })
}

/// Read all 7 counts in O(1) from `auto_stats`.
/// Returns `Ok(None)` if `auto_stats` does not exist or any of the 7 keys is missing.
pub fn read_fast_counts(conn: &Connection) -> Result<Option<BTreeMap<String, i64>>> {
    let mut stmt = match conn.prepare(
        "SELECT key, val FROM auto_stats WHERE key IN (\
         'sessions_total', 'sessions_with_summary', 'sessions_pending', \
         'memories_active', 'memories_superseded', 'memories_retired', 'memories_stale')",
    ) {
        Ok(s) => s,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
            if msg.contains("no such table") =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };

    let mut raw: BTreeMap<String, i64> = BTreeMap::new();
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (k, v) = row?;
        raw.insert(k, v);
    }

    if !STATS_KEYS.iter().all(|k| raw.contains_key(*k)) {
        return Ok(None);
    }

    let mut out = BTreeMap::new();
    for (src, dst) in [
        ("sessions_total", "sessions"),
        ("sessions_with_summary", "sessions_with_summary"),
        ("sessions_pending", "sessions_pending"),
        ("memories_active", "memories_active"),
        ("memories_superseded", "memories_superseded"),
        ("memories_retired", "memories_retired"),
        ("memories_stale", "memories_stale"),
    ] {
        if let Some(&val) = raw.get(src) {
            out.insert(dst.to_string(), val);
        } else {
            return Ok(None);
        }
    }
    Ok(Some(out))
}

/// O(1) primary-key lookup for a revision clock (`"vectors_rev"` or `"search_rev"`).
/// Returns `Ok(None)` if `auto_stats` does not exist or the key is absent.
pub fn read_rev(conn: &Connection, rev_key: &str) -> Result<Option<i64>> {
    match conn.query_row(
        "SELECT val FROM auto_stats WHERE key = ?",
        params![rev_key],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
            if msg.contains("no such table") =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// Clean rollback DDL dropping all triggers, `auto_stats`, and `idx_auto_sessions_pending_v2`.
pub fn drop_stats_sql() -> &'static str {
    DROP_STATS_ALL_SQL
}
