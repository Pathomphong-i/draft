//! File removal from index and working tree.

use crate::diff::tree::flatten_tree;
use crate::error::DaftError;
use crate::index::Stage;
use crate::object::Commit;
use crate::path_safety::{hash_file_as_blob, remove_empty_parent_dirs, safe_resolve_worktree_path};
use crate::repo::Repository;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

pub fn remove_paths(
    repo: &Repository,
    pathspecs: &[PathBuf],
    cached: bool,
    force: bool,
) -> Result<(), DaftError> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| DaftError::Config("Cannot remove files in a bare repository".into()))?;

    let mut lock = repo.lock_index()?;
    let mut index = repo.index()?;

    // Phase 1: Validate ALL pathspecs and dirty checks BEFORE deleting anything
    let mut validated: Vec<(String, PathBuf)> = Vec::with_capacity(pathspecs.len());
    let head_tree_files = if !force && !cached {
        match crate::refs::peel_reference(repo.dft_dir(), "HEAD") {
            Ok(head_oid) => {
                let raw = repo.cas().read_raw(&head_oid)?;
                let commit = Commit::deserialize(&raw.data)?;
                let mut map = BTreeMap::new();
                flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut map)?;
                Some(map)
            }
            Err(crate::error::RefError::UnbornBranch(_))
            | Err(crate::error::RefError::RefNotFound(_)) => Some(BTreeMap::new()),
            Err(e) => return Err(DaftError::Ref(e)),
        }
    } else {
        None
    };

    for spec in pathspecs {
        let (rel_str, full_path) = safe_resolve_worktree_path(workdir, spec)?;

        let idx_entry = index
            .find_entry(&rel_str, Stage::Normal)
            .or_else(|| index.find_entry(&rel_str, Stage::Ours))
            .or_else(|| index.find_entry(&rel_str, Stage::Theirs))
            .or_else(|| index.find_entry(&rel_str, Stage::Ancestor))
            .ok_or_else(|| {
                DaftError::Config(format!("pathspec '{}' did not match any files", rel_str))
            })?;

        if !force && !cached {
            // Check for unstaged modifications on disk relative to index
            if let Ok(meta) = fs::symlink_metadata(&full_path) {
                if meta.file_type().is_file() {
                    let (disk_oid, _) = hash_file_as_blob(&full_path)?;
                    if disk_oid != idx_entry.oid {
                        return Err(DaftError::Config(format!(
                            "the following file has local modifications: '{}' (use -f to force removal)",
                            rel_str
                        )));
                    }
                }
            }

            // Check for staged changes in index relative to HEAD
            if let Some(ref head_files) = head_tree_files {
                let differs_from_head = match head_files.get(&rel_str) {
                    Some((_, head_oid)) => *head_oid != idx_entry.oid,
                    None => true,
                };
                if differs_from_head {
                    return Err(DaftError::Config(format!(
                        "the following file has changes staged in the index: '{}' (use --cached to keep the file, or -f to force removal)",
                        rel_str
                    )));
                }
            }
        }

        validated.push((rel_str, full_path));
    }

    // Phase 2: Remove from index, write lockfile, remove worktree files safely, then commit lock
    for (rel_str, _) in &validated {
        index.remove_path(rel_str);
    }
    lock.write_index(&index)?;

    if !cached {
        for (_, full_path) in &validated {
            if let Ok(meta) = fs::symlink_metadata(full_path) {
                if meta.file_type().is_file() || meta.file_type().is_symlink() {
                    fs::remove_file(full_path)?;
                    remove_empty_parent_dirs(full_path, workdir);
                }
            }
        }
    }

    lock.commit()?;
    Ok(())
}
