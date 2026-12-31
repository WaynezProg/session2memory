//! Low-RSS quantized `i8` flat vector index (`vectors.<slug>.s2mv`) with hardware
//! ARM64 dotprod/NEON SIMD `i32` dot products and striped `pread` scanning.
//!
//! Only the compact header + string arena + metadata table (~1.5 MB for 50k vectors)
//! are kept resident in memory. The contiguous `i8` vector matrix is streamed via
//! lock-free `read_exact_at` (`pread`) into bounded 2 MB per-thread buffers across
//! at most 8 worker threads (<= 16 MB buffer RAM total), avoiding faulting the full
//! matrix into process RSS.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAGIC: [u8; 8] = *b"S2MVEC01";
const VERSION: u32 = 1;
const HEADER_SIZE: usize = 128;
const PROJECT_ENTRY_SIZE: usize = 8;
const META_ENTRY_SIZE: usize = 20;
const VECTOR_ALIGN: usize = 64;
const STRIPE_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const MAX_SCAN_THREADS: usize = 8;
const SEQ_SCAN_THRESHOLD: usize = 256;

const FLAG_IS_MEMORY: u8 = 1 << 0;
const FLAG_IS_CODING_SCOPE: u8 = 1 << 1;
const NO_PROJECT: u32 = u32::MAX;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorIndexBuildInfo {
    pub path: PathBuf,
    pub model: String,
    pub dims: usize,
    pub count: usize,
    pub skipped: usize,
    pub vectors_rev: i64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorCandidate {
    pub reference: String,
    pub is_memory: bool,
    pub approx_score: f32,
}

/// Safe ASCII filename slug with a short SHA-256 suffix so different models never collide.
pub fn model_slug(model: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in model.chars() {
        if slug.len() >= 40 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if ch == '_' {
            slug.push('_');
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let base = if trimmed.is_empty() { "model" } else { trimmed };
    let digest = Sha256::digest(model.as_bytes());
    let suffix = hex::encode(&digest[..4]);
    format!("{base}-{suffix}")
}

/// Path to the sidecar vector index for `model` under `store_dir`.
pub fn vector_index_path(store_dir: &Path, model: &str) -> PathBuf {
    store_dir
        .join("index")
        .join(format!("vectors.{}.s2mv", model_slug(model)))
}

#[inline]
fn align_up(value: usize, align: usize) -> Option<usize> {
    if align == 0 {
        return Some(value);
    }
    let rem = value % align;
    if rem == 0 {
        Some(value)
    } else {
        value.checked_add(align - rem)
    }
}

#[inline]
fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_i64_le(bytes: &[u8], off: usize) -> Option<i64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    Some(i64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[inline]
fn read_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[inline]
fn read_f32_le(bytes: &[u8], off: usize) -> Option<f32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn header_checksum(header_prefix: &[u8]) -> [u8; 8] {
    // Fast FNV-1a 64-bit checksum over header bytes [0..80] for <0.05 ms open validation.
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in header_prefix {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash.to_le_bytes()
}

/// Quantize a floating-point vector symmetrically into `i8`, returning `(scale, q_bytes)`.
#[inline]
pub fn quantize_i8(vec: &[f32]) -> (f32, Vec<i8>) {
    let mut max_abs: f32 = 0.0;
    for &v in vec {
        let a = v.abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    let scale = max_abs.max(1e-12) / 127.0;
    let inv_scale = 1.0 / scale;
    let mut out = Vec::with_capacity(vec.len());
    for &v in vec {
        let q = (v * inv_scale).round().clamp(-127.0, 127.0) as i8;
        out.push(q);
    }
    (scale, out)
}

#[inline]
fn quantize_i8_into(vec: &[f32], out: &mut Vec<u8>) -> f32 {
    out.clear();
    out.reserve(vec.len());
    let mut max_abs: f32 = 0.0;
    for &v in vec {
        let a = v.abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    let scale = max_abs.max(1e-12) / 127.0;
    let inv_scale = 1.0 / scale;
    for &v in vec {
        let q = (v * inv_scale).round().clamp(-127.0, 127.0) as i8;
        out.push(q as u8);
    }
    scale
}

/// Portable 16-wide unrolled `i32` dot product over contiguous `i8` slices.
#[inline]
fn dot_i8_16(a: &[i8], b: &[i8]) -> i32 {
    let n = a.len().min(b.len());
    let mut acc0 = 0i32;
    let mut acc1 = 0i32;
    let mut acc2 = 0i32;
    let mut acc3 = 0i32;
    let mut acc4 = 0i32;
    let mut acc5 = 0i32;
    let mut acc6 = 0i32;
    let mut acc7 = 0i32;

    let mut i = 0;
    while i + 16 <= n {
        acc0 += (a[i] as i32) * (b[i] as i32) + (a[i + 8] as i32) * (b[i + 8] as i32);
        acc1 += (a[i + 1] as i32) * (b[i + 1] as i32) + (a[i + 9] as i32) * (b[i + 9] as i32);
        acc2 += (a[i + 2] as i32) * (b[i + 2] as i32) + (a[i + 10] as i32) * (b[i + 10] as i32);
        acc3 += (a[i + 3] as i32) * (b[i + 3] as i32) + (a[i + 11] as i32) * (b[i + 11] as i32);
        acc4 += (a[i + 4] as i32) * (b[i + 4] as i32) + (a[i + 12] as i32) * (b[i + 12] as i32);
        acc5 += (a[i + 5] as i32) * (b[i + 5] as i32) + (a[i + 13] as i32) * (b[i + 13] as i32);
        acc6 += (a[i + 6] as i32) * (b[i + 6] as i32) + (a[i + 14] as i32) * (b[i + 14] as i32);
        acc7 += (a[i + 7] as i32) * (b[i + 7] as i32) + (a[i + 15] as i32) * (b[i + 15] as i32);
        i += 16;
    }

    let mut sum = ((acc0 + acc1) + (acc2 + acc3)) + ((acc4 + acc5) + (acc6 + acc7));
    while i < n {
        sum += (a[i] as i32) * (b[i] as i32);
        i += 1;
    }
    sum
}

/// ARM64 hardware `dotprod` (`sdot`) fast path: 64 `i8` MACs per loop across 4 accumulators.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon,dotprod")]
unsafe fn dot_i8_dotprod(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::aarch64::{vaddq_s32, vaddvq_s32, vdotq_s32, vdupq_n_s32, vld1q_s8};

    let n = a.len().min(b.len());
    let ap = a.as_ptr();
    let bp = b.as_ptr();

    let mut acc0 = vdupq_n_s32(0);
    let mut acc1 = vdupq_n_s32(0);
    let mut acc2 = vdupq_n_s32(0);
    let mut acc3 = vdupq_n_s32(0);

    let mut i = 0usize;
    while i + 64 <= n {
        acc0 = vdotq_s32(acc0, vld1q_s8(ap.add(i)), vld1q_s8(bp.add(i)));
        acc1 = vdotq_s32(acc1, vld1q_s8(ap.add(i + 16)), vld1q_s8(bp.add(i + 16)));
        acc2 = vdotq_s32(acc2, vld1q_s8(ap.add(i + 32)), vld1q_s8(bp.add(i + 32)));
        acc3 = vdotq_s32(acc3, vld1q_s8(ap.add(i + 48)), vld1q_s8(bp.add(i + 48)));
        i += 64;
    }
    while i + 16 <= n {
        acc0 = vdotq_s32(acc0, vld1q_s8(ap.add(i)), vld1q_s8(bp.add(i)));
        i += 16;
    }

    let total_v = vaddq_s32(vaddq_s32(acc0, acc1), vaddq_s32(acc2, acc3));
    let mut sum = vaddvq_s32(total_v);
    if i < n {
        sum += dot_i8_16(&a[i..n], &b[i..n]);
    }
    sum
}

/// ARM64 baseline NEON (`vmull_s8` + `vpadalq_s16`) fast path for CPUs without `dotprod`.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn dot_i8_neon(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::aarch64::{
        vaddvq_s32, vdupq_n_s32, vget_high_s8, vget_low_s8, vld1q_s8, vmull_s8, vpadalq_s16,
    };

    let n = a.len().min(b.len());
    let ap = a.as_ptr();
    let bp = b.as_ptr();
    let mut acc = vdupq_n_s32(0);

    let mut i = 0usize;
    while i + 16 <= n {
        let va = vld1q_s8(ap.add(i));
        let vb = vld1q_s8(bp.add(i));
        let lo = vmull_s8(vget_low_s8(va), vget_low_s8(vb));
        let hi = vmull_s8(vget_high_s8(va), vget_high_s8(vb));
        acc = vpadalq_s16(acc, lo);
        acc = vpadalq_s16(acc, hi);
        i += 16;
    }

    let mut sum = vaddvq_s32(acc);
    if i < n {
        sum += dot_i8_16(&a[i..n], &b[i..n]);
    }
    sum
}

#[inline]
fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("dotprod") {
            // SAFETY: feature check above guarantees `neon` and `dotprod` are supported.
            return unsafe { dot_i8_dotprod(a, b) };
        }
        if std::arch::is_aarch64_feature_detected!("neon") {
            // SAFETY: feature check above guarantees `neon` is supported.
            return unsafe { dot_i8_neon(a, b) };
        }
    }
    dot_i8_16(a, b)
}

#[inline]
fn bytes_as_i8(slice: &[u8]) -> &[i8] {
    // SAFETY: `i8` and `u8` have identical size (1), alignment (1), and all bit patterns are valid.
    unsafe { std::slice::from_raw_parts(slice.as_ptr() as *const i8, slice.len()) }
}

#[cfg(unix)]
fn read_exact_at_offset(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
fn read_exact_at_offset(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::io::Read;
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    cloned.read_exact(buf)
}

fn decode_valid_f32(blob: &[u8], expected_dims: usize, buf: &mut Vec<f32>) -> bool {
    let expected_bytes = match expected_dims.checked_mul(4) {
        Some(n) => n,
        None => return false,
    };
    if blob.len() != expected_bytes || expected_dims == 0 {
        return false;
    }
    buf.clear();
    buf.reserve(expected_dims);
    let mut off = 0;
    while off < blob.len() {
        let v = f32::from_le_bytes([blob[off], blob[off + 1], blob[off + 2], blob[off + 3]]);
        if !v.is_finite() {
            return false;
        }
        buf.push(v);
        off += 4;
    }
    true
}

fn unique_temp_path(dest: &Path, tag: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.s2mv");
    dest.with_file_name(format!(".{name}.{tag}.{pid}.{nanos}.{seq}.tmp"))
}

fn open_temp_file_0600(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .with_context(|| format!("create temp index file {}", path.display()))
}

struct TempFileGuard {
    path: PathBuf,
    keep: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, keep: false }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn write_all_atomic(
    dest: &Path,
    write_fn: impl FnOnce(&mut BufWriter<File>) -> Result<u64>,
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create index dir {}", parent.display()))?;
    }
    let tmp = unique_temp_path(dest, "out");
    let mut guard = TempFileGuard::new(tmp.clone());
    let file = open_temp_file_0600(&tmp)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let written = write_fn(&mut writer)?;
    writer.flush().context("flush temp vector index")?;
    let file = writer
        .into_inner()
        .map_err(|e| anyhow::anyhow!("finalize temp vector index buffer: {e}"))?;
    file.sync_all().context("sync temp vector index")?;
    drop(file);
    fs::rename(&tmp, dest)
        .with_context(|| format!("rename {} -> {}", tmp.display(), dest.display()))?;
    guard.keep = true;
    Ok(written)
}

fn detect_dominant_dims(conn: &Connection, model: &str) -> Result<(usize, usize)> {
    let mut dim_counts: HashMap<usize, usize> = HashMap::new();
    let mut pre_skipped = 0usize;

    for sql in [
        "SELECT length(v.vector) FROM auto_vectors v \
         JOIN auto_memories m ON m.memory_id = v.ref \
         WHERE v.model = ? AND m.status = 'active' AND m.scope IN ('coding', 'openclaw')",
        "SELECT length(v.vector) FROM auto_vectors v \
         JOIN auto_sessions s ON s.source_key = v.ref \
         WHERE v.model = ? AND s.summary IS NOT NULL AND s.scope IN ('coding', 'openclaw')",
    ] {
        let mut stmt = conn.prepare(sql)?;
        let mut qrows = stmt.query(params![model])?;
        while let Some(row) = qrows.next()? {
            let blen: i64 = row.get(0)?;
            if blen <= 0 || blen % 4 != 0 {
                pre_skipped += 1;
                continue;
            }
            let d = (blen / 4) as usize;
            *dim_counts.entry(d).or_insert(0) += 1;
        }
    }

    let dims = dim_counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(d, _)| d)
        .unwrap_or(0);
    Ok((dims, pre_skipped))
}

/// Build `<store_dir>/index/vectors.<slug>.s2mv` atomically with streaming low-RSS I/O.
/// Quantized `i8` vectors are streamed directly to a temporary file (`0o600`), never
/// holding the raw `f32` or quantized `i8` matrices in RAM.
pub fn build_vector_index(
    conn: &Connection,
    store_dir: &Path,
    model: &str,
    vectors_rev: i64,
) -> Result<VectorIndexBuildInfo> {
    let dest = vector_index_path(store_dir, model);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create index dir {}", parent.display()))?;
    }

    // Pass 1: find dominant dims via `length(v.vector)` without reading blob payloads.
    let (dims, pre_skipped) = detect_dominant_dims(conn, model)?;

    let vec_tmp_path = unique_temp_path(&dest, "vec");
    let vec_tmp_guard = TempFileGuard::new(vec_tmp_path.clone());
    let vec_tmp_file = open_temp_file_0600(&vec_tmp_path)?;
    let mut vec_writer = BufWriter::with_capacity(256 * 1024, vec_tmp_file);

    let mut strings_buf: Vec<u8> = Vec::new();
    let mut project_map: HashMap<String, u32> = HashMap::new();
    let mut project_entries: Vec<(u32, u32)> = Vec::new();
    let mut meta_bytes: Vec<u8> = Vec::new();
    let mut f32_buf: Vec<f32> = Vec::with_capacity(dims);
    let mut q_buf: Vec<u8> = Vec::with_capacity(dims);
    let mut count = 0usize;
    let mut skipped = pre_skipped;

    // Pass 2: stream vectors one row at a time directly to the temp file.
    if dims > 0 {
        let queries = [
            (
                true,
                "SELECT m.memory_id, m.project, m.scope, v.vector \
                 FROM auto_vectors v \
                 JOIN auto_memories m ON m.memory_id = v.ref \
                 WHERE v.model = ? AND m.status = 'active' AND m.scope IN ('coding', 'openclaw') \
                 ORDER BY m.memory_id",
            ),
            (
                false,
                "SELECT s.source_key, s.project, s.scope, v.vector \
                 FROM auto_vectors v \
                 JOIN auto_sessions s ON s.source_key = v.ref \
                 WHERE v.model = ? AND s.summary IS NOT NULL AND s.scope IN ('coding', 'openclaw') \
                 ORDER BY s.source_key",
            ),
        ];

        for (is_memory, sql) in queries {
            let mut stmt = conn.prepare(sql)?;
            let mut qrows = stmt.query(params![model])?;
            while let Some(row) = qrows.next()? {
                let blob_ref = row.get_ref(3)?.as_blob()?;
                if blob_ref.is_empty() || !blob_ref.len().is_multiple_of(4) {
                    // Already counted in `pre_skipped`.
                    continue;
                }
                if !decode_valid_f32(blob_ref, dims, &mut f32_buf) {
                    skipped += 1;
                    continue;
                }
                let reference = row.get_ref(0)?.as_str()?;
                let project = row
                    .get_ref(1)?
                    .as_str_or_null()?
                    .filter(|p| !p.is_empty());
                let scope = row.get_ref(2)?.as_str()?;

                let proj_idx = match project {
                    None => NO_PROJECT,
                    Some(p) => {
                        if let Some(&idx) = project_map.get(p) {
                            idx
                        } else {
                            let off = u32::try_from(strings_buf.len())
                                .context("vector strings arena exceeded u32")?;
                            let len = u32::try_from(p.len())
                                .context("project string length exceeded u32")?;
                            strings_buf.extend_from_slice(p.as_bytes());
                            let idx = u32::try_from(project_entries.len())
                                .context("project count exceeded u32")?;
                            project_entries.push((off, len));
                            project_map.insert(p.to_string(), idx);
                            idx
                        }
                    }
                };
                let ref_off = u32::try_from(strings_buf.len())
                    .context("vector strings arena exceeded u32")?;
                let ref_len = u32::try_from(reference.len())
                    .context("reference string length exceeded u32")?;
                strings_buf.extend_from_slice(reference.as_bytes());

                let scale = quantize_i8_into(&f32_buf, &mut q_buf);
                vec_writer
                    .write_all(&q_buf)
                    .context("stream quantized vector to temp file")?;

                let mut flags = 0u8;
                if is_memory {
                    flags |= FLAG_IS_MEMORY;
                }
                if scope == "coding" {
                    flags |= FLAG_IS_CODING_SCOPE;
                }
                meta_bytes.push(flags);
                meta_bytes.extend_from_slice(&[0u8; 3]);
                meta_bytes.extend_from_slice(&proj_idx.to_le_bytes());
                meta_bytes.extend_from_slice(&ref_off.to_le_bytes());
                meta_bytes.extend_from_slice(&ref_len.to_le_bytes());
                meta_bytes.extend_from_slice(&scale.to_le_bytes());
                count += 1;
            }
        }
    }

    drop(f32_buf);
    drop(q_buf);
    drop(project_map);

    vec_writer.flush().context("flush temp vectors file")?;
    let mut vec_tmp_file = vec_writer
        .into_inner()
        .map_err(|e| anyhow::anyhow!("finalize temp vectors buffer: {e}"))?;
    let vec_bytes_len = count
        .checked_mul(dims)
        .context("overflow computing vector matrix byte size")?;
    vec_tmp_file
        .seek(SeekFrom::Start(0))
        .context("rewind temp vectors file")?;

    let mut projects_bytes = Vec::with_capacity(project_entries.len() * PROJECT_ENTRY_SIZE);
    for (off, len) in &project_entries {
        projects_bytes.extend_from_slice(&off.to_le_bytes());
        projects_bytes.extend_from_slice(&len.to_le_bytes());
    }
    drop(project_entries);

    let strings_offset = HEADER_SIZE;
    let projects_offset = align_up(strings_offset + strings_buf.len(), 8)
        .context("overflow computing projects_offset")?;
    let metas_offset = align_up(projects_offset + projects_bytes.len(), 8)
        .context("overflow computing metas_offset")?;
    let vectors_offset = align_up(metas_offset + meta_bytes.len(), VECTOR_ALIGN)
        .context("overflow computing vectors_offset")?;
    let total_len = vectors_offset
        .checked_add(vec_bytes_len)
        .context("overflow computing total file size")?;
    let body_len = total_len - HEADER_SIZE;

    let dims_u32 = u32::try_from(dims).context("dims exceeded u32")?;
    let count_u32 = u32::try_from(count).context("count exceeded u32")?;
    let proj_count_u32 =
        u32::try_from(projects_bytes.len() / PROJECT_ENTRY_SIZE).context("project count overflow")?;

    let mut header = [0u8; HEADER_SIZE];
    header[0..8].copy_from_slice(&MAGIC);
    header[8..12].copy_from_slice(&VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&dims_u32.to_le_bytes());
    header[16..20].copy_from_slice(&count_u32.to_le_bytes());
    header[20..24].copy_from_slice(&proj_count_u32.to_le_bytes());
    header[24..32].copy_from_slice(&vectors_rev.to_le_bytes());
    header[32..40].copy_from_slice(&(strings_offset as u64).to_le_bytes());
    header[40..48].copy_from_slice(&(projects_offset as u64).to_le_bytes());
    header[48..56].copy_from_slice(&(metas_offset as u64).to_le_bytes());
    header[56..64].copy_from_slice(&(vectors_offset as u64).to_le_bytes());
    header[64..72].copy_from_slice(&(body_len as u64).to_le_bytes());

    let pad1 = projects_offset - (strings_offset + strings_buf.len());
    let pad2 = metas_offset - (projects_offset + projects_bytes.len());
    let pad3 = vectors_offset - (metas_offset + meta_bytes.len());

    let mut hasher = Sha256::new();
    hasher.update(&header[0..80]);
    hasher.update(&strings_buf);
    if pad1 > 0 {
        hasher.update(vec![0u8; pad1]);
    }
    hasher.update(&projects_bytes);
    if pad2 > 0 {
        hasher.update(vec![0u8; pad2]);
    }
    hasher.update(&meta_bytes);
    let meta_sha = hasher.finalize();
    header[80..112].copy_from_slice(&meta_sha);

    let hdr_cksum = header_checksum(&header[0..80]);
    header[112..120].copy_from_slice(&hdr_cksum);

    let bytes = write_all_atomic(&dest, |w| {
        w.write_all(&header)?;
        w.write_all(&strings_buf)?;
        if pad1 > 0 {
            w.write_all(&vec![0u8; pad1])?;
        }
        w.write_all(&projects_bytes)?;
        if pad2 > 0 {
            w.write_all(&vec![0u8; pad2])?;
        }
        w.write_all(&meta_bytes)?;
        if pad3 > 0 {
            w.write_all(&vec![0u8; pad3])?;
        }
        let mut reader = BufReader::with_capacity(256 * 1024, &mut vec_tmp_file);
        let copied = io::copy(&mut reader, w).context("copy quantized vectors to final file")?;
        if copied != vec_bytes_len as u64 {
            anyhow::bail!("vector stream length mismatch: copied {copied}, expected {vec_bytes_len}");
        }
        Ok(total_len as u64)
    })?;

    drop(vec_tmp_file);
    drop(vec_tmp_guard);

    Ok(VectorIndexBuildInfo {
        path: dest,
        model: model.to_string(),
        dims,
        count,
        skipped,
        vectors_rev,
        bytes,
    })
}

#[derive(Clone)]
struct ScoredEntry {
    score: f32,
    idx: usize,
}

impl ScoredEntry {
    #[inline]
    fn better_than(
        &self,
        other: &Self,
        ref_cmp: impl FnOnce(usize, usize) -> Ordering,
    ) -> bool {
        match self.score.total_cmp(&other.score) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => ref_cmp(self.idx, other.idx) == Ordering::Less,
        }
    }
}

/// Low-RSS reader for `vectors.<slug>.s2mv` sidecars.
/// Keeps only the compact header/strings/metadata resident in RAM and streams the
/// `i8` vector matrix via striped `pread` (`read_exact_at`).
pub struct MmapVectorIndex {
    file: File,
    header_meta: Vec<u8>,
    dims: usize,
    count: usize,
    project_count: usize,
    vectors_rev: i64,
    strings_offset: usize,
    projects_offset: usize,
    metas_offset: usize,
    vectors_offset: usize,
}

struct ScanParams<'a> {
    q_i8: &'a [i8],
    q_scale: f32,
    target_project_idx: Option<u32>,
    openclaw_only: bool,
    per_kind_k: usize,
    next_row: &'a AtomicUsize,
    io_error: &'a AtomicBool,
    stripe_rows: usize,
}

impl MmapVectorIndex {
    /// Open `path` if it exists, passes header/bounds checks, and matches `expected_rev`.
    /// Returns `None` silently on missing, stale, truncated, or corrupt files.
    pub fn open_if_fresh(path: &Path, expected_rev: i64) -> Option<Self> {
        let file = File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        let file_len = usize::try_from(meta.len()).ok()?;
        if file_len < HEADER_SIZE {
            return None;
        }
        let mut header = [0u8; HEADER_SIZE];
        read_exact_at_offset(&file, &mut header, 0).ok()?;

        if header.get(0..8)? != MAGIC.as_slice() {
            return None;
        }
        if read_u32_le(&header, 8)? != VERSION {
            return None;
        }
        let expected_cksum = header_checksum(header.get(0..80)?);
        if header.get(112..120)? != expected_cksum.as_slice() {
            return None;
        }
        let dims = usize::try_from(read_u32_le(&header, 12)?).ok()?;
        let count = usize::try_from(read_u32_le(&header, 16)?).ok()?;
        let project_count = usize::try_from(read_u32_le(&header, 20)?).ok()?;
        let vectors_rev = read_i64_le(&header, 24)?;
        if vectors_rev != expected_rev {
            return None;
        }
        let strings_offset = usize::try_from(read_u64_le(&header, 32)?).ok()?;
        let projects_offset = usize::try_from(read_u64_le(&header, 40)?).ok()?;
        let metas_offset = usize::try_from(read_u64_le(&header, 48)?).ok()?;
        let vectors_offset = usize::try_from(read_u64_le(&header, 56)?).ok()?;
        let body_len = usize::try_from(read_u64_le(&header, 64)?).ok()?;

        if HEADER_SIZE.checked_add(body_len)? != file_len {
            return None;
        }
        if strings_offset != HEADER_SIZE {
            return None;
        }
        if !vectors_offset.is_multiple_of(VECTOR_ALIGN) {
            return None;
        }
        let projects_bytes = project_count.checked_mul(PROJECT_ENTRY_SIZE)?;
        let metas_bytes = count.checked_mul(META_ENTRY_SIZE)?;
        let vec_bytes = count.checked_mul(dims)?;

        if strings_offset > projects_offset {
            return None;
        }
        if projects_offset.checked_add(projects_bytes)? > metas_offset {
            return None;
        }
        if metas_offset.checked_add(metas_bytes)? > vectors_offset {
            return None;
        }
        if vectors_offset.checked_add(vec_bytes)? != file_len {
            return None;
        }
        if count > 0 && dims == 0 {
            return None;
        }

        // Load ONLY header + strings + projects + metadata (never the `i8` matrix).
        let mut header_meta = vec![0u8; vectors_offset];
        header_meta[..HEADER_SIZE].copy_from_slice(&header);
        if vectors_offset > HEADER_SIZE {
            read_exact_at_offset(&file, &mut header_meta[HEADER_SIZE..], HEADER_SIZE as u64)
                .ok()?;
        }

        Some(Self {
            file,
            header_meta,
            dims,
            count,
            project_count,
            vectors_rev,
            strings_offset,
            projects_offset,
            metas_offset,
            vectors_offset,
        })
    }

    pub fn dims(&self) -> usize {
        self.dims
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn vectors_rev(&self) -> i64 {
        self.vectors_rev
    }

    #[inline]
    fn strings_slice(&self) -> Option<&[u8]> {
        self.header_meta.get(self.strings_offset..self.projects_offset)
    }

    #[inline]
    fn project_str(&self, project_idx: u32) -> Option<&str> {
        let idx = usize::try_from(project_idx).ok()?;
        if idx >= self.project_count {
            return None;
        }
        let entry_off = self
            .projects_offset
            .checked_add(idx.checked_mul(PROJECT_ENTRY_SIZE)?)?;
        let off = usize::try_from(read_u32_le(&self.header_meta, entry_off)?).ok()?;
        let len = usize::try_from(read_u32_le(&self.header_meta, entry_off.checked_add(4)?)?).ok()?;
        let strings = self.strings_slice()?;
        let slice = strings.get(off..off.checked_add(len)?)?;
        std::str::from_utf8(slice).ok()
    }

    #[inline]
    fn find_project_idx(&self, project: &str) -> Option<u32> {
        for i in 0..self.project_count {
            let idx = u32::try_from(i).ok()?;
            if self.project_str(idx) == Some(project) {
                return Some(idx);
            }
        }
        None
    }

    #[inline]
    fn meta_at(&self, row_idx: usize) -> Option<(u8, u32, u32, u32, f32)> {
        if row_idx >= self.count {
            return None;
        }
        let off = self
            .metas_offset
            .checked_add(row_idx.checked_mul(META_ENTRY_SIZE)?)?;
        let flags = *self.header_meta.get(off)?;
        let project_idx = read_u32_le(&self.header_meta, off + 4)?;
        let ref_off = read_u32_le(&self.header_meta, off + 8)?;
        let ref_len = read_u32_le(&self.header_meta, off + 12)?;
        let scale = read_f32_le(&self.header_meta, off + 16)?;
        if !scale.is_finite() {
            return None;
        }
        Some((flags, project_idx, ref_off, ref_len, scale))
    }

    #[inline]
    fn ref_str(&self, ref_off: u32, ref_len: u32) -> Option<&str> {
        let off = usize::try_from(ref_off).ok()?;
        let len = usize::try_from(ref_len).ok()?;
        let strings = self.strings_slice()?;
        let slice = strings.get(off..off.checked_add(len)?)?;
        std::str::from_utf8(slice).ok()
    }

    #[inline]
    fn row_ref_str(&self, row_idx: usize) -> Option<&str> {
        let (_, _, ref_off, ref_len, _) = self.meta_at(row_idx)?;
        self.ref_str(ref_off, ref_len)
    }

    /// Full integrity check verifying `meta_sha256` and every entry's bounds/UTF-8.
    pub fn verify_integrity(&self) -> bool {
        let Some(header_prefix) = self.header_meta.get(0..80) else {
            return false;
        };
        let Some(stored_sha) = self.header_meta.get(80..112) else {
            return false;
        };
        let Some(strings_and_pad) = self.header_meta.get(self.strings_offset..self.metas_offset)
        else {
            return false;
        };
        let Some(meta_end) = self
            .count
            .checked_mul(META_ENTRY_SIZE)
            .and_then(|n| self.metas_offset.checked_add(n))
        else {
            return false;
        };
        let Some(metas_bytes) = self.header_meta.get(self.metas_offset..meta_end) else {
            return false;
        };
        let mut hasher = Sha256::new();
        hasher.update(header_prefix);
        hasher.update(strings_and_pad);
        hasher.update(metas_bytes);
        if hasher.finalize().as_slice() != stored_sha {
            return false;
        }
        for i in 0..self.project_count {
            let Ok(idx) = u32::try_from(i) else {
                return false;
            };
            if self.project_str(idx).is_none() {
                return false;
            }
        }
        for i in 0..self.count {
            let Some((_, project_idx, ref_off, ref_len, _)) = self.meta_at(i) else {
                return false;
            };
            if project_idx != NO_PROJECT && self.project_str(project_idx).is_none() {
                return false;
            }
            if self.ref_str(ref_off, ref_len).is_none() {
                return false;
            }
        }
        true
    }

    fn insert_top_k(&self, heap: &mut Vec<ScoredEntry>, entry: ScoredEntry, k: usize) {
        if k == 0 {
            return;
        }
        if heap.len() < k {
            heap.push(entry);
            return;
        }
        let mut worst_pos = 0usize;
        for i in 1..heap.len() {
            if heap[worst_pos].better_than(&heap[i], |a, b| {
                self.row_ref_str(a).cmp(&self.row_ref_str(b))
            }) {
                worst_pos = i;
            }
        }
        if entry.better_than(&heap[worst_pos], |a, b| {
            self.row_ref_str(a).cmp(&self.row_ref_str(b))
        }) {
            heap[worst_pos] = entry;
        }
    }

    fn finalize_top_k(
        &self,
        mut entries: Vec<ScoredEntry>,
        is_memory: bool,
    ) -> Vec<VectorCandidate> {
        entries.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| self.row_ref_str(a.idx).cmp(&self.row_ref_str(b.idx)))
        });
        entries
            .into_iter()
            .filter_map(|e| {
                let reference = self.row_ref_str(e.idx)?.to_string();
                Some(VectorCandidate {
                    reference,
                    is_memory,
                    approx_score: e.score,
                })
            })
            .collect()
    }

    fn scan_stripe_range(&self, params: &ScanParams<'_>) -> (Vec<ScoredEntry>, Vec<ScoredEntry>) {
        let dims = self.dims;
        let stripe_rows = params.stripe_rows;
        let mut buf = vec![0u8; stripe_rows.saturating_mul(dims)];
        let mut mem_top: Vec<ScoredEntry> = Vec::with_capacity(params.per_kind_k);
        let mut ses_top: Vec<ScoredEntry> = Vec::with_capacity(params.per_kind_k);

        loop {
            if params.io_error.load(AtomicOrdering::Relaxed) {
                break;
            }
            let start_row = params
                .next_row
                .fetch_add(stripe_rows, AtomicOrdering::Relaxed);
            if start_row >= self.count {
                break;
            }
            let rows_here = stripe_rows.min(self.count - start_row);
            let byte_len = match rows_here.checked_mul(dims) {
                Some(n) => n,
                None => {
                    params.io_error.store(true, AtomicOrdering::Relaxed);
                    break;
                }
            };
            let file_off = match start_row
                .checked_mul(dims)
                .and_then(|n| self.vectors_offset.checked_add(n))
            {
                Some(o) => o as u64,
                None => {
                    params.io_error.store(true, AtomicOrdering::Relaxed);
                    break;
                }
            };
            let dst = &mut buf[..byte_len];
            if read_exact_at_offset(&self.file, dst, file_off).is_err() {
                params.io_error.store(true, AtomicOrdering::Relaxed);
                break;
            }
            let all_i8 = bytes_as_i8(dst);
            for r in 0..rows_here {
                let row_idx = start_row + r;
                let Some((flags, proj_idx, _, _, scale)) = self.meta_at(row_idx) else {
                    continue;
                };
                if params.openclaw_only && (flags & FLAG_IS_CODING_SCOPE) != 0 {
                    continue;
                }
                if let Some(wanted) = params.target_project_idx {
                    if proj_idx != wanted {
                        continue;
                    }
                }
                let row_start = r * dims;
                let row_vec = &all_i8[row_start..row_start + dims];
                let dot = dot_i8(params.q_i8, row_vec);
                let score = (dot as f32) * params.q_scale * scale;
                let entry = ScoredEntry {
                    score,
                    idx: row_idx,
                };
                if (flags & FLAG_IS_MEMORY) != 0 {
                    self.insert_top_k(&mut mem_top, entry, params.per_kind_k);
                } else {
                    self.insert_top_k(&mut ses_top, entry, params.per_kind_k);
                }
            }
        }
        (mem_top, ses_top)
    }

    /// Return `(top_memories, top_sessions)` using striped `pread` and hardware NEON/dotprod
    /// `i32` dot products across at most 8 worker threads (<= 2 MB buffer per thread).
    /// Gracefully returns empty vectors if `query_norm.len() != self.dims`, `count == 0`, or
    /// `per_kind_k == 0`.
    pub fn search_top_k(
        &self,
        query_norm: &[f32],
        project: Option<&str>,
        openclaw_only: bool,
        per_kind_k: usize,
    ) -> (Vec<VectorCandidate>, Vec<VectorCandidate>) {
        if self.count == 0 || self.dims == 0 || per_kind_k == 0 || query_norm.len() != self.dims {
            return (Vec::new(), Vec::new());
        }
        if query_norm.iter().any(|x| !x.is_finite()) {
            return (Vec::new(), Vec::new());
        }

        let target_project_idx = match project {
            None => None,
            Some(p) => match self.find_project_idx(p) {
                Some(idx) => Some(idx),
                None => return (Vec::new(), Vec::new()),
            },
        };

        let (q_scale, q_i8) = quantize_i8(query_norm);
        let stripe_rows = (STRIPE_BUFFER_BYTES / self.dims).max(1).min(self.count);
        let num_threads = if self.count < SEQ_SCAN_THRESHOLD {
            1
        } else {
            let max_stripes = self.count.div_ceil(stripe_rows).max(1);
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, MAX_SCAN_THREADS)
                .min(max_stripes)
        };

        let next_row = AtomicUsize::new(0);
        let io_error = AtomicBool::new(false);
        let params = ScanParams {
            q_i8: &q_i8,
            q_scale,
            target_project_idx,
            openclaw_only,
            per_kind_k,
            next_row: &next_row,
            io_error: &io_error,
            stripe_rows,
        };
        let (mem_top, ses_top) = if num_threads <= 1 {
            self.scan_stripe_range(&params)
        } else {
            let mut merged_mem: Vec<ScoredEntry> = Vec::with_capacity(per_kind_k);
            let mut merged_ses: Vec<ScoredEntry> = Vec::with_capacity(per_kind_k);
            std::thread::scope(|s| {
                let handles: Vec<_> = (0..num_threads)
                    .map(|_| s.spawn(|| self.scan_stripe_range(&params)))
                    .collect();
                for h in handles {
                    if let Ok((local_mem, local_ses)) = h.join() {
                        for e in local_mem {
                            self.insert_top_k(&mut merged_mem, e, per_kind_k);
                        }
                        for e in local_ses {
                            self.insert_top_k(&mut merged_ses, e, per_kind_k);
                        }
                    } else {
                        io_error.store(true, AtomicOrdering::Relaxed);
                    }
                }
            });
            (merged_mem, merged_ses)
        };

        if io_error.load(AtomicOrdering::Relaxed) {
            return (Vec::new(), Vec::new());
        }

        (
            self.finalize_top_k(mem_top, true),
            self.finalize_top_k(ses_top, false),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simd_dot_matches_scalar_exact() {
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut next_i8 = || -> i8 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed & 0xFF) as i8
        };

        for len in [0usize, 1, 15, 16, 63, 64, 127, 3072] {
            // Random full-range i8 (-128..=127)
            let a: Vec<i8> = (0..len).map(|_| next_i8()).collect();
            let b: Vec<i8> = (0..len).map(|_| next_i8()).collect();
            let scalar = dot_i8_16(&a, &b);
            assert_eq!(dot_i8(&a, &b), scalar, "dispatch mismatch len={len}");
            #[cfg(target_arch = "aarch64")]
            unsafe {
                if std::arch::is_aarch64_feature_detected!("neon") {
                    assert_eq!(dot_i8_neon(&a, &b), scalar, "neon mismatch len={len}");
                }
                if std::arch::is_aarch64_feature_detected!("dotprod") {
                    assert_eq!(dot_i8_dotprod(&a, &b), scalar, "dotprod mismatch len={len}");
                }
            }

            // Worst-case extremes: all -128 * -128 and alternating -128, 127
            let neg = vec![-128i8; len];
            let pos = vec![127i8; len];
            let alt: Vec<i8> = (0..len).map(|i| if i % 2 == 0 { -128 } else { 127 }).collect();
            for (lhs, rhs, tag) in [
                (&neg, &neg, "neg_neg"),
                (&neg, &pos, "neg_pos"),
                (&alt, &neg, "alt_neg"),
                (&alt, &pos, "alt_pos"),
            ] {
                let s = dot_i8_16(lhs, rhs);
                assert_eq!(dot_i8(lhs, rhs), s, "{tag} dispatch len={len}");
                #[cfg(target_arch = "aarch64")]
                unsafe {
                    if std::arch::is_aarch64_feature_detected!("neon") {
                        assert_eq!(dot_i8_neon(lhs, rhs), s, "{tag} neon len={len}");
                    }
                    if std::arch::is_aarch64_feature_detected!("dotprod") {
                        assert_eq!(dot_i8_dotprod(lhs, rhs), s, "{tag} dotprod len={len}");
                    }
                }
            }
        }
    }
}
