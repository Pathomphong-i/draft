//! Recursive staging of working tree files into the index.

use crate::cas::{ObjectType, RawObject};
use crate::error::DaftError;
use crate::index::{IndexEntry, IndexTime, Stage};
use crate::object::FileMode;
use crate::path_safety::safe_resolve_worktree_path;
use crate::repo::Repository;
use std::fs;
use std::path::PathBuf;
use walkdir::WalkDir;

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

pub fn add_paths(
    repo: &Repository,
    pathspecs: &[PathBuf],
    all: bool,
    update: bool,
) -> Result<(), DaftError> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| DaftError::Config("Cannot add files in a bare repository".into()))?;

    // Acquire index lock BEFORE reading index so concurrent staging cannot lose updates
    let index_path = repo.index_path();
    let index_file_mtime = fs::metadata(&index_path).ok().map(|m| metadata_mtime(&m));
    let mut lock = repo.lock_index()?;
    let mut index = repo.index()?;
    let dft_dir = repo.dft_dir();

    let mut files_to_stage = Vec::new();
    let ignore = crate::worktree::DaftIgnore::load_from_workdir(workdir);

    if all || pathspecs.iter().any(|p| p.as_os_str() == ".") {
        // Stage entire worktree (WalkDir does not follow symlinks by default)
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
                    if !ignore.is_ignored(&rel_str, false) {
                        files_to_stage.push((rel_str, path.to_path_buf()));
                    }
                }
            }
        }

        // Also check if any tracked files in index were deleted
        let mut deleted_paths = Vec::new();
        for entry in index.entries() {
            let full_path = workdir.join(&entry.path);
            if fs::symlink_metadata(&full_path).is_err() {
                deleted_paths.push(entry.path.clone());
            }
        }
        for del in deleted_paths {
            index.remove_path(&del);
        }
    } else {
        for spec in pathspecs {
            let (rel_str, full) = safe_resolve_worktree_path(workdir, spec)?;

            let meta = match fs::symlink_metadata(&full) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Check if it was a tracked file deleted on disk
                    if index.find_entry(&rel_str, Stage::Normal).is_some()
                        || index.find_entry(&rel_str, Stage::Ours).is_some()
                    {
                        index.remove_path(&rel_str);
                        continue;
                    }
                    return Err(DaftError::Config(format!(
                        "pathspec '{}' did not match any files",
                        spec.display()
                    )));
                }
                Err(e) => return Err(DaftError::Io(e)),
            };

            // Skip symlinks consistently so external targets are never followed/staged
            if meta.file_type().is_symlink() {
                continue;
            }

            if meta.file_type().is_dir() {
                for entry in WalkDir::new(&full)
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
                            let child_rel = rel.to_string_lossy().replace('\\', "/");
                            if !ignore.is_ignored(&child_rel, false) {
                                files_to_stage.push((child_rel, path.to_path_buf()));
                            }
                        }
                    }
                }
            } else if meta.file_type().is_file() && !ignore.is_ignored(&rel_str, false) {
                files_to_stage.push((rel_str, full));
            }
        }
    }

    // Process all files to stage
    for (rel_str, full_path) in files_to_stage {
        let existing = index.find_entry(&rel_str, Stage::Normal);
        if update && existing.is_none() {
            // Update mode only stages tracked files
            continue;
        }

        let meta = fs::symlink_metadata(&full_path)?;
        if !meta.file_type().is_file() {
            continue;
        }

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
            FileMode::EXECUTABLE.0
        } else {
            FileMode::REGULAR.0
        };

        let mtime = metadata_mtime(&meta);

        // Stat-cache fast path: skip re-reading & re-hashing unchanged files
        if let Some(idx) = existing {
            if mtime.sec != 0
                && mtime == idx.mtime
                && meta.len() == idx.file_size as u64
                && mode == idx.mode
                && is_not_racily_clean(mtime, index_file_mtime)
                && repo.cas().has_object(&idx.oid)
            {
                continue;
            }
        }

        let data = fs::read(&full_path)?;
        let data_len = data.len() as u32;
        let raw = RawObject::new(ObjectType::Blob, data);
        let oid = repo.cas().write_raw(&raw)?;

        let mut entry = IndexEntry::new(rel_str, oid, mode, Stage::Normal, data_len)?;
        entry.mtime = mtime;
        index.add_entry(entry);
    }

    lock.write_index(&index)?;
    lock.commit()?;
    Ok(())
}
