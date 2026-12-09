//! 3-way tree merge algorithm and decision matrix.

use super::three_way::{merge_text_3way, TextMergeResult};
use crate::cas::{ObjectId, ObjectStore, ObjectType};
use crate::diff::binary::is_binary;
use crate::diff::tree::flatten_tree;
use crate::error::DaftError;
use crate::object::{Blob, FileMode, Tree, TreeEntry};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone)]
pub struct ConflictedFile {
    pub base: Option<ObjectId>,
    pub ours: Option<ObjectId>,
    pub theirs: Option<ObjectId>,
    pub marker_content: String,
}

#[derive(Debug, Clone)]
pub struct TreeMergeResult {
    pub clean_files: BTreeMap<String, (FileMode, ObjectId)>,
    pub conflicted_files: BTreeMap<String, ConflictedFile>,
}

impl TreeMergeResult {
    pub fn has_conflicts(&self) -> bool {
        !self.conflicted_files.is_empty()
    }

    /// If no conflicts exist, constructs the merged Tree object in CAS and returns its ObjectId.
    pub fn write_clean_tree(&self, cas: &ObjectStore) -> Result<ObjectId, DaftError> {
        if self.has_conflicts() {
            return Err(DaftError::Config(
                "Cannot write tree with unresolved merge conflicts".into(),
            ));
        }
        build_hierarchical_tree(cas, &self.clean_files)
    }
}

/// 3-way merge of `FileMode`s. Returns `None` if both sides changed mode differently.
fn merge_mode(base: Option<FileMode>, ours: FileMode, theirs: FileMode) -> Option<FileMode> {
    if ours == theirs {
        Some(ours)
    } else if base == Some(ours) {
        Some(theirs)
    } else if base == Some(theirs) {
        Some(ours)
    } else {
        None
    }
}

fn format_binary_conflict(ours_label: &str, theirs_label: &str) -> String {
    format!(
        "<<<<<<< {}\n[Binary file]\n=======\n[Binary file]\n>>>>>>> {}\n",
        ours_label, theirs_label
    )
}

fn format_side_for_marker(data: &[u8]) -> String {
    if is_binary(data) {
        return "[Binary file]\n".to_string();
    }
    match std::str::from_utf8(data) {
        Ok(s) => {
            if s.is_empty() || s.ends_with('\n') {
                s.to_string()
            } else {
                format!("{}\n", s)
            }
        }
        Err(_) => "[Binary file]\n".to_string(),
    }
}

/// Recursively builds hierarchical Tree objects from a flat map of relative paths to (FileMode, ObjectId).
pub fn build_hierarchical_tree(
    cas: &ObjectStore,
    files: &BTreeMap<String, (FileMode, ObjectId)>,
) -> Result<ObjectId, DaftError> {
    // Group files by root directory component
    let mut direct_entries = Vec::new();
    let mut subdirs: BTreeMap<String, BTreeMap<String, (FileMode, ObjectId)>> = BTreeMap::new();

    for (path, (mode, oid)) in files {
        if let Some(slash_pos) = path.find('/') {
            let dir_name = &path[..slash_pos];
            let rest = &path[slash_pos + 1..];
            subdirs
                .entry(dir_name.to_string())
                .or_default()
                .insert(rest.to_string(), (*mode, *oid));
        } else {
            direct_entries.push(TreeEntry::new(*mode, path.as_str(), *oid)?);
        }
    }

    // Recurse into subdirectories
    for (dir_name, dir_files) in subdirs {
        let subtree_oid = build_hierarchical_tree(cas, &dir_files)?;
        direct_entries.push(TreeEntry::new(FileMode::TREE, dir_name, subtree_oid)?);
    }

    let tree = Tree::from_entries(direct_entries)?;
    let serialized = tree.serialize();
    let raw_obj = crate::cas::RawObject::new(ObjectType::Tree, serialized);
    let oid = cas.write_raw(&raw_obj)?;
    Ok(oid)
}

/// Executes a 3-way tree merge over base, ours, and theirs tree objects.
pub fn merge_trees_3way(
    cas: &ObjectStore,
    base_tree_id: Option<&ObjectId>,
    ours_tree_id: &ObjectId,
    theirs_tree_id: &ObjectId,
    ours_label: &str,
    theirs_label: &str,
) -> Result<TreeMergeResult, DaftError> {
    let mut base_files = BTreeMap::new();
    if let Some(b) = base_tree_id {
        flatten_tree(cas, b, "", &mut base_files)?;
    }

    let mut ours_files = BTreeMap::new();
    flatten_tree(cas, ours_tree_id, "", &mut ours_files)?;

    let mut theirs_files = BTreeMap::new();
    flatten_tree(cas, theirs_tree_id, "", &mut theirs_files)?;

    let mut all_paths = BTreeMap::new();
    for (p, info) in &base_files {
        all_paths.entry(p.clone()).or_insert((None, None, None)).0 = Some(*info);
    }
    for (p, info) in &ours_files {
        all_paths.entry(p.clone()).or_insert((None, None, None)).1 = Some(*info);
    }
    for (p, info) in &theirs_files {
        all_paths.entry(p.clone()).or_insert((None, None, None)).2 = Some(*info);
    }

    let mut clean_files = BTreeMap::new();
    let mut conflicted_files = BTreeMap::new();

    for (path, (base_info, ours_info, theirs_info)) in all_paths {
        match (base_info, ours_info, theirs_info) {
            // Case 1: Content unchanged in all three (still merge FileMode!)
            (Some(o), Some(a), Some(b)) if o.1 == a.1 && a.1 == b.1 => {
                if let Some(mode) = merge_mode(Some(o.0), a.0, b.0) {
                    clean_files.insert(path, (mode, a.1));
                } else {
                    conflicted_files.insert(
                        path,
                        ConflictedFile {
                            base: Some(o.1),
                            ours: Some(a.1),
                            theirs: Some(b.1),
                            marker_content: format!(
                                "<<<<<<< {}\n[Mode conflict: {:06o}]\n=======\n[Mode conflict: {:06o}]\n>>>>>>> {}\n",
                                ours_label, a.0.0, b.0.0, theirs_label
                            ),
                        },
                    );
                }
            }
            // Case 2: Only ours changed content (still merge FileMode!)
            (Some(o), Some(a), Some(b)) if o.1 == b.1 && o.1 != a.1 => {
                if let Some(mode) = merge_mode(Some(o.0), a.0, b.0) {
                    clean_files.insert(path, (mode, a.1));
                } else {
                    conflicted_files.insert(
                        path,
                        ConflictedFile {
                            base: Some(o.1),
                            ours: Some(a.1),
                            theirs: Some(b.1),
                            marker_content: format!(
                                "<<<<<<< {}\n[Mode conflict: {:06o}]\n=======\n[Mode conflict: {:06o}]\n>>>>>>> {}\n",
                                ours_label, a.0.0, b.0.0, theirs_label
                            ),
                        },
                    );
                }
            }
            // Case 3: Only theirs changed content (still merge FileMode!)
            (Some(o), Some(a), Some(b)) if o.1 == a.1 && o.1 != b.1 => {
                if let Some(mode) = merge_mode(Some(o.0), a.0, b.0) {
                    clean_files.insert(path, (mode, b.1));
                } else {
                    conflicted_files.insert(
                        path,
                        ConflictedFile {
                            base: Some(o.1),
                            ours: Some(a.1),
                            theirs: Some(b.1),
                            marker_content: format!(
                                "<<<<<<< {}\n[Mode conflict: {:06o}]\n=======\n[Mode conflict: {:06o}]\n>>>>>>> {}\n",
                                ours_label, a.0.0, b.0.0, theirs_label
                            ),
                        },
                    );
                }
            }
            // Case 4: Both changed content identically (still merge FileMode!)
            (Some(o), Some(a), Some(b)) if a.1 == b.1 => {
                if let Some(mode) = merge_mode(Some(o.0), a.0, b.0) {
                    clean_files.insert(path, (mode, a.1));
                } else {
                    conflicted_files.insert(
                        path,
                        ConflictedFile {
                            base: Some(o.1),
                            ours: Some(a.1),
                            theirs: Some(b.1),
                            marker_content: format!(
                                "<<<<<<< {}\n[Mode conflict: {:06o}]\n=======\n[Mode conflict: {:06o}]\n>>>>>>> {}\n",
                                ours_label, a.0.0, b.0.0, theirs_label
                            ),
                        },
                    );
                }
            }
            // Case 5: Deleted by ours, unchanged by theirs
            (Some(o), None, Some(b)) if o.1 == b.1 && o.0 == b.0 => {
                // Clean delete
            }
            // Case 6: Deleted by theirs, unchanged by ours
            (Some(o), Some(a), None) if o.1 == a.1 && o.0 == a.0 => {
                // Clean delete
            }
            // Case 7: Deleted by both
            (Some(_), None, None) => {
                // Clean delete
            }
            // Case 8: Added by ours only
            (None, Some(a), None) => {
                clean_files.insert(path, a);
            }
            // Case 9: Added by theirs only
            (None, None, Some(b)) => {
                clean_files.insert(path, b);
            }
            // Case 10: Added by both identically
            (None, Some(a), Some(b)) if a.1 == b.1 => {
                if let Some(mode) = merge_mode(None, a.0, b.0) {
                    clean_files.insert(path, (mode, a.1));
                } else {
                    conflicted_files.insert(
                        path,
                        ConflictedFile {
                            base: None,
                            ours: Some(a.1),
                            theirs: Some(b.1),
                            marker_content: format!(
                                "<<<<<<< {}\n[Mode conflict: {:06o}]\n=======\n[Mode conflict: {:06o}]\n>>>>>>> {}\n",
                                ours_label, a.0.0, b.0.0, theirs_label
                            ),
                        },
                    );
                }
            }
            // Case 11: Added by both differently (Add/Add conflict)
            (None, Some(a), Some(b)) => {
                let a_raw = cas.read_raw(&a.1)?;
                let b_raw = cas.read_raw(&b.1)?;
                let text_res = if is_binary(&a_raw.data) || is_binary(&b_raw.data) {
                    TextMergeResult {
                        content: format_binary_conflict(ours_label, theirs_label),
                        has_conflicts: true,
                    }
                } else {
                    match (
                        std::str::from_utf8(&a_raw.data),
                        std::str::from_utf8(&b_raw.data),
                    ) {
                        (Ok(a_str), Ok(b_str)) => {
                            merge_text_3way("", a_str, b_str, ours_label, theirs_label)
                        }
                        _ => TextMergeResult {
                            content: format_binary_conflict(ours_label, theirs_label),
                            has_conflicts: true,
                        },
                    }
                };

                conflicted_files.insert(
                    path,
                    ConflictedFile {
                        base: None,
                        ours: Some(a.1),
                        theirs: Some(b.1),
                        marker_content: text_res.content,
                    },
                );
            }
            // Case 12: Modify/Delete conflict (Ours modified, theirs deleted)
            (Some(o), Some(a), None) => {
                let a_raw = cas.read_raw(&a.1)?;
                let a_str = format_side_for_marker(&a_raw.data);
                conflicted_files.insert(
                    path,
                    ConflictedFile {
                        base: Some(o.1),
                        ours: Some(a.1),
                        theirs: None,
                        marker_content: format!(
                            "<<<<<<< {}\n{}=======\n>>>>>>> {}\n",
                            ours_label, a_str, theirs_label
                        ),
                    },
                );
            }
            // Case 13: Delete/Modify conflict (Ours deleted, theirs modified)
            (Some(o), None, Some(b)) => {
                let b_raw = cas.read_raw(&b.1)?;
                let b_str = format_side_for_marker(&b_raw.data);
                conflicted_files.insert(
                    path,
                    ConflictedFile {
                        base: Some(o.1),
                        ours: None,
                        theirs: Some(b.1),
                        marker_content: format!(
                            "<<<<<<< {}\n=======\n{}>>>>>>> {}\n",
                            ours_label, b_str, theirs_label
                        ),
                    },
                );
            }
            // Case 14: Modified by both differently (Text or Binary/non-UTF-8 merge)
            (Some(o), Some(a), Some(b)) => {
                let o_raw = cas.read_raw(&o.1)?;
                let a_raw = cas.read_raw(&a.1)?;
                let b_raw = cas.read_raw(&b.1)?;

                let merged_mode = merge_mode(Some(o.0), a.0, b.0);
                let utf8_triple =
                    if is_binary(&o_raw.data) || is_binary(&a_raw.data) || is_binary(&b_raw.data) {
                        None
                    } else {
                        match (
                            std::str::from_utf8(&o_raw.data),
                            std::str::from_utf8(&a_raw.data),
                            std::str::from_utf8(&b_raw.data),
                        ) {
                            (Ok(os), Ok(as_), Ok(bs)) => Some((os, as_, bs)),
                            _ => None,
                        }
                    };

                if let Some((o_str, a_str, b_str)) = utf8_triple {
                    let text_res = merge_text_3way(o_str, a_str, b_str, ours_label, theirs_label);
                    match (text_res.has_conflicts, merged_mode) {
                        (false, Some(mode)) => {
                            // Clean 3-way text merge! Write new blob to CAS
                            let new_blob = Blob::new(text_res.content.into_bytes());
                            let raw_obj =
                                crate::cas::RawObject::new(ObjectType::Blob, new_blob.into_data());
                            let new_oid = cas.write_raw(&raw_obj)?;
                            clean_files.insert(path, (mode, new_oid));
                        }
                        _ => {
                            conflicted_files.insert(
                                path,
                                ConflictedFile {
                                    base: Some(o.1),
                                    ours: Some(a.1),
                                    theirs: Some(b.1),
                                    marker_content: text_res.content,
                                },
                            );
                        }
                    }
                } else {
                    conflicted_files.insert(
                        path,
                        ConflictedFile {
                            base: Some(o.1),
                            ours: Some(a.1),
                            theirs: Some(b.1),
                            marker_content: format_binary_conflict(ours_label, theirs_label),
                        },
                    );
                }
            }
            (None, None, None) => unreachable!(),
        }
    }

    // Detect Directory/File (D/F) prefix collisions across clean_files and conflicted_files
    // (e.g. one side added file "foo" while the other added file "foo/bar.txt").
    let mut dir_prefixes: HashSet<String> = HashSet::new();
    for p in clean_files.keys().chain(conflicted_files.keys()) {
        let mut cursor = p.as_str();
        while let Some(slash) = cursor.rfind('/') {
            let prefix = &cursor[..slash];
            dir_prefixes.insert(prefix.to_string());
            cursor = prefix;
        }
    }

    let colliding_files: Vec<String> = clean_files
        .keys()
        .filter(|p| dir_prefixes.contains(p.as_str()))
        .cloned()
        .collect();

    for file_path in colliding_files {
        clean_files.remove(&file_path);
        let dir_prefix = format!("{}/", file_path);

        // Move colliding file into conflicted_files
        conflicted_files.insert(
            file_path.clone(),
            ConflictedFile {
                base: base_files.get(&file_path).map(|(_, id)| *id),
                ours: ours_files.get(&file_path).map(|(_, id)| *id),
                theirs: theirs_files.get(&file_path).map(|(_, id)| *id),
                marker_content: format!(
                    "<<<<<<< {}\n[Directory/File conflict at '{}']\n=======\n[Directory/File conflict at '{}']\n>>>>>>> {}\n",
                    ours_label, file_path, file_path, theirs_label
                ),
            },
        );

        // Also move colliding descendant paths out of clean_files so a D/F tree cannot be built
        let descendants: Vec<String> = clean_files
            .keys()
            .filter(|p| p.starts_with(&dir_prefix))
            .cloned()
            .collect();
        for desc in descendants {
            clean_files.remove(&desc);
            conflicted_files.insert(
                desc.clone(),
                ConflictedFile {
                    base: base_files.get(&desc).map(|(_, id)| *id),
                    ours: ours_files.get(&desc).map(|(_, id)| *id),
                    theirs: theirs_files.get(&desc).map(|(_, id)| *id),
                    marker_content: format!(
                        "<<<<<<< {}\n[Directory/File conflict: '{}' collides with file '{}']\n=======\n[Directory/File conflict: '{}' collides with file '{}']\n>>>>>>> {}\n",
                        ours_label, desc, file_path, desc, file_path, theirs_label
                    ),
                },
            );
        }
    }

    Ok(TreeMergeResult {
        clean_files,
        conflicted_files,
    })
}
