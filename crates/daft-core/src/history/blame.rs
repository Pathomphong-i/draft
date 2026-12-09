//! Line-by-line ancestry attribution (`dft blame`).

use crate::cas::{ObjectId, ObjectStore, ObjectType};
use crate::diff::myers::{myers_diff, split_lines, EditOpKind};
use crate::diff::tree::MAX_TREE_DEPTH;
use crate::error::DaftError;
use crate::graph::GraphError;
use crate::object::{Commit, FileMode, Signature, Tree};
use crate::repo::Repository;
use crate::worktree::reset::resolve_commit;
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct BlameLine {
    pub line_number: usize,
    pub commit_id: ObjectId,
    pub author: Signature,
    pub content: String,
}

/// Direct O(depth) path lookup inside a tree without flattening the entire tree.
fn lookup_path_in_tree(
    cas: &ObjectStore,
    root_tree_oid: &ObjectId,
    rel_path: &str,
) -> Result<Option<(FileMode, ObjectId)>, DaftError> {
    let clean = rel_path.trim_start_matches("./").trim_matches('/');
    if clean.is_empty() {
        return Ok(None);
    }

    let segments: Vec<&str> = clean.split('/').collect();
    if segments.len() > MAX_TREE_DEPTH {
        return Err(DaftError::Config(format!(
            "Path depth exceeded maximum tree depth ({})",
            MAX_TREE_DEPTH
        )));
    }

    let mut curr_tree_oid = *root_tree_oid;
    let mut visited_trees = HashSet::new();

    for (idx, seg) in segments.iter().enumerate() {
        if !visited_trees.insert(curr_tree_oid) {
            return Err(DaftError::Config(format!(
                "Cycle detected in tree object {}",
                curr_tree_oid
            )));
        }
        let raw = cas.read_raw(&curr_tree_oid)?;
        if raw.object_type != ObjectType::Tree {
            return Ok(None);
        }
        let tree = Tree::deserialize(&raw.data)?;
        let Some(entry) = tree.get(seg) else {
            return Ok(None);
        };

        let is_last = idx + 1 == segments.len();
        if is_last {
            if entry.mode.is_tree() {
                return Ok(None);
            }
            return Ok(Some((entry.mode, entry.oid)));
        } else if entry.mode.is_tree() {
            curr_tree_oid = entry.oid;
        } else {
            return Ok(None);
        }
    }

    Ok(None)
}

pub fn blame_file(
    repo: &Repository,
    path: &Path,
    commit_rev: Option<&str>,
) -> Result<Vec<BlameLine>, DaftError> {
    let start_oid = if let Some(rev) = commit_rev {
        resolve_commit(repo, rev)?
    } else {
        crate::refs::peel_reference(repo.dft_dir(), "HEAD").map_err(DaftError::Ref)?
    };

    let rel_str = path.to_string_lossy().replace('\\', "/");

    // Direct path lookup at start commit (no full tree flatten!)
    let raw = repo.cas().read_raw(&start_oid)?;
    let commit = Commit::deserialize(&raw.data)?;

    let (_, start_blob_oid) = lookup_path_in_tree(repo.cas().as_ref(), &commit.tree, &rel_str)?
        .ok_or_else(|| DaftError::Config(format!("no such path '{}' in {}", rel_str, start_oid)))?;

    let blob_raw = repo.cas().read_raw(&start_blob_oid)?;
    let text = std::str::from_utf8(&blob_raw.data)
        .map_err(|e| DaftError::Config(format!("file is binary or not UTF-8: {}", e)))?;

    // Preserve exact line endings (including CRLF and no-trailing-newline) to match myers_diff
    let lines: Vec<String> = split_lines(text).into_iter().map(String::from).collect();
    let num_lines = lines.len();
    if num_lines == 0 {
        return Ok(Vec::new());
    }

    let mut line_commits: Vec<Option<(ObjectId, Signature)>> = vec![None; num_lines];
    let mut current_oid = start_oid;
    let mut current_blob_oid = start_blob_oid;
    let mut current_text = text.to_string();
    // 1-to-1 aligned with lines of `current_text`: `Some(orig_idx)` or `None` for parent-only deleted lines
    let mut line_map: Vec<Option<usize>> = (0..num_lines).map(Some).collect();
    let mut visited_commits: HashSet<ObjectId> = HashSet::new();

    while line_map.iter().any(|m| m.is_some()) {
        if !visited_commits.insert(current_oid) {
            return Err(DaftError::Graph(GraphError::CycleDetected(current_oid)));
        }

        let cur_raw = repo.cas().read_raw(&current_oid)?;
        let cur_commit = Commit::deserialize(&cur_raw.data)?;

        if cur_commit.parents.is_empty() {
            // Root commit: attribute all remaining unattributed lines
            for orig_idx in line_map.iter().flatten() {
                if line_commits[*orig_idx].is_none() {
                    line_commits[*orig_idx] = Some((current_oid, cur_commit.author.clone()));
                }
            }
            break;
        }

        let parent_oid = cur_commit.parents[0];
        let parent_raw = repo.cas().read_raw(&parent_oid)?;
        let parent_commit = Commit::deserialize(&parent_raw.data)?;

        let parent_blob_info =
            lookup_path_in_tree(repo.cas().as_ref(), &parent_commit.tree, &rel_str)?;
        let Some((_, p_blob_oid)) = parent_blob_info else {
            // File was introduced in cur_commit
            for orig_idx in line_map.iter().flatten() {
                if line_commits[*orig_idx].is_none() {
                    line_commits[*orig_idx] = Some((current_oid, cur_commit.author.clone()));
                }
            }
            break;
        };

        // Fast path: blob OID identical in parent -> skip diffing completely
        if p_blob_oid == current_blob_oid {
            current_oid = parent_oid;
            continue;
        }

        let p_raw = repo.cas().read_raw(&p_blob_oid)?;
        let Ok(p_text) = std::str::from_utf8(&p_raw.data) else {
            // Parent version was non-UTF-8/binary -> attribute remaining lines to current commit
            for orig_idx in line_map.iter().flatten() {
                if line_commits[*orig_idx].is_none() {
                    line_commits[*orig_idx] = Some((current_oid, cur_commit.author.clone()));
                }
            }
            break;
        };

        // Diff raw parent text against raw current text (exact CRLF / newline preservation)
        let ops = myers_diff(p_text, &current_text);

        let mut next_line_map: Vec<Option<usize>> = Vec::new();
        let mut cur_line_idx = 0;

        for op in ops {
            match op.kind {
                EditOpKind::Equal => {
                    let mapped = line_map.get(cur_line_idx).copied().flatten();
                    next_line_map.push(mapped);
                    cur_line_idx += 1;
                }
                EditOpKind::Insert => {
                    // Line added or modified in cur_commit
                    if let Some(Some(orig_idx)) = line_map.get(cur_line_idx) {
                        if line_commits[*orig_idx].is_none() {
                            line_commits[*orig_idx] =
                                Some((current_oid, cur_commit.author.clone()));
                        }
                    }
                    cur_line_idx += 1;
                }
                EditOpKind::Delete => {
                    // Line existed in parent but was deleted in cur_commit: push `None` placeholder
                    // so `next_line_map` stays strictly 1-to-1 aligned with parent's lines!
                    next_line_map.push(None);
                }
            }
        }

        current_oid = parent_oid;
        current_blob_oid = p_blob_oid;
        current_text = p_text.to_string();
        line_map = next_line_map;
    }

    let default_sig = Signature::now("Unknown", "unknown@draft-vcs.org");
    let mut result = Vec::with_capacity(lines.len());
    for (i, content) in lines.into_iter().enumerate() {
        let (cid, author) = line_commits[i]
            .clone()
            .unwrap_or((start_oid, default_sig.clone()));
        result.push(BlameLine {
            line_number: i + 1,
            commit_id: cid,
            author,
            content,
        });
    }

    Ok(result)
}
