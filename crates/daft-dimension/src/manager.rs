//! Dimension Lifecycle Manager (`DimensionManager`).
//! Coordinates create, list, enter/switch, destroy/delete, rename, and info operations.

use crate::cow::{clone_symlink, detect_best_strategy, CowEngine};
use crate::dimension::{
    safe_child_path, validate_dimension_name, DimensionError, DimensionListItem, DimensionMetadata,
};
use crate::lock::{DimensionLockGuard, FileLockGuard};
use crate::snapshot::{Snapshot, SnapshotManager};
use crate::worktree::{
    atomic_write_bytes, read_current_dimension_name, resolve_head_content, resolve_root_workdir,
};
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::diff::tree::flatten_tree;
use daft_core::index::{Index, IndexTime, Stage};
use daft_core::merge::checkout_tree;
use daft_core::object::{Commit, FileMode};
use daft_core::worktree::{resolve_commit, DaftIgnore};
use daft_core::Repository;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use walkdir::WalkDir;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn unique_tmp_name(tag: &str) -> String {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".tmp_{}_{}_{}", tag, std::process::id(), seq)
}

/// RAII cleanup guard for staging directories; removes the directory on drop unless disarmed.
pub(crate) struct TempDirGuard {
    path: Option<PathBuf>,
}

impl TempDirGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn path(&self) -> &Path {
        self.path.as_deref().expect("TempDirGuard already disarmed")
    }

    pub(crate) fn disarm(&mut self) -> PathBuf {
        self.path.take().expect("TempDirGuard already disarmed")
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_dir_all(p);
        }
    }
}

/// Atomically copies `src` to `dst` via a sibling `NamedTempFile` + `sync_all` + `persist`.
pub(crate) fn atomic_copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p
        }
        _ => Path::new("."),
    };
    let mut reader = File::open(src)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    io::copy(&mut reader, &mut tmp)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dst).map_err(|e| e.error)?;
    Ok(())
}

/// Atomically writes `dimension.json` and `meta.json` inside `dim_dir`.
pub(crate) fn write_dimension_metadata_atomic(
    dim_dir: &Path,
    meta: &DimensionMetadata,
) -> Result<(), DimensionError> {
    let json_pretty = serde_json::to_string_pretty(meta)?;
    atomic_write_bytes(&dim_dir.join("dimension.json"), json_pretty.as_bytes())?;
    atomic_write_bytes(&dim_dir.join("meta.json"), json_pretty.as_bytes())?;
    Ok(())
}

fn metadata_mtime(meta: &fs::Metadata) -> IndexTime {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| IndexTime {
            sec: d.as_secs() as u32,
            nsec: d.subsec_nanos(),
        })
        .unwrap_or_default()
}

fn is_not_racily_clean(file_mtime: IndexTime, index_mtime: Option<IndexTime>) -> bool {
    let Some(idx_mt) = index_mtime else {
        return false;
    };
    if file_mtime.sec == 0 {
        return false;
    }
    file_mtime.sec < idx_mt.sec
        || (file_mtime.sec == idx_mt.sec && file_mtime.nsec != 0 && file_mtime.nsec < idx_mt.nsec)
}

/// Stream-hashes a file on disk as a Daft blob (`blob <len>\0<bytes>`) in constant memory.
fn stream_hash_file_as_blob(path: &Path) -> io::Result<ObjectId> {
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

    if total_read != len {
        let data = fs::read(path)?;
        let mut h = Sha256::new();
        h.update(format!("blob {}\0", data.len()).as_bytes());
        h.update(&data);
        return Ok(ObjectId::from_bytes(h.finalize().into()));
    }

    Ok(ObjectId::from_bytes(hasher.finalize().into()))
}

/// Computes accurate dirty state for any dimension workspace (active or inactive):
/// 1. Unmerged index entries
/// 2. Staged differences between `head_path` commit tree and `index_path`
/// 3. Unstaged deletions, type/mode changes, size changes, and same-size content edits (via blob SHA-256)
/// 4. Untracked non-ignored files or symbolic links in `workdir`
pub(crate) fn is_workspace_dirty(
    repo: &Repository,
    workdir: &Path,
    index_path: &Path,
    head_path: &Path,
    skip_dft_dir: Option<&Path>,
) -> Result<bool, DimensionError> {
    // 1. Read HEAD commit tree
    let mut head_tree_files: BTreeMap<String, (FileMode, ObjectId)> = BTreeMap::new();
    if let Ok(head_content) = fs::read_to_string(head_path) {
        if let Some(commit_oid) = resolve_head_content(repo, &head_content) {
            if let Ok(raw) = repo.cas().read_raw(&commit_oid) {
                if raw.object_type == ObjectType::Commit {
                    let commit = Commit::deserialize(&raw.data)
                        .map_err(|e| DimensionError::General(e.to_string()))?;
                    flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut head_tree_files)?;
                }
            }
        }
    }

    // 2. Read staging index
    let index_file_mtime = fs::metadata(index_path).ok().map(|m| metadata_mtime(&m));
    let index = if index_path.exists() {
        Index::read_from(index_path)?
    } else {
        Index::new()
    };

    if index.has_conflicts() {
        return Ok(true);
    }

    let mut index_files: BTreeMap<String, (u32, ObjectId, IndexTime, u32)> = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage() != Stage::Normal {
            return Ok(true);
        }
        index_files.insert(
            entry.path.clone(),
            (entry.mode, entry.oid, entry.mtime, entry.file_size),
        );
    }

    // 3. Staged changes: HEAD tree vs Index
    if head_tree_files.len() != index_files.len() {
        return Ok(true);
    }
    for (path, (head_mode, head_oid)) in &head_tree_files {
        match index_files.get(path) {
            Some((idx_mode, idx_oid, _, _)) => {
                if idx_oid != head_oid || *idx_mode != head_mode.0 {
                    return Ok(true);
                }
            }
            None => return Ok(true),
        }
    }

    if !workdir.exists() {
        return Ok(!index_files.is_empty());
    }

    // 4. Unstaged changes: Index vs Worktree
    for (path, (idx_mode, oid, idx_mtime, file_size)) in &index_files {
        let full_path = workdir.join(path);
        let meta = match fs::symlink_metadata(&full_path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(DimensionError::Io(e)),
        };

        let ft = meta.file_type();
        if ft.is_dir() {
            if *idx_mode != FileMode::GITLINK.0 {
                return Ok(true);
            }
            continue;
        }

        if ft.is_symlink() {
            if *idx_mode != FileMode::SYMLINK.0 {
                return Ok(true);
            }
            let target = fs::read_link(&full_path)?;
            let target_bytes = target.to_string_lossy().into_owned().into_bytes();
            let disk_oid = RawObject::blob(target_bytes).compute_id();
            if disk_oid != *oid {
                return Ok(true);
            }
            continue;
        }

        if ft.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if *idx_mode == FileMode::REGULAR.0 || *idx_mode == FileMode::EXECUTABLE.0 {
                    let disk_exec = (meta.permissions().mode() & 0o111) != 0;
                    let idx_exec = *idx_mode == FileMode::EXECUTABLE.0;
                    if disk_exec != idx_exec {
                        return Ok(true);
                    }
                } else {
                    return Ok(true);
                }
            }

            if meta.len() != *file_size as u64 {
                return Ok(true);
            }

            let disk_mtime = metadata_mtime(&meta);
            if idx_mtime.sec != 0
                && disk_mtime == *idx_mtime
                && is_not_racily_clean(disk_mtime, index_file_mtime)
            {
                continue;
            }

            let disk_oid = stream_hash_file_as_blob(&full_path)?;
            if disk_oid != *oid {
                return Ok(true);
            }
        }
    }

    // 5. Untracked files and symlinks
    let ignore = DaftIgnore::load_from_workdir(workdir);
    let canon_skip = skip_dft_dir.map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));

    let walker = WalkDir::new(workdir).into_iter().filter_entry(|entry| {
        if entry.depth() == 0 {
            return true;
        }
        let path = entry.path();
        if let Some(skip) = skip_dft_dir {
            if path == skip || path.starts_with(skip) {
                return false;
            }
            if let Some(ref cskip) = canon_skip {
                let cpath = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                if cpath == *cskip || cpath.starts_with(cskip) {
                    return false;
                }
            }
        }
        let name = entry.file_name().to_string_lossy();
        if daft_core::path_safety::is_reserved_vcs_component(&name) {
            return false;
        }
        !ignore.should_prune_entry(entry, workdir)
    });

    for entry_res in walker {
        let entry = entry_res.map_err(io::Error::from)?;
        let ft = entry.file_type();
        if ft.is_file() || ft.is_symlink() {
            if let Ok(rel) = entry.path().strip_prefix(workdir) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if !rel_str.is_empty()
                    && !ignore.is_ignored(&rel_str, false)
                    && !index_files.contains_key(&rel_str)
                {
                    return Ok(true);
                }
            }
        }
    }

    Ok(false)
}

/// Collects all non-ignored regular file and symlink relative paths under `workdir`,
/// pruning `dft_dir` and ignored directories before descending.
pub(crate) fn collect_workspace_entries(
    workdir: &Path,
    dft_dir: &Path,
    ignore: &DaftIgnore,
) -> io::Result<Vec<(PathBuf, bool)>> {
    let canon_dft = dft_dir
        .canonicalize()
        .unwrap_or_else(|_| dft_dir.to_path_buf());
    let mut entries = Vec::new();

    let walker = WalkDir::new(workdir).into_iter().filter_entry(|entry| {
        if entry.depth() == 0 {
            return true;
        }
        let path = entry.path();
        if path == dft_dir || path.starts_with(dft_dir) {
            return false;
        }
        let cpath = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if cpath == canon_dft || cpath.starts_with(&canon_dft) {
            return false;
        }
        let name = entry.file_name().to_string_lossy();
        if daft_core::path_safety::is_reserved_vcs_component(&name) {
            return false;
        }
        !ignore.should_prune_entry(entry, workdir)
    });

    for entry_res in walker {
        let entry = entry_res.map_err(io::Error::from)?;
        let ft = entry.file_type();
        if ft.is_file() || ft.is_symlink() {
            if let Ok(rel) = entry.path().strip_prefix(workdir) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if !rel_str.is_empty() && !ignore.is_ignored(&rel_str, false) {
                    entries.push((rel.to_path_buf(), ft.is_symlink()));
                }
            }
        }
    }

    Ok(entries)
}

fn remove_workspace_entries(
    workdir: &Path,
    entries: &[(PathBuf, bool)],
    dft_dir: &Path,
    ignore: &DaftIgnore,
) -> io::Result<()> {
    for (rel, _) in entries {
        let p = workdir.join(rel);
        match fs::symlink_metadata(&p) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || meta.file_type().is_file() {
                    fs::remove_file(&p)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    clean_empty_dirs(workdir, dft_dir, ignore)?;
    Ok(())
}

pub struct DimensionManager {
    repo: Arc<Repository>,
    dimensions_dir: PathBuf,
}

impl DimensionManager {
    pub fn new(repo: Arc<Repository>) -> Self {
        let dimensions_dir = repo.dft_dir().join("dimensions");
        Self {
            repo,
            dimensions_dir,
        }
    }

    pub fn dimensions_dir(&self) -> &Path {
        &self.dimensions_dir
    }

    pub fn repo(&self) -> &Arc<Repository> {
        &self.repo
    }

    /// Initializes dimension subsystem directories and pointers if not present.
    pub fn init(&self) -> Result<(), DimensionError> {
        fs::create_dir_all(&self.dimensions_dir)?;
        let current_file = self.repo.dft_dir().join("current_dimension");
        if !current_file.exists() {
            atomic_write_bytes(&current_file, b"mainline\n")?;
        }
        Ok(())
    }

    /// Returns the name of the currently active dimension (default: "mainline").
    pub fn current_dimension_name(&self) -> String {
        read_current_dimension_name(self.repo.dft_dir())
    }

    /// Atomically sets the active dimension pointer in `.dft/current_dimension`.
    pub fn set_current_dimension(&self, name: &str) -> Result<(), DimensionError> {
        Self::validate_dimension_name(name)?;
        let file = self.repo.dft_dir().join("current_dimension");
        atomic_write_bytes(&file, format!("{}\n", name).as_bytes())?;
        Ok(())
    }

    /// Validates dimension name syntax using strict single-segment identifier rules.
    pub fn validate_dimension_name(name: &str) -> Result<(), DimensionError> {
        validate_dimension_name(name)
    }

    fn switch_lock_path(&self) -> PathBuf {
        self.repo.dft_dir().join(".switch.lock")
    }

    pub(crate) fn namespace_lock_path(&self) -> PathBuf {
        self.repo.dft_dir().join(".dimensions_namespace.lock")
    }

    /// Creates a new parallel dimension workspace.
    pub fn create_dimension(
        &self,
        name: &str,
        from_ref: Option<&str>,
        creator: Option<&str>,
    ) -> Result<DimensionMetadata, DimensionError> {
        Self::validate_dimension_name(name)?;
        if name == "mainline" {
            return Err(DimensionError::AlreadyExists("mainline".to_string()));
        }

        let target_dir = safe_child_path(&self.dimensions_dir, name)?;
        if target_dir.exists() {
            return Err(DimensionError::AlreadyExists(name.to_string()));
        }

        let dft_dir = self.repo.dft_dir();
        let current_dim = self.current_dimension_name();

        // Resolve `from_ref` BEFORE creating ANY directories on disk so invalid refs leave zero orphans.
        let (head_content, base_commit_oid, checkout_tree_oid) = if let Some(from) = from_ref {
            let oid = resolve_commit(self.repo.as_ref(), from)?;
            let raw = self.repo.cas().read_raw(&oid)?;
            if raw.object_type != ObjectType::Commit {
                return Err(DimensionError::General(format!(
                    "Reference '{}' does not resolve to a commit object",
                    from
                )));
            }
            let commit = Commit::deserialize(&raw.data)
                .map_err(|e| DimensionError::General(e.to_string()))?;
            (format!("{}\n", oid.to_hex()), Some(oid), Some(commit.tree))
        } else {
            let head_path = if current_dim != "mainline" {
                let ml_head = self.dimensions_dir.join("mainline").join("HEAD");
                if ml_head.exists() {
                    ml_head
                } else {
                    dft_dir.join("HEAD")
                }
            } else {
                dft_dir.join("HEAD")
            };
            let h = fs::read_to_string(&head_path)
                .unwrap_or_else(|_| "ref: refs/heads/main\n".to_string());
            let oid = resolve_head_content(self.repo.as_ref(), &h);
            (h, oid, None)
        };

        // Stage everything inside a sibling temp directory with automatic RAII rollback on error.
        fs::create_dir_all(&self.dimensions_dir)?;
        let tmp_dir = self.dimensions_dir.join(unique_tmp_name(name));
        fs::create_dir_all(&tmp_dir)?;
        let mut stage_guard = TempDirGuard::new(tmp_dir);

        let ws_dir = stage_guard.path().join("workspace");
        fs::create_dir_all(&ws_dir)?;
        atomic_write_bytes(&stage_guard.path().join("HEAD"), head_content.as_bytes())?;

        let cow_strategy = detect_best_strategy(dft_dir);

        if let Some(tree_oid) = checkout_tree_oid {
            // `from_ref` specified: materialize workspace and index strictly from the resolved commit tree.
            let mut index = Index::new();
            checkout_tree(self.repo.cas().as_ref(), &tree_oid, &ws_dir, &mut index)?;
            index.write_to(&stage_guard.path().join("index"))?;
        } else if current_dim != "mainline" {
            let mainline_dir = self.dimensions_dir.join("mainline");
            let mainline_idx = mainline_dir.join("index");
            let mainline_ws = mainline_dir.join("workspace");
            if mainline_idx.exists() {
                atomic_copy_file(&mainline_idx, &stage_guard.path().join("index"))?;
            } else {
                Index::new().write_to(&stage_guard.path().join("index"))?;
            }
            if mainline_ws.exists() {
                CowEngine::clone_workspace(&mainline_ws, &ws_dir, cow_strategy, None)?;
            }
        } else {
            let root_index_path = dft_dir.join("index");
            if root_index_path.exists() {
                atomic_copy_file(&root_index_path, &stage_guard.path().join("index"))?;
            } else {
                Index::new().write_to(&stage_guard.path().join("index"))?;
            }

            if let Ok(wd) = resolve_root_workdir(&self.repo) {
                CowEngine::clone_workspace(&wd, &ws_dir, cow_strategy, Some(dft_dir))?;
            }
        }

        // Live dirty status is computed dynamically by `is_dimension_dirty` / `delete_dimension`,
        // so avoid hashing every newly cloned file in the worktree during `create_dimension`.
        let status_str = "clean".to_string();

        let now = chrono::Utc::now().to_rfc3339();
        let meta = DimensionMetadata {
            name: name.to_string(),
            creator: creator.unwrap_or("Draft Agent").to_string(),
            branch: name.to_string(),
            cow_mode: cow_strategy.to_string(),
            status: status_str,
            created_at: now,
            parent: Some("mainline".to_string()),
            head_commit: base_commit_oid,
            description: None,
        };

        write_dimension_metadata_atomic(stage_guard.path(), &meta)?;

        // Atomically publish staged dimension under brief namespace lock.
        let _ns_lock = FileLockGuard::acquire_timeout(
            &self.namespace_lock_path(),
            "create_dimension",
            Duration::from_secs(5),
        )?;
        if target_dir.exists() {
            return Err(DimensionError::AlreadyExists(name.to_string()));
        }
        fs::rename(stage_guard.path(), &target_dir)?;
        stage_guard.disarm();

        Ok(meta)
    }

    /// Enumerates all dimensions (including mainline) and their statuses.
    pub fn list_dimensions(&self) -> Result<Vec<DimensionListItem>, DimensionError> {
        let current = self.current_dimension_name();
        let mut list = Vec::new();

        // 1. Always include mainline
        list.push(DimensionListItem {
            name: "mainline".to_string(),
            branch: "main".to_string(),
            active: current == "mainline",
            status: "clean".to_string(),
            parent: None,
            cow_mode: Some("mainline".to_string()),
            disk_usage_bytes: Some(0),
        });

        // 2. Enumerate dimensions under .dft/dimensions (skipping mainline and dot-prefixed temp dirs)
        if let Ok(entries) = fs::read_dir(&self.dimensions_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name == "mainline" || name.starts_with('.') {
                        continue;
                    }
                    if validate_dimension_name(&name).is_err() {
                        continue;
                    }

                    let active = current == name;
                    let meta = self.read_dimension_metadata(&name).ok();
                    let branch = meta
                        .as_ref()
                        .map(|m| m.branch.clone())
                        .unwrap_or_else(|| "main".to_string());
                    let parent = meta.as_ref().and_then(|m| m.parent.clone());
                    let cow_mode = meta.as_ref().map(|m| m.cow_mode.clone());

                    let status = if let Some(ref m) = meta {
                        m.status.clone()
                    } else if path.join("workspace").exists()
                        && fs::read_dir(path.join("workspace"))
                            .map(|mut r| r.next().is_some())
                            .unwrap_or(false)
                    {
                        "dirty".to_string()
                    } else {
                        "clean".to_string()
                    };

                    let ws = path.join("workspace");
                    let disk_usage = if ws.exists() {
                        calculate_disk_usage(&ws)
                    } else {
                        0
                    };

                    list.push(DimensionListItem {
                        name,
                        branch,
                        active,
                        status,
                        parent,
                        cow_mode,
                        disk_usage_bytes: Some(disk_usage),
                    });
                }
            }
        }

        list.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(list)
    }

    /// Switches the active dimension context (CLI `enter` / `switch`).
    pub fn switch_dimension(&self, name: &str) -> Result<(), DimensionError> {
        Self::validate_dimension_name(name)?;
        let workdir = resolve_root_workdir(&self.repo)?;
        let dft_dir = self.repo.dft_dir();

        // Acquire repo-wide switch lock FIRST to serialize all root worktree / HEAD / index swaps.
        let _switch_lock = FileLockGuard::acquire_timeout(
            &self.switch_lock_path(),
            "switch_dimension",
            Duration::from_secs(10),
        )?;

        if name != "mainline" {
            let target_dir = safe_child_path(&self.dimensions_dir, name)?;
            if !target_dir.exists() {
                return Err(DimensionError::NotFound(name.to_string()));
            }
        }

        let current = self.current_dimension_name();
        if current == name {
            return Ok(());
        }

        // Acquire dimension locks (including "mainline") in canonical sorted lexicographical order
        // to eliminate AB-BA deadlocks across concurrent operations.
        let mut dims_to_lock = vec![current.clone(), name.to_string()];
        dims_to_lock.sort();
        dims_to_lock.dedup();
        let mut _dim_locks = Vec::with_capacity(dims_to_lock.len());
        for dim in &dims_to_lock {
            let guard = DimensionLockGuard::acquire_timeout(
                &self.dimensions_dir,
                dim,
                None,
                "switch",
                Duration::from_secs(5),
            )?;
            _dim_locks.push(guard);
        }

        let old_dim_dir = safe_child_path(&self.dimensions_dir, &current)?;
        let target_dim_dir = safe_child_path(&self.dimensions_dir, name)?;
        fs::create_dir_all(&old_dim_dir)?;

        let cow_strategy = detect_best_strategy(dft_dir);
        let ignore = DaftIgnore::load_from_workdir(&workdir);

        // Step 1: Atomically snapshot current worktree, index, and HEAD into `old_dim_dir`.
        // Saving into a fresh sibling temp dir and swapping into `old_ws` ensures files
        // deleted while `current` was active are never resurrected as zombies!
        let current_entries = collect_workspace_entries(&workdir, dft_dir, &ignore)?;

        let tmp_save_ws = old_dim_dir.join(unique_tmp_name("ws_save"));
        fs::create_dir_all(&tmp_save_ws)?;
        let mut save_guard = TempDirGuard::new(tmp_save_ws);

        for (rel, is_symlink) in &current_entries {
            let src = workdir.join(rel);
            let dst = save_guard.path().join(rel);
            if *is_symlink {
                clone_symlink(&src, &dst)?;
            } else {
                CowEngine::clone_file(&src, &dst, cow_strategy)?;
            }
        }

        let root_index_path = dft_dir.join("index");
        if root_index_path.exists() {
            atomic_copy_file(&root_index_path, &old_dim_dir.join("index"))?;
        } else {
            Index::new().write_to(&old_dim_dir.join("index"))?;
        }

        let old_head_content = fs::read_to_string(dft_dir.join("HEAD"))?;
        atomic_write_bytes(&old_dim_dir.join("HEAD"), old_head_content.as_bytes())?;

        // Atomically replace `old_ws` with `save_guard`, keeping a temporary backup until swap completes.
        let old_ws = old_dim_dir.join("workspace");
        let mut old_ws_backup_guard: Option<TempDirGuard> = None;
        if old_ws.exists() {
            let backup_path = old_dim_dir.join(unique_tmp_name("ws_backup"));
            fs::rename(&old_ws, &backup_path)?;
            old_ws_backup_guard = Some(TempDirGuard::new(backup_path));
        }
        if let Err(e) = fs::rename(save_guard.path(), &old_ws) {
            if let Some(mut bg) = old_ws_backup_guard.take() {
                let bp = bg.disarm();
                let _ = fs::rename(bp, &old_ws);
            }
            return Err(DimensionError::Io(e));
        }
        save_guard.disarm();

        // Step 2 & 3: Clear old worktree and materialize target dimension (with rollback on error).
        let apply_result: Result<(), DimensionError> = (|| {
            remove_workspace_entries(&workdir, &current_entries, dft_dir, &ignore)?;

            let target_ws = target_dim_dir.join("workspace");
            let target_idx_path = target_dim_dir.join("index");
            let target_ws_initialized = target_ws.exists()
                && (target_idx_path.exists() || fs::read_dir(&target_ws)?.next().is_some());

            if target_ws_initialized {
                CowEngine::clone_workspace(&target_ws, &workdir, cow_strategy, None)?;
                if target_idx_path.exists() {
                    atomic_copy_file(&target_idx_path, &root_index_path)?;
                } else {
                    Index::new().write_to(&root_index_path)?;
                }
            } else {
                let target_head_path = target_dim_dir.join("HEAD");
                let head_oid_opt = if target_head_path.exists() {
                    let h = fs::read_to_string(&target_head_path)?;
                    resolve_head_content(self.repo.as_ref(), &h)
                } else if name == "mainline" {
                    let h = fs::read_to_string(dft_dir.join("HEAD")).unwrap_or_default();
                    resolve_head_content(self.repo.as_ref(), &h)
                } else {
                    None
                };

                let mut index = Index::new();
                if let Some(head_oid) = head_oid_opt {
                    let raw = self.repo.cas().read_raw(&head_oid)?;
                    let commit = Commit::deserialize(&raw.data)
                        .map_err(|e| DimensionError::General(e.to_string()))?;
                    checkout_tree(self.repo.cas().as_ref(), &commit.tree, &workdir, &mut index)?;
                }
                index.write_to(&root_index_path)?;
            }

            // Swap `.dft/HEAD` atomically to target dimension's HEAD.
            let target_head_path = target_dim_dir.join("HEAD");
            if target_head_path.exists() {
                let target_head = fs::read_to_string(&target_head_path)?;
                atomic_write_bytes(&dft_dir.join("HEAD"), target_head.as_bytes())?;
            } else if name != "mainline" {
                return Err(DimensionError::NotFound(format!(
                    "HEAD missing for dimension '{}'",
                    name
                )));
            }

            // Commit active pointer atomically.
            self.set_current_dimension(name)?;
            Ok(())
        })();

        if let Err(err) = apply_result {
            // Rollback root workdir, index, and HEAD from `old_dim_dir` (just saved in Step 1).
            let rollback_ignore = DaftIgnore::load_from_workdir(&workdir);
            if let Ok(partial_entries) =
                collect_workspace_entries(&workdir, dft_dir, &rollback_ignore)
            {
                let _ =
                    remove_workspace_entries(&workdir, &partial_entries, dft_dir, &rollback_ignore);
            }
            if old_ws.exists() {
                let _ = CowEngine::clone_workspace(&old_ws, &workdir, cow_strategy, None);
            }
            if old_dim_dir.join("index").exists() {
                let _ = atomic_copy_file(&old_dim_dir.join("index"), &root_index_path);
            }
            let _ = atomic_write_bytes(&dft_dir.join("HEAD"), old_head_content.as_bytes());
            return Err(err);
        }

        // Drop backup guard cleanly on success.
        drop(old_ws_backup_guard);
        Ok(())
    }

    /// Deletes a dimension and cleans up its isolated workspace (CLI `destroy` / `delete`).
    pub fn delete_dimension(&self, name: &str, force: bool) -> Result<(), DimensionError> {
        Self::validate_dimension_name(name)?;
        if name == "mainline" {
            return Err(DimensionError::MainlineReserved);
        }

        let target_dir = safe_child_path(&self.dimensions_dir, name)?;
        let dft_dir = self.repo.dft_dir();

        let _switch_lock = FileLockGuard::acquire_timeout(
            &self.switch_lock_path(),
            "delete_dimension",
            Duration::from_secs(10),
        )?;

        if !target_dir.exists() {
            return Err(DimensionError::NotFound(name.to_string()));
        }

        let current = self.current_dimension_name();
        if current == name && !force {
            return Err(DimensionError::CannotDestroyActive(name.to_string()));
        }

        // Lock target (and "mainline" if deleting active dimension) in sorted order.
        let mut dims_to_lock = vec![name.to_string()];
        if current == name {
            dims_to_lock.push("mainline".to_string());
        }
        dims_to_lock.sort();
        dims_to_lock.dedup();
        let mut _guards = Vec::with_capacity(dims_to_lock.len());
        for dim in &dims_to_lock {
            _guards.push(DimensionLockGuard::acquire_timeout(
                &self.dimensions_dir,
                dim,
                None,
                "destroy",
                Duration::from_secs(5),
            )?);
        }

        if !force && self.is_dimension_dirty(name) {
            return Err(DimensionError::CannotDestroyDirty(name.to_string()));
        }

        // If deleting the currently active dimension (with force), restore `mainline` into the
        // root workdir, index, and HEAD BEFORE deleting `target_dir` so deleted dimension files
        // never pollute mainline.
        if current == name {
            let workdir = resolve_root_workdir(&self.repo)?;
            let cow_strategy = detect_best_strategy(dft_dir);
            let ignore = DaftIgnore::load_from_workdir(&workdir);
            let active_entries = collect_workspace_entries(&workdir, dft_dir, &ignore)?;
            remove_workspace_entries(&workdir, &active_entries, dft_dir, &ignore)?;

            let mainline_dir = safe_child_path(&self.dimensions_dir, "mainline")?;
            let mainline_ws = mainline_dir.join("workspace");
            let mainline_idx = mainline_dir.join("index");
            let root_index_path = dft_dir.join("index");
            let mainline_initialized = mainline_ws.exists()
                && (mainline_idx.exists() || fs::read_dir(&mainline_ws)?.next().is_some());

            if mainline_initialized {
                CowEngine::clone_workspace(&mainline_ws, &workdir, cow_strategy, None)?;
                if mainline_idx.exists() {
                    atomic_copy_file(&mainline_idx, &root_index_path)?;
                } else {
                    Index::new().write_to(&root_index_path)?;
                }
            } else {
                let ml_head_path = mainline_dir.join("HEAD");
                let head_oid_opt = if ml_head_path.exists() {
                    let h = fs::read_to_string(&ml_head_path)?;
                    resolve_head_content(self.repo.as_ref(), &h)
                } else {
                    let h = fs::read_to_string(dft_dir.join("HEAD")).unwrap_or_default();
                    resolve_head_content(self.repo.as_ref(), &h)
                };

                let mut index = Index::new();
                if let Some(head_oid) = head_oid_opt {
                    let raw = self.repo.cas().read_raw(&head_oid)?;
                    let commit = Commit::deserialize(&raw.data)
                        .map_err(|e| DimensionError::General(e.to_string()))?;
                    checkout_tree(self.repo.cas().as_ref(), &commit.tree, &workdir, &mut index)?;
                }
                index.write_to(&root_index_path)?;
            }

            if mainline_dir.join("HEAD").exists() {
                let ml_head = fs::read_to_string(mainline_dir.join("HEAD"))?;
                atomic_write_bytes(&dft_dir.join("HEAD"), ml_head.as_bytes())?;
            }

            self.set_current_dimension("mainline")?;
        }

        fs::remove_dir_all(&target_dir)?;

        // Clean up snapshots belonging to the deleted dimension if present.
        let snap_dir = safe_child_path(&SnapshotManager::snapshots_dir(dft_dir), name)?;
        if snap_dir.exists() {
            fs::remove_dir_all(&snap_dir)?;
        }

        Ok(())
    }

    /// Renames an existing dimension.
    pub fn rename_dimension(&self, old_name: &str, new_name: &str) -> Result<(), DimensionError> {
        Self::validate_dimension_name(old_name)?;
        Self::validate_dimension_name(new_name)?;
        if old_name == "mainline" || new_name == "mainline" {
            return Err(DimensionError::MainlineReserved);
        }

        let old_dir = safe_child_path(&self.dimensions_dir, old_name)?;
        let new_dir = safe_child_path(&self.dimensions_dir, new_name)?;

        let _switch_lock = FileLockGuard::acquire_timeout(
            &self.switch_lock_path(),
            "rename_dimension",
            Duration::from_secs(10),
        )?;

        if !old_dir.exists() {
            return Err(DimensionError::NotFound(old_name.to_string()));
        }
        if old_name == new_name {
            return Ok(());
        }
        if new_dir.exists() {
            return Err(DimensionError::AlreadyExists(new_name.to_string()));
        }

        // Identify child dimensions referencing `old_name` as parent so all touched dimensions
        // are locked in canonical sorted order.
        let mut child_dims = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.dimensions_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let cand = entry.file_name().to_string_lossy().to_string();
                    if cand == "mainline" || cand == old_name || cand.starts_with('.') {
                        continue;
                    }
                    if let Ok(meta) = self.read_dimension_metadata(&cand) {
                        if meta.parent.as_deref() == Some(old_name) {
                            child_dims.push(cand);
                        }
                    }
                }
            }
        }

        let mut dims_to_lock = Vec::with_capacity(1 + child_dims.len());
        dims_to_lock.push(old_name.to_string());
        dims_to_lock.extend(child_dims.iter().cloned());
        dims_to_lock.sort();
        dims_to_lock.dedup();

        let mut _guards = Vec::with_capacity(dims_to_lock.len());
        for dim in &dims_to_lock {
            _guards.push(DimensionLockGuard::acquire_timeout(
                &self.dimensions_dir,
                dim,
                None,
                "rename",
                Duration::from_secs(5),
            )?);
        }

        if !old_dir.exists() {
            return Err(DimensionError::NotFound(old_name.to_string()));
        }
        if new_dir.exists() {
            return Err(DimensionError::AlreadyExists(new_name.to_string()));
        }

        fs::rename(&old_dir, &new_dir)?;

        // Update renamed dimension metadata atomically (propagating errors).
        let mut meta = self.read_dimension_metadata(new_name)?;
        meta.name = new_name.to_string();
        meta.branch = new_name.to_string();
        write_dimension_metadata_atomic(&new_dir, &meta)?;

        // Update active dimension pointer atomically if currently active.
        let current = self.current_dimension_name();
        if current == old_name {
            self.set_current_dimension(new_name)?;
        }

        // Rename snapshots directory if present and rewrite `dimension_id` in snapshot records.
        let snaps_base = SnapshotManager::snapshots_dir(self.repo.dft_dir());
        let old_snap_dir = safe_child_path(&snaps_base, old_name)?;
        let new_snap_dir = safe_child_path(&snaps_base, new_name)?;
        if old_snap_dir.exists() {
            if let Some(parent) = new_snap_dir.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&old_snap_dir, &new_snap_dir)?;
            for entry_res in fs::read_dir(&new_snap_dir)? {
                let entry = entry_res?;
                let path = entry.path();
                let fname = entry.file_name();
                let fname_str = fname.to_string_lossy();
                if path.is_file()
                    && !fname_str.starts_with('.')
                    && path.extension().and_then(|s| s.to_str()) == Some("json")
                {
                    let content = fs::read_to_string(&path)?;
                    if let Ok(mut snap) = serde_json::from_str::<Snapshot>(&content) {
                        snap.dimension_id = new_name.to_string();
                        let updated = serde_json::to_string_pretty(&snap)?;
                        atomic_write_bytes(&path, updated.as_bytes())?;
                    }
                }
            }
        }

        // Update child dimensions' `parent` field atomically.
        for child in &child_dims {
            let child_dir = safe_child_path(&self.dimensions_dir, child)?;
            if child_dir.exists() {
                let mut child_meta = self.read_dimension_metadata(child)?;
                if child_meta.parent.as_deref() == Some(old_name) {
                    child_meta.parent = Some(new_name.to_string());
                    write_dimension_metadata_atomic(&child_dir, &child_meta)?;
                }
            }
        }

        Ok(())
    }

    /// Reads metadata for a specific dimension from `dimension.json` (or `meta.json`).
    pub fn read_dimension_metadata(&self, name: &str) -> Result<DimensionMetadata, DimensionError> {
        Self::validate_dimension_name(name)?;

        if name == "mainline" {
            let current = self.current_dimension_name();
            let head_path = if current != "mainline" {
                let ml_head = self.dimensions_dir.join("mainline").join("HEAD");
                if ml_head.exists() {
                    ml_head
                } else {
                    self.repo.dft_dir().join("HEAD")
                }
            } else {
                self.repo.dft_dir().join("HEAD")
            };
            let head_commit = fs::read_to_string(&head_path)
                .ok()
                .and_then(|c| resolve_head_content(self.repo.as_ref(), &c));

            return Ok(DimensionMetadata {
                name: "mainline".to_string(),
                creator: "system".to_string(),
                branch: "main".to_string(),
                cow_mode: "mainline".to_string(),
                status: "clean".to_string(),
                created_at: "".to_string(),
                parent: None,
                head_commit,
                description: Some("Root mainline dimension".to_string()),
            });
        }

        let dim_dir = safe_child_path(&self.dimensions_dir, name)?;
        if !dim_dir.exists() {
            return Err(DimensionError::NotFound(name.to_string()));
        }

        let primary = dim_dir.join("dimension.json");
        let fallback = dim_dir.join("meta.json");

        let content = if primary.exists() {
            fs::read_to_string(primary)?
        } else if fallback.exists() {
            fs::read_to_string(fallback)?
        } else {
            return Err(DimensionError::NotFound(format!(
                "{}: missing metadata",
                name
            )));
        };

        let meta = serde_json::from_str::<DimensionMetadata>(&content)?;
        Ok(meta)
    }

    /// Checks whether a dimension workspace contains uncommitted changes (staged, unstaged,
    /// same-size content edits, unmerged conflicts, or untracked files).
    pub fn is_dimension_dirty(&self, name: &str) -> bool {
        if Self::validate_dimension_name(name).is_err() {
            return false;
        }

        let dft_dir = self.repo.dft_dir();
        let current = self.current_dimension_name();

        if current == name {
            let Ok(workdir) = resolve_root_workdir(&self.repo) else {
                return false;
            };
            let index_path = dft_dir.join("index");
            let head_path = dft_dir.join("HEAD");
            return is_workspace_dirty(
                self.repo.as_ref(),
                &workdir,
                &index_path,
                &head_path,
                Some(dft_dir),
            )
            .unwrap_or(false);
        }

        let Ok(dim_dir) = safe_child_path(&self.dimensions_dir, name) else {
            return false;
        };
        let ws = dim_dir.join("workspace");
        let index_path = dim_dir.join("index");
        let head_path = if name == "mainline" && !dim_dir.join("HEAD").exists() {
            dft_dir.join("HEAD")
        } else {
            dim_dir.join("HEAD")
        };

        is_workspace_dirty(self.repo.as_ref(), &ws, &index_path, &head_path, None).unwrap_or(false)
    }
}

/// Copies workspace contents from `src` to `dst`, respecting `DaftIgnore`, preserving symlinks,
/// and propagating I/O errors.
pub fn copy_dir_contents(src: &Path, dst: &Path) -> io::Result<()> {
    if !src.exists() {
        return Ok(());
    }
    let cow_strategy = detect_best_strategy(dst);
    CowEngine::clone_workspace(src, dst, cow_strategy, None)
}

/// Prunes ignored / `.dft` / `.draft` / `.git` directories top-down before descending,
/// then removes empty non-ignored directories bottom-up.
pub(crate) fn clean_empty_dirs(root: &Path, dft_dir: &Path, ignore: &DaftIgnore) -> io::Result<()> {
    let canon_dft = dft_dir
        .canonicalize()
        .unwrap_or_else(|_| dft_dir.to_path_buf());
    let mut candidate_dirs = Vec::new();

    let walker = WalkDir::new(root).into_iter().filter_entry(|entry| {
        if entry.depth() == 0 {
            return true;
        }
        let path = entry.path();
        if path == dft_dir || path.starts_with(dft_dir) {
            return false;
        }
        let cpath = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if cpath == canon_dft || cpath.starts_with(&canon_dft) {
            return false;
        }
        let name = entry.file_name().to_string_lossy();
        if daft_core::path_safety::is_reserved_vcs_component(&name) {
            return false;
        }
        !ignore.should_prune_entry(entry, root)
    });

    for entry_res in walker {
        let entry = entry_res.map_err(io::Error::from)?;
        let path = entry.path();
        if path == root {
            continue;
        }
        if entry.file_type().is_dir() {
            candidate_dirs.push(path.to_path_buf());
        }
    }

    // Remove deepest directories first (reverse of pre-order traversal).
    for dir in candidate_dirs.into_iter().rev() {
        let _ = fs::remove_dir(dir);
    }
    Ok(())
}

fn calculate_disk_usage(dir: &Path) -> u64 {
    let mut total = 0;
    for entry in WalkDir::new(dir).into_iter().filter_map(|e| e.ok()) {
        if entry.file_type().is_file() {
            if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
    }
    total
}
