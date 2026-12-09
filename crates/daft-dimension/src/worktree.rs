//! Dimension Worktree Isolation Adapter (`DimensionRepository`).
//!
//! Encapsulates the Isolation Triplet:
//! 1. Isolated HEAD (`.dft/dimensions/<id>/HEAD`)
//! 2. Isolated Index (`.dft/dimensions/<id>/index`)
//! 3. Dedicated Workspace (`.dft/dimensions/<id>/workspace/`)
//!
//! Enables standard `daft-core` operations (add, status, commit, diff) to run
//! concurrently inside any dimension without touching the root repository worktree.

use crate::dimension::{safe_child_path, validate_dimension_name, DimensionError};
use daft_core::cas::{ObjectId, ObjectStore};
use daft_core::index::Index;
use daft_core::Repository;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::NamedTempFile;

/// Resolves the true main repository root working directory, defending against
/// both bare repositories and workspace-discovery aliasing (when `Repository::discover`
/// was invoked inside `.dft/dimensions/<dim>/workspace`).
pub(crate) fn resolve_root_workdir(repo: &Repository) -> Result<PathBuf, DimensionError> {
    let wd = repo.workdir().ok_or(DimensionError::BareRepository)?;

    if repo.dimension_name().is_some() {
        let dft_dir = repo.dft_dir();
        let is_dot_dft = dft_dir
            .file_name()
            .map(|n| n == ".dft" || n == ".draft")
            .unwrap_or(false);
        if is_dot_dft {
            return dft_dir
                .parent()
                .map(|p| p.to_path_buf())
                .ok_or(DimensionError::BareRepository);
        }
        return Err(DimensionError::BareRepository);
    }

    Ok(wd.to_path_buf())
}

/// Reads `.dft/current_dimension` with `"mainline"` fallback.
pub(crate) fn read_current_dimension_name(dft_dir: &Path) -> String {
    let file = dft_dir.join("current_dimension");
    if let Ok(c) = fs::read_to_string(file) {
        let trimmed = c.trim();
        if !trimmed.is_empty() && validate_dimension_name(trimmed).is_ok() {
            return trimmed.to_string();
        }
    }
    "mainline".to_string()
}

/// Atomically writes `content` to `path` via a sibling `NamedTempFile` + `sync_all` + `persist`.
pub(crate) fn atomic_write_bytes(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p
        }
        _ => Path::new("."),
    };
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Resolves a HEAD file's raw contents (direct commit hex or chained `ref: ...`) to a commit OID.
pub(crate) fn resolve_head_content(repo: &Repository, content: &str) -> Option<ObjectId> {
    let trimmed = content.trim();
    if let Ok(oid) = ObjectId::from_hex(trimmed) {
        return Some(oid);
    }
    if let Some(sym) = trimmed.strip_prefix("ref: ") {
        return repo.refs().resolve(sym.trim()).ok();
    }
    None
}

pub struct DimensionRepository {
    repo: Arc<Repository>,
    dimension_name: String,
    workdir: PathBuf,
    index_path: PathBuf,
    head_path: PathBuf,
}

impl DimensionRepository {
    /// Mounts the dimension repository adapter for the named dimension.
    pub fn for_dimension(
        repo: Arc<Repository>,
        dimension_name: &str,
    ) -> Result<Self, DimensionError> {
        validate_dimension_name(dimension_name)?;

        let dft_dir = repo.dft_dir();
        let dims_dir = dft_dir.join("dimensions");
        let root_workdir = resolve_root_workdir(&repo)?;
        let current_dim = read_current_dimension_name(dft_dir);

        let (workdir, index_path, head_path) = if dimension_name == current_dim {
            if dimension_name != "mainline" {
                let dim_dir = safe_child_path(&dims_dir, dimension_name)?;
                if !dim_dir.exists() {
                    return Err(DimensionError::NotFound(dimension_name.to_string()));
                }
            }
            (root_workdir, dft_dir.join("index"), dft_dir.join("HEAD"))
        } else if dimension_name == "mainline" {
            let mainline_dir = safe_child_path(&dims_dir, "mainline")?;
            (
                mainline_dir.join("workspace"),
                mainline_dir.join("index"),
                mainline_dir.join("HEAD"),
            )
        } else {
            let dim_dir = safe_child_path(&dims_dir, dimension_name)?;
            if !dim_dir.exists() {
                return Err(DimensionError::NotFound(dimension_name.to_string()));
            }
            (
                dim_dir.join("workspace"),
                dim_dir.join("index"),
                dim_dir.join("HEAD"),
            )
        };

        Ok(Self {
            repo,
            dimension_name: dimension_name.to_string(),
            workdir,
            index_path,
            head_path,
        })
    }

    pub fn dimension_name(&self) -> &str {
        &self.dimension_name
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    pub fn index_path(&self) -> &Path {
        &self.index_path
    }

    pub fn head_path(&self) -> &Path {
        &self.head_path
    }

    pub fn cas(&self) -> &Arc<ObjectStore> {
        self.repo.cas()
    }

    pub fn underlying_repo(&self) -> &Arc<Repository> {
        &self.repo
    }

    /// Reads the dimension-specific staging index.
    pub fn index(&self) -> Result<Index, daft_core::error::IndexError> {
        if self.index_path.exists() {
            Index::read_from(&self.index_path)
        } else {
            Ok(Index::new())
        }
    }

    /// Writes the updated staging index back to disk.
    pub fn write_index(&self, index: &Index) -> Result<(), daft_core::error::IndexError> {
        if let Some(parent) = self.index_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        index.write_to(&self.index_path)
    }

    /// Reads the HEAD commit OID or resolves (possibly chained) symbolic ref in this dimension.
    pub fn head_commit(&self) -> Option<ObjectId> {
        let content = fs::read_to_string(&self.head_path)
            .or_else(|_| {
                if self.dimension_name == "mainline" {
                    fs::read_to_string(self.repo.dft_dir().join("HEAD"))
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "HEAD not found",
                    ))
                }
            })
            .ok()?;

        resolve_head_content(&self.repo, &content)
    }

    /// Atomically sets the dimension's HEAD to a direct commit OID or symbolic ref.
    pub fn set_head(&self, target: &str) -> Result<(), DimensionError> {
        let payload = format!("{}\n", target);
        atomic_write_bytes(&self.head_path, payload.as_bytes())?;

        // Keep the dimension's stored HEAD mirrored when updating the currently active non-mainline dimension.
        let root_head = self.repo.dft_dir().join("HEAD");
        if self.dimension_name != "mainline" && self.head_path == root_head {
            let dim_dir = self
                .repo
                .dft_dir()
                .join("dimensions")
                .join(&self.dimension_name);
            if dim_dir.exists() {
                atomic_write_bytes(&dim_dir.join("HEAD"), payload.as_bytes())?;
            }
        }

        Ok(())
    }
}
