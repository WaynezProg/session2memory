//! Compression and archival of cold session files using native in-process `zstd`.
//!
//! * **Codex rollouts** in homes Codex does not maintain itself: compressed in place as
//!   `rollout-*.jsonl.zst`, original moved to `holding_root` and purged only after `hold_days`.
//! * **Claude Code transcripts**: copied into a compressed archive, original untouched.
//!
//! Every compressed output is decompressed back and compared by SHA-256 before moving or
//! replacing anything. Temp files are created owner-only (`0o600` on Unix) from the first byte
//! and matched to the source file's mode before atomic rename.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use s2m_core::models::{path_to_posix, SourceHome};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::store::AutoStore;
use crate::time::{duration_from_days, now_iso};

pub const ARCHIVE_ACTION: &str = "archive";
pub const COMPRESS_ACTION: &str = "compress";
const CHUNK_SIZE: usize = 1 << 20;

/// Optional sink for recording file copies in the source registry (`SourceRegistry::add_copy`).
pub trait FileCopySink {
    fn add_copy(&mut self, original: &Path, copy: &Path, original_gone: bool) -> Result<()>;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilesReport {
    pub examined: usize,
    pub done: usize,
    pub skipped_recent: usize,
    pub skipped_done: usize,
    pub skipped_busy: usize,
    pub failed: usize,
    pub source_bytes: u64,
    pub target_bytes: u64,
    pub purged: usize,
    pub purged_bytes: u64,
    pub errors: Vec<String>,
}

impl FilesReport {
    pub fn fail(&mut self, path: &Path, why: &str) {
        self.failed += 1;
        if self.errors.len() < 20 {
            let short: String = why.chars().take(160).collect();
            self.errors.push(format!("{}: {short}", path_to_posix(path)));
        }
    }
}

struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Compute lowercase hex SHA-256 of a file using streaming reads.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_SIZE.min(64 * 1024)];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Decompress a `.zst` file in-process via `zstd` and return SHA-256 of the decoded bytes.
pub fn sha256_of_decompressed(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut decoder =
        zstd::stream::Decoder::new(file).with_context(|| format!("zstd decode {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = decoder
            .read(&mut buf)
            .with_context(|| format!("zstd read {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn create_owner_only(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn mtime_ns(meta: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

#[cfg(not(unix))]
fn mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn mtime_secs(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn is_cold(meta: &fs::Metadata, now: DateTime<Utc>, min_age_days: f64) -> bool {
    let cutoff = now - duration_from_days(min_age_days);
    let cutoff_secs = cutoff.timestamp() as f64 + (cutoff.timestamp_subsec_nanos() as f64) * 1e-9;
    mtime_secs(meta) <= cutoff_secs
}

#[cfg(unix)]
fn preserve_times(src_meta: &fs::Metadata, target: &Path) {
    // Best-effort mtime preservation using filetimes if available isn't in std;
    // ignore gracefully so we don't add extra dependencies.
    let _ = (src_meta, target);
}

#[cfg(not(unix))]
fn preserve_times(_src_meta: &fs::Metadata, _target: &Path) {}

fn unique_temp_path(target: &Path) -> Result<PathBuf> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = target
        .file_name()
        .ok_or_else(|| anyhow!("target path has no filename: {}", target.display()))?
        .to_string_lossy();
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    Ok(target.with_file_name(format!("{base}.{pid}.{nanos}.{seq}.s2m-tmp")))
}

fn move_file(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(18) => {
            // EXDEV: cross-device move -> atomic copy via unique temp file next to dst,
            // flush+sync, match mode, rename onto dst, then remove src.
            let meta = fs::metadata(src)?;
            let tmp_path = unique_temp_path(dst)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            let mut input = File::open(src)?;
            let mut out = create_owner_only(&tmp_path)?;
            let mut guard = TempGuard::new(tmp_path.clone());
            io::copy(&mut input, &mut out)?;
            out.flush()?;
            out.sync_all()?;
            drop(out);
            #[cfg(unix)]
            {
                set_file_mode(&tmp_path, file_mode(&meta))?;
            }
            let _ = meta;
            fs::rename(&tmp_path, dst)?;
            guard.disarm();
            fs::remove_file(src)?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Compress `source` to `target` using native `zstd`, verifying SHA-256 of the
/// decompressed output matches `source` before atomic rename.
/// Returns `(sha256_of_original, compressed_size_bytes)`.
pub fn compress_verified(source: &Path, target: &Path, level: i32) -> Result<(String, u64)> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create target dir {}", parent.display()))?;
    }
    let temporary = unique_temp_path(target)?;
    let src_meta = fs::metadata(source).with_context(|| format!("stat {}", source.display()))?;
    #[cfg(unix)]
    let mode = file_mode(&src_meta);
    let _ = src_meta;

    let tmp_file = create_owner_only(&temporary)
        .with_context(|| format!("create owner-only temp {}", temporary.display()))?;
    let mut guard = TempGuard::new(temporary.clone());

    let mut original_hasher = Sha256::new();
    let mut encoder = zstd::stream::Encoder::new(tmp_file, level)
        .with_context(|| format!("init zstd encoder level {level}"))?;
    let mut input = File::open(source).with_context(|| format!("open {}", source.display()))?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        original_hasher.update(&buf[..n]);
        encoder.write_all(&buf[..n])?;
    }
    let mut finished = encoder.finish()?;
    finished.flush()?;
    drop(finished);

    let original_sha = hex::encode(original_hasher.finalize());
    let decoded_sha = sha256_of_decompressed(&temporary)?;
    if decoded_sha != original_sha {
        return Err(anyhow!("compressed copy does not match the original"));
    }

    #[cfg(unix)]
    {
        set_file_mode(&temporary, mode)
            .with_context(|| format!("set mode on {}", temporary.display()))?;
    }

    fs::rename(&temporary, target)
        .with_context(|| format!("rename {} -> {}", temporary.display(), target.display()))?;
    guard.disarm();

    let target_size = fs::metadata(target)?.len();
    Ok((original_sha, target_size))
}

fn sorted_files_matching(root: &Path, pred: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter().flatten() {
        if entry.file_type().is_file() && pred(entry.path()) {
            paths.push(entry.into_path());
        }
    }
    paths.sort();
    paths
}

/// Copy cold Claude transcripts (including subagent ones) into a compressed archive.
#[allow(clippy::too_many_arguments)]
pub fn archive_claude(
    store: &AutoStore,
    projects_root: &Path,
    archive_root: &Path,
    now: DateTime<Utc>,
    min_age_days: f64,
    level: i32,
    dry_run: bool,
    mut registry: Option<&mut dyn FileCopySink>,
) -> FilesReport {
    let mut report = FilesReport::default();
    if !projects_root.is_dir() {
        return report;
    }

    let files = sorted_files_matching(projects_root, |p| {
        p.extension().is_some_and(|e| e == "jsonl")
    });

    for path in files {
        let res: Result<()> = (|| {
            let meta = fs::metadata(&path)?;
            if !is_cold(&meta, now, min_age_days) {
                report.skipped_recent += 1;
                return Ok(());
            }
            report.examined += 1;
            let size = meta.len();
            let mtime = mtime_ns(&meta);
            if let Some(known) = store.file_action(&path)? {
                if known.source_bytes == size as i64
                    && known.source_mtime_ns == mtime
                    && Path::new(&known.target).exists()
                {
                    report.skipped_done += 1;
                    return Ok(());
                }
            }
            let rel = path.strip_prefix(projects_root)?;
            let target_name = format!(
                "{}.zst",
                rel.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
            let target = archive_root.join(rel).with_file_name(target_name);
            if dry_run {
                report.done += 1;
                report.source_bytes += size;
                return Ok(());
            }
            let (digest, compressed_size) = compress_verified(&path, &target, level)?;
            store.record_file_action(
                &path,
                ARCHIVE_ACTION,
                &target,
                size as i64,
                mtime,
                compressed_size as i64,
                &digest,
                Some(now),
            )?;
            if let Some(ref mut sink) = registry {
                sink.add_copy(&path, &target, false)?;
            }
            report.done += 1;
            report.source_bytes += size;
            report.target_bytes += compressed_size;
            Ok(())
        })();
        if let Err(err) = res {
            report.fail(&path, &err.to_string());
        }
    }

    report
}

fn busy_threads(home_root: &Path) -> HashSet<String> {
    let Some(parent) = home_root.parent() else {
        return HashSet::new();
    };
    let locks = parent.join("thread-writer-locks");
    let Ok(entries) = fs::read_dir(locks) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let thread = name.split('.').next()?.to_string();
            if thread.is_empty() {
                None
            } else {
                Some(thread)
            }
        })
        .collect()
}

/// Compress cold `rollout-*.jsonl` files in place, keeping each original in `holding_root`.
#[allow(clippy::too_many_arguments)]
pub fn compress_codex_rollouts(
    store: &AutoStore,
    homes: &[SourceHome],
    holding_root: &Path,
    now: DateTime<Utc>,
    min_age_days: f64,
    level: i32,
    dry_run: bool,
    mut registry: Option<&mut dyn FileCopySink>,
) -> FilesReport {
    let mut report = FilesReport::default();

    for home in homes {
        if !home.root.is_dir() {
            continue;
        }
        let busy = busy_threads(&home.root);
        let files = sorted_files_matching(&home.root, |p| {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            name.starts_with("rollout-") && name.ends_with(".jsonl")
        });

        for path in files {
            let res: Result<()> = (|| {
                let meta = fs::metadata(&path)?;
                if !is_cold(&meta, now, min_age_days) {
                    report.skipped_recent += 1;
                    return Ok(());
                }
                report.examined += 1;
                let fname = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let target = path.with_file_name(format!("{fname}.zst"));
                if busy.iter().any(|t| fname.contains(t.as_str())) || target.exists() {
                    report.skipped_busy += 1;
                    return Ok(());
                }
                if let Some(earlier) = store.file_action(&path)? {
                    if earlier.purged_at.is_none() && Path::new(&earlier.target).exists() {
                        report.skipped_busy += 1;
                        return Ok(());
                    }
                }
                let size = meta.len();
                let mtime = mtime_ns(&meta);
                if dry_run {
                    report.done += 1;
                    report.source_bytes += size;
                    return Ok(());
                }
                let (digest, compressed_size) = compress_verified(&path, &target, level)?;
                // Verify file wasn't modified during compression.
                let after_meta = fs::metadata(&path)?;
                if mtime_ns(&after_meta) != mtime {
                    let _ = fs::remove_file(&target);
                    report.skipped_busy += 1;
                    return Ok(());
                }
                preserve_times(&meta, &target);

                let rel = path.strip_prefix(&home.root)?;
                let held = holding_root.join(home.home_id.replace('/', "_")).join(rel);
                if let Some(parent) = held.parent() {
                    fs::create_dir_all(parent)?;
                }
                move_file(&path, &held)?;

                let moved_meta = fs::metadata(&held)?;
                if moved_meta.len() != size || mtime_ns(&moved_meta) != mtime {
                    // Undo if a writer slipped in between check and move.
                    let _ = move_file(&held, &path);
                    let _ = fs::remove_file(&target);
                    report.skipped_busy += 1;
                    return Ok(());
                }

                store.record_file_action(
                    &path,
                    COMPRESS_ACTION,
                    &held,
                    size as i64,
                    mtime,
                    compressed_size as i64,
                    &digest,
                    Some(now),
                )?;
                if let Some(ref mut sink) = registry {
                    sink.add_copy(&path, &target, true)?;
                }
                report.done += 1;
                report.source_bytes += size;
                report.target_bytes += compressed_size;
                Ok(())
            })();
            if let Err(err) = res {
                report.fail(&path, &err.to_string());
            }
        }
    }

    report
}

/// Remove held originals whose compressed replacement is still in place and intact.
pub fn purge_holding(
    store: &AutoStore,
    now: DateTime<Utc>,
    hold_days: f64,
    dry_run: bool,
) -> FilesReport {
    let mut report = FilesReport::default();
    let cutoff = now_iso(Some(now - duration_from_days(hold_days)));
    let actions = match store.file_actions(COMPRESS_ACTION, Some(&cutoff)) {
        Ok(list) => list,
        Err(err) => {
            report.errors.push(err.to_string());
            return report;
        }
    };

    for (raw_path, _done_at) in actions {
        let path = PathBuf::from(&raw_path);
        let action = match store.file_action(&path) {
            Ok(Some(a)) => a,
            Ok(None) => continue,
            Err(err) => {
                report.fail(&path, &err.to_string());
                continue;
            }
        };
        let held = PathBuf::from(&action.target);
        let fname = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let compressed = path.with_file_name(format!("{fname}.zst"));
        report.examined += 1;

        if !held.exists() {
            let _ = store.mark_purged(&raw_path);
            continue;
        }
        let resumed = path.exists();
        let res: Result<()> = (|| {
            let held_digest = sha256_file(&held)?;
            if held_digest != action.content_sha256 {
                return Err(anyhow!(
                    "held original changed after compression; kept for recovery"
                ));
            }
            if !resumed && (!compressed.exists() || sha256_of_decompressed(&compressed)? != held_digest)
            {
                return Err(anyhow!(
                    "compressed file missing or changed; held original kept"
                ));
            }
            let size = fs::metadata(&held)?.len();
            if !dry_run {
                fs::remove_file(&held)?;
                store.mark_purged(&raw_path)?;
            }
            report.purged += 1;
            report.purged_bytes += size;
            Ok(())
        })();
        if let Err(err) = res {
            report.fail(&path, &err.to_string());
        }
    }

    let _ = SystemTime::now();
    report
}

/// Undo one in-place compression while its original is still held.
pub fn restore_compressed(store: &AutoStore, path: &Path) -> Result<bool> {
    let Some(action) = store.file_action(path)? else {
        return Ok(false);
    };
    if action.purged_at.is_some() {
        return Ok(false);
    }
    let held = PathBuf::from(&action.target);
    if !held.exists() || path.exists() {
        return Ok(false);
    }
    move_file(&held, path)?;
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _ = fs::remove_file(path.with_file_name(format!("{fname}.zst")));
    store.mark_purged(&path_to_posix(path))?;
    Ok(true)
}
