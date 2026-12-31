//! JSON views and operator mutations matching `src/session2memory/auto/console.py`
//! and `apps/mac/Sources/S2MConsole/Models.swift`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, params_from_iter, types::Value as SqlValue};
use s2m_core::models::path_to_posix;
use serde::Serialize;
use serde_json::{json, Value};

use crate::curate::{is_ephemeral_project, MAX_TEXT_CHARS, TRIVIAL_DIGEST_CHARS};
use crate::scope::{Reader, Scope};
use crate::secrets::scrub_secrets_default;
use crate::store::{
    memory_id_for, row_to_memory, row_to_session, AddMemoryInput, AutoStore, MemoryRow,
    SessionRow, ACTIVE, MEMORY_KINDS, SESSION_COLUMNS,
};
use crate::time::{is_older_than, now_iso};

pub const STATUSES: &[&str] = &["active", "superseded", "retired", "stale"];
pub const RESTORABLE: &[&str] = &["retired", "stale"];
pub const CURATE_MAX_AGE_DAYS: f64 = 21.0;
pub const UNFILED_ID: &str = "general";
pub const UNFILED_LABEL: &str = "待歸類";
pub const BY_HAND: &str = "(手動)";

/// Standard CLI envelope expected by `S2MConsole/Models.swift`.
#[derive(Debug, Clone, Serialize)]
pub struct Envelope<T: Serialize> {
    pub ok: bool,
    pub data: Option<T>,
    pub error: Option<String>,
}

pub fn ok_envelope(data: Value) -> Value {
    json!({
        "ok": true,
        "data": data,
    })
}

pub fn err_envelope(error: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "error": error.into(),
    })
}

fn load_topic_labels(store: &AutoStore) -> Result<HashMap<String, String>> {
    if !store.has_topics() {
        return Ok(HashMap::new());
    }
    let mut stmt = store
        .connection()
        .prepare("SELECT topic_id, scope, name, description FROM auto_topics")?;
    let rows = stmt.query_map([], |row| {
        let id: String = row.get(0)?;
        let scope: String = row.get(1)?;
        let name: String = row.get(2)?;
        let description: Option<String> = row.get(3)?;
        let label = if scope == "openclaw" {
            match description {
                Some(ref d) if !d.is_empty() => format!("{name} · {d}"),
                _ => name,
            }
        } else {
            name
        };
        Ok((id, label))
    })?;
    rows.collect::<rusqlite::Result<HashMap<_, _>>>()
        .map_err(Into::into)
}

fn topic_json_from_map(topic_id: Option<&str>, labels: &HashMap<String, String>) -> Value {
    if let Some(tid) = topic_id {
        if let Some(label) = labels.get(tid) {
            return json!({
                "id": tid,
                "label": label,
            });
        }
    }
    json!({
        "id": UNFILED_ID,
        "label": UNFILED_LABEL,
    })
}

fn memory_json_with_topics(row: &MemoryRow, labels: &HashMap<String, String>) -> Value {
    json!({
        "id": row.memory_id,
        "project": row.project,
        "scope": row.scope,
        "kind": row.kind,
        "text": row.text,
        "status": row.status,
        "created_at": row.created_at,
        "last_confirmed_at": row.last_confirmed_at,
        "supersedes_id": row.supersedes_id,
        "evidence": row.evidence,
        "topic": topic_json_from_map(row.topic_id.as_deref(), labels),
    })
}

fn memory_json(row: &MemoryRow, store: &AutoStore) -> Value {
    let label_opt = row.topic_id.as_deref().and_then(|tid| {
        store.get_topic(tid).ok().flatten().map(|topic| {
            let label = if topic.scope == "openclaw" {
                match topic.description {
                    Some(ref d) if !d.is_empty() => format!("{} · {d}", topic.name),
                    _ => topic.name.clone(),
                }
            } else {
                topic.name.clone()
            };
            (tid.to_string(), label)
        })
    });
    let topic = match label_opt {
        Some((id, label)) => json!({"id": id, "label": label}),
        None => json!({"id": UNFILED_ID, "label": UNFILED_LABEL}),
    };
    json!({
        "id": row.memory_id,
        "project": row.project,
        "scope": row.scope,
        "kind": row.kind,
        "text": row.text,
        "status": row.status,
        "created_at": row.created_at,
        "last_confirmed_at": row.last_confirmed_at,
        "supersedes_id": row.supersedes_id,
        "evidence": row.evidence,
        "topic": topic,
    })
}

fn session_json(row: &SessionRow, full: bool) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("key".to_string(), json!(row.source_key));
    obj.insert("tool".to_string(), json!(row.tool));
    obj.insert("session_id".to_string(), json!(row.session_id));
    obj.insert("agent".to_string(), json!(row.agent));
    obj.insert("scope".to_string(), json!(row.scope));
    obj.insert("project".to_string(), json!(row.project));
    obj.insert("title".to_string(), json!(row.title));
    obj.insert("summary".to_string(), json!(row.summary));
    obj.insert("summary_origin".to_string(), json!(row.summary_origin));
    obj.insert("last_activity".to_string(), json!(row.last_activity));
    obj.insert(
        "pending".to_string(),
        json!(row.digest_version > row.curated_version),
    );
    if full {
        obj.insert("digest".to_string(), json!(row.digest));
    }
    Value::Object(obj)
}

pub fn overview(store: &AutoStore, store_dir: &Path) -> Result<Value> {
    let last = store.last_run()?;
    let last_run = last.map(|(run_id, finished_at, report)| {
        json!({
            "run_id": run_id,
            "finished_at": finished_at,
            "report": report,
        })
    });
    Ok(json!({
        "store": path_to_posix(store_dir),
        "counts": store.counts()?,
        "last_run": last_run,
    }))
}

pub fn projects(store: &AutoStore) -> Result<Vec<Value>> {
    struct Entry {
        project: String,
        name: String,
        active: i64,
        superseded: i64,
        retired: i64,
        stale: i64,
        sessions: i64,
        sessions_pending: i64,
        last_activity: Option<String>,
    }

    let mut found: BTreeMap<String, Entry> = BTreeMap::new();
    fn get_entry<'a>(map: &'a mut BTreeMap<String, Entry>, proj: &str) -> &'a mut Entry {
        map.entry(proj.to_string()).or_insert_with(|| {
            let name = Path::new(proj)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| proj.to_string());
            Entry {
                project: proj.to_string(),
                name,
                active: 0,
                superseded: 0,
                retired: 0,
                stale: 0,
                sessions: 0,
                sessions_pending: 0,
                last_activity: None,
            }
        })
    }

    {
        let mut stmt = store
            .connection()
            .prepare("SELECT project, status, count(*) FROM auto_memories GROUP BY project, status")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (proj, status, count) = row?;
            let entry = get_entry(&mut found, &proj);
            match status.as_str() {
                "active" => entry.active = count,
                "superseded" => entry.superseded = count,
                "retired" => entry.retired = count,
                "stale" => entry.stale = count,
                _ => {}
            }
        }
    }
    {
        let mut stmt = store.connection().prepare(
            "SELECT project, count(*), sum(digest_version > curated_version), max(last_activity) \
             FROM auto_sessions WHERE project IS NOT NULL GROUP BY project",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (proj, count, pending, latest) = row?;
            let entry = get_entry(&mut found, &proj);
            entry.sessions = count;
            entry.sessions_pending = pending.unwrap_or(0);
            entry.last_activity = latest;
        }
    }

    let mut entries: Vec<Entry> = found.into_values().collect();
    entries.sort_by(|a, b| {
        b.last_activity
            .as_deref()
            .unwrap_or("")
            .cmp(a.last_activity.as_deref().unwrap_or(""))
            .then_with(|| b.project.cmp(&a.project))
    });

    Ok(entries
        .into_iter()
        .map(|e| {
            json!({
                "project": e.project,
                "name": e.name,
                "active": e.active,
                "superseded": e.superseded,
                "retired": e.retired,
                "stale": e.stale,
                "sessions": e.sessions,
                "sessions_pending": e.sessions_pending,
                "last_activity": e.last_activity,
            })
        })
        .collect())
}

pub fn memories(
    store: &AutoStore,
    project: Option<&str>,
    scope: Option<&str>,
    topic: Option<&str>,
    status: &str,
    limit: usize,
) -> Result<Vec<Value>> {
    if project.is_none() && scope.is_none() && topic.is_none() {
        return Err(anyhow!("memories needs --scope, --topic or --project"));
    }
    let mut sql = format!("SELECT {} FROM auto_memories WHERE 1=1", store.memory_columns());
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(t) = topic {
        if t == UNFILED_ID {
            sql.push_str(" AND topic_id IS NULL");
        } else {
            sql.push_str(" AND topic_id=?");
            args.push(SqlValue::Text(t.to_string()));
        }
    }
    if let Some(p) = project {
        sql.push_str(" AND project=?");
        args.push(SqlValue::Text(p.to_string()));
    }
    if let Some(s) = scope {
        sql.push_str(" AND scope=?");
        args.push(SqlValue::Text(s.to_string()));
    }
    if status != "all" {
        sql.push_str(" AND status=?");
        args.push(SqlValue::Text(status.to_string()));
    }
    sql.push_str(" ORDER BY last_confirmed_at DESC, memory_id LIMIT ?");
    args.push(SqlValue::Integer(limit as i64));

    let labels = load_topic_labels(store)?;
    let mut stmt = store.connection().prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), row_to_memory)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(memory_json_with_topics(&row?, &labels));
    }
    Ok(out)
}

pub fn memory(store: &AutoStore, memory_id: &str) -> Result<Option<Value>> {
    let Some(row) = store.get_memory(memory_id)? else {
        return Ok(None);
    };
    let replaced_by: Vec<String> = {
        let mut stmt = store.connection().prepare(
            "SELECT memory_id FROM auto_memories WHERE supersedes_id=? ORDER BY created_at",
        )?;
        let rows = stmt.query_map(params![memory_id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut ev_sessions = Vec::new();
    for key in &row.evidence {
        if let Some(s) = store.get_session(key)? {
            ev_sessions.push(session_json(&s, false));
        } else {
            let tool = key.split(':').next().unwrap_or(key.as_str());
            ev_sessions.push(json!({
                "key": key,
                "tool": tool,
                "title": Value::Null,
                "summary": Value::Null,
            }));
        }
    }
    let events: Vec<Value> = store
        .events(memory_id)?
        .into_iter()
        .map(|(op, detail, at)| json!({"op": op, "at": at, "detail": detail}))
        .collect();
    let mut val = memory_json(&row, store);
    if let Some(map) = val.as_object_mut() {
        map.insert("replaced_by".to_string(), json!(replaced_by));
        map.insert(
            "restorable".to_string(),
            json!(RESTORABLE.contains(&row.status.as_str())),
        );
        map.insert("events".to_string(), json!(events));
        map.insert("evidence_sessions".to_string(), json!(ev_sessions));
    }
    Ok(Some(val))
}

fn like_pattern(word: &str) -> String {
    let escaped = word
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

#[allow(clippy::too_many_arguments)]
pub fn sessions(
    store: &AutoStore,
    project: Option<&str>,
    tool: Option<&str>,
    scope: Option<&str>,
    query: Option<&str>,
    pending: bool,
    limit: usize,
    offset: usize,
) -> Result<Vec<Value>> {
    let mut sql = format!("SELECT {SESSION_COLUMNS} FROM auto_sessions WHERE 1=1");
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(p) = project {
        sql.push_str(" AND project=?");
        args.push(SqlValue::Text(p.to_string()));
    }
    if let Some(t) = tool {
        sql.push_str(" AND tool=?");
        args.push(SqlValue::Text(t.to_string()));
    }
    if let Some(s) = scope {
        sql.push_str(" AND scope=?");
        args.push(SqlValue::Text(s.to_string()));
    }
    if pending {
        sql.push_str(" AND digest_version > curated_version");
    }
    if let Some(q) = query {
        for word in q.split_whitespace() {
            sql.push_str(
                " AND (coalesce(title, '') || ' ' || coalesce(summary, '') || ' ' || source_key) \
                 LIKE ? ESCAPE '\\'",
            );
            args.push(SqlValue::Text(like_pattern(word)));
        }
    }
    sql.push_str(" ORDER BY last_activity DESC, source_key LIMIT ? OFFSET ?");
    args.push(SqlValue::Integer(limit as i64));
    args.push(SqlValue::Integer(offset as i64));

    let mut stmt = store.connection().prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), row_to_session)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(session_json(&row?, false));
    }
    Ok(out)
}

pub fn search(
    store: &AutoStore,
    query: &str,
    project: Option<&str>,
    scope: Option<&str>,
    status: &str,
    limit: usize,
) -> Result<Vec<Value>> {
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        return Err(anyhow!("search needs at least one word"));
    }
    let mut sql = format!("SELECT {} FROM auto_memories WHERE 1=1", store.memory_columns());
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(p) = project {
        sql.push_str(" AND project=?");
        args.push(SqlValue::Text(p.to_string()));
    }
    if let Some(s) = scope {
        sql.push_str(" AND scope=?");
        args.push(SqlValue::Text(s.to_string()));
    }
    if status != "all" {
        sql.push_str(" AND status=?");
        args.push(SqlValue::Text(status.to_string()));
    }
    for word in words {
        sql.push_str(" AND text LIKE ? ESCAPE '\\'");
        args.push(SqlValue::Text(like_pattern(word)));
    }
    sql.push_str(" ORDER BY last_confirmed_at DESC, memory_id LIMIT ?");
    args.push(SqlValue::Integer(limit as i64));

    let labels = load_topic_labels(store)?;
    let mut stmt = store.connection().prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), row_to_memory)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(memory_json_with_topics(&row?, &labels));
    }
    Ok(out)
}

pub fn curation_status(
    store: &AutoStore,
    row: &SessionRow,
    now: Option<DateTime<Utc>>,
) -> Result<(Vec<String>, bool, bool, Vec<String>)> {
    let mut blocked = Vec::new();
    if row.digest.as_deref().unwrap_or("").is_empty() {
        blocked.push("it has no digest to read".to_string());
    }
    match row.project {
        None => blocked.push("its workspace is unknown".to_string()),
        Some(ref p) if is_ephemeral_project(p) => {
            blocked.push("its workspace is a scratch, benchmark or deleted directory".to_string())
        }
        _ => {}
    }
    if let Some(ref d) = row.digest {
        if !d.is_empty()
            && row.summary_origin.as_deref() != Some("native")
            && d.chars().count() < TRIVIAL_DIGEST_CHARS
        {
            blocked.push("it is one short exchange, too little to distil".to_string());
        }
    }
    let waiting = row.digest_version > row.curated_version;
    let by_hand = store.curate_by_hand()?.contains(&row.source_key);
    let expires = waiting
        && blocked.is_empty()
        && !by_hand
        && is_older_than(
            row.last_activity.as_deref(),
            CURATE_MAX_AGE_DAYS,
            now.unwrap_or_else(Utc::now),
        );
    let mut notes = Vec::new();
    if expires {
        notes.push(format!(
            "It has waited more than {} days: a run with the default age limit drops it from the queue unread. Curate Anyway keeps it.",
            CURATE_MAX_AGE_DAYS as i64
        ));
    }
    if waiting && by_hand {
        notes.push("Sent back by hand: the run reads it whatever its age.".to_string());
    }
    if row.scope == "openclaw" {
        notes.push(
            "It belongs to OpenClaw agents; a run curates it only when started with that scope."
                .to_string(),
        );
    }
    Ok((blocked, expires, by_hand, notes))
}

pub fn session(store: &AutoStore, source_key: &str) -> Result<Option<Value>> {
    let Some(row) = store.get_session(source_key)? else {
        return Ok(None);
    };
    let sql = format!(
        "SELECT {} FROM auto_memories, json_each(evidence_json) \
         WHERE json_each.value=? ORDER BY last_confirmed_at DESC",
        store.memory_columns()
    );
    let labels = load_topic_labels(store)?;
    let fed: Vec<Value> = {
        let mut stmt = store.connection().prepare(&sql)?;
        let rows = stmt.query_map(params![source_key], row_to_memory)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(memory_json_with_topics(&r?, &labels));
        }
        out
    };
    let (blocked, expires, by_hand, notes) = curation_status(store, &row, None)?;
    let mut val = session_json(&row, true);
    if let Some(map) = val.as_object_mut() {
        map.insert("memories".to_string(), json!(fed));
        map.insert(
            "curation".to_string(),
            json!({
                "blocked": blocked,
                "expires": expires,
                "by_hand": by_hand,
                "notes": notes,
            }),
        );
    }
    Ok(Some(val))
}

pub fn runs(store: &AutoStore, limit: usize) -> Result<Vec<Value>> {
    let mut stmt = store.connection().prepare(
        "SELECT run_id, started_at, finished_at, report_json FROM auto_runs \
         ORDER BY started_at DESC LIMIT ?",
    )?;
    let rows = stmt.query_map(params![limit as i64], |row| {
        let run_id: String = row.get(0)?;
        let started_at: String = row.get(1)?;
        let finished_at: Option<String> = row.get(2)?;
        let report_json: Option<String> = row.get(3)?;
        let report = report_json
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!({}));
        Ok(json!({
            "run_id": run_id,
            "started_at": started_at,
            "finished_at": finished_at,
            "report": report,
        }))
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

pub fn retire(store: &AutoStore, memory_id: &str, reason: &str) -> Result<Value> {
    let row = store
        .get_memory(memory_id)?
        .ok_or_else(|| anyhow!("no memory {memory_id}"))?;
    if row.status != ACTIVE {
        return Err(anyhow!(
            "{memory_id} is {}; only an active memory can be retired",
            row.status
        ));
    }
    let full = format!("by hand: {reason}").trim().to_string();
    store.set_memory_status(memory_id, "retired", &full, None, &[])?;
    memory(store, memory_id)?.ok_or_else(|| anyhow!("memory {memory_id} disappeared"))
}

pub fn restore(store: &AutoStore, memory_id: &str, reason: &str) -> Result<Value> {
    let row = store
        .get_memory(memory_id)?
        .ok_or_else(|| anyhow!("no memory {memory_id}"))?;
    if !RESTORABLE.contains(&row.status.as_str()) {
        return Err(anyhow!(
            "{memory_id} is {}; only a retired or stale memory can be restored",
            row.status
        ));
    }
    let full = format!("by hand: {reason}").trim().to_string();
    store.restore_memory(memory_id, &full, None)?;
    memory(store, memory_id)?.ok_or_else(|| anyhow!("memory {memory_id} disappeared"))
}

fn tidy(text: &str) -> Result<String> {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() {
        return Err(anyhow!("the text is empty"));
    }
    let count = joined.chars().count();
    if count > MAX_TEXT_CHARS {
        return Err(anyhow!(
            "the text has {count} characters; a memory holds at most {MAX_TEXT_CHARS}"
        ));
    }
    Ok(joined)
}

pub fn edit(store: &AutoStore, memory_id: &str, text: &str, reason: &str) -> Result<Value> {
    let row = store
        .get_memory(memory_id)?
        .ok_or_else(|| anyhow!("no memory {memory_id}"))?;
    if row.status != ACTIVE {
        return Err(anyhow!(
            "{memory_id} is {}; only an active memory can be edited",
            row.status
        ));
    }
    let cleaned = tidy(text)?;
    let scrubbed = scrub_secrets_default(&cleaned);
    let candidate_id = memory_id_for(&row.project, &row.kind, &scrubbed);
    if let Some(taken) = store.get_memory(&candidate_id)? {
        if taken.memory_id == memory_id {
            return Err(anyhow!("the text did not change"));
        }
        return Err(anyhow!(
            "{} ({}) already says this",
            taken.memory_id,
            taken.status
        ));
    }
    let scope = if row.scope == "openclaw" {
        Scope::Openclaw
    } else {
        Scope::Coding
    };
    let (new_id, _) = store.add_memory(&AddMemoryInput {
        project: &row.project,
        scope,
        kind: &row.kind,
        text: &cleaned,
        evidence: &row.evidence,
        run_id: None,
        supersedes_id: Some(memory_id),
        now: None,
        topic_id: row.topic_id.as_deref(),
    })?;
    let supersede_reason = format!("by hand: {reason}（改寫為 {new_id}）")
        .trim()
        .to_string();
    store.set_memory_status(memory_id, "superseded", &supersede_reason, None, &[])?;
    let edit_reason = format!("by hand: {reason}").trim().to_string();
    store.record_event(
        &new_id,
        "edit",
        &json!({"reason": edit_reason, "from": memory_id}),
        None,
    )?;
    memory(store, &new_id)?.ok_or_else(|| anyhow!("memory {new_id} disappeared"))
}

fn scope_of_project(store: &AutoStore, project: &str) -> Result<Scope> {
    let mut stmt = store
        .connection()
        .prepare("SELECT DISTINCT scope FROM auto_sessions WHERE project=?")?;
    let rows = stmt.query_map(params![project], |r| r.get::<_, String>(0))?;
    let mut scopes = BTreeSet::new();
    for r in rows {
        scopes.insert(r?);
    }
    if scopes.len() == 1 && scopes.contains("openclaw") {
        Ok(Scope::Openclaw)
    } else {
        Ok(Scope::Coding)
    }
}

pub fn add(
    store: &AutoStore,
    project: Option<&str>,
    kind: &str,
    text: &str,
    reason: &str,
    topic: Option<&str>,
) -> Result<Value> {
    if !MEMORY_KINDS.contains(&kind) {
        return Err(anyhow!(
            "unknown kind {kind}; choose from {}",
            MEMORY_KINDS.join(", ")
        ));
    }
    let filed = match topic {
        Some(tid) => Some(
            store
                .get_topic(tid)?
                .ok_or_else(|| anyhow!("no topic {tid}"))?,
        ),
        None => None,
    };
    let proj = match project.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => p,
        None if filed.is_some() => BY_HAND,
        None => return Err(anyhow!("a memory needs a topic")),
    };
    let cleaned = tidy(text)?;
    let scrubbed = scrub_secrets_default(&cleaned);
    let candidate_id = memory_id_for(proj, kind, &scrubbed);
    if let Some(taken) = store.get_memory(&candidate_id)? {
        return Err(anyhow!(
            "{} ({}) already says this",
            taken.memory_id,
            taken.status
        ));
    }
    let scope = match filed {
        Some(ref t) if t.scope == "openclaw" => Scope::Openclaw,
        Some(_) => Scope::Coding,
        None => scope_of_project(store, proj)?,
    };
    let before: BTreeSet<String> = match topic {
        Some(tid) => store
            .memories(
                None,
                Some(ACTIVE),
                Reader::Coding,
                5000,
                Some(&[tid.to_string()]),
            )?
            .into_iter()
            .map(|m| m.memory_id)
            .collect(),
        None => BTreeSet::new(),
    };
    let (memory_id, _) = store.add_memory(&AddMemoryInput {
        project: proj,
        scope,
        kind,
        text: &cleaned,
        evidence: &[],
        run_id: None,
        supersedes_id: None,
        now: None,
        topic_id: topic,
    })?;
    if before.contains(&memory_id) {
        return Err(anyhow!("{memory_id} (active) already says this"));
    }
    let note_reason = format!("by hand: {reason}").trim().to_string();
    store.record_event(&memory_id, "note", &json!({"reason": note_reason}), None)?;
    memory(store, &memory_id)?.ok_or_else(|| anyhow!("memory {memory_id} disappeared"))
}

pub fn topics(store: &AutoStore, scope: Option<&str>) -> Result<Vec<Value>> {
    Ok(store
        .topics(Reader::Coding, scope)?
        .into_iter()
        .map(|row| {
            json!({
                "id": row.topic_id,
                "scope": row.scope,
                "name": row.name,
                "description": row.description,
                "active": row.active,
                "last_confirmed_at": row.last_confirmed_at,
            })
        })
        .collect())
}

fn one_topic(store: &AutoStore, topic_id: &str) -> Result<Value> {
    topics(store, None)?
        .into_iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(topic_id))
        .ok_or_else(|| anyhow!("no topic {topic_id}"))
}

pub fn topic_add(
    store: &AutoStore,
    name: &str,
    scope: &str,
    description: Option<&str>,
) -> Result<Value> {
    let sc = match scope {
        "coding" => Scope::Coding,
        "openclaw" => Scope::Openclaw,
        other => return Err(anyhow!("unknown scope {other}")),
    };
    if store.topic_named(name, sc)?.is_some() {
        return Err(anyhow!("there is already a topic with this name"));
    }
    let tid = store.ensure_topic(name, sc, description)?;
    one_topic(store, &tid)
}

pub fn topic_edit(
    store: &AutoStore,
    topic_id: &str,
    name: Option<&str>,
    description: Option<&str>,
) -> Result<Value> {
    store.update_topic(topic_id, name, description)?;
    one_topic(store, topic_id)
}

pub fn topic_merge(store: &AutoStore, source: &str, target: &str, reason: &str) -> Result<Value> {
    let full = format!("by hand: {reason}").trim().to_string();
    let moved = store.merge_topic(source, target, &full)?;
    let mut val = one_topic(store, target)?;
    if let Some(map) = val.as_object_mut() {
        map.insert("moved".to_string(), json!(moved));
    }
    Ok(val)
}

pub fn move_memory(store: &AutoStore, memory_id: &str, topic_id: &str, reason: &str) -> Result<Value> {
    let row = store
        .get_memory(memory_id)?
        .ok_or_else(|| anyhow!("no memory {memory_id}"))?;
    let target = store
        .get_topic(topic_id)?
        .ok_or_else(|| anyhow!("no topic {topic_id}"))?;
    if (row.scope == "openclaw") != (target.scope == "openclaw") {
        return Err(anyhow!(
            "coding memory and OpenClaw agents' memory are kept apart"
        ));
    }
    if row.topic_id.as_deref() == Some(topic_id) {
        return Err(anyhow!("it is already filed there"));
    }
    let full = format!("by hand: {reason}").trim().to_string();
    store.set_memory_topic(memory_id, Some(topic_id), &full, None)?;
    memory(store, memory_id)?.ok_or_else(|| anyhow!("memory {memory_id} disappeared"))
}

fn set_curated(store: &AutoStore, source_key: &str, pending: bool) -> Result<Value> {
    let row = store
        .get_session(source_key)?
        .ok_or_else(|| anyhow!("no session {source_key}"))?;
    if pending {
        let (blocked, _, _, _) = curation_status(store, &row, None)?;
        if !blocked.is_empty() {
            return Err(anyhow!(
                "{source_key} would not be curated: {}",
                blocked.join("; ")
            ));
        }
    }
    let version = if pending && row.digest_version > row.curated_version {
        row.curated_version
    } else if pending {
        row.digest_version - 1
    } else {
        row.digest_version
    };
    store.connection().execute(
        "UPDATE auto_sessions SET curated_version=?, updated_at=? WHERE source_key=?",
        params![version, now_iso(None), source_key],
    )?;
    let mut by_hand = store.curate_by_hand()?;
    if pending {
        by_hand.insert(source_key.to_string());
    } else {
        by_hand.remove(source_key);
    }
    store.set_curate_by_hand(&by_hand)?;
    session(store, source_key)?.ok_or_else(|| anyhow!("session {source_key} disappeared"))
}

pub fn requeue(store: &AutoStore, source_key: &str) -> Result<Value> {
    set_curated(store, source_key, true)
}

pub fn skip(store: &AutoStore, source_key: &str) -> Result<Value> {
    set_curated(store, source_key, false)
}
