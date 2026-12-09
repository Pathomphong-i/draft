use crate::error::AgentError;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(unix)]
fn is_retryable_flock_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN || code == libc::EINTR
    )
}

#[cfg(unix)]
fn verify_locked_inode(file: &File, lock_path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let fd_meta = file.metadata()?;
    match fs::symlink_metadata(lock_path) {
        Ok(path_meta) => Ok(path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// RAII exclusive advisory file lock backed by `flock(2)` on Unix.
pub(crate) struct FileLockGuard {
    file: Option<File>,
}

impl FileLockGuard {
    pub(crate) fn acquire(lock_path: &Path) -> Result<Self, AgentError> {
        Self::acquire_timeout(lock_path, DEFAULT_LOCK_TIMEOUT)
    }

    pub(crate) fn acquire_timeout(lock_path: &Path, timeout: Duration) -> Result<Self, AgentError> {
        if let Some(parent) = lock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        if let Ok(meta) = fs::symlink_metadata(lock_path) {
            if meta.file_type().is_symlink() {
                return Err(AgentError::LockError(format!(
                    "Refusing to lock symbolic link '{}'",
                    lock_path.display()
                )));
            }
        }

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let start = Instant::now();
            let mut backoff_ms = 1u64;

            loop {
                let file = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(lock_path)?;

                let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if ret == 0 {
                    match verify_locked_inode(&file, lock_path) {
                        Ok(true) => return Ok(Self { file: Some(file) }),
                        Ok(false) => {
                            unsafe {
                                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                            }
                            if start.elapsed() >= timeout {
                                return Err(AgentError::LockError(format!(
                                    "Timed out acquiring lock '{}'",
                                    lock_path.display()
                                )));
                            }
                            std::thread::sleep(Duration::from_millis(backoff_ms));
                            backoff_ms = (backoff_ms * 2).min(10);
                            continue;
                        }
                        Err(err) => {
                            unsafe {
                                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                            }
                            return Err(AgentError::Io(err));
                        }
                    }
                }

                let err = io::Error::last_os_error();
                if !is_retryable_flock_error(&err) {
                    return Err(AgentError::Io(err));
                }

                if start.elapsed() >= timeout {
                    return Err(AgentError::LockError(format!(
                        "Timed out acquiring lock '{}'",
                        lock_path.display()
                    )));
                }

                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(10);
            }
        }

        #[cfg(not(unix))]
        {
            let _ = timeout;
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(lock_path)?;
            Ok(Self { file: Some(file) })
        }
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            if let Some(file) = self.file.take() {
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.file.take();
        }
    }
}

/// Atomically writes `data` to `path` using a sibling `NamedTempFile`, `sync_all()`, and `persist()`.
pub(crate) fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), AgentError> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p
        }
        _ => Path::new("."),
    };
    atomic_write_bytes_via_dir(parent, path, data)
}

/// Atomically writes `data` to `target_path` by staging a `NamedTempFile` inside `tmp_dir`,
/// calling `sync_all()`, and atomically persisting to `target_path`.
pub(crate) fn atomic_write_bytes_via_dir(
    tmp_dir: &Path,
    target_path: &Path,
    data: &[u8],
) -> Result<(), AgentError> {
    fs::create_dir_all(tmp_dir)?;
    if let Some(parent) = target_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut tmp = NamedTempFile::new_in(tmp_dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(target_path)
        .map_err(|e| AgentError::Io(e.error))?;
    Ok(())
}
