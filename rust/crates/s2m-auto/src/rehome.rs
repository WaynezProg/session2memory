//! Give back to OpenClaw agents what was mistakenly registered as coding work
//! from `plugin-state/<plugin>/sessions` folders.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::params;
use s2m_core::models::path_to_posix;
use serde::{Deserialize, Serialize};

use crate::scope::{plugin_session_owner, within};
use crate::store::AutoStore;
use crate::time::now_iso;

pub const REASON: &str = "from an OpenClaw agent's plugin sessions";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RehomeReport {
    pub sessions_moved: usize,
    pub sessions_without_owner: usize,
    pub memories_handed_over: usize,
    pub memories_refiled: usize,
    pub memories_kept_coding: usize,
    pub topics_emptied: usize,
    pub by_agent: BTreeMap<String, usize>,
}

fn plugin_folders(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter(|root| {
            root.file_name().is_some_and(|n| n == "sessions")
                && root
                    .parent()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .is_some_and(|n| n == "plugin-state")
        })
        .cloned()
        .collect()
}

pub fn rehome(store: &AutoStore, roots: &[PathBuf], dry_run: bool) -> Result<RehomeReport> {
    let mut report = RehomeReport::default();
    let folders = plugin_folders(roots);
    if folders.is_empty() {
        return Ok(report);
    }

    let mut owners: HashMap<String, Option<PathBuf>> = HashMap::new();
    let mut owner_of = |project: &str| -> Option<PathBuf> {
        if let Some(cached) = owners.get(project) {
            return cached.clone();
        }
        let resolved = plugin_session_owner(Path::new(project), roots);
        owners.insert(project.to_string(), resolved.clone());
        resolved
    };

    let sessions: Vec<(String, String, String)> = {
        let mut stmt = store.connection().prepare(
            "SELECT source_key, project, scope FROM auto_sessions WHERE project IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, proj, _)| within(Path::new(proj), &folders))
            .collect()
    };

    let plugin_keys: HashSet<String> = sessions.iter().map(|(k, _, _)| k.clone()).collect();
    let session_scope: HashMap<String, String> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT source_key, scope FROM auto_sessions")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()?
    };

    let home_of: HashMap<String, Option<PathBuf>> = sessions
        .iter()
        .map(|(k, proj, _)| (k.clone(), owner_of(proj)))
        .collect();

    let memory_rows: Vec<(String, String, String, Option<String>)> = {
        let mut stmt = store.connection().prepare(
            "SELECT memory_id, project, evidence_json, topic_id FROM auto_memories WHERE scope='coding'",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut emptied: HashSet<String> = HashSet::new();
    for (memory_id, project, evidence_json, topic_id) in memory_rows {
        let evidence: Vec<String> = serde_json::from_str(&evidence_json).unwrap_or_default();
        let from_plugin: Vec<&String> = evidence
            .iter()
            .filter(|k| plugin_keys.contains(*k))
            .collect();
        if from_plugin.is_empty() && !within(Path::new(&project), &folders) {
            continue;
        }
        let others = evidence.iter().any(|k| {
            !plugin_keys.contains(k)
                && session_scope.get(k).map(String::as_str) != Some("openclaw")
        });
        if others || from_plugin.is_empty() {
            report.memories_kept_coding += 1;
            continue;
        }
        let homes: Vec<&PathBuf> = from_plugin
            .iter()
            .filter_map(|k| home_of.get(*k).and_then(Option::as_ref))
            .collect();
        let home: Option<PathBuf> = if homes.is_empty() {
            owner_of(&project)
        } else {
            let mut counts: HashMap<&PathBuf, usize> = HashMap::new();
            for h in &homes {
                *counts.entry(*h).or_insert(0) += 1;
            }
            let mut best = homes[0];
            let mut best_count = counts[best];
            for h in &homes {
                let c = counts[*h];
                if c > best_count {
                    best = *h;
                    best_count = c;
                }
            }
            Some(best.clone())
        };
        report.memories_handed_over += 1;
        if let Some(ref h) = home {
            let name = h
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            *report.by_agent.entry(name).or_insert(0) += 1;
        }
        if dry_run {
            continue;
        }
        let agent_topic = match home {
            Some(ref h) => store.agent_topic(&path_to_posix(h), &[])?,
            None => None,
        };
        let before = store.get_memory(&memory_id)?;
        store.hand_to_agent(&memory_id, agent_topic.as_deref(), REASON, None)?;
        let after = store.get_memory(&memory_id)?;
        if let (Some(b), Some(a)) = (before, after) {
            if b.topic_id != a.topic_id {
                report.memories_refiled += 1;
                if let Some(tid) = topic_id {
                    emptied.insert(tid);
                }
            }
        }
    }

    for (key, _project, scope) in sessions {
        let home = home_of.get(&key).and_then(Option::as_ref);
        if home.is_none() {
            report.sessions_without_owner += 1;
        }
        if scope == "openclaw" && home.is_none() {
            continue;
        }
        report.sessions_moved += 1;
        if dry_run {
            continue;
        }
        let home_posix = home.map(|h| path_to_posix(h));
        store.connection().execute(
            "UPDATE auto_sessions SET scope='openclaw', project=COALESCE(?, project), \
             updated_at=? WHERE source_key=?",
            params![home_posix, now_iso(None), key],
        )?;
    }

    if !dry_run {
        for tid in emptied {
            if store.drop_empty_topic(&tid)? {
                report.topics_emptied += 1;
            }
        }
    }

    Ok(report)
}
