use crate::error::AwarenessError;
use crate::fs_util::{is_regular_file_modified, metadata_mtime, stream_hash_file_as_blob};
use daft_core::cas::{ObjectId, ObjectStore};
use daft_core::diff::tree::flatten_tree;
use daft_core::diff::unified::generate_file_patch;
use daft_core::diff::FilePatch;
use daft_core::graph::{walk_commits, StoreCommitGraph};
use daft_core::history::LogEntry;
use daft_core::index::{IndexEntry, Stage};
use daft_core::object::Commit;
use daft_core::{DaftError, Repository};
use daft_dimension::DimensionRepository;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;

/// Lazy representation of a file in a dimension's virtual projection.
///
/// Unchanged tracked files remain `CasBlob(oid)` without ever decompressing or reading
/// file contents until a caller actually needs the raw bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VirtualFileEntry {
    CasBlob(ObjectId),
    WorktreeFile { path: PathBuf, oid: ObjectId },
}

impl VirtualFileEntry {
    pub(crate) fn oid(&self) -> ObjectId {
        match self {
            Self::CasBlob(oid) => *oid,
            Self::WorktreeFile { oid, .. } => *oid,
        }
    }

    pub(crate) fn read_bytes(&self, cas: &ObjectStore) -> Result<Vec<u8>, AwarenessError> {
        match self {
            Self::CasBlob(oid) => Ok(cas.read_raw(oid)?.data),
            Self::WorktreeFile { path, .. } => Ok(fs::read(path)?),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DimensionStatusReport {
    pub dimension: String,
    pub branch: String,
    pub head_oid: Option<String>,
    pub is_clean: bool,
    pub staged_added: Vec<PathBuf>,
    pub staged_modified: Vec<PathBuf>,
    pub staged_deleted: Vec<PathBuf>,
    pub unstaged_modified: Vec<PathBuf>,
    pub unstaged_deleted: Vec<PathBuf>,
    pub untracked: Vec<PathBuf>,
}

pub struct ObserveSubsystem {
    repo: Arc<Repository>,
}

impl ObserveSubsystem {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    /// Validates dimension identifier safety and ensures the dimension exists (or is mainline).
    fn ensure_dimension_exists(&self, dimension: &str) -> Result<(), AwarenessError> {
        daft_dimension::validate_dimension_name(dimension)?;
        if dimension == "mainline" {
            return Ok(());
        }
        let dim_dir = self.repo.dft_dir().join("dimensions").join(dimension);
        match fs::symlink_metadata(&dim_dir) {
            Ok(meta) if meta.file_type().is_dir() => Ok(()),
            _ => Err(AwarenessError::DimensionNotFound(dimension.to_string())),
        }
    }

    /// Non-destructively reads file content in target dimension using 3-tier fallback.
    ///
    /// Strictly enforces worktree path containment via `daft_core::safe_resolve_worktree_path`
    /// and refuses symlink traversal or leaf symlinks.
    pub fn cat_file(&self, dimension: &str, path: &Path) -> Result<Vec<u8>, AwarenessError> {
        self.ensure_dimension_exists(dimension)?;

        let dim_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dimension)?;
        let workdir = dim_repo.workdir();

        // Enforce path confinement (rejects absolute paths outside workdir, `..`, `.dft`, symlink ancestors)
        let (rel_path_str, ws_file) = daft_core::safe_resolve_worktree_path(workdir, path)?;

        // Tier 1: Dedicated Workspace (never follow leaf symlinks)
        if workdir != self.repo.dft_dir() {
            if let Ok(meta) = fs::symlink_metadata(&ws_file) {
                if meta.file_type().is_symlink() {
                    return Err(AwarenessError::Core(DaftError::Config(format!(
                        "Refusing to read symbolic link '{}'",
                        path.display()
                    ))));
                }
                if meta.file_type().is_file() {
                    return Ok(fs::read(&ws_file)?);
                }
            }
        }

        // Tier 2: Staging Index
        if let Ok(index) = dim_repo.index() {
            if let Some(entry) = index
                .entries()
                .iter()
                .find(|e| e.stage() == Stage::Normal && e.path == rel_path_str)
            {
                if let Ok(raw) = self.repo.cas().read_raw(&entry.oid) {
                    return Ok(raw.data);
                }
            }
        }

        // Tier 3: HEAD Commit Tree
        if let Some(head_oid) = dim_repo.head_commit() {
            if let Ok(head_raw) = self.repo.cas().read_raw(&head_oid) {
                if let Ok(commit) = Commit::deserialize(&head_raw.data) {
                    let mut files = BTreeMap::new();
                    if flatten_tree(self.repo.cas().as_ref(), &commit.tree, "", &mut files).is_ok()
                    {
                        if let Some((_mode, oid)) = files.get(&rel_path_str) {
                            if let Ok(raw) = self.repo.cas().read_raw(oid) {
                                return Ok(raw.data);
                            }
                        }
                    }
                }
            }
        }

        Err(AwarenessError::FileNotFoundInDimension {
            path: path.to_path_buf(),
            dimension: dimension.to_string(),
        })
    }

    /// Remotely inspects working tree, staging index, and HEAD status of dimension.
    pub fn status(&self, dimension: &str) -> Result<DimensionStatusReport, AwarenessError> {
        self.ensure_dimension_exists(dimension)?;

        let dim_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dimension)?;
        let head_oid_opt = dim_repo.head_commit();

        let mut head_files = BTreeMap::new();
        if let Some(head_oid) = head_oid_opt {
            if let Ok(raw) = self.repo.cas().read_raw(&head_oid) {
                if let Ok(commit) = Commit::deserialize(&raw.data) {
                    let _ =
                        flatten_tree(self.repo.cas().as_ref(), &commit.tree, "", &mut head_files);
                }
            }
        }

        let index_file_mtime = fs::metadata(dim_repo.index_path())
            .ok()
            .map(|m| metadata_mtime(&m));
        let index = dim_repo.index().unwrap_or_default();
        let mut index_entries: BTreeMap<String, &IndexEntry> = BTreeMap::new();
        for entry in index.entries() {
            if entry.stage() == Stage::Normal {
                index_entries.insert(entry.path.clone(), entry);
            }
        }

        let mut staged_added = Vec::new();
        let mut staged_modified = Vec::new();
        let mut staged_deleted = Vec::new();

        // Staged changes: index vs HEAD tree
        for (path, entry) in &index_entries {
            match head_files.get(path) {
                Some((_head_mode, head_oid)) => {
                    if entry.oid != *head_oid {
                        staged_modified.push(PathBuf::from(path));
                    }
                }
                None => {
                    staged_added.push(PathBuf::from(path));
                }
            }
        }
        for path in head_files.keys() {
            if !index_entries.contains_key(path) {
                staged_deleted.push(PathBuf::from(path));
            }
        }

        // Unstaged changes: workspace vs index (with mtime stat-cache + streaming hash)
        let mut unstaged_modified = Vec::new();
        let mut unstaged_deleted = Vec::new();
        let mut untracked = Vec::new();

        let workdir = dim_repo.workdir();
        if workdir != self.repo.dft_dir() && workdir.exists() {
            let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(workdir);
            for entry in WalkDir::new(workdir)
                .into_iter()
                .filter_entry(|e| !ignore.should_prune_entry(e, workdir))
                .filter_map(|e| e.ok())
            {
                if entry.file_type().is_file() {
                    if let Ok(rel) = entry.path().strip_prefix(workdir) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if ignore.is_ignored(&rel_str, false) {
                            continue;
                        }
                        if let Some(idx_entry) = index_entries.get(&rel_str) {
                            if let Ok(meta) = entry.metadata() {
                                if is_regular_file_modified(
                                    entry.path(),
                                    &meta,
                                    idx_entry,
                                    index_file_mtime,
                                )
                                .unwrap_or(false)
                                {
                                    unstaged_modified.push(PathBuf::from(&rel_str));
                                }
                            }
                        } else {
                            untracked.push(PathBuf::from(&rel_str));
                        }
                    }
                }
            }

            for path in index_entries.keys() {
                let p = workdir.join(path);
                if fs::symlink_metadata(&p).is_err() {
                    unstaged_deleted.push(PathBuf::from(path));
                }
            }
        }

        staged_added.sort();
        staged_modified.sort();
        staged_deleted.sort();
        unstaged_modified.sort();
        unstaged_deleted.sort();
        untracked.sort();

        let is_clean = staged_added.is_empty()
            && staged_modified.is_empty()
            && staged_deleted.is_empty()
            && unstaged_modified.is_empty()
            && unstaged_deleted.is_empty()
            && untracked.is_empty();

        Ok(DimensionStatusReport {
            dimension: dimension.to_string(),
            branch: dimension.to_string(),
            head_oid: head_oid_opt.map(|o| o.to_hex()),
            is_clean,
            staged_added,
            staged_modified,
            staged_deleted,
            unstaged_modified,
            unstaged_deleted,
            untracked,
        })
    }

    /// Detects when `HEAD` was advanced directly via plumbing (`DimensionRepository::set_head`)
    /// without updating the staging index or workspace, leaving `index` frozen at an ancestor tree
    /// of `HEAD` while `HEAD` was written at or after `index`.
    fn is_index_stale_behind_head(
        cas: &ObjectStore,
        dim_repo: &DimensionRepository,
        head_oid: ObjectId,
        head_tree: &BTreeMap<String, ObjectId>,
        index_map: &BTreeMap<String, &IndexEntry>,
    ) -> bool {
        // Fast path: index already matches HEAD tree
        if index_map.len() == head_tree.len()
            && index_map
                .iter()
                .all(|(p, e)| head_tree.get(p) == Some(&e.oid))
        {
            return false;
        }

        // If index was written strictly after HEAD, the user intentionally staged changes
        let head_mtime = fs::metadata(dim_repo.head_path())
            .ok()
            .and_then(|m| m.modified().ok());
        let index_mtime = fs::metadata(dim_repo.index_path())
            .ok()
            .and_then(|m| m.modified().ok());
        if let (Some(hm), Some(im)) = (head_mtime, index_mtime) {
            if hm < im {
                return false;
            }
        }

        // Check whether index matches the exact tree of a strict ancestor of HEAD (bounded BFS)
        const MAX_ANCESTORS: usize = 32;
        let mut visited: HashSet<ObjectId> = HashSet::new();
        let mut queue: VecDeque<ObjectId> = VecDeque::new();
        visited.insert(head_oid);

        if let Ok(raw) = cas.read_raw(&head_oid) {
            if let Ok(commit) = Commit::deserialize(&raw.data) {
                for parent in commit.parents {
                    if visited.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
        }

        let mut checked = 0usize;
        while let Some(anc_oid) = queue.pop_front() {
            if checked >= MAX_ANCESTORS {
                break;
            }
            checked += 1;

            if let Ok(raw) = cas.read_raw(&anc_oid) {
                if let Ok(commit) = Commit::deserialize(&raw.data) {
                    let mut anc_entries = BTreeMap::new();
                    if flatten_tree(cas, &commit.tree, "", &mut anc_entries).is_ok()
                        && anc_entries.len() == index_map.len()
                        && anc_entries
                            .iter()
                            .all(|(p, (_, oid))| index_map.get(p).map(|e| e.oid) == Some(*oid))
                    {
                        return true;
                    }
                    for parent in commit.parents {
                        if visited.insert(parent) {
                            queue.push_back(parent);
                        }
                    }
                }
            }
        }

        false
    }

    /// Computes a lazy virtual projection (`path -> VirtualFileEntry`) for a dimension.
    ///
    /// Accurately reconciles HEAD tree, staging index (including staged additions, modifications,
    /// and deletions), and working tree delta (including unstaged modifications, unstaged deletions,
    /// and untracked files) without loading unchanged blobs into memory.
    pub(crate) fn get_dimension_virtual_entries(
        &self,
        dimension: &str,
    ) -> Result<BTreeMap<String, VirtualFileEntry>, AwarenessError> {
        self.ensure_dimension_exists(dimension)?;

        let dim_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dimension)?;

        // 1. Flatten HEAD tree OIDs (no blob reads)
        let head_oid = dim_repo.head_commit();
        let mut head_tree: BTreeMap<String, ObjectId> = BTreeMap::new();
        if let Some(oid) = head_oid {
            if let Ok(raw) = self.repo.cas().read_raw(&oid) {
                if let Ok(commit) = Commit::deserialize(&raw.data) {
                    let mut flattened = BTreeMap::new();
                    let _ =
                        flatten_tree(self.repo.cas().as_ref(), &commit.tree, "", &mut flattened);
                    for (path, (_mode, blob_oid)) in flattened {
                        head_tree.insert(path, blob_oid);
                    }
                }
            }
        }

        // 2. Read staging index (Stage::Normal entries)
        let index_exists = dim_repo.index_path().exists();
        let index_file_mtime = fs::metadata(dim_repo.index_path())
            .ok()
            .map(|m| metadata_mtime(&m));
        let index = dim_repo.index().unwrap_or_default();
        let mut index_map: BTreeMap<String, &IndexEntry> = BTreeMap::new();
        for entry in index.entries() {
            if entry.stage() == Stage::Normal {
                index_map.insert(entry.path.clone(), entry);
            }
        }

        let stale_index = if index_exists {
            head_oid.is_some_and(|h_oid| {
                Self::is_index_stale_behind_head(
                    self.repo.cas().as_ref(),
                    &dim_repo,
                    h_oid,
                    &head_tree,
                    &index_map,
                )
            })
        } else {
            false
        };

        // Start from index when present and current (honors staged additions, edits, AND deletions);
        // otherwise start from HEAD tree.
        let mut files: BTreeMap<String, VirtualFileEntry> = BTreeMap::new();
        if !index_exists || stale_index {
            for (path, oid) in &head_tree {
                files.insert(path.clone(), VirtualFileEntry::CasBlob(*oid));
            }
        } else {
            for (path, entry) in &index_map {
                files.insert(path.clone(), VirtualFileEntry::CasBlob(entry.oid));
            }
        }

        // 3. Apply working-tree delta relative to index (unstaged edits, deletions, untracked files)
        let workdir = dim_repo.workdir();
        if workdir != self.repo.dft_dir() && workdir.exists() {
            let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(workdir);
            for entry in WalkDir::new(workdir)
                .into_iter()
                .filter_entry(|e| !ignore.should_prune_entry(e, workdir))
                .filter_map(|e| e.ok())
            {
                if entry.file_type().is_file() {
                    if let Ok(rel) = entry.path().strip_prefix(workdir) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if ignore.is_ignored(&rel_str, false) {
                            continue;
                        }

                        if index_exists {
                            if let Some(idx_entry) = index_map.get(&rel_str) {
                                if let Ok(meta) = entry.metadata() {
                                    if is_regular_file_modified(
                                        entry.path(),
                                        &meta,
                                        idx_entry,
                                        index_file_mtime,
                                    )
                                    .unwrap_or(false)
                                    {
                                        if let Ok(disk_oid) = stream_hash_file_as_blob(entry.path())
                                        {
                                            files.insert(
                                                rel_str,
                                                VirtualFileEntry::WorktreeFile {
                                                    path: entry.path().to_path_buf(),
                                                    oid: disk_oid,
                                                },
                                            );
                                        }
                                    }
                                }
                            } else if let Ok(disk_oid) = stream_hash_file_as_blob(entry.path()) {
                                // Untracked file in workspace
                                files.insert(
                                    rel_str,
                                    VirtualFileEntry::WorktreeFile {
                                        path: entry.path().to_path_buf(),
                                        oid: disk_oid,
                                    },
                                );
                            }
                        } else if let Ok(disk_oid) = stream_hash_file_as_blob(entry.path()) {
                            // No index file exists yet; overlay workspace files onto HEAD
                            if head_tree.get(&rel_str) != Some(&disk_oid) {
                                files.insert(
                                    rel_str,
                                    VirtualFileEntry::WorktreeFile {
                                        path: entry.path().to_path_buf(),
                                        oid: disk_oid,
                                    },
                                );
                            }
                        }
                    }
                }
            }

            // Honor unstaged deletions: tracked index entries removed from disk
            if index_exists {
                for path in index_map.keys() {
                    if fs::symlink_metadata(workdir.join(path)).is_err() {
                        files.remove(path);
                    }
                }
            }
        }

        Ok(files)
    }

    /// Computes virtual files projection for a dimension (HEAD tree + Index + Workspace).
    pub fn get_dimension_virtual_files(
        &self,
        dimension: &str,
    ) -> Result<BTreeMap<String, Vec<u8>>, AwarenessError> {
        let entries = self.get_dimension_virtual_entries(dimension)?;
        let cas = self.repo.cas().as_ref();
        let mut files = BTreeMap::new();
        for (path, entry) in entries {
            if let Ok(bytes) = entry.read_bytes(cas) {
                files.insert(path, bytes);
            }
        }
        Ok(files)
    }

    /// Computes unified diff between two dimensions without switching to either.
    pub fn diff(
        &self,
        dim1: &str,
        dim2: &str,
        path_filter: Option<&Path>,
    ) -> Result<Vec<FilePatch>, AwarenessError> {
        let entries1 = self.get_dimension_virtual_entries(dim1)?;
        let entries2 = self.get_dimension_virtual_entries(dim2)?;
        let cas = self.repo.cas().as_ref();

        let filter_str = path_filter.map(|p| {
            crate::territory::glob::normalize_glob(&p.to_string_lossy())
                .trim_end_matches('/')
                .to_string()
        });

        let mut all_paths = BTreeSet::new();
        all_paths.extend(entries1.keys().cloned());
        all_paths.extend(entries2.keys().cloned());

        let mut patches = Vec::new();
        for path in all_paths {
            if let Some(ref filter) = filter_str {
                if !filter.is_empty()
                    && filter != "."
                    && &path != filter
                    && !path.starts_with(&format!("{}/", filter))
                {
                    continue;
                }
            }

            let e1 = entries1.get(&path);
            let e2 = entries2.get(&path);

            // Fast OID equality check: skip unchanged blobs without reading bytes
            if e1.map(VirtualFileEntry::oid) == e2.map(VirtualFileEntry::oid) {
                continue;
            }

            let b1 = match e1 {
                Some(entry) => Some(entry.read_bytes(cas)?),
                None => None,
            };
            let b2 = match e2 {
                Some(entry) => Some(entry.read_bytes(cas)?),
                None => None,
            };

            if b1 != b2 {
                let patch = generate_file_patch(
                    b1.as_ref().map(|_| path.as_str()),
                    b2.as_ref().map(|_| path.as_str()),
                    b1.as_deref(),
                    b2.as_deref(),
                    3,
                );
                patches.push(patch);
            }
        }

        Ok(patches)
    }

    /// Traverses commit DAG of target dimension from its current HEAD.
    pub fn log(
        &self,
        dimension: &str,
        max_count: Option<usize>,
    ) -> Result<Vec<LogEntry>, AwarenessError> {
        self.ensure_dimension_exists(dimension)?;
        let dim_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dimension)?;

        let head_oid = match dim_repo.head_commit() {
            Some(oid) => oid,
            None => return Ok(Vec::new()),
        };

        let graph = StoreCommitGraph::new(self.repo.cas().as_ref());
        let ordered = walk_commits(&graph, &[head_oid])?;

        let mut entries = Vec::new();
        for oid in ordered {
            if let Some(limit) = max_count {
                if entries.len() >= limit {
                    break;
                }
            }
            if let Ok(raw) = self.repo.cas().read_raw(&oid) {
                if let Ok(commit) = Commit::deserialize(&raw.data) {
                    entries.push(LogEntry {
                        oid,
                        parents: commit.parents,
                        author: commit.author,
                        committer: commit.committer,
                        message: commit.message,
                    });
                }
            }
        }

        Ok(entries)
    }
}
