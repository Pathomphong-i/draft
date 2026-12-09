//! Shared convergence helpers for commit/tree loading, symbolic-ref-safe HEAD updates,
//! 3-way union merging, bounded topological DAG range traversal, and OOM-safe conflict writes.

use crate::error::ConvergenceError;
use crate::strategy::MergeStrategy;
use daft_core::cas::{ObjectId, ObjectStore, ObjectType, RawObject};
use daft_core::diff::binary::is_binary;
use daft_core::diff::myers::{myers_diff, EditOpKind};
use daft_core::diff::tree::flatten_tree;
use daft_core::error::RefError;
use daft_core::graph::GraphError;
use daft_core::index::{Index, IndexEntry, IndexTime, Stage};
use daft_core::merge::{build_hierarchical_tree, merge_trees_3way};
use daft_core::object::{Commit, FileMode};
use daft_core::path_safety::{safe_resolve_worktree_path, write_file_nofollow};
use daft_core::refs::ReferenceTarget;
use daft_core::{DaftError, Repository};
use daft_dimension::DimensionRepository;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// RAII rollback guard for a newly auto-created dimension directory.
/// Removes the directory on drop unless `disarm()` is called after full completion.
pub(crate) struct AutoCreatedDimGuard {
    dim_dir: Option<PathBuf>,
}

impl AutoCreatedDimGuard {
    pub(crate) fn new(dim_dir: PathBuf) -> Self {
        Self {
            dim_dir: Some(dim_dir),
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.dim_dir = None;
    }
}

impl Drop for AutoCreatedDimGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.dim_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Reads and deserializes a `Commit` from CAS, propagating all storage and format errors.
pub(crate) fn read_commit(cas: &ObjectStore, oid: &ObjectId) -> Result<Commit, ConvergenceError> {
    let raw = cas.read_raw(oid)?;
    if raw.object_type != ObjectType::Commit {
        return Err(ConvergenceError::General(format!(
            "Object {} has type '{}', expected 'commit'",
            oid.to_hex(),
            raw.object_type
        )));
    }
    Ok(Commit::deserialize(&raw.data)?)
}

/// Flattens a commit's root tree into a map of relative path -> `(FileMode, ObjectId)`.
pub(crate) fn flatten_commit_tree(
    cas: &ObjectStore,
    commit_oid: &ObjectId,
) -> Result<BTreeMap<String, (FileMode, ObjectId)>, ConvergenceError> {
    let commit = read_commit(cas, commit_oid)?;
    let mut files = BTreeMap::new();
    flatten_tree(cas, &commit.tree, "", &mut files)?;
    Ok(files)
}

/// Updates the HEAD or active symbolic branch reference for `target_dim` to `new_commit_oid`.
///
/// - For `"mainline"`, preserves symbolic refs (e.g. `ref: refs/heads/main` or any active branch)
///   by updating the leaf ref via `RefManager::write_ref` instead of detaching `HEAD`.
/// - When `"mainline"` is NOT the active dimension, reads `.dft/dimensions/mainline/HEAD` and
///   never mutates the currently active dimension's `.dft/HEAD`.
/// - For non-mainline dimensions, updates the dimension's isolated HEAD atomically.
pub(crate) fn update_dimension_head(
    repo: &Repository,
    target_repo: &DimensionRepository,
    target_dim: &str,
    new_commit_oid: ObjectId,
) -> Result<(), ConvergenceError> {
    if target_dim != "mainline" {
        target_repo.set_head(&new_commit_oid.to_hex())?;
        return Ok(());
    }

    let head_path = target_repo.head_path();
    let is_active_mainline = head_path == repo.dft_dir().join("HEAD");

    if head_path.exists() {
        let content = fs::read_to_string(head_path)?;
        let parsed = ReferenceTarget::parse(&content).map_err(DaftError::from)?;
        match parsed {
            ReferenceTarget::Symbolic(sym) => {
                let mut leaf_ref = sym;
                let mut visited = HashSet::new();
                for _ in 0..10 {
                    if !visited.insert(leaf_ref.clone()) {
                        return Err(ConvergenceError::Core(DaftError::Ref(
                            RefError::SymbolicRefLoop(leaf_ref),
                        )));
                    }
                    match repo.refs().read_ref(&leaf_ref) {
                        Ok(r) => match r.target {
                            ReferenceTarget::Symbolic(next) => leaf_ref = next,
                            ReferenceTarget::Direct(_) => break,
                        },
                        Err(RefError::RefNotFound(_)) => break, // unborn branch
                        Err(e) => return Err(ConvergenceError::Core(DaftError::Ref(e))),
                    }
                }
                repo.refs()
                    .write_ref(
                        &leaf_ref,
                        &ReferenceTarget::Direct(new_commit_oid),
                        None,
                        None,
                    )
                    .map_err(DaftError::from)?;
            }
            ReferenceTarget::Direct(_) => {
                if is_active_mainline {
                    repo.set_head(&ReferenceTarget::Direct(new_commit_oid))
                        .map_err(DaftError::from)?;
                } else {
                    target_repo.set_head(&new_commit_oid.to_hex())?;
                }
            }
        }
    } else {
        repo.refs()
            .write_ref(
                "refs/heads/main",
                &ReferenceTarget::Direct(new_commit_oid),
                None,
                None,
            )
            .map_err(DaftError::from)?;
        target_repo.set_head("ref: refs/heads/main")?;
    }

    Ok(())
}

/// Returns `true` if bytes are binary (NUL in first 8000 bytes) or invalid UTF-8.
#[inline]
pub(crate) fn is_binary_or_non_utf8(data: &[u8]) -> bool {
    is_binary(data) || std::str::from_utf8(data).is_err()
}

/// Returns `Some(&str)` if `data` is non-binary valid UTF-8 text, else `None`.
#[inline]
pub(crate) fn as_valid_text(data: &[u8]) -> Option<&str> {
    if is_binary(data) {
        None
    } else {
        std::str::from_utf8(data).ok()
    }
}

/// 3-way merge of `FileMode`s. Returns `None` if both sides changed mode differently.
pub(crate) fn merge_file_mode(
    base: Option<FileMode>,
    ours: FileMode,
    theirs: FileMode,
) -> Option<FileMode> {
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

/// N-way merge of `FileMode`s against an optional `base`.
/// Returns `Some(mode)` if at most one distinct new mode differs from `base`, else `None`.
pub(crate) fn merge_file_mode_nway(base: Option<FileMode>, sides: &[FileMode]) -> Option<FileMode> {
    if sides.is_empty() {
        return base;
    }
    let mut changed_mode: Option<FileMode> = None;
    for &m in sides {
        if Some(m) != base {
            match changed_mode {
                None => changed_mode = Some(m),
                Some(prev) if prev == m => {}
                Some(_) => return None,
            }
        }
    }
    changed_mode.or(base).or_else(|| sides.first().copied())
}

fn split_lines_preserving(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            lines.push(&text[start..=i]);
            start = i + 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

#[derive(Debug, Clone)]
struct LineChange {
    base_start: usize,
    base_count: usize,
    lines: Vec<String>,
}

fn extract_line_changes(base_text: &str, other_text: &str) -> Vec<LineChange> {
    let ops = myers_diff(base_text, other_text);
    let mut changes = Vec::new();
    let mut i = 0;
    let mut base_pos = 0;

    while i < ops.len() {
        if ops[i].kind == EditOpKind::Equal {
            base_pos += 1;
            i += 1;
            continue;
        }

        let change_start = base_pos;
        let mut base_deleted = 0;
        let mut replacement = Vec::new();

        while i < ops.len() && ops[i].kind != EditOpKind::Equal {
            match ops[i].kind {
                EditOpKind::Delete => {
                    base_deleted += 1;
                    base_pos += 1;
                }
                EditOpKind::Insert => {
                    replacement.push(ops[i].text.to_string());
                }
                EditOpKind::Equal => unreachable!(),
            }
            i += 1;
        }

        changes.push(LineChange {
            base_start: change_start,
            base_count: base_deleted,
            lines: replacement,
        });
    }

    changes
}

/// True 3-way line-level union merge using linear-space Myers diff.
///
/// - Cleanly applies non-overlapping edits from both sides (including deletions).
/// - For conflicting hunks where both sides edited the same base region differently,
///   concatenates `ours` hunk lines followed by `theirs` hunk lines without global line
///   deduplication (preserving repeated `}`, empty lines, `return;`, and exact line endings).
pub(crate) fn merge_text_3way_union(base: &str, ours: &str, theirs: &str) -> String {
    if ours == theirs {
        return ours.to_string();
    }
    if base == ours {
        return theirs.to_string();
    }
    if base == theirs {
        return ours.to_string();
    }

    let base_lines: Vec<String> = split_lines_preserving(base)
        .into_iter()
        .map(String::from)
        .collect();
    let changes_a = extract_line_changes(base, ours);
    let changes_b = extract_line_changes(base, theirs);

    let mut out = String::new();
    let mut a_idx = 0;
    let mut b_idx = 0;
    let mut base_cursor = 0;
    let n_base = base_lines.len();

    while base_cursor < n_base || a_idx < changes_a.len() || b_idx < changes_b.len() {
        let next_a = changes_a.get(a_idx);
        let next_b = changes_b.get(b_idx);

        let next_start = match (next_a, next_b) {
            (Some(a), Some(b)) => a.base_start.min(b.base_start),
            (Some(a), None) => a.base_start,
            (None, Some(b)) => b.base_start,
            (None, None) => n_base,
        };

        if base_cursor < next_start && base_cursor < n_base {
            let end = next_start.min(n_base);
            for line in &base_lines[base_cursor..end] {
                out.push_str(line);
            }
            base_cursor = end;
        }

        if a_idx >= changes_a.len() && b_idx >= changes_b.len() && base_cursor >= n_base {
            break;
        }
        if a_idx >= changes_a.len() && b_idx >= changes_b.len() {
            continue;
        }

        let window_start = base_cursor;
        let mut window_end = window_start;
        let mut cur_a_changes = Vec::new();
        let mut cur_b_changes = Vec::new();

        loop {
            let mut expanded = false;
            if let Some(ca) = changes_a.get(a_idx) {
                if ca.base_start < window_end
                    || (window_start == window_end && ca.base_start == window_start)
                {
                    window_end = window_end.max(ca.base_start + ca.base_count);
                    cur_a_changes.push(ca);
                    a_idx += 1;
                    expanded = true;
                }
            }
            if let Some(cb) = changes_b.get(b_idx) {
                if cb.base_start < window_end
                    || (window_start == window_end && cb.base_start == window_start)
                {
                    window_end = window_end.max(cb.base_start + cb.base_count);
                    cur_b_changes.push(cb);
                    b_idx += 1;
                    expanded = true;
                }
            }
            if !expanded {
                break;
            }
        }

        let a_active = !cur_a_changes.is_empty();
        let b_active = !cur_b_changes.is_empty();

        let mut a_lines = Vec::new();
        let mut pos_a = window_start;
        for ca in cur_a_changes {
            while pos_a < ca.base_start && pos_a < n_base {
                a_lines.push(base_lines[pos_a].clone());
                pos_a += 1;
            }
            a_lines.extend(ca.lines.clone());
            pos_a = ca.base_start + ca.base_count;
        }
        while pos_a < window_end && pos_a < n_base {
            a_lines.push(base_lines[pos_a].clone());
            pos_a += 1;
        }

        let mut b_lines = Vec::new();
        let mut pos_b = window_start;
        for cb in cur_b_changes {
            while pos_b < cb.base_start && pos_b < n_base {
                b_lines.push(base_lines[pos_b].clone());
                pos_b += 1;
            }
            b_lines.extend(cb.lines.clone());
            pos_b = cb.base_start + cb.base_count;
        }
        while pos_b < window_end && pos_b < n_base {
            b_lines.push(base_lines[pos_b].clone());
            pos_b += 1;
        }

        if a_active && !b_active {
            for l in &a_lines {
                out.push_str(l);
            }
        } else if !a_active && b_active {
            for l in &b_lines {
                out.push_str(l);
            }
        } else if a_lines == b_lines {
            for l in &a_lines {
                out.push_str(l);
            }
        } else {
            // Union conflicting hunk: concatenate ours lines followed by theirs lines cleanly.
            for l in &a_lines {
                out.push_str(l);
            }
            if !a_lines.is_empty() && !b_lines.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            for l in &b_lines {
                out.push_str(l);
            }
        }

        base_cursor = window_end.max(base_cursor);
    }

    out
}

/// Checks if inserting `candidate` into `existing_paths` would create a Directory/File collision.
pub(crate) fn would_cause_df_collision<V>(
    existing_paths: &BTreeMap<String, V>,
    candidate: &str,
) -> bool {
    // Check if any ancestor directory of `candidate` is already a file in `existing_paths`.
    let mut cursor = candidate;
    while let Some(slash) = cursor.rfind('/') {
        let prefix = &cursor[..slash];
        if existing_paths.contains_key(prefix) {
            return true;
        }
        cursor = prefix;
    }
    // Check if `candidate` is a directory prefix of any existing file.
    let prefix = format!("{}/", candidate);
    existing_paths
        .range(prefix.clone()..)
        .next()
        .map(|(k, _)| k.starts_with(&prefix))
        .unwrap_or(false)
}

/// Runs a 3-way tree merge and resolves any conflicts according to `strategy`.
///
/// - `ManualMarkers` returns `Err(ConvergenceError::Conflict(n, paths))` on conflicts.
/// - `Ours`, `Theirs`, and `Union` resolve conflicts deterministically while preserving `FileMode`
///   and protecting binary files and Directory/File integrity.
pub(crate) fn resolve_tree_merge_with_strategy(
    cas: &ObjectStore,
    base_tree_id: Option<&ObjectId>,
    ours_tree_id: &ObjectId,
    theirs_tree_id: &ObjectId,
    ours_label: &str,
    theirs_label: &str,
    strategy: MergeStrategy,
) -> Result<ObjectId, ConvergenceError> {
    let mut merge_res = merge_trees_3way(
        cas,
        base_tree_id,
        ours_tree_id,
        theirs_tree_id,
        ours_label,
        theirs_label,
    )?;

    if !merge_res.has_conflicts() {
        return Ok(merge_res.write_clean_tree(cas)?);
    }

    if strategy == MergeStrategy::ManualMarkers {
        let mut conflicts: Vec<String> = merge_res.conflicted_files.keys().cloned().collect();
        conflicts.sort();
        return Err(ConvergenceError::Conflict(conflicts.len(), conflicts));
    }

    let mut base_files = BTreeMap::new();
    if let Some(b) = base_tree_id {
        flatten_tree(cas, b, "", &mut base_files)?;
    }
    let mut ours_files = BTreeMap::new();
    flatten_tree(cas, ours_tree_id, "", &mut ours_files)?;
    let mut theirs_files = BTreeMap::new();
    flatten_tree(cas, theirs_tree_id, "", &mut theirs_files)?;

    let conflicted_paths: Vec<String> = merge_res.conflicted_files.keys().cloned().collect();

    for path in conflicted_paths {
        let v_base = base_files.get(&path).copied();
        let v_ours = ours_files.get(&path).copied();
        let v_theirs = theirs_files.get(&path).copied();

        match strategy {
            MergeStrategy::Ours => {
                if let Some(v) = v_ours {
                    if !would_cause_df_collision(&merge_res.clean_files, &path) {
                        merge_res.clean_files.insert(path, v);
                    }
                }
            }
            MergeStrategy::Theirs => {
                if let Some(v) = v_theirs {
                    if !would_cause_df_collision(&merge_res.clean_files, &path) {
                        merge_res.clean_files.insert(path, v);
                    }
                }
            }
            MergeStrategy::Union => match (v_ours, v_theirs) {
                (Some((o_mode, o_oid)), Some((t_mode, t_oid))) => {
                    let base_raw = match v_base {
                        Some((_, b_oid)) => Some(cas.read_raw(&b_oid)?),
                        None => None,
                    };
                    let ours_raw = cas.read_raw(&o_oid)?;
                    let theirs_raw = cas.read_raw(&t_oid)?;

                    let base_text = match &base_raw {
                        Some(raw) => as_valid_text(&raw.data),
                        None => Some(""),
                    };

                    let chosen = if let (Some(b_str), Some(o_str), Some(t_str)) = (
                        base_text,
                        as_valid_text(&ours_raw.data),
                        as_valid_text(&theirs_raw.data),
                    ) {
                        let unioned = merge_text_3way_union(b_str, o_str, t_str);
                        let blob_oid = cas.write_raw(&RawObject::blob(unioned.into_bytes()))?;
                        let mode = merge_file_mode(v_base.map(|(m, _)| m), o_mode, t_mode)
                            .unwrap_or(o_mode);
                        (mode, blob_oid)
                    } else {
                        // Binary / non-UTF-8 cannot be text-unioned: preserve ours safely.
                        (o_mode, o_oid)
                    };

                    if !would_cause_df_collision(&merge_res.clean_files, &path) {
                        merge_res.clean_files.insert(path, chosen);
                    }
                }
                (Some(v), None) => {
                    if !would_cause_df_collision(&merge_res.clean_files, &path) {
                        merge_res.clean_files.insert(path, v);
                    }
                }
                (None, Some(v)) => {
                    let ours_has_conflict_here = would_cause_df_collision(&ours_files, &path);
                    if !ours_has_conflict_here
                        && !would_cause_df_collision(&merge_res.clean_files, &path)
                    {
                        merge_res.clean_files.insert(path, v);
                    }
                }
                (None, None) => {}
            },
            MergeStrategy::ManualMarkers => unreachable!(),
        }
    }

    Ok(build_hierarchical_tree(cas, &merge_res.clean_files)?)
}

/// Computes the exact DAG commit set `ancestors(include_roots) \ ancestors(exclude_roots)`
/// using bounded traversal, returning commits in valid topological order (parent before child)
/// with Kahn's algorithm breaking ties by `(committer.time, oid)` ascending.
///
/// Each tuple is `(origin_root_index, oid, Commit)` where `origin_root_index` is the earliest
/// index in `include_roots` from which `oid` was reached.
pub(crate) fn collect_commit_range_topo(
    cas: &ObjectStore,
    include_roots: &[ObjectId],
    exclude_roots: &[ObjectId],
) -> Result<Vec<(usize, ObjectId, Commit)>, ConvergenceError> {
    if include_roots.is_empty() {
        return Ok(Vec::new());
    }

    let exclude_set: HashSet<ObjectId> = exclude_roots.iter().copied().collect();
    let mut commits: HashMap<ObjectId, (usize, Commit)> = HashMap::new();
    let mut hit_root_commit = false;

    // Bounded BFS from each include_root in order, stopping at exclude_set.
    for (root_idx, &root_oid) in include_roots.iter().enumerate() {
        if exclude_set.contains(&root_oid) || commits.contains_key(&root_oid) {
            continue;
        }
        let mut queue = VecDeque::new();
        let mut local_queued = HashSet::new();
        queue.push_back(root_oid);
        local_queued.insert(root_oid);

        while let Some(curr) = queue.pop_front() {
            if exclude_set.contains(&curr) || commits.contains_key(&curr) {
                continue;
            }
            let commit = read_commit(cas, &curr)?;
            if commit.parents.is_empty() {
                hit_root_commit = true;
            }
            for &p in &commit.parents {
                if !exclude_set.contains(&p) && !commits.contains_key(&p) && local_queued.insert(p)
                {
                    queue.push_back(p);
                }
            }
            commits.insert(curr, (root_idx, commit));
        }
    }

    if commits.is_empty() {
        return Ok(Vec::new());
    }

    // Fast path: when there is a single exclude root and NO path from `include_roots` escaped
    // past it to a root commit, every maximal path in `commits` exits through `exclude_roots[0]`.
    // In a DAG, no commit in `commits` can also be an ancestor of `exclude_roots[0]` without a
    // cycle (which Kahn's sort below detects). Thus we never touch deep history behind `exclude`!
    //
    // Fallback: if any path reached a root commit (e.g. a merge from a branch forked before
    // `exclude`, or unrelated/inverted `exclude`), collect `ancestors(exclude_roots)` and filter.
    if !exclude_roots.is_empty() && (hit_root_commit || exclude_roots.len() > 1) {
        let mut excluded_ancestors: HashSet<ObjectId> = HashSet::new();
        let mut q = VecDeque::new();
        for &ex in exclude_roots {
            if excluded_ancestors.insert(ex) {
                q.push_back(ex);
            }
        }
        while let Some(curr) = q.pop_front() {
            let commit = read_commit(cas, &curr)?;
            for &p in &commit.parents {
                if excluded_ancestors.insert(p) {
                    q.push_back(p);
                }
            }
        }
        commits.retain(|oid, _| !excluded_ancestors.contains(oid));
    }

    if commits.is_empty() {
        return Ok(Vec::new());
    }

    // Kahn's topological sort (parent BEFORE child) over the induced subgraph `commits`.
    // Ties among ready (in-degree 0) commits are broken by `(committer.time, oid)` ascending.
    let mut in_degree: HashMap<ObjectId, usize> = HashMap::with_capacity(commits.len());
    let mut children: HashMap<ObjectId, Vec<ObjectId>> = HashMap::with_capacity(commits.len());

    for (&oid, (_, commit)) in &commits {
        let mut unique_parents = HashSet::new();
        let mut deg = 0usize;
        for &p in &commit.parents {
            if commits.contains_key(&p) && unique_parents.insert(p) {
                children.entry(p).or_default().push(oid);
                deg += 1;
            }
        }
        in_degree.insert(oid, deg);
    }

    let mut ready: BinaryHeap<Reverse<(i64, ObjectId)>> = BinaryHeap::new();
    for (&oid, &deg) in &in_degree {
        if deg == 0 {
            let time = commits[&oid].1.committer.time;
            ready.push(Reverse((time, oid)));
        }
    }

    let total = commits.len();
    let mut ordered = Vec::with_capacity(total);

    while let Some(Reverse((_time, oid))) = ready.pop() {
        if let Some((origin_idx, commit)) = commits.remove(&oid) {
            ordered.push((origin_idx, oid, commit));
        }
        if let Some(child_list) = children.remove(&oid) {
            for child_oid in child_list {
                if let Some(deg) = in_degree.get_mut(&child_oid) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        if let Some((_, child_commit)) = commits.get(&child_oid) {
                            ready.push(Reverse((child_commit.committer.time, child_oid)));
                        }
                    }
                }
            }
        }
    }

    if ordered.len() < total {
        let cycle_oid = commits.keys().next().copied().unwrap_or(ObjectId::ZERO);
        return Err(ConvergenceError::Graph(GraphError::CycleDetected(
            cycle_oid,
        )));
    }

    Ok(ordered)
}

/// Resolves the directory where merge state files (`MERGE_HEAD`, `MERGE_MSG`) live for `target_dim`.
pub(crate) fn merge_state_dir(
    repo: &Repository,
    target_repo: &DimensionRepository,
    target_dim: &str,
) -> PathBuf {
    if target_repo.head_path() == repo.dft_dir().join("HEAD") {
        repo.dft_dir().to_path_buf()
    } else {
        repo.dft_dir().join("dimensions").join(target_dim)
    }
}

/// Atomically writes `MERGE_HEAD` (one OID per line) and optional `MERGE_MSG`.
pub(crate) fn write_merge_state(
    state_dir: &Path,
    merge_heads: &[ObjectId],
    merge_msg: Option<&str>,
) -> Result<(), ConvergenceError> {
    if merge_heads.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(state_dir)?;

    let mut head_content = String::new();
    for oid in merge_heads {
        head_content.push_str(&oid.to_hex());
        head_content.push('\n');
    }
    write_file_nofollow(&state_dir.join("MERGE_HEAD"), head_content.as_bytes())?;

    if let Some(msg) = merge_msg {
        write_file_nofollow(&state_dir.join("MERGE_MSG"), msg.as_bytes())?;
    }
    Ok(())
}

/// Removes `MERGE_HEAD` and `MERGE_MSG` after a clean merge completes.
pub(crate) fn clear_merge_state(state_dir: &Path) {
    let mh = state_dir.join("MERGE_HEAD");
    if mh.exists() {
        let _ = fs::remove_file(mh);
    }
    let mm = state_dir.join("MERGE_MSG");
    if mm.exists() {
        let _ = fs::remove_file(mm);
    }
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

/// Removes tracked files from `index` and `workdir` that were cleanly deleted during a conflicted merge.
pub(crate) fn remove_deleted_paths_on_conflict<V>(
    workdir: &Path,
    index: &mut Index,
    clean_files: &BTreeMap<String, V>,
    conflicted_paths: &BTreeSet<String>,
) -> Result<(), ConvergenceError> {
    let mut deleted: Vec<String> = index
        .entries()
        .iter()
        .filter(|e| !clean_files.contains_key(&e.path) && !conflicted_paths.contains(&e.path))
        .map(|e| e.path.clone())
        .collect();
    deleted.sort();
    deleted.dedup();

    for del_path in deleted {
        index.remove_path(&del_path);
        if let Ok((_, full_p)) = safe_resolve_worktree_path(workdir, Path::new(&del_path)) {
            if let Ok(meta) = fs::symlink_metadata(&full_p) {
                if meta.file_type().is_file() || meta.file_type().is_symlink() {
                    let _ = fs::remove_file(&full_p);
                }
            }
        }
    }
    Ok(())
}

/// Materializes a single clean file entry into `workdir` and updates `index` with `Stage::Normal`.
pub(crate) fn materialize_clean_file_entry(
    cas: &ObjectStore,
    workdir: &Path,
    index: &mut Index,
    path: &str,
    mode: FileMode,
    oid: ObjectId,
) -> Result<(), ConvergenceError> {
    let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(path))?;

    if mode.is_gitlink() {
        if !full_path.exists() {
            fs::create_dir_all(&full_path)?;
        }
        let meta = fs::symlink_metadata(&full_path)?;
        let mut entry = IndexEntry::new(path, oid, mode.0, Stage::Normal, 0)?;
        entry.mtime = symlink_mtime(&meta);
        index.add_entry(entry);
        return Ok(());
    }

    let raw = cas.read_raw(&oid)?;
    if let Some(parent) = full_path.parent() {
        fs::create_dir_all(parent)?;
    }

    if mode.is_symlink() {
        let link_target = std::str::from_utf8(&raw.data).map_err(|e| {
            ConvergenceError::General(format!("Invalid UTF-8 in symlink '{}': {}", path, e))
        })?;
        if link_target.contains('\0') {
            return Err(ConvergenceError::General(format!(
                "Symlink target for '{}' contains NUL byte",
                path
            )));
        }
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
        let meta = fs::symlink_metadata(&full_path)?;
        let mut entry = IndexEntry::new(path, oid, mode.0, Stage::Normal, raw.data.len() as u32)?;
        entry.mtime = symlink_mtime(&meta);
        index.add_entry(entry);
        return Ok(());
    }

    write_file_nofollow(&full_path, &raw.data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = if mode.is_executable() { 0o755 } else { 0o644 };
        let _ = fs::set_permissions(&full_path, fs::Permissions::from_mode(perms));
    }
    let meta = fs::symlink_metadata(&full_path)?;
    let mut entry = IndexEntry::new(path, oid, mode.0, Stage::Normal, raw.data.len() as u32)?;
    entry.mtime = symlink_mtime(&meta);
    index.add_entry(entry);
    Ok(())
}

/// Checks whether any ancestor path between `workdir` and `full_path` is an existing regular file
/// (which happens during Directory/File conflicts).
fn has_file_blocking_parent(workdir: &Path, full_path: &Path) -> bool {
    let mut curr = full_path.parent();
    while let Some(dir) = curr {
        if dir == workdir || !dir.starts_with(workdir) {
            break;
        }
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if meta.file_type().is_file() {
                return true;
            }
        }
        curr = dir.parent();
    }
    false
}

/// Streams conflict markers atomically into `workdir/<rel_path>` via a sibling `NamedTempFile`
/// without following symlinks or buffering all conflicted files in RAM simultaneously.
pub(crate) fn stream_conflict_markers_to_file<F>(
    workdir: &Path,
    rel_path: &str,
    writer_fn: F,
) -> Result<(), ConvergenceError>
where
    F: FnOnce(&mut BufWriter<&mut NamedTempFile>) -> Result<(), ConvergenceError>,
{
    let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(rel_path))?;

    if has_file_blocking_parent(workdir, &full_path) {
        return Ok(());
    }
    if let Ok(meta) = fs::symlink_metadata(&full_path) {
        if meta.file_type().is_dir() {
            return Ok(());
        }
    }

    let parent = match full_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p
        }
        _ => workdir,
    };

    if let Ok(meta) = fs::symlink_metadata(&full_path) {
        if meta.file_type().is_symlink() {
            fs::remove_file(&full_path)?;
        }
    }

    let mut tmp = NamedTempFile::new_in(parent)?;
    {
        let mut bw = BufWriter::new(&mut tmp);
        writer_fn(&mut bw)?;
        bw.flush()?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }

    tmp.persist(&full_path)
        .map_err(|e| ConvergenceError::Io(e.error))?;
    Ok(())
}

/// Records Stage 1 (Ancestor), Stage 2 (Ours), and Stage 3 (Theirs) conflict entries in `index`.
pub(crate) fn record_conflict_stages(
    index: &mut Index,
    path: &str,
    base: Option<(FileMode, ObjectId)>,
    ours: Option<(FileMode, ObjectId)>,
    theirs: Option<(FileMode, ObjectId)>,
) -> Result<(), ConvergenceError> {
    index.remove_path(path);
    if let Some((m, oid)) = base {
        index.add_entry(IndexEntry::new(path, oid, m.0, Stage::Ancestor, 0)?);
    }
    if let Some((m, oid)) = ours {
        index.add_entry(IndexEntry::new(path, oid, m.0, Stage::Ours, 0)?);
    }
    if let Some((m, oid)) = theirs {
        index.add_entry(IndexEntry::new(path, oid, m.0, Stage::Theirs, 0)?);
    }
    Ok(())
}

/// Ensures `ours` raw binary blob is intact on disk when a binary conflict occurs,
/// never writing UTF-8 lossy text or `<<<<<<<` markers into a binary file.
pub(crate) fn preserve_binary_ours_on_disk(
    cas: &ObjectStore,
    workdir: &Path,
    path: &str,
    ours: Option<(FileMode, ObjectId)>,
) -> Result<(), ConvergenceError> {
    let Some((mode, oid)) = ours else {
        return Ok(());
    };
    let (_, full_path) = safe_resolve_worktree_path(workdir, Path::new(path))?;
    if has_file_blocking_parent(workdir, &full_path) {
        return Ok(());
    }
    if let Ok(meta) = fs::symlink_metadata(&full_path) {
        if meta.file_type().is_dir() {
            return Ok(());
        }
    }
    let raw = cas.read_raw(&oid)?;
    if let Some(parent) = full_path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_file_nofollow(&full_path, &raw.data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = if mode.is_executable() { 0o755 } else { 0o644 };
        let _ = fs::set_permissions(&full_path, fs::Permissions::from_mode(perms));
    }
    Ok(())
}
