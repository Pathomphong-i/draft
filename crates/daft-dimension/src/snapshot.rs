//! Dimension Snapshots Engine (`SnapshotManager`).
//!
//! Provides point-in-time state capture of dimension workspaces:
//! - Freezes complete worktree state (including untracked, dirty files, and symlinks) into immutable CAS trees
//! - Stored under `.dft/snapshots/<dimension_id>/<snapshot_id>.json`
//! - Non-destructive: creates zero commits on the branch DAG and leaves working tree untouched
//! - Supports full restore to any prior snapshot checkpoint and retention pruning

use crate::dimension::{
    safe_child_path, validate_dimension_name, validate_snapshot_name, DimensionError,
};
use crate::lock::DimensionLockGuard;
use crate::manager::{clean_empty_dirs, is_workspace_dirty};
use crate::worktree::{atomic_write_bytes, read_current_dimension_name, resolve_root_workdir};
use chrono::{DateTime, Utc};
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::diff::tree::flatten_tree;
use daft_core::index::Index;
use daft_core::merge::{build_hierarchical_tree, checkout_tree};
use daft_core::object::FileMode;
use daft_core::worktree::DaftIgnore;
use daft_core::Repository;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use walkdir::WalkDir;

static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Immutable representation of a captured dimension snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub snapshot_id: String,
    pub name: String,
    pub dimension_id: String,
    pub tree_oid: ObjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_oid: Option<ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_ref: Option<String>,
    pub created_at: DateTime<Utc>,
    pub description: String,
    pub file_count: usize,
    pub total_bytes: u64,
}

impl Snapshot {
    pub fn to_list_item(&self) -> SnapshotListItem {
        SnapshotListItem {
            snapshot_id: self.snapshot_id.clone(),
            name: self.name.clone(),
            dimension_id: self.dimension_id.clone(),
            tree_oid: self.tree_oid.to_hex(),
            commit_oid: self.commit_oid.map(|o| o.to_hex()),
            created_at: self.created_at.to_rfc3339(),
            description: self.description.clone(),
            file_count: self.file_count,
        }
    }
}

/// Lightweight snapshot summary item for listing queries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotListItem {
    pub snapshot_id: String,
    pub name: String,
    pub dimension_id: String,
    pub tree_oid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_oid: Option<String>,
    pub created_at: String,
    pub description: String,
    pub file_count: usize,
}

struct DimensionPaths {
    is_active: bool,
    worktree_dir: PathBuf,
    index_path: PathBuf,
    head_path: PathBuf,
}

/// Resolves worktree, index, and HEAD paths consistently with `DimensionRepository::for_dimension`:
/// active dimension (`current_dim == dimension_id`) maps to the root repo worktree/index/HEAD;
/// EVERY inactive dimension (INCLUDING inactive `"mainline"`) maps to `.dft/dimensions/<id>/`.
fn resolve_dimension_paths(
    repo: &Repository,
    dimension_id: &str,
) -> Result<DimensionPaths, DimensionError> {
    validate_dimension_name(dimension_id)?;
    let dft_dir = repo.dft_dir();
    let dims_dir = dft_dir.join("dimensions");
    let current_dim = read_current_dimension_name(dft_dir);

    if current_dim == dimension_id {
        if dimension_id != "mainline" {
            let dim_dir = safe_child_path(&dims_dir, dimension_id)?;
            if !dim_dir.exists() {
                return Err(DimensionError::NotFound(dimension_id.to_string()));
            }
        }
        let worktree_dir = resolve_root_workdir(repo)?;
        Ok(DimensionPaths {
            is_active: true,
            worktree_dir,
            index_path: dft_dir.join("index"),
            head_path: dft_dir.join("HEAD"),
        })
    } else {
        let dim_dir = safe_child_path(&dims_dir, dimension_id)?;
        if dimension_id != "mainline" && !dim_dir.exists() {
            return Err(DimensionError::NotFound(dimension_id.to_string()));
        }
        let head_path = if dimension_id == "mainline" && !dim_dir.join("HEAD").exists() {
            dft_dir.join("HEAD")
        } else {
            dim_dir.join("HEAD")
        };
        Ok(DimensionPaths {
            is_active: false,
            worktree_dir: dim_dir.join("workspace"),
            index_path: dim_dir.join("index"),
            head_path,
        })
    }
}

pub struct SnapshotManager;

impl SnapshotManager {
    /// Base snapshots directory.
    pub fn snapshots_dir(dft_dir: &Path) -> PathBuf {
        dft_dir.join("snapshots")
    }

    /// Snapshots directory for a specific dimension.
    pub fn dimension_snapshots_dir(dft_dir: &Path, dimension_id: &str) -> PathBuf {
        Self::snapshots_dir(dft_dir).join(dimension_id)
    }

    /// Creates an immutable snapshot of a dimension's live state.
    pub fn create_snapshot(
        repo: &Repository,
        dimension_id: &str,
        name: &str,
        description: Option<&str>,
    ) -> Result<Snapshot, DimensionError> {
        validate_dimension_name(dimension_id)?;
        validate_snapshot_name(name)?;

        let dft_dir = repo.dft_dir();
        let dims_dir = dft_dir.join("dimensions");
        let snap_dir = safe_child_path(&Self::snapshots_dir(dft_dir), dimension_id)?;

        // Acquire per-dimension lock so snapshot creation observes a consistent state
        // and uniqueness checks cannot race.
        let _dim_lock = DimensionLockGuard::acquire_timeout(
            &dims_dir,
            dimension_id,
            None,
            "snapshot_create",
            Duration::from_secs(5),
        )?;

        let paths = resolve_dimension_paths(repo, dimension_id)?;
        if !paths.worktree_dir.exists() {
            return Err(DimensionError::NotFound(format!(
                "Dimension workspace for '{}' does not exist",
                dimension_id
            )));
        }

        fs::create_dir_all(&snap_dir)?;

        // Ensure name uniqueness within dimension
        let existing = Self::list_snapshots(repo, Some(dimension_id))?;
        if existing.iter().any(|s| s.name == name) {
            return Err(DimensionError::General(format!(
                "Snapshot '{}' already exists in dimension '{}'",
                name, dimension_id
            )));
        }

        // Scan working directory files & symlinks and write blobs to CAS
        let mut tree_files: BTreeMap<String, (FileMode, ObjectId)> = BTreeMap::new();
        let mut total_bytes = 0u64;
        let mut file_count = 0usize;

        let ignore = DaftIgnore::load_from_workdir(&paths.worktree_dir);
        let canon_dft = dft_dir
            .canonicalize()
            .unwrap_or_else(|_| dft_dir.to_path_buf());

        let walker = WalkDir::new(&paths.worktree_dir)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let path = entry.path();
                if paths.is_active {
                    if path == dft_dir || path.starts_with(dft_dir) {
                        return false;
                    }
                    let cpath = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                    if cpath == canon_dft || cpath.starts_with(&canon_dft) {
                        return false;
                    }
                }
                let fname = entry.file_name().to_string_lossy();
                if daft_core::path_safety::is_reserved_vcs_component(&fname) {
                    return false;
                }
                !ignore.should_prune_entry(entry, &paths.worktree_dir)
            });

        for entry_res in walker {
            let entry = entry_res.map_err(io::Error::from)?;
            let path = entry.path();
            let ft = entry.file_type();

            let rel = match path.strip_prefix(&paths.worktree_dir) {
                Ok(r) if !r.as_os_str().is_empty() => r,
                _ => continue,
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if ignore.is_ignored(&rel_str, ft.is_dir()) {
                continue;
            }

            if ft.is_symlink() {
                let target = fs::read_link(path)?;
                let target_bytes = target.to_string_lossy().into_owned().into_bytes();
                total_bytes += target_bytes.len() as u64;
                file_count += 1;

                let raw = RawObject::new(ObjectType::Blob, target_bytes);
                let blob_oid = repo.cas().write_raw(&raw)?;
                tree_files.insert(rel_str, (FileMode::SYMLINK, blob_oid));
            } else if ft.is_file() {
                let data = fs::read(path)?;
                total_bytes += data.len() as u64;
                file_count += 1;

                let raw = RawObject::new(ObjectType::Blob, data);
                let blob_oid = repo.cas().write_raw(&raw)?;

                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    let meta = entry.metadata().map_err(io::Error::from)?;
                    if meta.permissions().mode() & 0o111 != 0 {
                        FileMode(0o100755)
                    } else {
                        FileMode(0o100644)
                    }
                };
                #[cfg(not(unix))]
                let mode = FileMode(0o100644);

                tree_files.insert(rel_str, (mode, blob_oid));
            }
        }

        // Construct hierarchical CAS tree
        let tree_oid = build_hierarchical_tree(repo.cas().as_ref(), &tree_files)?;

        // Capture HEAD reference & commit OID from the resolved dimension HEAD
        let head_content = fs::read_to_string(&paths.head_path).unwrap_or_default();
        let trimmed_head = head_content.trim();
        let head_ref = trimmed_head
            .strip_prefix("ref: ")
            .map(|sym| sym.trim().to_string());

        let commit_oid = if let Some(ref sym) = head_ref {
            repo.refs().resolve(sym).ok()
        } else {
            ObjectId::from_hex(trimmed_head).ok()
        };

        let now = Utc::now();
        let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let snapshot_id = format!(
            "snap_{}_{}_{:x}_{}",
            now.timestamp_millis(),
            std::process::id(),
            seq,
            &tree_oid.to_hex()[..8]
        );
        let desc = description
            .unwrap_or("Point-in-time dimension checkpoint")
            .to_string();

        let snapshot = Snapshot {
            snapshot_id: snapshot_id.clone(),
            name: name.to_string(),
            dimension_id: dimension_id.to_string(),
            tree_oid,
            commit_oid,
            head_ref,
            created_at: now,
            description: desc,
            file_count,
            total_bytes,
        };

        // Atomic write with automatic temp cleanup on failure
        let final_file = snap_dir.join(format!("{}.json", snapshot_id));
        let serialized = serde_json::to_string_pretty(&snapshot)?;

        let mut tmp = tempfile::Builder::new()
            .prefix(".tmp_")
            .suffix(".json")
            .tempfile_in(&snap_dir)?;
        tmp.write_all(serialized.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(&final_file).map_err(|e| e.error)?;

        Ok(snapshot)
    }

    /// Lists snapshots, optionally filtered by dimension.
    pub fn list_snapshots(
        repo: &Repository,
        dimension_filter: Option<&str>,
    ) -> Result<Vec<Snapshot>, DimensionError> {
        let base_dir = Self::snapshots_dir(repo.dft_dir());
        if let Some(dim) = dimension_filter {
            validate_dimension_name(dim)?;
        }

        if !base_dir.exists() {
            return Ok(Vec::new());
        }

        let mut snapshots = Vec::new();
        let target_dirs: Vec<PathBuf> = if let Some(dim) = dimension_filter {
            vec![safe_child_path(&base_dir, dim)?]
        } else {
            fs::read_dir(&base_dir)?
                .filter_map(|e| e.ok())
                .filter(|e| {
                    let name = e.file_name();
                    let name_str = name.to_string_lossy();
                    e.path().is_dir() && !name_str.starts_with('.')
                })
                .map(|e| e.path())
                .collect()
        };

        for dir in target_dirs {
            if !dir.exists() {
                continue;
            }
            for entry in fs::read_dir(dir)?.filter_map(|e| e.ok()) {
                let path = entry.path();
                let fname = entry.file_name();
                let fname_str = fname.to_string_lossy();
                // Ignore transient temp files (`.tmp_*`) and non-JSON entries
                if fname_str.starts_with('.') {
                    continue;
                }
                if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                    if let Ok(content) = fs::read_to_string(&path) {
                        if let Ok(snap) = serde_json::from_str::<Snapshot>(&content) {
                            snapshots.push(snap);
                        }
                    }
                }
            }
        }

        snapshots.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.snapshot_id.cmp(&a.snapshot_id))
        });
        Ok(snapshots)
    }

    /// Restores a dimension workspace, index, and HEAD to a captured snapshot state.
    pub fn restore_snapshot(
        repo: &Repository,
        dimension_id: &str,
        name_or_id: &str,
        force: bool,
    ) -> Result<Snapshot, DimensionError> {
        validate_dimension_name(dimension_id)?;
        validate_snapshot_name(name_or_id)?;

        let dft_dir = repo.dft_dir();
        let dims_dir = dft_dir.join("dimensions");

        // Lock target dimension before checking dirty state and mutating worktree/index/HEAD.
        let _dim_lock = DimensionLockGuard::acquire_timeout(
            &dims_dir,
            dimension_id,
            None,
            "snapshot_restore",
            Duration::from_secs(5),
        )?;

        let snapshots = Self::list_snapshots(repo, Some(dimension_id))?;
        let snapshot = snapshots
            .into_iter()
            .find(|s| s.name == name_or_id || s.snapshot_id == name_or_id)
            .ok_or_else(|| {
                DimensionError::NotFound(format!(
                    "Snapshot '{}' not found in dimension '{}'",
                    name_or_id, dimension_id
                ))
            })?;

        let paths = resolve_dimension_paths(repo, dimension_id)?;
        fs::create_dir_all(&paths.worktree_dir)?;

        // Safety check for BOTH active and inactive dimensions (staged, unstaged, untracked, unmerged)
        if !force {
            let skip_dft = if paths.is_active { Some(dft_dir) } else { None };
            let dirty = is_workspace_dirty(
                repo,
                &paths.worktree_dir,
                &paths.index_path,
                &paths.head_path,
                skip_dft,
            )?;
            if dirty {
                return Err(DimensionError::General(
                    "Working tree contains uncommitted changes. Use --force to overwrite."
                        .to_string(),
                ));
            }
        }

        // Remove files/symlinks created after the snapshot (respecting DaftIgnore)
        let mut snapshot_files = BTreeMap::new();
        flatten_tree(
            repo.cas().as_ref(),
            &snapshot.tree_oid,
            "",
            &mut snapshot_files,
        )?;

        let ignore = DaftIgnore::load_from_workdir(&paths.worktree_dir);
        let canon_dft = dft_dir
            .canonicalize()
            .unwrap_or_else(|_| dft_dir.to_path_buf());
        let mut to_remove = Vec::new();

        let walker = WalkDir::new(&paths.worktree_dir)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let path = entry.path();
                if paths.is_active {
                    if path == dft_dir || path.starts_with(dft_dir) {
                        return false;
                    }
                    let cpath = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                    if cpath == canon_dft || cpath.starts_with(&canon_dft) {
                        return false;
                    }
                }
                let fname = entry.file_name().to_string_lossy();
                if daft_core::path_safety::is_reserved_vcs_component(&fname) {
                    return false;
                }
                !ignore.should_prune_entry(entry, &paths.worktree_dir)
            });

        for entry_res in walker {
            let entry = entry_res.map_err(io::Error::from)?;
            let ft = entry.file_type();
            if ft.is_file() || ft.is_symlink() {
                if let Ok(rel) = entry.path().strip_prefix(&paths.worktree_dir) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    if !rel_str.is_empty()
                        && !ignore.is_ignored(&rel_str, false)
                        && !snapshot_files.contains_key(&rel_str)
                    {
                        to_remove.push(entry.path().to_path_buf());
                    }
                }
            }
        }

        for extra_path in to_remove {
            match fs::symlink_metadata(&extra_path) {
                Ok(meta) if meta.file_type().is_file() || meta.file_type().is_symlink() => {
                    fs::remove_file(&extra_path)?;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(DimensionError::Io(e)),
            }
        }
        clean_empty_dirs(&paths.worktree_dir, dft_dir, &ignore)?;

        // Load target dimension's OWN index (never active repo.index() for inactive dimensions!)
        let mut index = if paths.index_path.exists() {
            Index::read_from(&paths.index_path)?
        } else {
            Index::new()
        };
        if index.has_conflicts() {
            let conflict_paths: Vec<String> = index.conflicts().keys().cloned().collect();
            for p in conflict_paths {
                index.remove_path(&p);
            }
        }

        checkout_tree(
            repo.cas().as_ref(),
            &snapshot.tree_oid,
            &paths.worktree_dir,
            &mut index,
        )?;

        if let Some(parent) = paths.index_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        index.write_to(&paths.index_path)?;

        // Restore saved HEAD if recorded in snapshot metadata
        let restored_head_payload = if let Some(ref sym) = snapshot.head_ref {
            Some(format!("ref: {}\n", sym))
        } else {
            snapshot.commit_oid.map(|oid| format!("{}\n", oid.to_hex()))
        };
        if let Some(payload) = restored_head_payload {
            atomic_write_bytes(&paths.head_path, payload.as_bytes())?;
            if paths.is_active && dimension_id != "mainline" {
                let dim_dir = safe_child_path(&dims_dir, dimension_id)?;
                if dim_dir.exists() {
                    atomic_write_bytes(&dim_dir.join("HEAD"), payload.as_bytes())?;
                }
            }
        }

        Ok(snapshot)
    }

    /// Deletes a snapshot record.
    pub fn delete_snapshot(
        repo: &Repository,
        dimension_id: &str,
        name_or_id: &str,
    ) -> Result<Snapshot, DimensionError> {
        validate_dimension_name(dimension_id)?;
        validate_snapshot_name(name_or_id)?;

        let dft_dir = repo.dft_dir();
        let dims_dir = dft_dir.join("dimensions");
        let _dim_lock = if dimension_id == "mainline" || dims_dir.join(dimension_id).exists() {
            Some(DimensionLockGuard::acquire_timeout(
                &dims_dir,
                dimension_id,
                None,
                "snapshot_delete",
                Duration::from_secs(5),
            )?)
        } else {
            None
        };

        let snapshots = Self::list_snapshots(repo, Some(dimension_id))?;
        let snapshot = snapshots
            .into_iter()
            .find(|s| s.name == name_or_id || s.snapshot_id == name_or_id)
            .ok_or_else(|| {
                DimensionError::NotFound(format!(
                    "Snapshot '{}' not found in dimension '{}'",
                    name_or_id, dimension_id
                ))
            })?;

        validate_snapshot_name(&snapshot.snapshot_id)?;
        let snap_dir = safe_child_path(&Self::snapshots_dir(dft_dir), dimension_id)?;
        let file_path = snap_dir.join(format!("{}.json", snapshot.snapshot_id));
        if file_path.parent() != Some(snap_dir.as_path()) {
            return Err(DimensionError::InvalidName(snapshot.snapshot_id));
        }

        match fs::remove_file(&file_path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(DimensionError::Io(e)),
        }

        Ok(snapshot)
    }

    /// Prunes older snapshots for `dimension_id`, retaining only the `keep_latest` most recent.
    /// Returns the list of pruned snapshots.
    pub fn prune_snapshots(
        repo: &Repository,
        dimension_id: &str,
        keep_latest: usize,
    ) -> Result<Vec<Snapshot>, DimensionError> {
        validate_dimension_name(dimension_id)?;

        let dft_dir = repo.dft_dir();
        let dims_dir = dft_dir.join("dimensions");
        let _dim_lock = if dimension_id == "mainline" || dims_dir.join(dimension_id).exists() {
            Some(DimensionLockGuard::acquire_timeout(
                &dims_dir,
                dimension_id,
                None,
                "snapshot_prune",
                Duration::from_secs(5),
            )?)
        } else {
            None
        };

        let snapshots = Self::list_snapshots(repo, Some(dimension_id))?;
        if snapshots.len() <= keep_latest {
            return Ok(Vec::new());
        }

        let snap_dir = safe_child_path(&Self::snapshots_dir(dft_dir), dimension_id)?;
        let mut pruned = Vec::new();
        for snap in snapshots.into_iter().skip(keep_latest) {
            validate_snapshot_name(&snap.snapshot_id)?;
            let file_path = snap_dir.join(format!("{}.json", snap.snapshot_id));
            if file_path.parent() != Some(snap_dir.as_path()) {
                continue;
            }
            match fs::remove_file(&file_path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(DimensionError::Io(e)),
            }
            pruned.push(snap);
        }

        Ok(pruned)
    }
}
