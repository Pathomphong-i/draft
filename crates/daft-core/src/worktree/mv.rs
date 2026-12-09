//! Move or rename a file in working tree and index.

use crate::error::DaftError;
use crate::index::IndexEntry;
use crate::path_safety::{remove_empty_parent_dirs, safe_resolve_worktree_path};
use crate::repo::Repository;
use std::fs;
use std::path::Path;

pub fn move_path(
    repo: &Repository,
    source: &Path,
    target: &Path,
    force: bool,
) -> Result<(), DaftError> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| DaftError::Config("Cannot move files in a bare repository".into()))?;
    let mut index = repo.index()?;

    let (src_rel, full_src) = safe_resolve_worktree_path(workdir, source)?;
    let (tgt_rel, full_tgt) = safe_resolve_worktree_path(workdir, target)?;

    let existing_entry = index
        .find_entry(&src_rel, crate::index::Stage::Normal)
        .cloned()
        .ok_or_else(|| DaftError::Config(format!("bad source, source={}", src_rel)))?;

    if src_rel == tgt_rel {
        return Ok(());
    }

    if fs::symlink_metadata(&full_src).is_err() {
        return Err(DaftError::Config(format!(
            "source file does not exist on disk: {}",
            src_rel
        )));
    }

    if fs::symlink_metadata(&full_tgt).is_ok() && !force {
        return Err(DaftError::Config(format!(
            "destination exists, source={}, destination={}",
            src_rel, tgt_rel
        )));
    }

    if let Some(parent) = full_tgt.parent() {
        fs::create_dir_all(parent)?;
    }

    fs::rename(&full_src, &full_tgt)?;
    remove_empty_parent_dirs(&full_src, workdir);

    index.remove_path(&src_rel);
    let mut new_entry = IndexEntry::new(
        tgt_rel,
        existing_entry.oid,
        existing_entry.mode,
        existing_entry.stage(),
        existing_entry.file_size,
    )?;
    new_entry.mtime = existing_entry.mtime;
    index.add_entry(new_entry);

    index.write_to(&repo.index_path())?;
    Ok(())
}
