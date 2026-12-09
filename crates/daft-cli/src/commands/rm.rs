use crate::cli::RmArgs;
use crate::error::CliError;
use daft_core::path_safety::safe_resolve_worktree_path;
use daft_core::worktree::remove_paths;
use daft_core::Repository;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::PathBuf;

pub fn execute(args: RmArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| CliError::General("Cannot remove files in a bare repository".into()))?;
    let index = repo.index()?;

    let mut expanded: Vec<PathBuf> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    for spec in &args.paths {
        let (norm, full_path) = safe_resolve_worktree_path(workdir, spec)?;
        let prefix = format!("{}/", norm);
        let tracked_children: Vec<String> = index
            .entries()
            .iter()
            .filter(|e| e.path.starts_with(&prefix))
            .map(|e| e.path.clone())
            .collect();

        let is_dir = fs::symlink_metadata(&full_path)
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false)
            || !tracked_children.is_empty();

        if is_dir {
            if !args.recursive {
                return Err(CliError::General(format!(
                    "not removing '{}' recursively without -r",
                    norm
                )));
            }
            if tracked_children.is_empty() {
                return Err(CliError::General(format!(
                    "pathspec '{}' did not match any tracked files",
                    norm
                )));
            }
            for child in tracked_children {
                if seen.insert(child.clone()) {
                    expanded.push(PathBuf::from(child));
                }
            }
        } else if seen.insert(norm.clone()) {
            expanded.push(PathBuf::from(norm));
        }
    }

    remove_paths(&repo, &expanded, args.cached, args.force)?;
    Ok(())
}
