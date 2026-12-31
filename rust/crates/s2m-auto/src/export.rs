//! Export distilled memory and session summaries as Markdown for HKS and humans.
//!
//! Uses a manifest (`.s2m-export-manifest.tsv`) storing `relpath\tsize\tmtime_ns\tsha256_16`
//! so incremental re-exports skip reading unchanged files while still detecting external
//! deletions, size changes, and same-length edits with updated mtimes.
//!
//! Streams session rows in bounded chunks of `EXPORT_SESSION_CHUNK` (512) through a
//! bounded `rayon` pool so peak RSS stays low even on 36,000+ exported files.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use s2m_core::models::{path_to_posix, truncate_chars};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::scope::Reader;
use crate::store::{
    readable_scopes, row_to_session, AutoStore, MemoryRow, SessionRow, ACTIVE, MEMORY_KINDS,
    SESSION_COLUMNS,
};

pub const EXPORT_MANIFEST_FILE: &str = ".s2m-export-manifest.tsv";
pub const EXPORT_SESSION_CHUNK: usize = 512;
pub const THREADS_ENV: &str = "SESSION2MEMORY_THREADS";

/// Bounded worker thread count (`SESSION2MEMORY_THREADS`, else `min(cpus, 8)`).
pub fn bounded_threads() -> usize {
    std::env::var(THREADS_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(8)
        })
        .max(1)
}

fn with_bounded_pool<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    let pool_opt = POOL.get_or_init(|| {
        // Cap export workers at <=4 to reduce APFS metadata/rename contention.
        rayon::ThreadPoolBuilder::new()
            .num_threads(bounded_threads().clamp(1, 4))
            .build()
            .ok()
    });
    match pool_opt {
        Some(pool) => pool.install(f),
        None => f(),
    }
}

static SLUG_CLEAN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").ok());

pub fn kind_title(kind: &str) -> &str {
    match kind {
        "decision" => "決定",
        "constraint" => "限制",
        "pitfall" => "坑",
        "fact" => "事實",
        "preference" => "偏好",
        "procedure" => "做法",
        other => other,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportReport {
    pub projects: usize,
    pub sessions: usize,
    pub files_written: usize,
    pub files_unchanged: usize,
    pub files_removed: usize,
}

fn sha256_prefix(input: &str, len: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let full = hex::encode(hasher.finalize());
    truncate_chars(&full, len).to_string()
}

pub fn project_slug(project: &str) -> String {
    let parts: Vec<String> = Path::new(project)
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let tail = if parts.len() >= 2 {
        parts[parts.len() - 2..].join("-")
    } else {
        parts.join("-")
    };
    let cleaned = match SLUG_CLEAN_RE.as_ref() {
        Some(re) => re.replace_all(&tail, "-").into_owned(),
        None => tail,
    };
    let trimmed = cleaned.trim_matches('-');
    let name = if trimmed.is_empty() {
        "project"
    } else {
        trimmed
    };
    format!("{}-{}", truncate_chars(name, 60), sha256_prefix(project, 8))
}

fn unique_export_temp(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export".to_string());
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    path.with_file_name(format!(
        ".{base}.{}.{nanos}.{seq}.s2m-tmp",
        std::process::id()
    ))
}

struct ExportTempGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for ExportTempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let tmp = unique_export_temp(path);
    let mut guard = ExportTempGuard {
        path: tmp.clone(),
        armed: true,
    };
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    guard.armed = false;
    Ok(())
}

#[cfg(unix)]
fn meta_mtime_ns(meta: &fs::Metadata) -> i128 {
    use std::os::unix::fs::MetadataExt;
    (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128)
}

#[cfg(not(unix))]
fn meta_mtime_ns(meta: &fs::Metadata) -> i128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

type ManifestEntry = (u64, i128, String);

fn load_manifest(root: &Path) -> HashMap<String, ManifestEntry> {
    let mut out = HashMap::new();
    let Ok(raw) = fs::read_to_string(root.join(EXPORT_MANIFEST_FILE)) else {
        return out;
    };
    for line in raw.lines() {
        let mut parts = line.split('\t');
        let (Some(rel), Some(size_s), Some(mtime_s), Some(hash)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if parts.next().is_some() || rel.is_empty() {
            continue;
        }
        let (Ok(size), Ok(mtime_ns)) = (size_s.parse::<u64>(), mtime_s.parse::<i128>()) else {
            continue;
        };
        out.insert(rel.to_string(), (size, mtime_ns, hash.to_string()));
    }
    out
}

fn save_manifest(root: &Path, entries: &BTreeMap<String, ManifestEntry>) -> Result<()> {
    fs::create_dir_all(root)?;
    let mut buf = String::with_capacity(entries.len() * 64);
    for (rel, (size, mtime_ns, hash)) in entries {
        if rel.contains('\t') || rel.contains('\n') || rel.contains('\r') {
            continue;
        }
        buf.push_str(rel);
        buf.push('\t');
        buf.push_str(&size.to_string());
        buf.push('\t');
        buf.push_str(&mtime_ns.to_string());
        buf.push('\t');
        buf.push_str(hash);
        buf.push('\n');
    }
    atomic_write(&root.join(EXPORT_MANIFEST_FILE), &buf)
}

pub fn render_project(project: &str, memories: &[MemoryRow]) -> String {
    let mut lines = vec![
        "---".to_string(),
        "type: project_memory".to_string(),
        format!("project: {project}"),
        format!("memories: {}", memories.len()),
        "---".to_string(),
        String::new(),
        format!("# 專案記憶：{project}"),
        String::new(),
    ];
    for kind in MEMORY_KINDS {
        let chosen: Vec<&MemoryRow> = memories.iter().filter(|m| m.kind == *kind).collect();
        if chosen.is_empty() {
            continue;
        }
        lines.push(format!("## {}", kind_title(kind)));
        lines.push(String::new());
        for memory in chosen {
            let sources = memory
                .evidence
                .iter()
                .take(3)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("、");
            let date = truncate_chars(&memory.last_confirmed_at, 10);
            lines.push(format!(
                "- {}（{}；確認於 {}；來源 {}）",
                memory.text, memory.memory_id, date, sources
            ));
        }
        lines.push(String::new());
    }
    lines.join("\n")
}

pub fn render_session(session: &SessionRow) -> String {
    let fallback_title = format!("{} session {}", session.tool, session.session_id);
    let title = session.title.as_deref().unwrap_or(&fallback_title);
    let lines = [
        "---",
        "type: session_summary",
        &format!("source: {}", session.source_key),
        &format!("tool: {}", session.tool),
        &format!("scope: {}", session.scope),
        &format!("project: {}", session.project.as_deref().unwrap_or("")),
        &format!(
            "last_activity: {}",
            session.last_activity.as_deref().unwrap_or("")
        ),
        &format!(
            "summary_origin: {}",
            session.summary_origin.as_deref().unwrap_or("")
        ),
        "---",
        "",
        &format!("# {title}"),
        "",
        session.summary.as_deref().unwrap_or(""),
        "",
    ];
    lines.join("\n")
}

pub fn session_path(root: &Path, session: &SessionRow) -> PathBuf {
    let month = truncate_chars(
        session.last_activity.as_deref().unwrap_or("unknown"),
        7,
    );
    let cleaned = match SLUG_CLEAN_RE.as_ref() {
        Some(re) => re.replace_all(&session.session_id, "_").into_owned(),
        None => session.session_id.clone(),
    };
    let safe = truncate_chars(&cleaned, 80);
    let unique = sha256_prefix(&session.source_key, 8);
    root.join("sessions")
        .join(month)
        .join(format!("{}--{safe}-{unique}.md", session.tool))
}

fn flush_chunk(
    root: &Path,
    planned: Vec<(PathBuf, String)>,
    manifest: &HashMap<String, ManifestEntry>,
    created_dirs: &mut HashSet<PathBuf>,
    expected: &mut HashSet<PathBuf>,
    next_manifest: &mut BTreeMap<String, ManifestEntry>,
    report: &mut ExportReport,
) -> Result<()> {
    if planned.is_empty() {
        return Ok(());
    }
    // Deduplicate target paths within chunk (preserving last entry).
    let mut dedup: BTreeMap<PathBuf, String> = BTreeMap::new();
    for (path, content) in planned {
        dedup.insert(path, content);
    }
    let items: Vec<(PathBuf, String)> = dedup.into_iter().collect();

    for (path, _) in &items {
        expected.insert(path.clone());
        if let Some(parent) = path.parent() {
            if created_dirs.insert(parent.to_path_buf()) {
                fs::create_dir_all(parent)?;
            }
        }
    }

    let results: Result<Vec<(bool, String, ManifestEntry)>> = with_bounded_pool(|| {
        items
            .par_iter()
            .map(|(path, content)| -> Result<(bool, String, ManifestEntry)> {
                let rel = path
                    .strip_prefix(root)
                    .map(path_to_posix)
                    .unwrap_or_else(|_| path_to_posix(path));
                let content_len = content.len() as u64;
                let content_hash = sha256_prefix(content, 16);
                let safe_rel = !(rel.contains('\t') || rel.contains('\n') || rel.contains('\r'));

                let exists = if let Ok(meta) = fs::metadata(path) {
                    let disk_len = meta.len();
                    let disk_mtime = meta_mtime_ns(&meta);
                    if safe_rel {
                        if let Some((m_len, m_mtime, m_hash)) = manifest.get(&rel) {
                            if *m_len == content_len
                                && *m_mtime == disk_mtime
                                && *m_hash == content_hash
                                && disk_len == content_len
                            {
                                return Ok((
                                    false,
                                    rel,
                                    (content_len, disk_mtime, content_hash),
                                ));
                            }
                        }
                    }
                    if disk_len == content_len {
                        if let Ok(existing) = fs::read_to_string(path) {
                            if existing == *content {
                                return Ok((
                                    false,
                                    rel,
                                    (content_len, disk_mtime, content_hash),
                                ));
                            }
                        }
                    }
                    true
                } else {
                    false
                };

                // Direct write for brand-new files avoids APFS temp+rename overhead;
                // overwrites of existing files stay strictly atomic via temp+rename.
                if exists {
                    atomic_write(path, content)?;
                } else {
                    fs::write(path, content)?;
                }
                let new_mtime = fs::metadata(path).map(|m| meta_mtime_ns(&m)).unwrap_or(0);
                Ok((true, rel, (content_len, new_mtime, content_hash)))
            })
            .collect()
    });

    for (wrote, rel, entry) in results? {
        if wrote {
            report.files_written += 1;
        } else {
            report.files_unchanged += 1;
        }
        next_manifest.insert(rel, entry);
    }
    Ok(())
}

pub fn export(
    store: &AutoStore,
    root: &Path,
    reader: Reader,
    session_limit: Option<usize>,
) -> Result<ExportReport> {
    let mut by_project: BTreeMap<String, Vec<MemoryRow>> = BTreeMap::new();
    for memory in store.memories(None, Some(ACTIVE), reader, 100_000, None)? {
        by_project
            .entry(memory.project.clone())
            .or_default()
            .push(memory);
    }
    let project_entries: Vec<(String, Vec<MemoryRow>)> = by_project.into_iter().collect();

    let mut report = ExportReport {
        projects: project_entries.len(),
        ..Default::default()
    };

    let manifest = load_manifest(root);
    let mut created_dirs: HashSet<PathBuf> = HashSet::new();
    let mut expected: HashSet<PathBuf> = HashSet::new();
    let mut next_manifest: BTreeMap<String, ManifestEntry> = BTreeMap::new();

    // Flush project memory files first.
    let project_planned: Vec<(PathBuf, String)> = with_bounded_pool(|| {
        project_entries
            .par_iter()
            .map(|(project, memories)| {
                let target = root
                    .join("projects")
                    .join(format!("{}.md", project_slug(project)));
                (target, render_project(project, memories))
            })
            .collect()
    });
    drop(project_entries);
    flush_chunk(
        root,
        project_planned,
        &manifest,
        &mut created_dirs,
        &mut expected,
        &mut next_manifest,
        &mut report,
    )?;

    // Stream summarized sessions in chunks of EXPORT_SESSION_CHUNK (512) rows so peak RSS
    // stays bounded even on 36,000+ session stores.
    let scopes = readable_scopes(reader);
    let marks = vec!["?"; scopes.len()].join(",");
    let mut sql = format!(
        "SELECT {SESSION_COLUMNS} FROM auto_sessions \
         WHERE scope IN ({marks}) AND summary IS NOT NULL AND summary != '' \
         ORDER BY last_activity DESC"
    );
    let mut args: Vec<SqlValue> = scopes.iter().map(|s| SqlValue::Text((*s).into())).collect();
    if let Some(lim) = session_limit {
        sql.push_str(" LIMIT ?");
        args.push(SqlValue::Integer(lim as i64));
    }

    let mut stmt = store.connection().prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(args))?;
    let mut chunk: Vec<SessionRow> = Vec::with_capacity(EXPORT_SESSION_CHUNK);
    while let Some(row) = rows.next()? {
        chunk.push(row_to_session(row)?);
        if chunk.len() >= EXPORT_SESSION_CHUNK {
            report.sessions += chunk.len();
            let planned: Vec<(PathBuf, String)> = with_bounded_pool(|| {
                chunk
                    .par_iter()
                    .map(|s| (session_path(root, s), render_session(s)))
                    .collect()
            });
            chunk.clear();
            flush_chunk(
                root,
                planned,
                &manifest,
                &mut created_dirs,
                &mut expected,
                &mut next_manifest,
                &mut report,
            )?;
        }
    }
    if !chunk.is_empty() {
        report.sessions += chunk.len();
        let planned: Vec<(PathBuf, String)> = with_bounded_pool(|| {
            chunk
                .par_iter()
                .map(|s| (session_path(root, s), render_session(s)))
                .collect()
        });
        chunk.clear();
        flush_chunk(
            root,
            planned,
            &manifest,
            &mut created_dirs,
            &mut expected,
            &mut next_manifest,
            &mut report,
        )?;
    }

    // Parallel stale `.md` discovery and removal (manifest is `.tsv`, never touched).
    let mut stale: Vec<PathBuf> = Vec::new();
    for folder in ["projects", "sessions"] {
        let dir = root.join(folder);
        if !dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(dir).follow_links(false).into_iter().flatten() {
            if entry.file_type().is_file()
                && entry.path().extension().is_some_and(|e| e == "md")
                && !expected.contains(entry.path())
            {
                stale.push(entry.into_path());
            }
        }
    }
    let removed: usize = with_bounded_pool(|| {
        stale
            .par_iter()
            .filter(|path| fs::remove_file(path).is_ok())
            .count()
    });
    report.files_removed = removed;

    save_manifest(root, &next_manifest)?;
    Ok(report)
}
