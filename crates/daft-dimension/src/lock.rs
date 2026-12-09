//! Fine-Grained Per-Dimension Concurrency & Locking for Daft.
//!
//! Provides advisory kernel-level file locking (`flock`) paired with JSON process metadata
//! for automated crash recovery and full agent observability.
//! Cross-dimension operations never collide: Dimension A's lock is completely independent
//! of Dimension B's lock.

use crate::dimension::safe_child_path;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thiserror::Error;

const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Error, Debug)]
pub enum DimensionLockError {
    #[error("Dimension '{0}' not found")]
    DimensionNotFound(String),

    #[error("Invalid dimension name: '{0}'")]
    InvalidDimensionName(String),

    #[error("Dimension '{dimension}' lock is held by another process: {holder:?}")]
    LockContention {
        dimension: String,
        holder: Option<LockInfo>,
    },

    #[error("I/O error during lock operation: {0}")]
    Io(#[from] io::Error),

    #[error("Lock metadata JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Metadata recorded inside the dimension `.lock` file while held.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockInfo {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub operation: String,
    pub acquired_at: String,
}

fn read_holder_info_gracefully(lock_path: &Path) -> Option<LockInfo> {
    for attempt in 0..2 {
        let mut content = String::new();
        if let Ok(mut reader) = File::open(lock_path) {
            if reader.read_to_string(&mut content).is_ok() {
                if let Ok(info) = serde_json::from_str::<LockInfo>(&content) {
                    return Some(info);
                }
            }
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    None
}

fn write_lock_info_inplace(file: &mut File, info: &LockInfo) -> io::Result<()> {
    let json = serde_json::to_string_pretty(info)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let bytes = json.as_bytes();
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.flush()?;
    Ok(())
}

#[cfg(unix)]
fn is_retryable_flock_error(err: &io::Error) -> bool {
    match err.raw_os_error() {
        Some(code) => code == libc::EWOULDBLOCK || code == libc::EAGAIN || code == libc::EINTR,
        None => false,
    }
}

#[cfg(unix)]
fn is_eintr(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::EINTR)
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

/// RAII lock guard for an exclusive dimension lock.
/// Automatically unlocks the advisory kernel `flock` and truncates metadata on `drop`.
#[derive(Debug)]
pub struct DimensionLockGuard {
    dimension_id: String,
    lock_path: PathBuf,
    file: Option<File>,
}

impl DimensionLockGuard {
    /// Acquires the exclusive dimension lock with the default timeout (30 seconds).
    pub fn acquire(
        dimensions_dir: &Path,
        dimension_id: &str,
        agent_id: Option<&str>,
        operation: &str,
    ) -> Result<Self, DimensionLockError> {
        Self::acquire_timeout(
            dimensions_dir,
            dimension_id,
            agent_id,
            operation,
            DEFAULT_LOCK_TIMEOUT,
        )
    }

    /// Attempts non-blocking acquisition of the dimension lock.
    pub fn try_acquire(
        dimensions_dir: &Path,
        dimension_id: &str,
        agent_id: Option<&str>,
        operation: &str,
    ) -> Result<Self, DimensionLockError> {
        Self::acquire_timeout(
            dimensions_dir,
            dimension_id,
            agent_id,
            operation,
            Duration::ZERO,
        )
    }

    /// Acquires the dimension lock, waiting up to `timeout` before failing.
    pub fn acquire_timeout(
        dimensions_dir: &Path,
        dimension_id: &str,
        agent_id: Option<&str>,
        operation: &str,
        timeout: Duration,
    ) -> Result<Self, DimensionLockError> {
        let dim_dir = safe_child_path(dimensions_dir, dimension_id)
            .map_err(|_| DimensionLockError::InvalidDimensionName(dimension_id.to_string()))?;

        if dimension_id == "mainline" {
            fs::create_dir_all(&dim_dir)?;
        } else if !dim_dir.exists() {
            return Err(DimensionLockError::DimensionNotFound(
                dimension_id.to_string(),
            ));
        }

        let lock_path = dim_dir.join(".lock");
        let start = Instant::now();

        loop {
            if dimension_id != "mainline" && !dim_dir.exists() {
                return Err(DimensionLockError::DimensionNotFound(
                    dimension_id.to_string(),
                ));
            }

            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
            {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound && dimension_id != "mainline" => {
                    return Err(DimensionLockError::DimensionNotFound(
                        dimension_id.to_string(),
                    ));
                }
                Err(e) => return Err(DimensionLockError::Io(e)),
            };

            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };

                if ret == 0 {
                    // Verify locked fd still corresponds to the live inode at `lock_path`
                    // so concurrent delete/rename cannot split locks across unlinked vs new inodes.
                    let inode_ok = verify_locked_inode(&file, &lock_path)?;
                    if !inode_ok {
                        unsafe {
                            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                        }
                        drop(file);
                        if dimension_id != "mainline" && !dim_dir.exists() {
                            return Err(DimensionLockError::DimensionNotFound(
                                dimension_id.to_string(),
                            ));
                        }
                        if start.elapsed() >= timeout {
                            return Err(DimensionLockError::LockContention {
                                dimension: dimension_id.to_string(),
                                holder: read_holder_info_gracefully(&lock_path),
                            });
                        }
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }

                    // Lock acquired on verified live inode: inscribe process metadata.
                    let mut file = file;
                    let info = LockInfo {
                        pid: std::process::id(),
                        agent_id: agent_id.map(|s| s.to_string()),
                        operation: operation.to_string(),
                        acquired_at: chrono::Utc::now().to_rfc3339(),
                    };
                    if let Err(e) = write_lock_info_inplace(&mut file, &info) {
                        unsafe {
                            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                        }
                        return Err(DimensionLockError::Io(e));
                    }

                    return Ok(Self {
                        dimension_id: dimension_id.to_string(),
                        lock_path,
                        file: Some(file),
                    });
                }

                let err = io::Error::last_os_error();
                if !is_retryable_flock_error(&err) {
                    return Err(DimensionLockError::Io(err));
                }

                if is_eintr(&err) {
                    continue;
                }
            }

            #[cfg(not(unix))]
            {
                let mut file = file;
                let info = LockInfo {
                    pid: std::process::id(),
                    agent_id: agent_id.map(|s| s.to_string()),
                    operation: operation.to_string(),
                    acquired_at: chrono::Utc::now().to_rfc3339(),
                };
                write_lock_info_inplace(&mut file, &info)?;
                return Ok(Self {
                    dimension_id: dimension_id.to_string(),
                    lock_path,
                    file: Some(file),
                });
            }

            if start.elapsed() >= timeout {
                let holder = read_holder_info_gracefully(&lock_path);
                return Err(DimensionLockError::LockContention {
                    dimension: dimension_id.to_string(),
                    holder,
                });
            }

            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// Explicitly releases the lock ahead of RAII drop.
    pub fn release(mut self) {
        self.unlock_internal();
    }

    fn unlock_internal(&mut self) {
        if let Some(file) = self.file.take() {
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let _ = file.set_len(0);
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
            }
        }
    }

    pub fn dimension_id(&self) -> &str {
        &self.dimension_id
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for DimensionLockGuard {
    fn drop(&mut self) {
        self.unlock_internal();
    }
}

/// Internal advisory file lock guard for repository-wide critical sections
/// (e.g. `.dft/.switch.lock` and namespace mutations).
#[derive(Debug)]
pub(crate) struct FileLockGuard {
    file: Option<File>,
}

impl FileLockGuard {
    pub(crate) fn acquire_timeout(
        lock_path: &Path,
        operation: &str,
        timeout: Duration,
    ) -> Result<Self, DimensionLockError> {
        if let Some(parent) = lock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let start = Instant::now();
        loop {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock_path)?;

            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if ret == 0 {
                    let inode_ok = verify_locked_inode(&file, lock_path)?;
                    if !inode_ok {
                        unsafe {
                            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                        }
                        drop(file);
                        if start.elapsed() >= timeout {
                            return Err(DimensionLockError::LockContention {
                                dimension: operation.to_string(),
                                holder: read_holder_info_gracefully(lock_path),
                            });
                        }
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }

                    let mut file = file;
                    let info = LockInfo {
                        pid: std::process::id(),
                        agent_id: None,
                        operation: operation.to_string(),
                        acquired_at: chrono::Utc::now().to_rfc3339(),
                    };
                    if let Err(e) = write_lock_info_inplace(&mut file, &info) {
                        unsafe {
                            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                        }
                        return Err(DimensionLockError::Io(e));
                    }

                    return Ok(Self { file: Some(file) });
                }

                let err = io::Error::last_os_error();
                if !is_retryable_flock_error(&err) {
                    return Err(DimensionLockError::Io(err));
                }
                if is_eintr(&err) {
                    continue;
                }
            }

            #[cfg(not(unix))]
            {
                let mut file = file;
                let info = LockInfo {
                    pid: std::process::id(),
                    agent_id: None,
                    operation: operation.to_string(),
                    acquired_at: chrono::Utc::now().to_rfc3339(),
                };
                write_lock_info_inplace(&mut file, &info)?;
                return Ok(Self { file: Some(file) });
            }

            if start.elapsed() >= timeout {
                return Err(DimensionLockError::LockContention {
                    dimension: operation.to_string(),
                    holder: read_holder_info_gracefully(lock_path),
                });
            }

            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let _ = file.set_len(0);
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
            }
        }
    }
}
