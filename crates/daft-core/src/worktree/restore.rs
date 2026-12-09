//! Restore working tree or staged files from tree or index.

use super::reset::resolve_commit;
use crate::diff::tree::flatten_tree;
use crate::error::DaftError;
use crate::index::Stage;
use crate::object::Commit;
use crate::path_safety::{
    remove_empty_parent_dirs, safe_resolve_worktree_path, write_file_nofollow,
};
use crate::repo::Repository;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

pub fn restore(
    repo: &Repository,
    pathspecs: &[PathBuf],
    staged: bool,
    worktree: bool,
    source: Option<&str>,
) -> Result<(), DaftError> {
    let repo_workdir = repo
        .workdir()
        .ok_or_else(|| DaftError::Config("Cannot restore in a bare repository".into()))?;

    let mut index = repo.index()?;

    // If neither --staged nor --worktree specified, default to --worktree
    let do_worktree = worktree || !staged;
    let do_staged = staged;

    // Validate all pathspecs up front before mutating index or worktree
    let mut resolved_specs = Vec::with_capacity(pathspecs.len());
    for spec in pathspecs {
        resolved_specs.push(safe_resolve_worktree_path(repo_workdir, spec)?);
    }

    // Load source tree if specified or if --staged
    let source_tree_files = if let Some(src) = source {
        let commit_oid = resolve_commit(repo, src)?;
        let raw = repo.cas().read_raw(&commit_oid)?;
        let commit = Commit::deserialize(&raw.data)?;
        let mut map = BTreeMap::new();
        flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut map)?;
        Some(map)
    } else if do_staged {
        match crate::refs::peel_reference(repo.dft_dir(), "HEAD") {
            Ok(head_oid) => {
                let raw = repo.cas().read_raw(&head_oid)?;
                let commit = Commit::deserialize(&raw.data)?;
                let mut map = BTreeMap::new();
                flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut map)?;
                Some(map)
            }
            Err(crate::error::RefError::UnbornBranch(_))
            | Err(crate::error::RefError::RefNotFound(_)) => {
                // Unborn branch, source tree is empty
                Some(BTreeMap::new())
            }
            Err(e) => return Err(DaftError::Ref(e)),
        }
    } else {
        None
    };

    for (rel_str, full_path) in resolved_specs {
        let was_in_index = index.find_entry(&rel_str, Stage::Normal).is_some()
            || index.find_entry(&rel_str, Stage::Ours).is_some()
            || index.find_entry(&rel_str, Stage::Theirs).is_some()
            || index.find_entry(&rel_str, Stage::Ancestor).is_some();

        if do_staged {
            if let Some(ref tree_files) = source_tree_files {
                if let Some((mode, oid)) = tree_files.get(&rel_str) {
                    let (_obj_type, size) = repo.cas().read_header(oid)?;
                    let entry = crate::index::IndexEntry::new(
                        &rel_str,
                        *oid,
                        mode.0,
                        Stage::Normal,
                        size as u32,
                    )?;
                    index.add_entry(entry);
                } else {
                    index.remove_path(&rel_str);
                }
            }
        }

        if do_worktree {
            if let Some(ref tree_files) = source_tree_files {
                if let Some((mode, oid)) = tree_files.get(&rel_str) {
                    let raw = repo.cas().read_raw(oid)?;
                    if let Some(p) = full_path.parent() {
                        fs::create_dir_all(p)?;
                    }
                    write_file_nofollow(&full_path, &raw.data)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let perms = if mode.is_executable() { 0o755 } else { 0o644 };
                        let _ = fs::set_permissions(&full_path, fs::Permissions::from_mode(perms));
                    }
                } else if was_in_index {
                    // Only remove files that were tracked in index; never delete untracked files!
                    if let Ok(meta) = fs::symlink_metadata(&full_path) {
                        if meta.file_type().is_file() || meta.file_type().is_symlink() {
                            fs::remove_file(&full_path)?;
                            remove_empty_parent_dirs(&full_path, repo_workdir);
                        }
                    }
                }
            } else {
                // Restore from Index
                if let Some(entry) = index.find_entry(&rel_str, Stage::Normal) {
                    let raw = repo.cas().read_raw(&entry.oid)?;
                    if let Some(p) = full_path.parent() {
                        fs::create_dir_all(p)?;
                    }
                    write_file_nofollow(&full_path, &raw.data)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let perms = if (entry.mode & 0o111) != 0 {
                            0o755
                        } else {
                            0o644
                        };
                        let _ = fs::set_permissions(&full_path, fs::Permissions::from_mode(perms));
                    }
                }
            }
        }
    }

    index.write_to(&repo.index_path())?;
    Ok(())
}
