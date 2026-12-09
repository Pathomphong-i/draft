//! Shared internal filesystem stat-cache and constant-memory streaming blob hashing helpers.

use daft_core::cas::ObjectId;
use daft_core::index::{IndexEntry, IndexTime};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::time::UNIX_EPOCH;

/// Extracts a file's modification time as a `daft_core::index::IndexTime`.
pub(crate) fn metadata_mtime(meta: &fs::Metadata) -> IndexTime {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| IndexTime {
            sec: d.as_secs() as u32,
            nsec: d.subsec_nanos(),
        })
        .unwrap_or_default()
}

/// Returns `true` when `file_mtime` is strictly older than `index_mtime`, guaranteeing the file
/// cannot be racily clean within the same filesystem timestamp tick as the index write.
pub(crate) fn is_not_racily_clean(file_mtime: IndexTime, index_mtime: Option<IndexTime>) -> bool {
    let Some(idx_mt) = index_mtime else {
        return false;
    };
    if file_mtime.sec == 0 {
        return false;
    }
    file_mtime.sec < idx_mt.sec
        || (file_mtime.sec == idx_mt.sec && file_mtime.nsec != 0 && file_mtime.nsec < idx_mt.nsec)
}

/// Stream-hashes a regular file on disk as a Daft blob (`blob <len>\0<bytes>`) in constant memory.
pub(crate) fn stream_hash_file_as_blob(path: &Path) -> io::Result<ObjectId> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut hasher = Sha256::new();
    hasher.update(format!("blob {}\0", len).as_bytes());

    let mut buf = [0u8; 8192];
    let mut total_read: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_read += n as u64;
    }

    // If the file changed size mid-read, fall back to hashing exact bytes so OID stays consistent.
    if total_read != len {
        let data = fs::read(path)?;
        let mut h = Sha256::new();
        h.update(format!("blob {}\0", data.len()).as_bytes());
        h.update(&data);
        return Ok(ObjectId::from_bytes(h.finalize().into()));
    }

    Ok(ObjectId::from_bytes(hasher.finalize().into()))
}

/// Checks whether a regular file on disk has been modified relative to `idx_entry`.
///
/// Fast-paths clean files using `(file_size, mtime)` with a racily-clean guard so clean files
/// never trigger disk reads or hashing. When `mtime` differs or is racily clean, stream-hashes
/// the file in constant memory without allocating the full blob in RAM.
pub(crate) fn is_regular_file_modified(
    path: &Path,
    meta: &fs::Metadata,
    idx_entry: &IndexEntry,
    index_file_mtime: Option<IndexTime>,
) -> io::Result<bool> {
    if meta.len() != idx_entry.file_size as u64 {
        return Ok(true);
    }

    let disk_mtime = metadata_mtime(meta);
    if idx_entry.mtime.sec != 0
        && disk_mtime == idx_entry.mtime
        && is_not_racily_clean(disk_mtime, index_file_mtime)
    {
        return Ok(false);
    }

    let disk_oid = stream_hash_file_as_blob(path)?;
    Ok(disk_oid != idx_entry.oid)
}
