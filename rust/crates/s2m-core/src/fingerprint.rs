use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
#[cfg(not(unix))]
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

const CHUNK_SIZE: usize = 1 << 20;

fn mtime_ns(metadata: &fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.mtime_nsec())
    }
    #[cfg(not(unix))]
    {
        metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64)
    }
}

/// Digest of the file bytes streamed in 1 MiB chunks plus `st_mtime_ns`.
///
/// Mirrors Python's `state.fingerprint.source_file_fingerprint`.
pub fn source_file_fingerprint(path: &Path) -> (String, i64) {
    let Ok(metadata) = fs::metadata(path) else {
        return (String::new(), 0);
    };
    let modified_ns = mtime_ns(&metadata);
    let Ok(mut file) = File::open(path) else {
        return (String::new(), modified_ns);
    };

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return (String::new(), modified_ns),
        }
    }
    (format!("sha256:{}", hex::encode(hasher.finalize())), modified_ns)
}
