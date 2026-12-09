//! Clean untracked files and directories from the working tree.

use super::status::find_untracked_files;
use crate::error::DaftError;
use crate::repo::Repository;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Default)]
pub struct CleanOptions {
    pub force: bool,
    pub directories: bool,
    pub dry_run: bool,
}

pub fn clean_untracked(repo: &Repository, opts: CleanOptions) -> Result<Vec<PathBuf>, DaftError> {
    if !opts.force && !opts.dry_run {
        return Err(DaftError::Config(
            "clean.requireForce defaults to true and neither -i, -n, nor -f given; refusing to clean".into(),
        ));
    }

    let workdir = repo
        .workdir()
        .ok_or_else(|| DaftError::Config("Cannot clean in a bare repository".into()))?;
    let index = repo.index()?;
    let untracked = find_untracked_files(workdir, &index, repo.dft_dir())?;

    let mut removed = Vec::new();

    for rel in untracked {
        let full = workdir.join(&rel);
        if let Ok(meta) = fs::symlink_metadata(&full) {
            if meta.file_type().is_file() || meta.file_type().is_symlink() {
                if opts.dry_run {
                    removed.push(PathBuf::from(&rel));
                } else {
                    fs::remove_file(&full)?;
                    removed.push(PathBuf::from(&rel));
                }
            }
        }
    }

    if opts.directories {
        let ignore = crate::worktree::DaftIgnore::load_from_workdir(workdir);
        let dft_dir = repo.dft_dir();
        // Prune `.dft`/ignored directories BEFORE descending into them
        for entry in walkdir::WalkDir::new(workdir)
            .contents_first(true)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                let p = e.path();
                if !workdir.starts_with(dft_dir) && p.starts_with(dft_dir) {
                    return false;
                }
                !ignore.should_prune_entry(e, workdir)
            })
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            if path == workdir || (!workdir.starts_with(dft_dir) && path.starts_with(dft_dir)) {
                continue;
            }
            if entry.file_type().is_dir() {
                if let Ok(rel) = path.strip_prefix(workdir) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    if ignore.is_ignored(&rel_str, true) {
                        continue;
                    }
                    // Check if directory is empty
                    if let Ok(mut read) = fs::read_dir(path) {
                        if read.next().is_none() && (opts.dry_run || fs::remove_dir(path).is_ok()) {
                            removed.push(rel.to_path_buf());
                        }
                    }
                }
            }
        }
    }

    Ok(removed)
}
