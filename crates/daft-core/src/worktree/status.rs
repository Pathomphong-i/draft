//! Status reconciliation between HEAD commit tree, Index, and Working Tree.

use crate::cas::ObjectType;
use crate::diff::tree::flatten_tree;
use crate::error::DaftError;
use crate::index::IndexTime;
use crate::object::{Commit, FileMode};
use crate::path_safety::hash_file_as_blob;
use crate::refs::ReferenceTarget;
use crate::repo::Repository;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use walkdir::WalkDir;

#[derive(Debug, Default, Clone)]
pub struct StatusReport {
    pub branch: String,
    pub is_detached: bool,
    pub is_empty_repo: bool,
    pub staged_added: Vec<String>,
    pub staged_modified: Vec<String>,
    pub staged_deleted: Vec<String>,
    pub unstaged_modified: Vec<String>,
    pub unstaged_deleted: Vec<String>,
    pub untracked: Vec<String>,
    pub unmerged: Vec<String>,
}

impl StatusReport {
    pub fn is_clean(&self) -> bool {
        self.staged_added.is_empty()
            && self.staged_modified.is_empty()
            && self.staged_deleted.is_empty()
            && self.unstaged_modified.is_empty()
            && self.unstaged_deleted.is_empty()
            && self.untracked.is_empty()
            && self.unmerged.is_empty()
    }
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

/// Computes the status report for the current repository.
pub fn get_status(repo: &Repository) -> Result<StatusReport, DaftError> {
    let mut report = StatusReport::default();

    // 1. Determine active branch / HEAD
    let head_ref = repo.head()?;
    match &head_ref.target {
        ReferenceTarget::Symbolic(sym) => {
            report.branch = sym.strip_prefix("refs/heads/").unwrap_or(sym).to_string();
            report.is_detached = false;
        }
        ReferenceTarget::Direct(oid) => {
            report.branch = oid.to_hex()[..8].to_string();
            report.is_detached = true;
        }
    }

    // 2. Read HEAD commit tree (if repository has commits)
    let head_commit_oid = match crate::refs::peel_reference(repo.dft_dir(), "HEAD") {
        Ok(oid) => Some(oid),
        Err(crate::error::RefError::UnbornBranch(_))
        | Err(crate::error::RefError::RefNotFound(_)) => None,
        Err(e) => return Err(DaftError::Ref(e)),
    };
    let mut head_tree_files = BTreeMap::new();

    if let Some(commit_oid) = head_commit_oid {
        let raw = repo.cas().read_raw(&commit_oid)?;
        if raw.object_type == ObjectType::Commit {
            let commit = Commit::deserialize(&raw.data)?;
            flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut head_tree_files)?;
        }
    } else {
        report.is_empty_repo = true;
    }

    // 3. Read Index
    let index_path = repo.index_path();
    let index_file_mtime = fs::metadata(&index_path).ok().map(|m| metadata_mtime(&m));
    let index = repo.index()?;
    let mut index_files = BTreeMap::new();
    let mut unmerged_paths = BTreeSet::new();

    for entry in index.entries() {
        if entry.stage() != crate::index::Stage::Normal {
            unmerged_paths.insert(entry.path.clone());
        } else {
            index_files.insert(
                entry.path.clone(),
                (entry.mode, entry.oid, entry.mtime, entry.file_size),
            );
        }
    }
    report.unmerged = unmerged_paths.into_iter().collect();

    // 4. Staged Changes: Compare HEAD tree vs Index (content OID + FileMode)
    let mut all_staged_paths = BTreeSet::new();
    for p in head_tree_files.keys() {
        all_staged_paths.insert(p.clone());
    }
    for p in index_files.keys() {
        all_staged_paths.insert(p.clone());
    }

    for p in all_staged_paths {
        let in_head = head_tree_files.get(&p);
        let in_index = index_files.get(&p);

        match (in_head, in_index) {
            (Some((head_mode, head_oid)), Some((idx_mode, idx_oid, _, _))) => {
                if head_oid != idx_oid || head_mode.0 != *idx_mode {
                    report.staged_modified.push(p);
                }
            }
            (None, Some(_)) => {
                report.staged_added.push(p);
            }
            (Some(_), None) => {
                report.staged_deleted.push(p);
            }
            (None, None) => {}
        }
    }

    // 5. Unstaged Modifications & Untracked Files: Compare Index vs Worktree
    if let Some(workdir) = repo.workdir() {
        // Check tracked files in index against disk using symlink_metadata, stat-cache,
        // and streaming SHA-256 hashing (no CAS blob decompression!).
        for (path, (idx_mode, oid, idx_mtime, size)) in &index_files {
            let full_path = workdir.join(path);
            let meta = match fs::symlink_metadata(&full_path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    report.unstaged_deleted.push(path.clone());
                    continue;
                }
                Err(e) => return Err(DaftError::Io(e)),
            };

            let ft = meta.file_type();
            if ft.is_dir() {
                // Directory replaced a tracked file (unless gitlink)
                if *idx_mode != FileMode::GITLINK.0 {
                    report.unstaged_modified.push(path.clone());
                }
                continue;
            }

            if ft.is_symlink() {
                if *idx_mode != FileMode::SYMLINK.0 {
                    report.unstaged_modified.push(path.clone());
                }
                continue;
            }

            if ft.is_file() {
                // Check mode changes on Unix for regular vs executable files
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if *idx_mode == FileMode::REGULAR.0 || *idx_mode == FileMode::EXECUTABLE.0 {
                        let disk_exec = (meta.permissions().mode() & 0o111) != 0;
                        let idx_exec = *idx_mode == FileMode::EXECUTABLE.0;
                        if disk_exec != idx_exec {
                            report.unstaged_modified.push(path.clone());
                            continue;
                        }
                    } else {
                        report.unstaged_modified.push(path.clone());
                        continue;
                    }
                }

                // Quick size check
                if meta.len() != *size as u64 {
                    report.unstaged_modified.push(path.clone());
                    continue;
                }

                // Stat-cache fast path (with racily-clean check)
                let disk_mtime = metadata_mtime(&meta);
                if idx_mtime.sec != 0
                    && disk_mtime == *idx_mtime
                    && is_not_racily_clean(disk_mtime, index_file_mtime)
                {
                    continue;
                }

                // Stream-hash disk file as blob without reading/decompressing CAS
                let (disk_oid, _) = hash_file_as_blob(&full_path)?;
                if disk_oid != *oid {
                    report.unstaged_modified.push(path.clone());
                }
            }
        }

        // Find untracked files on disk
        let untracked = find_untracked_files(workdir, &index, repo.dft_dir())?;
        report.untracked = untracked;
    }

    report.staged_added.sort();
    report.staged_modified.sort();
    report.staged_deleted.sort();
    report.unstaged_modified.sort();
    report.unstaged_deleted.sort();
    report.untracked.sort();

    Ok(report)
}

/// Recursively traverses workdir to find untracked files.
pub fn find_untracked_files(
    workdir: &Path,
    index: &crate::index::Index,
    dft_dir: &Path,
) -> Result<Vec<String>, DaftError> {
    let mut untracked = Vec::new();

    let ignore = crate::worktree::DaftIgnore::load_from_workdir(workdir);

    for entry in WalkDir::new(workdir)
        .into_iter()
        .filter_entry(|e| !ignore.should_prune_entry(e, workdir))
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        if !workdir.starts_with(dft_dir) && path.starts_with(dft_dir) {
            continue;
        }

        if entry.file_type().is_file() {
            if let Ok(rel) = path.strip_prefix(workdir) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if rel_str.is_empty() || ignore.is_ignored(&rel_str, false) {
                    continue;
                }
                // Check if in index
                if index
                    .find_entry(&rel_str, crate::index::Stage::Normal)
                    .is_none()
                    && index
                        .find_entry(&rel_str, crate::index::Stage::Ours)
                        .is_none()
                    && index
                        .find_entry(&rel_str, crate::index::Stage::Theirs)
                        .is_none()
                    && index
                        .find_entry(&rel_str, crate::index::Stage::Ancestor)
                        .is_none()
                {
                    untracked.push(rel_str);
                }
            }
        }
    }

    Ok(untracked)
}
