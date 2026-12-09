use crate::error::ConvergenceError;
use daft_dimension::lock::DimensionLockError;
use daft_dimension::{
    validate_dimension_name, DimensionError, DimensionLockGuard, DimensionManager,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum number of dimensions that can be locked simultaneously to prevent
/// file descriptor exhaustion (`EMFILE`).
pub const MAX_SIMULTANEOUS_DIMENSION_LOCKS: usize = 200;

const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

thread_local! {
    /// Tracks `(canonical_dimensions_dir, dimension_name) -> refcount` held via
    /// `MultiDimensionLockGuard` on the current thread so nested convergence calls
    /// inside an outer `MultiDimensionLockGuard` (e.g. `daft-sync` calling `SpliceEngine`)
    /// do not self-deadlock on POSIX `flock` per-FD locks.
    static THREAD_HELD_LOCKS: RefCell<HashMap<(PathBuf, String), usize>> =
        RefCell::new(HashMap::new());
}

fn canonical_dims_dir(dims_dir: &Path) -> PathBuf {
    if let Ok(canon) = dims_dir.canonicalize() {
        return canon;
    }
    if let (Some(parent), Some(name)) = (dims_dir.parent(), dims_dir.file_name()) {
        if let Ok(canon_parent) = parent.canonicalize() {
            return canon_parent.join(name);
        }
    }
    dims_dir.to_path_buf()
}

fn map_lock_error(dim: &str, err: DimensionLockError) -> ConvergenceError {
    match err {
        DimensionLockError::DimensionNotFound(d) => ConvergenceError::DimensionNotFound(d),
        DimensionLockError::InvalidDimensionName(d) => {
            ConvergenceError::Dimension(DimensionError::InvalidName(d))
        }
        other => ConvergenceError::LockFailure(dim.to_string(), other.to_string()),
    }
}

fn prepare_sorted_dims(
    dim_manager: &DimensionManager,
    mut dims: Vec<String>,
) -> Result<Vec<String>, ConvergenceError> {
    let dims_dir = dim_manager.dimensions_dir();

    // Validate every name before deduplication/locking so malformed names are always rejected.
    for dim in &dims {
        validate_dimension_name(dim)?;
    }

    // Canonical lexicographical order + dedup to eliminate AB-BA deadlocks and self-deadlocks.
    dims.sort();
    dims.dedup();

    if dims.len() > MAX_SIMULTANEOUS_DIMENSION_LOCKS {
        return Err(ConvergenceError::General(format!(
            "Cannot lock {} dimensions simultaneously (maximum is {} to avoid file descriptor exhaustion)",
            dims.len(),
            MAX_SIMULTANEOUS_DIMENSION_LOCKS
        )));
    }

    // Verify all non-mainline dimensions exist (and are not symlinks) before acquiring any lock.
    for dim in &dims {
        if dim == "mainline" {
            continue;
        }
        let dim_dir = dims_dir.join(dim);
        match fs::symlink_metadata(&dim_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(ConvergenceError::Dimension(DimensionError::InvalidName(
                        dim.clone(),
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(ConvergenceError::DimensionNotFound(dim.clone()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConvergenceError::DimensionNotFound(dim.clone()));
            }
            Err(e) => return Err(ConvergenceError::Io(e)),
        }
    }

    Ok(dims)
}

pub struct MultiDimensionLockGuard {
    guards: Vec<DimensionLockGuard>,
    held_keys: Vec<(PathBuf, String)>,
}

impl MultiDimensionLockGuard {
    /// Acquires exclusive advisory locks on all specified dimensions (including `"mainline"`)
    /// in canonical lexicographical order to guarantee deadlock freedom.
    pub fn acquire(
        dim_manager: &DimensionManager,
        dims: Vec<String>,
    ) -> Result<Self, ConvergenceError> {
        let dims = prepare_sorted_dims(dim_manager, dims)?;
        let dims_dir = dim_manager.dimensions_dir();
        let mut guards = Vec::with_capacity(dims.len());

        for dim in &dims {
            let guard = DimensionLockGuard::acquire_timeout(
                dims_dir,
                dim,
                None,
                "convergence",
                LOCK_ACQUIRE_TIMEOUT,
            )
            .map_err(|e| map_lock_error(dim, e))?;
            guards.push(guard);
        }

        let canon_dir = canonical_dims_dir(dims_dir);
        let mut held_keys = Vec::with_capacity(dims.len());
        THREAD_HELD_LOCKS.with(|cell| {
            let mut map = cell.borrow_mut();
            for dim in dims {
                let key = (canon_dir.clone(), dim);
                *map.entry(key.clone()).or_insert(0) += 1;
                held_keys.push(key);
            }
        });

        Ok(Self { guards, held_keys })
    }

    /// Internal lock acquisition used by convergence engines.
    ///
    /// If the current thread already holds an enclosing `MultiDimensionLockGuard` covering
    /// *every* requested dimension for the same repository, validates all dimensions and reuses
    /// the outer lock set without re-opening `flock` file descriptors (avoiding same-thread
    /// self-deadlock when callers like `daft-sync` hold `MultiDimensionLockGuard` across engine calls).
    /// Otherwise, performs full `Self::acquire`.
    pub(crate) fn acquire_internal(
        dim_manager: &DimensionManager,
        dims: Vec<String>,
    ) -> Result<Self, ConvergenceError> {
        let sorted_dims = prepare_sorted_dims(dim_manager, dims)?;
        let canon_dir = canonical_dims_dir(dim_manager.dimensions_dir());

        let all_already_held = !sorted_dims.is_empty()
            && THREAD_HELD_LOCKS.with(|cell| {
                let map = cell.borrow();
                sorted_dims.iter().all(|dim| {
                    map.get(&(canon_dir.clone(), dim.clone()))
                        .copied()
                        .unwrap_or(0)
                        > 0
                })
            });

        if all_already_held {
            return Ok(Self {
                guards: Vec::new(),
                held_keys: Vec::new(),
            });
        }

        Self::acquire(dim_manager, sorted_dims)
    }
}

impl Drop for MultiDimensionLockGuard {
    fn drop(&mut self) {
        // Release OS locks in reverse acquisition order first, then clear thread-local entries.
        while let Some(guard) = self.guards.pop() {
            drop(guard);
        }
        if !self.held_keys.is_empty() {
            let keys = std::mem::take(&mut self.held_keys);
            THREAD_HELD_LOCKS.with(|cell| {
                let mut map = cell.borrow_mut();
                for key in keys {
                    if let Some(count) = map.get_mut(&key) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            map.remove(&key);
                        }
                    }
                }
            });
        }
    }
}
