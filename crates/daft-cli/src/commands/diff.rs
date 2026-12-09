use crate::cli::DiffArgs;
use crate::error::CliError;
use crate::output::print_output;
use daft_core::cas::{ObjectId, ObjectStore};
use daft_core::diff::tree::flatten_tree;
use daft_core::diff::{
    diff_commits, diff_index_to_tree, diff_worktree_to_index, format_unified_diff,
    generate_file_patch, EditOpKind, FilePatch,
};
use daft_core::index::{Index, Stage};
use daft_core::object::Commit;
use daft_core::path_safety::safe_resolve_worktree_path;
use daft_core::refs::peel_reference;
use daft_core::worktree::resolve_commit;
use daft_core::Repository;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::Path;

#[derive(Serialize, Debug)]
pub struct DiffJson {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub is_binary: bool,
    pub hunks: Vec<HunkJson>,
}

#[derive(Serialize, Debug)]
pub struct HunkJson {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub lines: Vec<String>,
}

fn diff_worktree_to_tree(
    workdir: &Path,
    index: &Index,
    tree_oid: &ObjectId,
    cas: &ObjectStore,
) -> Result<Vec<FilePatch>, CliError> {
    let mut tree_files = BTreeMap::new();
    flatten_tree(cas, tree_oid, "", &mut tree_files)?;

    let mut all_paths: BTreeSet<String> = tree_files.keys().cloned().collect();
    for entry in index.entries() {
        if entry.stage() == Stage::Normal {
            all_paths.insert(entry.path.clone());
        }
    }

    let mut patches = Vec::new();
    for path in all_paths {
        let old_bytes = match tree_files.get(&path) {
            Some((_, oid)) => Some(cas.read_raw(oid)?.data),
            None => None,
        };

        let new_bytes = match safe_resolve_worktree_path(workdir, Path::new(&path)) {
            Ok((_, full_path)) => match fs::symlink_metadata(&full_path) {
                Ok(meta) if meta.file_type().is_file() => Some(fs::read(&full_path)?),
                _ => None,
            },
            Err(_) => None,
        };

        match (old_bytes.as_deref(), new_bytes.as_deref()) {
            (Some(old), Some(new)) if old != new => {
                patches.push(generate_file_patch(
                    Some(&path),
                    Some(&path),
                    Some(old),
                    Some(new),
                    3,
                ));
            }
            (Some(old), None) => {
                patches.push(generate_file_patch(Some(&path), None, Some(old), None, 3));
            }
            (None, Some(new)) => {
                patches.push(generate_file_patch(None, Some(&path), None, Some(new), 3));
            }
            _ => {}
        }
    }

    Ok(patches)
}

fn format_diffstat(patches: &[FilePatch]) -> String {
    if patches.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    let mut total_ins = 0usize;
    let mut total_del = 0usize;

    let max_path_len = patches
        .iter()
        .map(|p| {
            p.new_path
                .as_deref()
                .or(p.old_path.as_deref())
                .unwrap_or("")
                .len()
        })
        .max()
        .unwrap_or(0);

    for p in patches {
        let name = p
            .new_path
            .as_deref()
            .or(p.old_path.as_deref())
            .unwrap_or("");
        if p.is_binary {
            out.push_str(&format!(" {:width$} | Bin\n", name, width = max_path_len));
            continue;
        }
        let mut ins = 0usize;
        let mut del = 0usize;
        for h in &p.hunks {
            for l in &h.lines {
                match l.kind {
                    EditOpKind::Insert => ins += 1,
                    EditOpKind::Delete => del += 1,
                    EditOpKind::Equal => {}
                }
            }
        }
        total_ins += ins;
        total_del += del;
        let changes = ins + del;
        let max_bar = 40usize;
        let (plus_n, minus_n) = if changes <= max_bar {
            (ins, del)
        } else {
            let plus = (ins * max_bar).div_ceil(changes).min(max_bar);
            let minus = max_bar.saturating_sub(plus);
            (plus, minus)
        };
        let bar = format!("{}{}", "+".repeat(plus_n), "-".repeat(minus_n));
        out.push_str(&format!(
            " {:width$} | {:>4} {}\n",
            name,
            changes,
            bar,
            width = max_path_len
        ));
    }

    let file_word = if patches.len() == 1 { "file" } else { "files" };
    out.push_str(&format!(
        " {} {} changed, {} insertions(+), {} deletions(-)\n",
        patches.len(),
        file_word,
        total_ins,
        total_del
    ));
    out
}

pub fn execute(args: DiffArgs, json: bool) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;

    if args.revisions.len() > 2 {
        return Err(CliError::General(
            "Expected at most 2 revisions for diff".into(),
        ));
    }

    let patches = if args.revisions.len() == 2 {
        let oid1 = resolve_commit(&repo, &args.revisions[0])?;
        let oid2 = resolve_commit(&repo, &args.revisions[1])?;
        diff_commits(&oid1, &oid2, repo.cas().as_ref())?
    } else if args.revisions.len() == 1 {
        let oid1 = resolve_commit(&repo, &args.revisions[0])?;
        let raw = repo.cas().read_raw(&oid1)?;
        let commit = Commit::deserialize(&raw.data)?;
        if args.staged {
            let index = repo.index()?;
            diff_index_to_tree(&index, Some(&commit.tree), repo.cas().as_ref())?
        } else if let Some(workdir) = repo.workdir() {
            let index = repo.index()?;
            diff_worktree_to_tree(workdir, &index, &commit.tree, repo.cas().as_ref())?
        } else {
            let head_oid = peel_reference(repo.dft_dir(), "HEAD")?;
            diff_commits(&oid1, &head_oid, repo.cas().as_ref())?
        }
    } else if args.staged {
        let index = repo.index()?;
        let head_tree = if let Ok(head_oid) = peel_reference(repo.dft_dir(), "HEAD") {
            let raw = repo.cas().read_raw(&head_oid)?;
            let commit = Commit::deserialize(&raw.data)?;
            Some(commit.tree)
        } else {
            None
        };
        diff_index_to_tree(&index, head_tree.as_ref(), repo.cas().as_ref())?
    } else {
        let workdir = repo.workdir().ok_or_else(|| {
            CliError::General("Cannot diff working tree in a bare repository".into())
        })?;
        let index = repo.index()?;
        diff_worktree_to_index(workdir, &index, repo.cas().as_ref())?
    };

    if json {
        let json_patches: Vec<DiffJson> = patches
            .iter()
            .map(|p| DiffJson {
                old_path: p.old_path.clone(),
                new_path: p.new_path.clone(),
                is_binary: p.is_binary,
                hunks: p
                    .hunks
                    .iter()
                    .map(|h| HunkJson {
                        old_start: h.old_start,
                        old_count: h.old_count,
                        new_start: h.new_start,
                        new_count: h.new_count,
                        lines: h
                            .lines
                            .iter()
                            .map(|l| {
                                let prefix = match l.kind {
                                    EditOpKind::Insert => "+",
                                    EditOpKind::Delete => "-",
                                    EditOpKind::Equal => " ",
                                };
                                format!("{}{}", prefix, l.content)
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect();
        print_output(true, &json_patches, "");
    } else if args.stat {
        let stat = format_diffstat(&patches);
        if !stat.is_empty() {
            print!("{}", stat);
        }
    } else {
        let formatted = format_unified_diff(&patches);
        if !formatted.trim().is_empty() {
            print!("{}", formatted);
        }
    }

    Ok(())
}
