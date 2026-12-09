//! 3-Way Recursive Merge Engine for Daft VCS.

pub mod three_way;
pub mod tree_merge;

pub use three_way::{merge_text_3way, TextMergeResult};
pub use tree_merge::{build_hierarchical_tree, merge_trees_3way, ConflictedFile, TreeMergeResult};

use crate::cas::{ObjectId, ObjectStore, ObjectType};
use crate::diff::tree::flatten_tree;
use crate::error::DaftError;
use crate::graph::{all_merge_bases, is_ancestor};
use crate::index::{Index, IndexEntry, IndexTime, Stage};
use crate::object::{Commit, FileMode, Signature};
use crate::path_safety::{
    remove_empty_parent_dirs, safe_resolve_worktree_path, write_file_nofollow,
};
use crate::refs::ReferenceTarget;
use crate::repo::Repository;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub enum MergeOutcome {
    AlreadyUpToDate,
    FastForward { new_head: ObjectId },
    Clean { commit_oid: ObjectId },
    Conflict { conflicting_files: Vec<String> },
}

/// Resolves user signature from environment variables or sensible defaults.
pub fn get_signature() -> Signature {
    let name = std::env::var("DFT_AUTHOR_NAME")
        .or_else(|_| std::env::var("DRAFT_AUTHOR_NAME"))
        .or_else(|_| std::env::var("GIT_AUTHOR_NAME"))
        .unwrap_or_else(|_| "Draft User".to_string());
    let email = std::env::var("DFT_AUTHOR_EMAIL")
        .or_else(|_| std::env::var("DRAFT_AUTHOR_EMAIL"))
        .or_else(|_| std::env::var("GIT_AUTHOR_EMAIL"))
        .unwrap_or_else(|_| "user@draft-vcs.org".to_string());
    Signature::now(name, email)
}

fn symlink_mtime(meta: &fs::Metadata) -> IndexTime {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| IndexTime {
            sec: d.as_secs() as u32,
            nsec: d.subsec_nanos(),
        })
        .unwrap_or_default()
}

/// Restores / writes a tree object to working directory and syncs the index safely.
/// Enforces path traversal protection, refuses symlink ancestors, uses no-follow atomic
/// file writes, cleans empty parent directories, and handles `SYMLINK`/`GITLINK` safely.
pub fn checkout_tree(
    cas: &ObjectStore,
    tree_oid: &ObjectId,
    workdir: &Path,
    index: &mut Index,
) -> Result<(), DaftError> {
    let mut tree_files = std::collections::BTreeMap::new();
    flatten_tree(cas, tree_oid, "", &mut tree_files)?;

    // Validate all target paths up front before touching disk
    let mut validated_writes = Vec::with_capacity(tree_files.len());
    for (path, (mode, oid)) in &tree_files {
        let (rel, full_path) = safe_resolve_worktree_path(workdir, Path::new(path))?;
        validated_writes.push((rel, full_path, *mode, *oid));
    }

    // Remove deleted files from disk & index (and clean empty parent dirs)
    let mut paths_to_remove = Vec::new();
    for entry in index.entries() {
        if !tree_files.contains_key(&entry.path) {
            paths_to_remove.push(entry.path.clone());
            if let Ok((_, full_p)) = safe_resolve_worktree_path(workdir, Path::new(&entry.path)) {
                if let Ok(meta) = fs::symlink_metadata(&full_p) {
                    if meta.file_type().is_file() || meta.file_type().is_symlink() {
                        let _ = fs::remove_file(&full_p);
                        remove_empty_parent_dirs(&full_p, workdir);
                    }
                }
            }
        }
    }
    for p in paths_to_remove {
        index.remove_path(&p);
    }

    // Write added / updated files safely
    for (path, _full_path, mode, oid) in validated_writes {
        // Re-check ancestor symlink safety right before writing (in case an earlier entry created a symlink)
        let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(&path))?;

        if mode.is_gitlink() {
            if !full_path.exists() {
                fs::create_dir_all(&full_path)?;
            }
            let meta = fs::symlink_metadata(&full_path)?;
            let mut entry = IndexEntry::new(&path, oid, mode.0, Stage::Normal, 0)?;
            entry.mtime = symlink_mtime(&meta);
            index.add_entry(entry);
            continue;
        }

        let raw = cas.read_raw(&oid)?;
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)?;
        }

        if mode.is_symlink() {
            let link_target = std::str::from_utf8(&raw.data).map_err(|e| {
                DaftError::Config(format!("Invalid UTF-8 in symlink '{}': {}", path, e))
            })?;
            if link_target.contains('\0') {
                return Err(DaftError::Config(format!(
                    "Symlink target for '{}' contains NUL byte",
                    path
                )));
            }
            // Unlink any existing file or symlink at destination before creating new symlink
            if let Ok(meta) = fs::symlink_metadata(&full_path) {
                if meta.file_type().is_file() || meta.file_type().is_symlink() {
                    fs::remove_file(&full_path)?;
                }
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(link_target, &full_path)?;
            }
            #[cfg(not(unix))]
            {
                write_file_nofollow(&full_path, &raw.data)?;
            }
            // Use symlink_metadata (never follow broken symlinks, never chmod symlinks!)
            let meta = fs::symlink_metadata(&full_path)?;
            let mut entry =
                IndexEntry::new(&path, oid, mode.0, Stage::Normal, raw.data.len() as u32)?;
            entry.mtime = symlink_mtime(&meta);
            index.add_entry(entry);
            continue;
        }

        // Regular or executable file: write atomically without following existing symlinks
        write_file_nofollow(&full_path, &raw.data)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = if mode.is_executable() { 0o755 } else { 0o644 };
            let _ = fs::set_permissions(&full_path, fs::Permissions::from_mode(perms));
        }

        let meta = fs::symlink_metadata(&full_path)?;
        let mut entry = IndexEntry::new(&path, oid, mode.0, Stage::Normal, raw.data.len() as u32)?;
        entry.mtime = symlink_mtime(&meta);
        index.add_entry(entry);
    }

    Ok(())
}

/// Merges `theirs` commit into current HEAD.
pub fn merge_commits(
    repo: &Repository,
    theirs_name: &str,
    theirs_oid: &ObjectId,
    message: Option<&str>,
) -> Result<MergeOutcome, DaftError> {
    let head_ref = repo.head()?;
    let ours_oid = match head_ref.target {
        ReferenceTarget::Direct(oid) => oid,
        ReferenceTarget::Symbolic(ref sym) => {
            let target = repo.refs().read_ref(sym)?;
            match target.target {
                ReferenceTarget::Direct(oid) => oid,
                ReferenceTarget::Symbolic(_) => {
                    return Err(DaftError::Ref(crate::error::RefError::SymbolicRefLoop(
                        sym.clone(),
                    )));
                }
            }
        }
    };

    if ours_oid == *theirs_oid {
        return Ok(MergeOutcome::AlreadyUpToDate);
    }

    let cas = repo.cas();
    let graph = crate::graph::StoreCommitGraph::new(cas.as_ref());

    // Check if theirs is already an ancestor of ours
    if is_ancestor(&graph, theirs_oid, &ours_oid)? {
        return Ok(MergeOutcome::AlreadyUpToDate);
    }

    // Check if fast-forward is possible (ours is ancestor of theirs)
    if is_ancestor(&graph, &ours_oid, theirs_oid)? {
        // Fast-forward merge: checkout tree and write index BEFORE advancing refs!
        let theirs_raw = cas.read_raw(theirs_oid)?;
        let theirs_commit = Commit::deserialize(&theirs_raw.data)?;

        if let Some(workdir) = repo.workdir() {
            let mut index = repo.index()?;
            checkout_tree(cas.as_ref(), &theirs_commit.tree, workdir, &mut index)?;
            index.write_to(&repo.index_path())?;
        }

        if let ReferenceTarget::Symbolic(target_name) = &head_ref.target {
            repo.refs().write_ref(
                target_name,
                &ReferenceTarget::Direct(*theirs_oid),
                None,
                None,
            )?;
        } else {
            repo.set_head(&ReferenceTarget::Direct(*theirs_oid))?;
        }

        return Ok(MergeOutcome::FastForward {
            new_head: *theirs_oid,
        });
    }

    // Standard 3-way merge
    let bases = all_merge_bases(&graph, &ours_oid, theirs_oid)?;
    let base_tree_oid = if let Some(base_oid) = bases.first() {
        let base_raw = cas.read_raw(base_oid)?;
        let base_commit = Commit::deserialize(&base_raw.data)?;
        Some(base_commit.tree)
    } else {
        None
    };

    let ours_raw = cas.read_raw(&ours_oid)?;
    let ours_commit = Commit::deserialize(&ours_raw.data)?;
    let theirs_raw = cas.read_raw(theirs_oid)?;
    let theirs_commit = Commit::deserialize(&theirs_raw.data)?;

    let merge_result = merge_trees_3way(
        cas.as_ref(),
        base_tree_oid.as_ref(),
        &ours_commit.tree,
        &theirs_commit.tree,
        "HEAD",
        theirs_name,
    )?;

    if !merge_result.has_conflicts() {
        // Clean merge: create commit, checkout tree + write index BEFORE advancing branch refs!
        let merged_tree_oid = merge_result.write_clean_tree(cas.as_ref())?;
        let sig = get_signature();
        let default_msg = format!("Merge branch '{}'", theirs_name);
        let commit_msg = message.unwrap_or(&default_msg);

        let new_commit = Commit::new(
            merged_tree_oid,
            vec![ours_oid, *theirs_oid],
            sig.clone(),
            sig,
            commit_msg,
        );
        let new_commit_raw = new_commit.serialize();
        let raw_commit_obj = crate::cas::RawObject::new(ObjectType::Commit, new_commit_raw);
        let new_commit_oid = cas.write_raw(&raw_commit_obj)?;

        if let Some(workdir) = repo.workdir() {
            let mut index = repo.index()?;
            checkout_tree(cas.as_ref(), &merged_tree_oid, workdir, &mut index)?;
            index.write_to(&repo.index_path())?;
        }

        if let ReferenceTarget::Symbolic(target_name) = &head_ref.target {
            repo.refs().write_ref(
                target_name,
                &ReferenceTarget::Direct(new_commit_oid),
                None,
                None,
            )?;
        } else {
            repo.set_head(&ReferenceTarget::Direct(new_commit_oid))?;
        }

        // Clean up MERGE_HEAD if any
        let merge_head = repo.dft_dir().join("MERGE_HEAD");
        if merge_head.exists() {
            let _ = fs::remove_file(merge_head);
        }
        let merge_msg = repo.dft_dir().join("MERGE_MSG");
        if merge_msg.exists() {
            let _ = fs::remove_file(merge_msg);
        }

        Ok(MergeOutcome::Clean {
            commit_oid: new_commit_oid,
        })
    } else {
        // Conflicts encountered
        let mut index = repo.index()?;
        let workdir = repo.workdir().ok_or_else(|| {
            DaftError::Config("Cannot perform conflicted merge in bare repository".into())
        })?;

        // Remove files cleanly deleted by `theirs` (present in index but absent from both clean & conflicted)
        let mut deleted_paths = Vec::new();
        for entry in index.entries() {
            if !merge_result.clean_files.contains_key(&entry.path)
                && !merge_result.conflicted_files.contains_key(&entry.path)
            {
                deleted_paths.push(entry.path.clone());
            }
        }
        deleted_paths.sort();
        deleted_paths.dedup();
        for del_path in deleted_paths {
            index.remove_path(&del_path);
            if let Ok((_, full_p)) = safe_resolve_worktree_path(workdir, Path::new(&del_path)) {
                if let Ok(meta) = fs::symlink_metadata(&full_p) {
                    if meta.file_type().is_file() || meta.file_type().is_symlink() {
                        let _ = fs::remove_file(&full_p);
                        remove_empty_parent_dirs(&full_p, workdir);
                    }
                }
            }
        }

        // Write clean files safely
        for (path, (mode, oid)) in &merge_result.clean_files {
            let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(path))?;
            if mode.is_gitlink() {
                if !full_path.exists() {
                    fs::create_dir_all(&full_path)?;
                }
                index.add_entry(IndexEntry::new(path, *oid, mode.0, Stage::Normal, 0)?);
                continue;
            }
            let raw = cas.read_raw(oid)?;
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
            let meta = fs::symlink_metadata(&full_path)?;
            let mut entry =
                IndexEntry::new(path, *oid, mode.0, Stage::Normal, raw.data.len() as u32)?;
            entry.mtime = symlink_mtime(&meta);
            index.add_entry(entry);
        }

        // Write conflicted files and stages safely
        let mut conflicting_paths = Vec::new();
        for (path, conf) in &merge_result.conflicted_files {
            conflicting_paths.push(path.clone());
            let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(path))?;
            if let Some(p) = full_path.parent() {
                // If an existing regular file blocks a D/F conflict parent dir, skip creating subdir over it
                if fs::symlink_metadata(p)
                    .map(|m| m.file_type().is_file())
                    .unwrap_or(false)
                {
                    // Record conflict stages in index without crashing on D/F write
                } else {
                    fs::create_dir_all(p)?;
                    if !full_path.is_dir() {
                        write_file_nofollow(&full_path, conf.marker_content.as_bytes())?;
                    }
                }
            } else if !full_path.is_dir() {
                write_file_nofollow(&full_path, conf.marker_content.as_bytes())?;
            }

            // Remove normal stage if any
            index.remove_path(path);

            if let Some(base_oid) = conf.base {
                index.add_entry(IndexEntry::new(
                    path,
                    base_oid,
                    FileMode::REGULAR.0,
                    Stage::Ancestor,
                    0,
                )?);
            }
            if let Some(ours_oid) = conf.ours {
                index.add_entry(IndexEntry::new(
                    path,
                    ours_oid,
                    FileMode::REGULAR.0,
                    Stage::Ours,
                    0,
                )?);
            }
            if let Some(theirs_oid) = conf.theirs {
                index.add_entry(IndexEntry::new(
                    path,
                    theirs_oid,
                    FileMode::REGULAR.0,
                    Stage::Theirs,
                    0,
                )?);
            }
        }

        index.write_to(&repo.index_path())?;

        // Record merge state
        fs::write(
            repo.dft_dir().join("MERGE_HEAD"),
            format!("{}\n", theirs_oid),
        )?;
        fs::write(
            repo.dft_dir().join("MERGE_MSG"),
            message.unwrap_or(&format!("Merge branch '{}'", theirs_name)),
        )?;

        Ok(MergeOutcome::Conflict {
            conflicting_files: conflicting_paths,
        })
    }
}

/// Aborts the current conflicted merge and restores the pre-merge state.
pub fn merge_abort(repo: &Repository) -> Result<(), DaftError> {
    let merge_head_path = repo.dft_dir().join("MERGE_HEAD");
    if !merge_head_path.exists() {
        return Err(DaftError::Config("There is no merge to abort".into()));
    }

    // Re-read HEAD commit tree
    let head_oid = crate::refs::peel_reference(repo.dft_dir(), "HEAD")?;
    let raw = repo.cas().read_raw(&head_oid)?;
    let commit = Commit::deserialize(&raw.data)?;

    if let Some(workdir) = repo.workdir() {
        let mut index = repo.index()?;
        checkout_tree(repo.cas().as_ref(), &commit.tree, workdir, &mut index)?;
        index.write_to(&repo.index_path())?;
    }

    let _ = fs::remove_file(merge_head_path);
    let merge_msg = repo.dft_dir().join("MERGE_MSG");
    if merge_msg.exists() {
        let _ = fs::remove_file(merge_msg);
    }

    Ok(())
}
