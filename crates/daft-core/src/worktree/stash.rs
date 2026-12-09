//! Stash engine: saves dirty working tree and index state into stash stack.

use super::reset::{reset, ResetMode};
use super::status::get_status;
use crate::cas::{ObjectId, ObjectType, RawObject};
use crate::diff::tree::flatten_tree;
use crate::error::DaftError;
use crate::index::{IndexEntry, Stage};
use crate::merge::get_signature;
use crate::merge::tree_merge::{build_hierarchical_tree, merge_trees_3way};
use crate::object::{Commit, FileMode, Signature};
use crate::path_safety::{
    remove_empty_parent_dirs, safe_resolve_worktree_path, write_file_nofollow,
};
use crate::reflog::ReflogEntry;
use crate::refs::ReferenceTarget;
use crate::repo::Repository;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

fn stash_ref_path(repo: &Repository) -> PathBuf {
    repo.dft_dir().join("refs").join("stash")
}

fn stash_log_path(repo: &Repository) -> PathBuf {
    repo.dft_dir().join("logs").join("refs").join("stash")
}

fn sanitize_single_line(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            other => other,
        })
        .collect()
}

/// Captures a snapshot of the current working tree (and staged index) as a flat file map
/// without modifying `.dft/index` on disk.
fn snapshot_worktree_files(
    repo: &Repository,
    workdir: &Path,
) -> Result<BTreeMap<String, (FileMode, ObjectId)>, DaftError> {
    let mut tree_files = BTreeMap::new();
    let ignore = crate::worktree::DaftIgnore::load_from_workdir(workdir);
    let dft_dir = repo.dft_dir();

    // Walk all non-ignored regular files on disk (WalkDir does not follow symlinks)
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
                let data = fs::read(path)?;
                let raw = RawObject::new(ObjectType::Blob, data);
                let oid = repo.cas().write_raw(&raw)?;
                let meta = fs::symlink_metadata(path)?;
                let is_exec = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        meta.permissions().mode() & 0o111 != 0
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                };
                let mode = if is_exec {
                    FileMode::EXECUTABLE
                } else {
                    FileMode::REGULAR
                };
                tree_files.insert(rel_str, (mode, oid));
            }
        }
    }

    Ok(tree_files)
}

pub fn stash_push(repo: &Repository, message: Option<&str>) -> Result<Option<ObjectId>, DaftError> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| DaftError::Config("Cannot stash in a bare repository".into()))?;

    let status = get_status(repo)?;
    if status.staged_added.is_empty()
        && status.staged_modified.is_empty()
        && status.staged_deleted.is_empty()
        && status.unstaged_modified.is_empty()
        && status.unstaged_deleted.is_empty()
        && status.untracked.is_empty()
    {
        return Ok(None);
    }

    let head_oid = crate::refs::peel_reference(repo.dft_dir(), "HEAD").map_err(DaftError::Ref)?;
    let sig = get_signature();
    let branch_name = sanitize_single_line(&status.branch);
    let desc = sanitize_single_line(message.unwrap_or("WIP"));
    let commit_msg = format!("WIP on {}: {}", branch_name, desc);

    // 1. Build stash tree purely in memory without mutating live `.dft/index` on disk
    let tree_files = snapshot_worktree_files(repo, workdir)?;
    let worktree_tree_oid = build_hierarchical_tree(repo.cas().as_ref(), &tree_files)?;

    // 2. Create stash commit
    let stash_commit = Commit::new(
        worktree_tree_oid,
        vec![head_oid],
        sig.clone(),
        sig.clone(),
        &commit_msg,
    );
    let serialized = stash_commit.serialize();
    let raw = RawObject::new(ObjectType::Commit, serialized);
    let stash_oid = repo.cas().write_raw(&raw)?;

    // 3. Atomically record into refs/stash via RefLock and update stash reflog
    let prev_stash_oid = repo.refs().resolve("refs/stash").unwrap_or(ObjectId::ZERO);

    repo.refs().write_ref(
        "refs/stash",
        &ReferenceTarget::Direct(stash_oid),
        None,
        None,
    )?;

    let log_path = stash_log_path(repo);
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let log_entry = ReflogEntry::new(
        prev_stash_oid,
        stash_oid,
        &sig.name,
        &sig.email,
        sig.time,
        Signature::format_tz(sig.tz_offset),
        &commit_msg,
    );
    let log_line = log_entry.format_line();
    let mut existing_log = if log_path.exists() {
        fs::read_to_string(&log_path)?
    } else {
        String::new()
    };
    existing_log.insert_str(0, &log_line);
    write_file_nofollow(&log_path, existing_log.as_bytes())?;

    // 4. Reset worktree & index hard to HEAD and remove stashed untracked files
    reset(repo, "HEAD", ResetMode::Hard)?;
    for untracked_file in &status.untracked {
        if let Ok((_, full_p)) = safe_resolve_worktree_path(workdir, Path::new(untracked_file)) {
            if let Ok(meta) = fs::symlink_metadata(&full_p) {
                if meta.file_type().is_file() || meta.file_type().is_symlink() {
                    let _ = fs::remove_file(&full_p);
                    remove_empty_parent_dirs(&full_p, workdir);
                }
            }
        }
    }

    Ok(Some(stash_oid))
}

pub fn stash_list(repo: &Repository) -> Result<Vec<String>, DaftError> {
    let log_path = stash_log_path(repo);
    if !log_path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(&log_path)?;
    let mut items = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        if let Some((_, msg)) = line.split_once('\t') {
            items.push(format!("stash@{}: {}", idx, msg));
        }
    }
    Ok(items)
}

pub fn stash_apply(repo: &Repository, index: usize) -> Result<(), DaftError> {
    let log_path = stash_log_path(repo);
    if !log_path.exists() {
        return Err(DaftError::Config("No stash found".into()));
    }
    let content = fs::read_to_string(&log_path)?;
    let line = content
        .lines()
        .nth(index)
        .ok_or_else(|| DaftError::Config(format!("No stash entry at index {}", index)))?;

    let parts: Vec<&str> = line.split_whitespace().collect();
    let stash_oid_str = parts
        .get(1)
        .ok_or_else(|| DaftError::Config("Corrupt stash log".into()))?;
    let stash_oid = ObjectId::from_hex(stash_oid_str)
        .map_err(|_| DaftError::Config("Invalid stash commit OID".into()))?;

    let raw = repo.cas().read_raw(&stash_oid)?;
    let stash_commit = Commit::deserialize(&raw.data)?;

    let workdir = repo
        .workdir()
        .ok_or_else(|| DaftError::Config("Cannot apply stash in a bare repository".into()))?;

    // Base = stash_commit.parents[0] tree (HEAD at the time stash was created)
    let base_tree_oid = if let Some(base_commit_oid) = stash_commit.parents.first() {
        let base_raw = repo.cas().read_raw(base_commit_oid)?;
        let base_commit = Commit::deserialize(&base_raw.data)?;
        Some(base_commit.tree)
    } else {
        None
    };

    // Ours = current working tree state
    let ours_files = snapshot_worktree_files(repo, workdir)?;
    let ours_tree_oid = build_hierarchical_tree(repo.cas().as_ref(), &ours_files)?;

    // Perform proper 3-way merge: base = stash parent, ours = current worktree, theirs = stash tree
    let merge_result = merge_trees_3way(
        repo.cas().as_ref(),
        base_tree_oid.as_ref(),
        &ours_tree_oid,
        &stash_commit.tree,
        "Updated upstream",
        "Stashed changes",
    )?;

    // Remove files that existed in ours and were cleanly deleted by the stash
    for path in ours_files.keys() {
        if !merge_result.clean_files.contains_key(path)
            && !merge_result.conflicted_files.contains_key(path)
        {
            let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(path))?;
            if let Ok(meta) = fs::symlink_metadata(&full_path) {
                if meta.file_type().is_file() || meta.file_type().is_symlink() {
                    fs::remove_file(&full_path)?;
                    remove_empty_parent_dirs(&full_path, workdir);
                }
            }
        }
    }

    // Write clean merged files that differ from current worktree
    for (path, (mode, oid)) in &merge_result.clean_files {
        if ours_files.get(path) == Some(&(*mode, *oid)) {
            continue;
        }
        let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(path))?;
        let blob_raw = repo.cas().read_raw(oid)?;
        if let Some(p) = full_path.parent() {
            fs::create_dir_all(p)?;
        }
        write_file_nofollow(&full_path, &blob_raw.data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = if mode.is_executable() { 0o755 } else { 0o644 };
            let _ = fs::set_permissions(&full_path, fs::Permissions::from_mode(perms));
        }
    }

    if merge_result.has_conflicts() {
        let mut current_index = repo.index()?;
        let mut base_files = BTreeMap::new();
        if let Some(ref b) = base_tree_oid {
            flatten_tree(repo.cas().as_ref(), b, "", &mut base_files)?;
        }

        let mut conflict_paths = Vec::new();
        for (path, conf) in &merge_result.conflicted_files {
            conflict_paths.push(path.clone());
            let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(path))?;
            if let Some(p) = full_path.parent() {
                fs::create_dir_all(p)?;
            }
            write_file_nofollow(&full_path, conf.marker_content.as_bytes())?;

            current_index.remove_path(path);
            if let Some(base_oid) = conf.base {
                let mode = base_files
                    .get(path)
                    .map(|(m, _)| m.0)
                    .unwrap_or(FileMode::REGULAR.0);
                current_index.add_entry(IndexEntry::new(path, base_oid, mode, Stage::Ancestor, 0)?);
            }
            if let Some(ours_oid) = conf.ours {
                let mode = ours_files
                    .get(path)
                    .map(|(m, _)| m.0)
                    .unwrap_or(FileMode::REGULAR.0);
                current_index.add_entry(IndexEntry::new(path, ours_oid, mode, Stage::Ours, 0)?);
            }
            if let Some(theirs_oid) = conf.theirs {
                current_index.add_entry(IndexEntry::new(
                    path,
                    theirs_oid,
                    FileMode::REGULAR.0,
                    Stage::Theirs,
                    0,
                )?);
            }
        }
        current_index.write_to(&repo.index_path())?;

        return Err(DaftError::Config(format!(
            "Stash apply resulted in merge conflicts in: {}",
            conflict_paths.join(", ")
        )));
    }

    Ok(())
}

pub fn stash_drop(repo: &Repository, index: usize) -> Result<(), DaftError> {
    let log_path = stash_log_path(repo);
    if !log_path.exists() {
        return Err(DaftError::Config("No stash found".into()));
    }
    let content = fs::read_to_string(&log_path)?;
    let mut lines: Vec<&str> = content.lines().collect();
    if index >= lines.len() {
        return Err(DaftError::Config(format!(
            "No stash entry at index {}",
            index
        )));
    }
    lines.remove(index);

    if lines.is_empty() {
        stash_clear(repo)?;
    } else {
        let top_parts: Vec<&str> = lines[0].split_whitespace().collect();
        let top_oid_str = top_parts
            .get(1)
            .ok_or_else(|| DaftError::Config("Corrupt stash log".into()))?;
        let top_oid = ObjectId::from_hex(top_oid_str)
            .map_err(|_| DaftError::Config("Invalid stash commit OID in log".into()))?;

        let new_content = lines.join("\n") + "\n";
        write_file_nofollow(&log_path, new_content.as_bytes())?;

        // Atomically update refs/stash to new top entry
        repo.refs()
            .write_ref("refs/stash", &ReferenceTarget::Direct(top_oid), None, None)?;
    }

    Ok(())
}

pub fn stash_pop(repo: &Repository, index: usize) -> Result<(), DaftError> {
    stash_apply(repo, index)?;
    stash_drop(repo, index)?;
    Ok(())
}

pub fn stash_clear(repo: &Repository) -> Result<(), DaftError> {
    let ref_path = stash_ref_path(repo);
    if ref_path.exists() {
        let _ = fs::remove_file(ref_path);
    }
    let log_path = stash_log_path(repo);
    if log_path.exists() {
        let _ = fs::remove_file(log_path);
    }
    Ok(())
}
