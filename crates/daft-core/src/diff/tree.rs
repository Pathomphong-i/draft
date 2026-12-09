//! Iterative hierarchical tree flattening and diffing with true O(1) subtree pruning,
//! depth limits, and active-ancestor cycle detection.

use super::unified::{generate_file_patch, FilePatch};
use crate::cas::{ObjectId, ObjectStore, ObjectType};
use crate::error::DaftError;
use crate::object::{FileMode, Tree, TreeEntry};
use std::collections::{BTreeMap, HashSet};

/// Maximum permitted directory nesting depth in a tree traversal.
pub const MAX_TREE_DEPTH: usize = 4096;

enum FlattenFrame {
    Enter {
        tree_id: ObjectId,
        prefix: String,
        depth: usize,
    },
    Exit(ObjectId),
}

/// Iteratively flattens a tree into a map of full relative path -> (FileMode, ObjectId).
///
/// Enforces `MAX_TREE_DEPTH` and active-ancestor cycle detection (allowing legitimate
/// DAG-shared identical sibling subtrees while rejecting true ancestor cycles).
pub fn flatten_tree(
    cas: &ObjectStore,
    tree_id: &ObjectId,
    prefix: &str,
    out: &mut BTreeMap<String, (FileMode, ObjectId)>,
) -> Result<(), DaftError> {
    let mut stack: Vec<FlattenFrame> = vec![FlattenFrame::Enter {
        tree_id: *tree_id,
        prefix: prefix.to_string(),
        depth: 0,
    }];
    let mut active_ancestors: HashSet<ObjectId> = HashSet::new();

    while let Some(frame) = stack.pop() {
        match frame {
            FlattenFrame::Exit(tid) => {
                active_ancestors.remove(&tid);
            }
            FlattenFrame::Enter {
                tree_id: tid,
                prefix: cur_prefix,
                depth,
            } => {
                if depth > MAX_TREE_DEPTH {
                    return Err(DaftError::Config(format!(
                        "Tree nesting depth exceeded maximum limit ({})",
                        MAX_TREE_DEPTH
                    )));
                }
                if !active_ancestors.insert(tid) {
                    return Err(DaftError::Config(format!(
                        "Cycle detected in tree object {}",
                        tid
                    )));
                }
                stack.push(FlattenFrame::Exit(tid));

                let raw = cas.read_raw(&tid)?;
                if raw.object_type != ObjectType::Tree {
                    return Err(DaftError::Object(crate::object::ObjectError::UnknownType(
                        format!("Expected tree object, got {}", raw.object_type),
                    )));
                }
                let tree = Tree::deserialize(&raw.data)?;

                for entry in tree.entries().iter().rev() {
                    let path = if cur_prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{}/{}", cur_prefix, entry.name)
                    };

                    if entry.mode.is_tree() {
                        stack.push(FlattenFrame::Enter {
                            tree_id: entry.oid,
                            prefix: path,
                            depth: depth + 1,
                        });
                    } else {
                        out.insert(path, (entry.mode, entry.oid));
                    }
                }
            }
        }
    }

    Ok(())
}

enum DiffFrame {
    Enter {
        old_tree: Option<ObjectId>,
        new_tree: Option<ObjectId>,
        prefix: String,
        depth: usize,
    },
    Exit {
        old_tree: Option<ObjectId>,
        new_tree: Option<ObjectId>,
    },
}

fn read_tree_map(
    cas: &ObjectStore,
    tree_id: &ObjectId,
) -> Result<BTreeMap<String, TreeEntry>, DaftError> {
    let raw = cas.read_raw(tree_id)?;
    if raw.object_type != ObjectType::Tree {
        return Err(DaftError::Object(crate::object::ObjectError::UnknownType(
            format!("Expected tree object, got {}", raw.object_type),
        )));
    }
    let tree = Tree::deserialize(&raw.data)?;
    let mut map = BTreeMap::new();
    for entry in tree.entries() {
        map.insert(entry.name.clone(), entry.clone());
    }
    Ok(map)
}

/// Computes the file-level difference between two CAS tree objects.
///
/// Performs true O(1) subtree pruning whenever `old_entry.oid == new_entry.oid`
/// without descending into or reading unchanged subtrees.
pub fn diff_trees(
    cas: &ObjectStore,
    old_tree_id: Option<&ObjectId>,
    new_tree_id: Option<&ObjectId>,
) -> Result<Vec<FilePatch>, DaftError> {
    if old_tree_id == new_tree_id {
        return Ok(Vec::new());
    }

    let mut stack = vec![DiffFrame::Enter {
        old_tree: old_tree_id.copied(),
        new_tree: new_tree_id.copied(),
        prefix: String::new(),
        depth: 0,
    }];
    let mut active_old: HashSet<ObjectId> = HashSet::new();
    let mut active_new: HashSet<ObjectId> = HashSet::new();
    let mut patches: Vec<FilePatch> = Vec::new();

    while let Some(frame) = stack.pop() {
        match frame {
            DiffFrame::Exit { old_tree, new_tree } => {
                if let Some(oid) = old_tree {
                    active_old.remove(&oid);
                }
                if let Some(nid) = new_tree {
                    active_new.remove(&nid);
                }
            }
            DiffFrame::Enter {
                old_tree,
                new_tree,
                prefix,
                depth,
            } => {
                // O(1) subtree pruning: identical tree OIDs cannot have any differences
                if old_tree == new_tree {
                    continue;
                }
                if depth > MAX_TREE_DEPTH {
                    return Err(DaftError::Config(format!(
                        "Tree nesting depth exceeded maximum limit ({})",
                        MAX_TREE_DEPTH
                    )));
                }
                if let Some(oid) = old_tree {
                    if !active_old.insert(oid) {
                        return Err(DaftError::Config(format!(
                            "Cycle detected in old tree object {}",
                            oid
                        )));
                    }
                }
                if let Some(nid) = new_tree {
                    if !active_new.insert(nid) {
                        if let Some(oid) = old_tree {
                            active_old.remove(&oid);
                        }
                        return Err(DaftError::Config(format!(
                            "Cycle detected in new tree object {}",
                            nid
                        )));
                    }
                }
                stack.push(DiffFrame::Exit { old_tree, new_tree });

                let old_map = match old_tree {
                    Some(oid) => read_tree_map(cas, &oid)?,
                    None => BTreeMap::new(),
                };
                let new_map = match new_tree {
                    Some(nid) => read_tree_map(cas, &nid)?,
                    None => BTreeMap::new(),
                };

                let mut union: BTreeMap<String, (Option<TreeEntry>, Option<TreeEntry>)> =
                    BTreeMap::new();
                for (name, e) in old_map {
                    union.entry(name).or_insert((None, None)).0 = Some(e);
                }
                for (name, e) in new_map {
                    union.entry(name).or_insert((None, None)).1 = Some(e);
                }

                // Collect child frames in reverse so DFS visits them in lexicographic order
                let mut child_frames = Vec::new();
                for (name, (old_entry, new_entry)) in union {
                    let child_path = if prefix.is_empty() {
                        name
                    } else {
                        format!("{}/{}", prefix, name)
                    };

                    match (old_entry, new_entry) {
                        (Some(oe), Some(ne)) => {
                            if oe.oid == ne.oid && oe.mode == ne.mode {
                                // Identical subtree or identical blob -> O(1) prune!
                                continue;
                            }
                            match (oe.mode.is_tree(), ne.mode.is_tree()) {
                                (true, true) => {
                                    if oe.oid != ne.oid {
                                        child_frames.push(DiffFrame::Enter {
                                            old_tree: Some(oe.oid),
                                            new_tree: Some(ne.oid),
                                            prefix: child_path,
                                            depth: depth + 1,
                                        });
                                    }
                                }
                                (true, false) => {
                                    // Directory replaced by file
                                    child_frames.push(DiffFrame::Enter {
                                        old_tree: Some(oe.oid),
                                        new_tree: None,
                                        prefix: child_path.clone(),
                                        depth: depth + 1,
                                    });
                                    let new_raw = cas.read_raw(&ne.oid)?;
                                    patches.push(generate_file_patch(
                                        None,
                                        Some(&child_path),
                                        None,
                                        Some(&new_raw.data),
                                        3,
                                    ));
                                }
                                (false, true) => {
                                    // File replaced by directory
                                    let old_raw = cas.read_raw(&oe.oid)?;
                                    patches.push(generate_file_patch(
                                        Some(&child_path),
                                        None,
                                        Some(&old_raw.data),
                                        None,
                                        3,
                                    ));
                                    child_frames.push(DiffFrame::Enter {
                                        old_tree: None,
                                        new_tree: Some(ne.oid),
                                        prefix: child_path,
                                        depth: depth + 1,
                                    });
                                }
                                (false, false) => {
                                    if oe.oid != ne.oid {
                                        let old_raw = cas.read_raw(&oe.oid)?;
                                        let new_raw = cas.read_raw(&ne.oid)?;
                                        patches.push(generate_file_patch(
                                            Some(&child_path),
                                            Some(&child_path),
                                            Some(&old_raw.data),
                                            Some(&new_raw.data),
                                            3,
                                        ));
                                    }
                                }
                            }
                        }
                        (Some(oe), None) => {
                            if oe.mode.is_tree() {
                                child_frames.push(DiffFrame::Enter {
                                    old_tree: Some(oe.oid),
                                    new_tree: None,
                                    prefix: child_path,
                                    depth: depth + 1,
                                });
                            } else {
                                let old_raw = cas.read_raw(&oe.oid)?;
                                patches.push(generate_file_patch(
                                    Some(&child_path),
                                    None,
                                    Some(&old_raw.data),
                                    None,
                                    3,
                                ));
                            }
                        }
                        (None, Some(ne)) => {
                            if ne.mode.is_tree() {
                                child_frames.push(DiffFrame::Enter {
                                    old_tree: None,
                                    new_tree: Some(ne.oid),
                                    prefix: child_path,
                                    depth: depth + 1,
                                });
                            } else {
                                let new_raw = cas.read_raw(&ne.oid)?;
                                patches.push(generate_file_patch(
                                    None,
                                    Some(&child_path),
                                    None,
                                    Some(&new_raw.data),
                                    3,
                                ));
                            }
                        }
                        (None, None) => unreachable!(),
                    }
                }

                for cf in child_frames.into_iter().rev() {
                    stack.push(cf);
                }
            }
        }
    }

    patches.sort_by(|a, b| {
        let pa = a
            .old_path
            .as_deref()
            .or(a.new_path.as_deref())
            .unwrap_or("");
        let pb = b
            .old_path
            .as_deref()
            .or(b.new_path.as_deref())
            .unwrap_or("");
        pa.cmp(pb)
    });

    Ok(patches)
}
