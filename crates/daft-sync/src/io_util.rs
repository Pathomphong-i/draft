use crate::error::SyncError;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use tempfile::NamedTempFile;

/// Default maximum log file size before rotation (10 MiB).
pub(crate) const MAX_LOG_SIZE_BYTES: u64 = 10 * 1024 * 1024;

/// Atomically writes `data` to `path` via a sibling `NamedTempFile`, `sync_all()`, and `persist()`.
pub(crate) fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), SyncError> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p
        }
        _ => Path::new("."),
    };

    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| SyncError::Io(e.error))?;
    Ok(())
}

/// Exclusive advisory file lock guard backed by POSIX `flock`.
///
/// Never unlinks the lock file on drop so POSIX inode-level mutual exclusion remains intact.
pub(crate) struct FileLockGuard {
    file: File,
}

impl FileLockGuard {
    pub(crate) fn acquire(lock_path: &Path) -> Result<Self, SyncError> {
        if let Some(parent) = lock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            loop {
                let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if ret == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(SyncError::Io(err));
            }
        }

        Ok(Self { file })
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

/// Rotates `log_path` to `<log_path>.1` (keeping 1 backup) when its size reaches `max_bytes`.
///
/// Caller must hold the corresponding log `FileLockGuard`.
pub(crate) fn rotate_log_if_needed(log_path: &Path, max_bytes: u64) -> Result<(), SyncError> {
    let size = match fs::metadata(log_path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(SyncError::Io(e)),
    };

    if size < max_bytes {
        return Ok(());
    }

    let mut backup_os = log_path.as_os_str().to_os_string();
    backup_os.push(".1");
    let backup_path = std::path::PathBuf::from(backup_os);

    fs::rename(log_path, backup_path)?;
    Ok(())
}
