use crate::cli::AddArgs;
use crate::error::CliError;
use daft_awareness::TerritoryManager;
use daft_core::cas::ObjectId;
use daft_core::index::{IndexEntry, IndexTime, Stage};
use daft_core::path_safety::safe_resolve_worktree_path;
use daft_core::worktree::add_paths;
use daft_core::Repository;
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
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

/// Streams a file in 8 KiB chunks to compute its Daft blob OID without loading the whole file into RAM.
fn stream_blob_oid(path: &Path) -> std::io::Result<ObjectId> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let header = format!("blob {}\0", len);

    let mut hasher = Sha256::new();
    hasher.update(header.as_bytes());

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
        // File changed concurrently; re-stream from scratch once
        let mut f2 = File::open(path)?;
        let len2 = f2.metadata()?.len();
        let mut h2 = Sha256::new();
        h2.update(format!("blob {}\0", len2).as_bytes());
        loop {
            let n = f2.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h2.update(&buf[..n]);
        }
        return Ok(ObjectId::from_bytes(h2.finalize().into()));
    }

    Ok(ObjectId::from_bytes(hasher.finalize().into()))
}

fn is_file_modified_relative_to_index(
    path: &Path,
    ie: &IndexEntry,
    index_file_mtime: Option<IndexTime>,
) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return true;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    // Compare full u64 length safely (never truncate `meta.len()` to `u32`!)
    if meta.len() != ie.file_size as u64 {
        return true;
    }
    // Stat-cache fast path: skip hashing when mtime and size match and file is not racily clean
    let disk_mtime = metadata_mtime(&meta);
    if ie.mtime.sec != 0
        && disk_mtime == ie.mtime
        && is_not_racily_clean(disk_mtime, index_file_mtime)
    {
        return false;
    }
    match stream_blob_oid(path) {
        Ok(oid) => oid != ie.oid,
        Err(_) => true,
    }
}

fn is_workdir_root_spec(workdir: &Path, spec: &Path) -> bool {
    if spec.as_os_str() == "." || spec.as_os_str() == "./" {
        return true;
    }
    if spec.is_absolute() {
        if spec == workdir {
            return true;
        }
        if let (Ok(c_spec), Ok(c_wd)) = (spec.canonicalize(), workdir.canonicalize()) {
            return c_spec == c_wd;
        }
    }
    spec.components().all(|c| matches!(c, Component::CurDir))
}

pub fn is_path_fenced(dft_dir: &Path, rel_path: &str, current_dim: Option<&str>) -> bool {
    let territory_mgr = TerritoryManager::new(dft_dir);
    if let Ok(fences) = territory_mgr.list_fences() {
        let norm = rel_path.trim_start_matches("./").replace('\\', "/");
        for f in fences {
            if f.hard {
                if let Some(dim) = current_dim {
                    if f.is_violated_by(&norm, dim) {
                        return true;
                    }
                } else if daft_awareness::matches_glob(&f.path_glob, &norm) {
                    return true;
                }
            }
        }
    }
    false
}

/// Checks hard fences on modified or deleted tracked files (used before `commit -a`).
pub fn check_tracked_fence_violations(
    repo: &Repository,
    current_dim: &str,
) -> Result<(), CliError> {
    let territory_mgr = TerritoryManager::new(repo.dft_dir());
    let fences = match territory_mgr.list_fences() {
        Ok(f) if !f.is_empty() => f,
        _ => return Ok(()),
    };
    let Some(workdir) = repo.workdir() else {
        return Ok(());
    };
    let index = repo.index()?;
    let index_file_mtime = fs::metadata(repo.index_path())
        .ok()
        .map(|m| metadata_mtime(&m));

    for entry in index.entries() {
        if entry.stage() != Stage::Normal {
            continue;
        }
        let Ok((norm, full_path)) = safe_resolve_worktree_path(workdir, Path::new(&entry.path))
        else {
            continue;
        };
        let is_changed = match fs::symlink_metadata(&full_path) {
            Err(_) => true, // Tracked file deleted on disk
            Ok(_) => is_file_modified_relative_to_index(&full_path, entry, index_file_mtime),
        };
        if is_changed {
            for f in &fences {
                if f.hard && f.is_violated_by(&norm, current_dim) {
                    return Err(CliError::FenceViolation(norm));
                }
            }
        }
    }

    Ok(())
}

pub fn check_fence_violations(
    repo: &Repository,
    pathspecs: &[PathBuf],
    all: bool,
    current_dim: &str,
) -> Result<(), CliError> {
    let territory_mgr = TerritoryManager::new(repo.dft_dir());
    let fences = match territory_mgr.list_fences() {
        Ok(f) => f,
        Err(_) => return Ok(()),
    };
    if fences.is_empty() {
        return Ok(());
    }

    let workdir = match repo.workdir() {
        Some(w) => w,
        None => return Ok(()),
    };

    let check_path = |rel_str: &str| -> Result<(), CliError> {
        let norm = rel_str.trim_start_matches("./").replace('\\', "/");
        for f in &fences {
            if f.hard && f.is_violated_by(&norm, current_dim) {
                return Err(CliError::FenceViolation(norm));
            }
        }
        Ok(())
    };

    let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(workdir);
    let index = repo.index().ok();
    let index_file_mtime = fs::metadata(repo.index_path())
        .ok()
        .map(|m| metadata_mtime(&m));

    if all || pathspecs.iter().any(|p| is_workdir_root_spec(workdir, p)) {
        for entry in WalkDir::new(workdir)
            .into_iter()
            .filter_entry(|e| !ignore.should_prune_entry(e, workdir))
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            if !workdir.starts_with(repo.dft_dir()) && path.starts_with(repo.dft_dir()) {
                continue;
            }
            if entry.file_type().is_file() {
                if let Ok(rel) = path.strip_prefix(workdir) {
                    let norm = rel.to_string_lossy().replace('\\', "/");
                    if ignore.is_ignored(&norm, false) {
                        continue;
                    }

                    let is_candidate = match &index {
                        Some(idx) => match idx.find_entry(&norm, Stage::Normal) {
                            Some(ie) => {
                                is_file_modified_relative_to_index(path, ie, index_file_mtime)
                            }
                            None => true,
                        },
                        None => true,
                    };

                    if is_candidate {
                        check_path(&norm)?;
                    }
                }
            }
        }

        // Also check tracked files deleted from workdir
        if let Some(ref idx) = index {
            for ie in idx.entries() {
                if ie.stage() == Stage::Normal {
                    if let Ok((norm, full_p)) =
                        safe_resolve_worktree_path(workdir, Path::new(&ie.path))
                    {
                        if fs::symlink_metadata(&full_p).is_err() {
                            check_path(&norm)?;
                        }
                    }
                }
            }
        }
    } else {
        for spec in pathspecs {
            // Strictly resolve and normalize pathspec via safe_resolve_worktree_path BEFORE
            // checking fences so traversal forms like `src/../fenced_file` cannot bypass fences.
            let (norm_rel, full) = safe_resolve_worktree_path(workdir, spec)?;

            if let Ok(meta) = fs::symlink_metadata(&full) {
                if meta.file_type().is_dir() {
                    for entry in WalkDir::new(&full)
                        .into_iter()
                        .filter_entry(|e| !ignore.should_prune_entry(e, workdir))
                        .filter_map(|e| e.ok())
                    {
                        let path = entry.path();
                        if !workdir.starts_with(repo.dft_dir()) && path.starts_with(repo.dft_dir())
                        {
                            continue;
                        }
                        if entry.file_type().is_file() {
                            if let Ok(rel) = path.strip_prefix(workdir) {
                                let child_norm = rel.to_string_lossy().replace('\\', "/");
                                if !ignore.is_ignored(&child_norm, false) {
                                    let is_candidate = match &index {
                                        Some(idx) => {
                                            match idx.find_entry(&child_norm, Stage::Normal) {
                                                Some(ie) => is_file_modified_relative_to_index(
                                                    path,
                                                    ie,
                                                    index_file_mtime,
                                                ),
                                                None => true,
                                            }
                                        }
                                        None => true,
                                    };
                                    if is_candidate {
                                        check_path(&child_norm)?;
                                    }
                                }
                            }
                        }
                    }
                } else {
                    check_path(&norm_rel)?;
                }
            } else {
                // Deleted tracked path or non-existent pathspec: still check normalized path against fences
                check_path(&norm_rel)?;
            }
        }
    }

    Ok(())
}

pub fn execute(args: AddArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let current_dim = repo
        .dimension_name()
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            crate::commands::layer2::dimension::get_current_dimension(repo.dft_dir())
        });

    if args.update && args.pathspecs.is_empty() && !args.all {
        check_tracked_fence_violations(&repo, &current_dim)?;
    } else {
        check_fence_violations(&repo, &args.pathspecs, args.all, &current_dim)?;
    }

    add_paths(&repo, &args.pathspecs, args.all, args.update)?;
    Ok(())
}
