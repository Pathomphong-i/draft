//! Live State Fork Engine (`fork_dimension`).
//!
//! Spawns an isolated parallel dimension from any in-flight, dirty dimension:
//! - Captures uncommitted file modifications (unstaged changes + untracked files + symlinks)
//! - Captures the binary staging index byte-for-byte
//! - Clones working tree via CoW reflinks
//! - Preserves pristine Git/Daft history: zero dummy or intermediate commits are recorded
//! - The source dimension remains 100% undisturbed

use crate::cow::{detect_best_strategy, CowEngine};
use crate::dimension::{safe_child_path, DimensionError, DimensionMetadata};
use crate::lock::{DimensionLockGuard, FileLockGuard};
use crate::manager::{
    atomic_copy_file, is_workspace_dirty, unique_tmp_name, write_dimension_metadata_atomic,
    DimensionManager, TempDirGuard,
};
use crate::worktree::{atomic_write_bytes, resolve_head_content, resolve_root_workdir};
use daft_core::Index;
use std::fs;
use std::time::Duration;

impl DimensionManager {
    /// Forks a new dimension from the live state of `source_name`.
    pub fn fork_dimension(
        &self,
        new_name: &str,
        source_name: &str,
    ) -> Result<DimensionMetadata, DimensionError> {
        Self::validate_dimension_name(new_name)?;
        Self::validate_dimension_name(source_name)?;

        if new_name == "mainline" {
            return Err(DimensionError::AlreadyExists("mainline".to_string()));
        }

        let target_dir = safe_child_path(self.dimensions_dir(), new_name)?;
        if target_dir.exists() {
            return Err(DimensionError::AlreadyExists(new_name.to_string()));
        }

        let source_dir = safe_child_path(self.dimensions_dir(), source_name)?;
        if source_name != "mainline" && !source_dir.exists() {
            return Err(DimensionError::NotFound(source_name.to_string()));
        }

        // Lock source dimension (including "mainline") to observe a consistent snapshot of its live state.
        let _src_lock = DimensionLockGuard::acquire_timeout(
            self.dimensions_dir(),
            source_name,
            None,
            "fork_from",
            Duration::from_secs(5),
        )?;

        let dft_dir = self.repo().dft_dir();
        let current = self.current_dimension_name();

        // Build child dimension inside a sibling temp directory with RAII rollback on error.
        fs::create_dir_all(self.dimensions_dir())?;
        let tmp_dir = self.dimensions_dir().join(unique_tmp_name(new_name));
        fs::create_dir_all(&tmp_dir)?;
        let mut stage_guard = TempDirGuard::new(tmp_dir);

        let child_ws = stage_guard.path().join("workspace");
        fs::create_dir_all(&child_ws)?;

        // 1. Duplicate HEAD reference without falling back to `.dft/HEAD` for missing non-mainline HEAD.
        let head_content = if current == source_name {
            fs::read_to_string(dft_dir.join("HEAD"))?
        } else if source_name == "mainline" {
            let ml_head = source_dir.join("HEAD");
            if ml_head.exists() {
                fs::read_to_string(&ml_head)?
            } else {
                fs::read_to_string(dft_dir.join("HEAD"))?
            }
        } else {
            let src_head = source_dir.join("HEAD");
            if !src_head.exists() {
                return Err(DimensionError::NotFound(format!(
                    "HEAD missing for dimension '{}'",
                    source_name
                )));
            }
            fs::read_to_string(&src_head)?
        };
        atomic_write_bytes(&stage_guard.path().join("HEAD"), head_content.as_bytes())?;
        let head_commit = resolve_head_content(self.repo().as_ref(), &head_content);

        // 2. Clone Staging Index byte-for-byte, symmetrically with workspace selection.
        let src_index = if current == source_name {
            dft_dir.join("index")
        } else {
            source_dir.join("index")
        };
        let dst_index = stage_guard.path().join("index");
        if src_index.exists() {
            atomic_copy_file(&src_index, &dst_index)?;
        } else {
            Index::new().write_to(&dst_index)?;
        }

        // 3. CoW Clone Live Working Tree (preserving symlinks and respecting DaftIgnore).
        let cow_strategy = detect_best_strategy(dft_dir);
        if current == source_name {
            let wd = resolve_root_workdir(self.repo().as_ref())?;
            CowEngine::clone_workspace(&wd, &child_ws, cow_strategy, Some(dft_dir))?;
        } else if source_dir.join("workspace").exists() {
            let src_ws = source_dir.join("workspace");
            CowEngine::clone_workspace(&src_ws, &child_ws, cow_strategy, None)?;
        }

        // 4. Compute real dirty status and inscribe metadata atomically.
        let dirty = is_workspace_dirty(
            self.repo().as_ref(),
            &child_ws,
            &dst_index,
            &stage_guard.path().join("HEAD"),
            None,
        )
        .unwrap_or(false);
        let status = if dirty { "dirty" } else { "clean" }.to_string();

        let now = chrono::Utc::now().to_rfc3339();
        let meta = DimensionMetadata {
            name: new_name.to_string(),
            creator: "Draft Agent".to_string(),
            branch: new_name.to_string(),
            cow_mode: cow_strategy.to_string(),
            status,
            created_at: now,
            parent: Some(source_name.to_string()),
            head_commit,
            description: Some(format!("Live fork from {}", source_name)),
        };

        write_dimension_metadata_atomic(stage_guard.path(), &meta)?;

        // 5. Atomically publish staged dimension under brief namespace lock.
        let _ns_lock = FileLockGuard::acquire_timeout(
            &self.namespace_lock_path(),
            "fork_dimension",
            Duration::from_secs(5),
        )?;
        if target_dir.exists() {
            return Err(DimensionError::AlreadyExists(new_name.to_string()));
        }
        fs::rename(stage_guard.path(), &target_dir)?;
        stage_guard.disarm();

        Ok(meta)
    }
}
