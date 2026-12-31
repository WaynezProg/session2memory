//! Source registry: stable session identity, source versions, and location manifest.
//!
//! Mirrors Python's `src/session2memory/state/sources.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use s2m_core::models::{path_to_posix, SessionMessage, SessionReader, SessionRecord, SourceHome};
use thiserror::Error;

use crate::timestamps::{file_size_and_mtime_ns, now_utc_iso};

#[derive(Debug, Error)]
pub enum SourceRegistryError {
    #[error("{0}")]
    Value(String),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationReason {
    FirstSeen,
    Unchanged,
    Alias,
    Append,
    Rewrite,
    OlderCopy,
}

impl ObservationReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ObservationReason::FirstSeen => "first-seen",
            ObservationReason::Unchanged => "unchanged",
            ObservationReason::Alias => "alias",
            ObservationReason::Append => "append",
            ObservationReason::Rewrite => "rewrite",
            ObservationReason::OlderCopy => "older-copy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceObservation {
    pub source_key: String,
    pub version_no: i64,
    pub reason: ObservationReason,
    pub new_locators: BTreeSet<String>,
}

impl SourceObservation {
    pub fn has_new_content(&self) -> bool {
        matches!(
            self.reason,
            ObservationReason::FirstSeen | ObservationReason::Append | ObservationReason::Rewrite
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLocation {
    pub source_key: String,
    pub path: PathBuf,
    pub home_id: Option<String>,
    pub encoding: String,
    pub state: String,
    pub content_digest: String,
    pub version_no: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEvidence {
    pub ok: bool,
    pub source_key: Option<String>,
    pub locator: Option<String>,
    pub path: Option<PathBuf>,
    pub text: Option<String>,
    pub error: Option<String>,
}

impl ResolvedEvidence {
    fn fail(source_key: Option<String>, locator: Option<String>, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            source_key,
            locator,
            path: None,
            text: None,
            error: Some(error.into()),
        }
    }
}

fn encoding_for(path: &Path) -> &'static str {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.ends_with(".zst") || name.ends_with(".zstd") {
        return "zstd";
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some("sqlite") | Some("db") => "sqlite",
        _ => "plain",
    }
}

/// Native locator when the adapter provides one, physical line number otherwise.
pub fn message_locator(message: &SessionMessage) -> String {
    match &message.locator {
        Some(loc) if !loc.is_empty() => loc.clone(),
        _ => format!("line:{}", message.index),
    }
}

pub struct SourceRegistry<'conn> {
    conn: &'conn Connection,
}

impl<'conn> SourceRegistry<'conn> {
    pub fn new(conn: &'conn Connection) -> Self {
        Self { conn }
    }

    // ---- homes ---------------------------------------------------------------

    pub fn register_home(&self, home: &SourceHome) -> Result<(), SourceRegistryError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO source_homes (home_id, tool, agent, root) VALUES (?, ?, ?, ?)",
            params![
                home.home_id,
                home.tool,
                home.agent,
                path_to_posix(&home.root)
            ],
        )?;
        Ok(())
    }

    pub fn list_homes(&self) -> Result<Vec<SourceHome>, SourceRegistryError> {
        let mut stmt = self
            .conn
            .prepare("SELECT home_id, tool, agent, root FROM source_homes ORDER BY home_id")?;
        let rows = stmt
            .query_map([], |row| {
                Ok(SourceHome {
                    home_id: row.get(0)?,
                    tool: row.get(1)?,
                    agent: row.get(2)?,
                    root: PathBuf::from(row.get::<_, String>(3)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- observe -------------------------------------------------------------

    /// Register one read of a session file and report what is new about it.
    pub fn observe(
        &self,
        record: &SessionRecord,
        workspace_id: Option<&str>,
    ) -> Result<SourceObservation, SourceRegistryError> {
        let Some(content_digest) = record.content_digest.as_deref() else {
            return Err(SourceRegistryError::Value(
                "observe() requires an adapter that sets content_digest".to_string(),
            ));
        };
        if content_digest.is_empty() {
            return Err(SourceRegistryError::Value(
                "observe() requires an adapter that sets content_digest".to_string(),
            ));
        }
        let key = record.source_key();
        let now = now_utc_iso();
        let mut current: BTreeMap<String, (i64, String, String)> = BTreeMap::new();
        for (pos, message) in record.messages.iter().enumerate() {
            current.insert(
                message_locator(message),
                (
                    pos as i64,
                    message.role.as_str().to_string(),
                    message.raw_pointer.digest.clone(),
                ),
            );
        }

        let existing_version: Option<i64> = self
            .conn
            .query_row(
                "SELECT version_no FROM sources WHERE source_key=?",
                params![key],
                |row| row.get(0),
            )
            .optional()?;

        let (version_no, reason, new_locators) = if let Some(latest) = existing_version {
            let known: Option<i64> = self
                .conn
                .query_row(
                    "SELECT version_no FROM source_versions WHERE source_key=? AND content_digest=? \
                     ORDER BY version_no DESC LIMIT 1",
                    params![key, content_digest],
                    |row| row.get(0),
                )
                .optional()?;
            let source_posix = path_to_posix(&record.source_path);
            if let Some(known_version) = known {
                let seen_here: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT 1 FROM source_locations WHERE source_key=? AND path=? \
                         AND content_digest=?",
                        params![key, source_posix, content_digest],
                        |row| row.get(0),
                    )
                    .optional()?;
                let mut reason = if seen_here.is_some() {
                    ObservationReason::Unchanged
                } else {
                    ObservationReason::Alias
                };
                let mut vno = known_version;
                let mut new_locs = BTreeSet::new();
                let held_latest: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT 1 FROM source_locations WHERE source_key=? AND path=? AND version_no=?",
                        params![key, source_posix, latest],
                        |row| row.get(0),
                    )
                    .optional()?;
                if seen_here.is_none() && held_latest.is_some() && vno != latest {
                    reason = ObservationReason::Rewrite;
                    vno = latest + 1;
                    new_locs = current.keys().cloned().collect();
                    self.conn.execute(
                        "UPDATE sources SET version_no=? WHERE source_key=?",
                        params![vno, key],
                    )?;
                    self.insert_version(&key, vno, content_digest, record.record_count, reason, &now)?;
                    self.write_messages(&key, &current, &new_locs, vno)?;
                }
                (vno, reason, new_locs)
            } else {
                let mut existing_msgs: HashMap<String, String> = HashMap::new();
                {
                    let mut stmt = self.conn.prepare(
                        "SELECT locator, message_digest FROM source_messages WHERE source_key=?",
                    )?;
                    let rows = stmt.query_map(params![key], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?;
                    for pair in rows {
                        let (loc, dig) = pair?;
                        existing_msgs.insert(loc, dig);
                    }
                }
                let changed: BTreeSet<String> = current
                    .iter()
                    .filter(|(loc, (_, _, digest))| {
                        existing_msgs.get(*loc).map(String::as_str) != Some(digest.as_str())
                    })
                    .map(|(loc, _)| loc.clone())
                    .collect();
                let kept = existing_msgs.iter().all(|(loc, digest)| {
                    current
                        .get(loc)
                        .is_some_and(|(_, _, cur_digest)| cur_digest == digest)
                });
                let at_latest: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT 1 FROM source_locations \
                         WHERE source_key=? AND path=? AND version_no=?",
                        params![key, source_posix, latest],
                        |row| row.get(0),
                    )
                    .optional()?;
                if changed.is_empty() && current.len() < existing_msgs.len() && at_latest.is_none() {
                    (0, ObservationReason::OlderCopy, BTreeSet::new())
                } else {
                    let reason = if kept {
                        ObservationReason::Append
                    } else {
                        ObservationReason::Rewrite
                    };
                    let vno = latest + 1;
                    self.conn.execute(
                        "UPDATE sources SET version_no=? WHERE source_key=?",
                        params![vno, key],
                    )?;
                    self.insert_version(&key, vno, content_digest, record.record_count, reason, &now)?;
                    self.write_messages(&key, &current, &changed, vno)?;
                    (vno, reason, changed)
                }
            }
        } else {
            let reason = ObservationReason::FirstSeen;
            let new_locs: BTreeSet<String> = current.keys().cloned().collect();
            self.conn.execute(
                "INSERT INTO sources (source_key, tool, session_id, agent, workspace_id, \
                 first_home_id, version_no) VALUES (?, ?, ?, ?, ?, ?, 1)",
                params![
                    key,
                    record.tool,
                    record.session_id,
                    record.agent,
                    workspace_id,
                    record.home_id
                ],
            )?;
            self.insert_version(&key, 1, content_digest, record.record_count, reason, &now)?;
            self.write_messages(&key, &current, &new_locs, 1)?;
            (1, reason, new_locs)
        };

        self.upsert_location(record, content_digest, version_no, &now)?;
        self.refresh_location_states(&key)?;
        Ok(SourceObservation {
            source_key: key,
            version_no,
            reason,
            new_locators,
        })
    }

    fn insert_version(
        &self,
        key: &str,
        version_no: i64,
        content_digest: &str,
        record_count: usize,
        reason: ObservationReason,
        now: &str,
    ) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT INTO source_versions (source_key, version_no, content_digest, record_count, \
             reason, observed_at) VALUES (?, ?, ?, ?, ?, ?)",
            params![
                key,
                version_no,
                content_digest,
                record_count as i64,
                reason.as_str(),
                now
            ],
        )?;
        Ok(())
    }

    fn write_messages(
        &self,
        key: &str,
        current: &BTreeMap<String, (i64, String, String)>,
        locators: &BTreeSet<String>,
        version_no: i64,
    ) -> Result<(), rusqlite::Error> {
        let mut stmt = self.conn.prepare(
            "INSERT OR REPLACE INTO source_messages (source_key, locator, ord, role, \
             message_digest, version_no) VALUES (?, ?, ?, ?, ?, ?)",
        )?;
        for loc in locators {
            if let Some((ord, role, digest)) = current.get(loc) {
                stmt.execute(params![key, loc, ord, role, digest, version_no])?;
            }
        }
        Ok(())
    }

    fn upsert_location(
        &self,
        record: &SessionRecord,
        content_digest: &str,
        version_no: i64,
        now: &str,
    ) -> Result<(), rusqlite::Error> {
        let (size, mtime_ns) = file_size_and_mtime_ns(&record.source_path);
        self.conn.execute(
            "INSERT OR REPLACE INTO source_locations (source_key, path, home_id, encoding, state, \
             content_digest, version_no, bytes, mtime_ns, observed_at) \
             VALUES (?, ?, ?, ?, 'present', ?, ?, ?, ?, ?)",
            params![
                record.source_key(),
                path_to_posix(&record.source_path),
                record.home_id,
                encoding_for(&record.source_path),
                content_digest,
                version_no,
                size,
                mtime_ns,
                now
            ],
        )?;
        Ok(())
    }

    fn refresh_location_states(&self, key: &str) -> Result<(), rusqlite::Error> {
        let rows: Vec<(String, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT path, state FROM source_locations WHERE source_key=?")?;
            let iter = stmt.query_map(params![key], |row| Ok((row.get(0)?, row.get(1)?)))?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (raw_path, state) in rows {
            let actual = if Path::new(&raw_path).exists() {
                "present"
            } else {
                "missing"
            };
            if actual != state {
                self.conn.execute(
                    "UPDATE source_locations SET state=? WHERE source_key=? AND path=?",
                    params![actual, key, raw_path],
                )?;
            }
        }
        Ok(())
    }

    /// Register `copy` as a location of every source located at `original`.
    pub fn add_copy(
        &self,
        original: &Path,
        copy: &Path,
        original_gone: bool,
    ) -> Result<usize, SourceRegistryError> {
        let original_posix = path_to_posix(original);
        let rows: Vec<(String, Option<String>, String, i64)> = {
            let mut stmt = self.conn.prepare(
                "SELECT source_key, home_id, content_digest, version_no FROM source_locations \
                 WHERE path=?",
            )?;
            let iter = stmt.query_map(params![original_posix], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let (size, mtime_ns) = file_size_and_mtime_ns(copy);
        let copy_posix = path_to_posix(copy);
        let copy_enc = encoding_for(copy);
        let now = now_utc_iso();
        for (source_key, home_id, content_digest, version_no) in &rows {
            self.conn.execute(
                "INSERT OR REPLACE INTO source_locations (source_key, path, home_id, encoding, \
                 state, content_digest, version_no, bytes, mtime_ns, observed_at) \
                 VALUES (?, ?, ?, ?, 'present', ?, ?, ?, ?, ?)",
                params![
                    source_key,
                    copy_posix,
                    home_id,
                    copy_enc,
                    content_digest,
                    version_no,
                    size,
                    mtime_ns,
                    now
                ],
            )?;
            if original_gone {
                self.conn.execute(
                    "UPDATE source_locations SET state='missing' WHERE source_key=? AND path=?",
                    params![source_key, original_posix],
                )?;
            }
        }
        Ok(rows.len())
    }

    // ---- candidates and refs -------------------------------------------------

    pub fn link_candidate(
        &self,
        candidate_id: &str,
        source_key: &str,
        locator: &str,
        message_digest: &str,
    ) -> Result<(), SourceRegistryError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO candidate_sources (candidate_id, source_key, locator, \
             message_digest) VALUES (?, ?, ?, ?)",
            params![candidate_id, source_key, locator, message_digest],
        )?;
        Ok(())
    }

    pub fn add_ref(
        &self,
        parent_kind: &str,
        parent_id: &str,
        source_key: &str,
    ) -> Result<(), SourceRegistryError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO source_refs (parent_kind, parent_id, source_key) \
             VALUES (?, ?, ?)",
            params![parent_kind, parent_id, source_key],
        )?;
        Ok(())
    }

    pub fn refs_for(&self, source_key: &str) -> Result<Vec<(String, String)>, SourceRegistryError> {
        let mut stmt = self.conn.prepare(
            "SELECT parent_kind, parent_id FROM source_refs WHERE source_key=? \
             ORDER BY parent_kind, parent_id",
        )?;
        let rows = stmt
            .query_map(params![source_key], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- queries -------------------------------------------------------------

    pub fn source_keys(
        &self,
        agent: Option<&str>,
        workspace_id: Option<&str>,
    ) -> Result<Vec<String>, SourceRegistryError> {
        let mut sql = String::from("SELECT source_key FROM sources WHERE 1=1");
        let mut args: Vec<String> = Vec::new();
        if let Some(a) = agent {
            sql.push_str(" AND agent=?");
            args.push(a.to_string());
        }
        if let Some(ws) = workspace_id {
            sql.push_str(" AND workspace_id=?");
            args.push(ws.to_string());
        }
        sql.push_str(" ORDER BY source_key");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn versions(&self, source_key: &str) -> Result<Vec<(i64, String)>, SourceRegistryError> {
        let mut stmt = self.conn.prepare(
            "SELECT version_no, reason FROM source_versions WHERE source_key=? ORDER BY version_no",
        )?;
        let rows = stmt
            .query_map(params![source_key], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn locations(&self, source_key: &str) -> Result<Vec<SourceLocation>, SourceRegistryError> {
        self.refresh_location_states(source_key)?;
        self.locations_readonly(source_key)
    }

    pub fn locations_readonly(
        &self,
        source_key: &str,
    ) -> Result<Vec<SourceLocation>, SourceRegistryError> {
        let mut stmt = self.conn.prepare(
            "SELECT path, home_id, encoding, state, content_digest, version_no \
             FROM source_locations WHERE source_key=? \
             ORDER BY version_no DESC, encoding='plain' DESC, path",
        )?;
        let rows = stmt
            .query_map(params![source_key], |row| {
                let path = PathBuf::from(row.get::<_, String>(0)?);
                Ok(SourceLocation {
                    source_key: source_key.to_string(),
                    path,
                    home_id: row.get(1)?,
                    encoding: row.get(2)?,
                    state: row.get(3)?,
                    content_digest: row.get(4)?,
                    version_no: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- evidence resolution -------------------------------------------------

    pub fn resolve_candidate(
        &self,
        candidate_id: &str,
        readers: &HashMap<String, SessionReader>,
    ) -> Result<ResolvedEvidence, SourceRegistryError> {
        let row: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT source_key, locator, message_digest FROM candidate_sources \
                 WHERE candidate_id=?",
                params![candidate_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((key, locator, digest)) = row else {
            return Ok(ResolvedEvidence::fail(
                None,
                None,
                "candidate has no registered source",
            ));
        };
        let Some((tool, session_id)) = key.split_once(':') else {
            return Ok(ResolvedEvidence::fail(
                Some(key),
                Some(locator),
                "malformed source_key",
            ));
        };
        let Some(reader) = readers.get(tool) else {
            return Ok(ResolvedEvidence::fail(
                Some(key.clone()),
                Some(locator),
                format!("no reader for tool {tool}"),
            ));
        };
        let mut tried = Vec::new();
        for location in self.locations(&key)? {
            if location.state != "present" {
                continue;
            }
            tried.push(path_to_posix(&location.path));
            let record = match reader(&location.path, session_id) {
                Ok(Some(rec)) => rec,
                _ => continue,
            };
            for message in &record.messages {
                if message_locator(message) == locator && message.raw_pointer.digest == digest {
                    return Ok(ResolvedEvidence {
                        ok: true,
                        source_key: Some(key),
                        locator: Some(locator),
                        path: Some(location.path),
                        text: Some(message.text.clone()),
                        error: None,
                    });
                }
            }
        }
        let detail = if tried.is_empty() {
            String::new()
        } else {
            format!(" (checked {} location(s))", tried.len())
        };
        Ok(ResolvedEvidence::fail(
            Some(key),
            Some(locator),
            format!("no present location holds this message{detail}"),
        ))
    }
}
