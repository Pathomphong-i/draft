use crate::common::{
    as_valid_text, clear_merge_state, flatten_commit_tree, is_binary_or_non_utf8,
    materialize_clean_file_entry, merge_file_mode_nway, merge_state_dir, merge_text_3way_union,
    preserve_binary_ours_on_disk, record_conflict_stages, remove_deleted_paths_on_conflict,
    stream_conflict_markers_to_file, update_dimension_head, write_merge_state, AutoCreatedDimGuard,
};
use crate::error::ConvergenceError;
use crate::lock_order::MultiDimensionLockGuard;
use crate::strategy::MergeStrategy;
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::graph::{merge_base_octopus, StoreCommitGraph};
use daft_core::merge::{build_hierarchical_tree, checkout_tree, get_signature, merge_text_3way};
use daft_core::object::{Commit, FileMode};
use daft_core::Repository;
use daft_dimension::{
    validate_dimension_name, DimensionLockGuard, DimensionManager, DimensionRepository,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvergeOptions {
    pub into: Option<String>,
    pub strategy: MergeStrategy,
    pub message: Option<String>,
    pub no_commit: bool,
}

impl Default for ConvergeOptions {
    fn default() -> Self {
        Self {
            into: None,
            strategy: MergeStrategy::ManualMarkers,
            message: None,
            no_commit: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConvergeOutcome {
    Clean {
        target_dimension: String,
        commit_oid: Option<ObjectId>,
        merged_dimensions: Vec<String>,
    },
    Conflict {
        target_dimension: String,
        conflicting_files: Vec<String>,
    },
}

struct ConflictEntry {
    path: String,
    base: Option<(FileMode, ObjectId)>,
    ours: Option<(FileMode, ObjectId)>,
    changed_sources: Vec<(String, Option<(FileMode, ObjectId)>)>,
    is_binary: bool,
}

pub struct ConvergeEngine {
    repo: Arc<Repository>,
}

impl ConvergeEngine {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    pub fn converge(
        &self,
        dimensions: &[String],
        options: ConvergeOptions,
    ) -> Result<ConvergeOutcome, ConvergenceError> {
        if dimensions.is_empty() {
            return Err(ConvergenceError::EmptyDimensionList);
        }

        let dim_mgr = DimensionManager::new(Arc::clone(&self.repo));
        let dims_dir = dim_mgr.dimensions_dir();

        // Validate and deduplicate source dimensions while preserving order.
        let mut unique_dims: Vec<String> = Vec::with_capacity(dimensions.len());
        let mut seen_dims: HashSet<String> = HashSet::with_capacity(dimensions.len());
        for dim in dimensions {
            validate_dimension_name(dim)?;
            if dim != "mainline" && !dims_dir.join(dim).exists() {
                return Err(ConvergenceError::DimensionNotFound(dim.clone()));
            }
            if seen_dims.insert(dim.clone()) {
                unique_dims.push(dim.clone());
            }
        }

        let target = options
            .into
            .clone()
            .unwrap_or_else(|| dim_mgr.current_dimension_name());
        validate_dimension_name(&target)?;

        if unique_dims.iter().any(|d| d == &target) {
            return Err(ConvergenceError::SelfConvergence(target));
        }

        let target_existed = target == "mainline" || dims_dir.join(&target).exists();

        // Deadlock-free canonical locking BEFORE reading commits or auto-creating target.
        // If `target` does not exist yet, defer creation until merge succeeds cleanly and lock
        // `"mainline"` alongside sources (since `create_dimension` clones mainline state).
        let mut lock_dims = unique_dims.clone();
        if target_existed {
            lock_dims.push(target.clone());
        } else {
            lock_dims.push("mainline".to_string());
        }
        let _guard = MultiDimensionLockGuard::acquire_internal(&dim_mgr, lock_dims)?;

        let cas = self.repo.cas();

        let target_head = if target_existed {
            let target_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), &target)?;
            target_repo.head_commit()
        } else {
            // New target created via `create_dimension(target, None, None)` starts at mainline HEAD.
            let mainline_repo =
                DimensionRepository::for_dimension(Arc::clone(&self.repo), "mainline")?;
            mainline_repo.head_commit()
        };

        let mut source_heads = Vec::with_capacity(unique_dims.len());
        for dim in &unique_dims {
            let dim_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dim)?;
            if let Some(h) = dim_repo.head_commit() {
                source_heads.push((dim.clone(), h));
            }
        }

        let graph = StoreCommitGraph::new(cas.as_ref());
        let mut all_commit_oids = Vec::new();
        if let Some(th) = target_head {
            all_commit_oids.push(th);
        }
        for (_d, h) in &source_heads {
            if !all_commit_oids.contains(h) {
                all_commit_oids.push(*h);
            }
        }

        let lca_base = if all_commit_oids.is_empty() {
            None
        } else {
            merge_base_octopus(&graph, &all_commit_oids)?
        };

        // Flatten trees (propagating ALL CAS/object/tree errors).
        let base_files = match lca_base {
            Some(b_oid) => flatten_commit_tree(cas.as_ref(), &b_oid)?,
            None => BTreeMap::new(),
        };

        let target_files = match target_head {
            Some(th) => flatten_commit_tree(cas.as_ref(), &th)?,
            None => BTreeMap::new(),
        };

        type FileTreeMap = BTreeMap<String, (FileMode, ObjectId)>;
        let mut source_files: Vec<(String, FileTreeMap)> = Vec::with_capacity(source_heads.len());
        for (dim, h) in &source_heads {
            let s_files = flatten_commit_tree(cas.as_ref(), h)?;
            source_files.push((dim.clone(), s_files));
        }

        let mut universe = BTreeSet::new();
        universe.extend(base_files.keys().cloned());
        universe.extend(target_files.keys().cloned());
        for (_d, s_map) in &source_files {
            universe.extend(s_map.keys().cloned());
        }

        let mut clean_files: BTreeMap<String, (FileMode, ObjectId)> = BTreeMap::new();
        let mut conflicts: Vec<ConflictEntry> = Vec::new();

        for path in universe {
            let v_base = base_files.get(&path).copied();
            let v_tgt = target_files.get(&path).copied();

            let tgt_changed = v_tgt != v_base;
            let mut changed_sources: Vec<(String, Option<(FileMode, ObjectId)>)> = Vec::new();
            for (dim, s_map) in &source_files {
                let s_val = s_map.get(&path).copied();
                if s_val != v_base {
                    changed_sources.push((dim.clone(), s_val));
                }
            }

            if !tgt_changed && changed_sources.is_empty() {
                if let Some(v) = v_tgt.or(v_base) {
                    clean_files.insert(path, v);
                }
                continue;
            }

            if !tgt_changed && changed_sources.len() == 1 {
                if let Some(v) = changed_sources[0].1 {
                    clean_files.insert(path, v);
                }
                continue;
            }

            if tgt_changed && changed_sources.is_empty() {
                if let Some(v) = v_tgt {
                    clean_files.insert(path, v);
                }
                continue;
            }

            // Check if all changed sides made the exact same modification/deletion.
            let mut distinct_changes: Vec<Option<(FileMode, ObjectId)>> = Vec::new();
            if tgt_changed {
                distinct_changes.push(v_tgt);
            }
            for (_d, s_val) in &changed_sources {
                if !distinct_changes.contains(s_val) {
                    distinct_changes.push(*s_val);
                }
            }

            if distinct_changes.len() == 1 {
                if let Some(v) = distinct_changes[0] {
                    clean_files.insert(path, v);
                }
                continue;
            }

            // Before declaring conflict, attempt clean 3-way line-level text merge
            // when a base version exists and all changed sides are present non-binary UTF-8 files.
            if let Some((base_mode, base_oid)) = v_base {
                let all_present = (!tgt_changed || v_tgt.is_some())
                    && changed_sources.iter().all(|(_, sv)| sv.is_some());

                if all_present {
                    let mut modes: Vec<FileMode> = Vec::new();
                    if tgt_changed {
                        if let Some((m, _)) = v_tgt {
                            modes.push(m);
                        }
                    }
                    for (_, sv) in &changed_sources {
                        if let Some((m, _)) = sv {
                            modes.push(*m);
                        }
                    }

                    if let Some(merged_mode) = merge_file_mode_nway(Some(base_mode), &modes) {
                        let base_raw = cas.read_raw(&base_oid)?;
                        if let Some(base_text) = as_valid_text(&base_raw.data) {
                            let mut side_texts: Vec<(String, String)> = Vec::new();
                            let mut all_text = true;

                            if tgt_changed {
                                let (_, t_oid) = v_tgt.expect("checked present");
                                let t_raw = cas.read_raw(&t_oid)?;
                                match as_valid_text(&t_raw.data) {
                                    Some(s) => side_texts.push((target.clone(), s.to_string())),
                                    None => all_text = false,
                                }
                            }

                            if all_text {
                                for (d, sv) in &changed_sources {
                                    let (_, s_oid) = sv.expect("checked present");
                                    let s_raw = cas.read_raw(&s_oid)?;
                                    match as_valid_text(&s_raw.data) {
                                        Some(s) => side_texts.push((d.clone(), s.to_string())),
                                        None => {
                                            all_text = false;
                                            break;
                                        }
                                    }
                                }
                            }

                            if all_text && side_texts.len() >= 2 {
                                let mut acc = side_texts[0].1.clone();
                                let mut acc_label = side_texts[0].0.clone();
                                let mut clean_merge_ok = true;

                                for (label, text) in &side_texts[1..] {
                                    let res =
                                        merge_text_3way(base_text, &acc, text, &acc_label, label);
                                    if res.has_conflicts {
                                        clean_merge_ok = false;
                                        break;
                                    }
                                    acc = res.content;
                                    acc_label = format!("{}+{}", acc_label, label);
                                }

                                if clean_merge_ok {
                                    let blob_oid =
                                        cas.write_raw(&RawObject::blob(acc.into_bytes()))?;
                                    clean_files.insert(path, (merged_mode, blob_oid));
                                    continue;
                                }
                            }
                        }
                    }
                }
            }

            // True conflict: resolve according to MergeStrategy.
            match options.strategy {
                MergeStrategy::Ours => {
                    if let Some(v) = v_tgt {
                        clean_files.insert(path, v);
                    }
                }
                MergeStrategy::Theirs => {
                    if let Some((_d, s_val)) = changed_sources.last() {
                        if let Some(v) = s_val {
                            clean_files.insert(path, *v);
                        }
                    } else if let Some(v) = v_tgt {
                        clean_files.insert(path, v);
                    }
                }
                MergeStrategy::Union => {
                    let base_raw = match v_base {
                        Some((_, b_oid)) => Some(cas.read_raw(&b_oid)?),
                        None => None,
                    };

                    let mut is_bin = base_raw
                        .as_ref()
                        .map(|r| is_binary_or_non_utf8(&r.data))
                        .unwrap_or(false);

                    let mut present_sides: Vec<(FileMode, ObjectId)> = Vec::new();
                    let mut seen_oids: HashSet<ObjectId> = HashSet::new();
                    if tgt_changed {
                        if let Some(v) = v_tgt {
                            seen_oids.insert(v.1);
                            present_sides.push(v);
                        }
                    }
                    for (_d, s_val) in &changed_sources {
                        if let Some(v) = s_val {
                            if seen_oids.insert(v.1) {
                                present_sides.push(*v);
                            }
                        }
                    }

                    let mut side_strings: Vec<String> = Vec::with_capacity(present_sides.len());
                    if !is_bin {
                        for (_, oid) in &present_sides {
                            let raw = cas.read_raw(oid)?;
                            match as_valid_text(&raw.data) {
                                Some(s) => side_strings.push(s.to_string()),
                                None => {
                                    is_bin = true;
                                    break;
                                }
                            }
                        }
                    }

                    if is_bin {
                        // Binary / non-UTF-8 cannot be union-merged: preserve target or last source safely.
                        if let Some(v) = v_tgt {
                            clean_files.insert(path, v);
                        } else if let Some(v) = present_sides.last().copied() {
                            clean_files.insert(path, v);
                        }
                    } else if !side_strings.is_empty() {
                        let base_str = base_raw
                            .as_ref()
                            .and_then(|r| as_valid_text(&r.data))
                            .unwrap_or("");
                        let mut acc = side_strings[0].clone();
                        for next_text in &side_strings[1..] {
                            acc = merge_text_3way_union(base_str, &acc, next_text);
                        }

                        let modes: Vec<FileMode> = present_sides.iter().map(|(m, _)| *m).collect();
                        let mode = merge_file_mode_nway(v_base.map(|(m, _)| m), &modes)
                            .or_else(|| v_tgt.map(|(m, _)| m))
                            .unwrap_or(present_sides[0].0);

                        let blob_oid = cas.write_raw(&RawObject::blob(acc.into_bytes()))?;
                        clean_files.insert(path, (mode, blob_oid));
                    }
                }
                MergeStrategy::ManualMarkers => {
                    let mut is_bin = false;
                    if let Some((_, oid)) = v_base {
                        let raw = cas.read_raw(&oid)?;
                        if is_binary_or_non_utf8(&raw.data) {
                            is_bin = true;
                        }
                    }
                    if !is_bin {
                        if let Some((_, oid)) = v_tgt {
                            let raw = cas.read_raw(&oid)?;
                            if is_binary_or_non_utf8(&raw.data) {
                                is_bin = true;
                            }
                        }
                    }
                    if !is_bin {
                        for (_d, s_val) in &changed_sources {
                            if let Some((_, oid)) = s_val {
                                let raw = cas.read_raw(oid)?;
                                if is_binary_or_non_utf8(&raw.data) {
                                    is_bin = true;
                                    break;
                                }
                            }
                        }
                    }

                    conflicts.push(ConflictEntry {
                        path,
                        base: v_base,
                        ours: v_tgt,
                        changed_sources,
                        is_binary: is_bin,
                    });
                }
            }
        }

        // Detect Directory/File (D/F) prefix collisions across clean_files (and conflicts).
        let mut dir_prefixes: HashSet<String> = HashSet::new();
        for p in clean_files.keys().chain(conflicts.iter().map(|c| &c.path)) {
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
            let dir_prefix = format!("{}/", file_path);
            let descendants: Vec<String> = clean_files
                .keys()
                .filter(|p| p.starts_with(&dir_prefix))
                .cloned()
                .collect();

            match options.strategy {
                MergeStrategy::ManualMarkers => {
                    clean_files.remove(&file_path);
                    conflicts.push(ConflictEntry {
                        path: file_path.clone(),
                        base: base_files.get(&file_path).copied(),
                        ours: target_files.get(&file_path).copied(),
                        changed_sources: source_files
                            .iter()
                            .filter_map(|(d, m)| {
                                m.get(&file_path).copied().map(|v| (d.clone(), Some(v)))
                            })
                            .collect(),
                        is_binary: true,
                    });
                    for desc in descendants {
                        clean_files.remove(&desc);
                        conflicts.push(ConflictEntry {
                            path: desc.clone(),
                            base: base_files.get(&desc).copied(),
                            ours: target_files.get(&desc).copied(),
                            changed_sources: source_files
                                .iter()
                                .filter_map(|(d, m)| {
                                    m.get(&desc).copied().map(|v| (d.clone(), Some(v)))
                                })
                                .collect(),
                            is_binary: true,
                        });
                    }
                }
                MergeStrategy::Ours | MergeStrategy::Union => {
                    if target_files.contains_key(&file_path) {
                        for desc in descendants {
                            clean_files.remove(&desc);
                        }
                    } else {
                        clean_files.remove(&file_path);
                    }
                }
                MergeStrategy::Theirs => {
                    let last_has_file = source_files
                        .last()
                        .map(|(_, m)| m.contains_key(&file_path))
                        .unwrap_or(false);
                    if last_has_file {
                        for desc in descendants {
                            clean_files.remove(&desc);
                        }
                    } else {
                        clean_files.remove(&file_path);
                    }
                }
            }
        }

        // Also move any clean descendant whose ancestor directory is a conflicted file.
        if !conflicts.is_empty() {
            let conflicted_set: HashSet<String> =
                conflicts.iter().map(|c| c.path.clone()).collect();
            let blocked_descendants: Vec<String> = clean_files
                .keys()
                .filter(|p| {
                    let mut cursor = p.as_str();
                    while let Some(slash) = cursor.rfind('/') {
                        let prefix = &cursor[..slash];
                        if conflicted_set.contains(prefix) {
                            return true;
                        }
                        cursor = prefix;
                    }
                    false
                })
                .cloned()
                .collect();
            for desc in blocked_descendants {
                clean_files.remove(&desc);
                conflicts.push(ConflictEntry {
                    path: desc.clone(),
                    base: base_files.get(&desc).copied(),
                    ours: target_files.get(&desc).copied(),
                    changed_sources: source_files
                        .iter()
                        .filter_map(|(d, m)| m.get(&desc).copied().map(|v| (d.clone(), Some(v))))
                        .collect(),
                    is_binary: true,
                });
            }
        }

        if !conflicts.is_empty() {
            conflicts.sort_by(|a, b| a.path.cmp(&b.path));
            let conflicting_files: Vec<String> = conflicts.iter().map(|c| c.path.clone()).collect();

            // If target did NOT exist prior to converge, do not leave behind an orphaned dimension.
            if !target_existed {
                return Ok(ConvergeOutcome::Conflict {
                    target_dimension: target,
                    conflicting_files,
                });
            }

            let target_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), &target)?;
            let target_ws = target_repo.workdir();
            fs::create_dir_all(target_ws)?;

            let mut index = target_repo.index()?;
            let conflict_path_set: BTreeSet<String> = conflicting_files.iter().cloned().collect();

            remove_deleted_paths_on_conflict(
                target_ws,
                &mut index,
                &clean_files,
                &conflict_path_set,
            )?;

            // Materialize all cleanly merged files first.
            for (path, (mode, oid)) in &clean_files {
                materialize_clean_file_entry(
                    cas.as_ref(),
                    target_ws,
                    &mut index,
                    path,
                    *mode,
                    *oid,
                )?;
            }

            // Stream conflicted files one by one directly to disk and record Stage 1/2/3 entries.
            let footer_dims = unique_dims.join(",");
            for entry in &conflicts {
                if entry.is_binary {
                    // Never corrupt binary / non-UTF-8 files with UTF-8 conflict markers!
                    preserve_binary_ours_on_disk(cas.as_ref(), target_ws, &entry.path, entry.ours)?;
                } else {
                    stream_conflict_markers_to_file(target_ws, &entry.path, |bw| {
                        writeln!(bw, "<<<<<<< ours ({})", target)?;
                        if let Some((_, oid)) = entry.ours {
                            let raw = cas.read_raw(&oid)?;
                            bw.write_all(&raw.data)?;
                            if !raw.data.ends_with(b"\n") {
                                bw.write_all(b"\n")?;
                            }
                        }
                        if let Some((_, oid)) = entry.base {
                            writeln!(bw, "||||||| base")?;
                            let raw = cas.read_raw(&oid)?;
                            bw.write_all(&raw.data)?;
                            if !raw.data.ends_with(b"\n") {
                                bw.write_all(b"\n")?;
                            }
                        }
                        writeln!(bw, "=======")?;
                        for (d, s_val) in &entry.changed_sources {
                            if let Some((_, oid)) = s_val {
                                writeln!(bw, "// [{}]", d)?;
                                let raw = cas.read_raw(oid)?;
                                bw.write_all(&raw.data)?;
                                if !raw.data.ends_with(b"\n") {
                                    bw.write_all(b"\n")?;
                                }
                            }
                        }
                        writeln!(bw, ">>>>>>> {}", footer_dims)?;
                        Ok(())
                    })?;
                }

                let theirs_stage = entry.changed_sources.iter().rev().find_map(|(_, sv)| *sv);
                record_conflict_stages(
                    &mut index,
                    &entry.path,
                    entry.base,
                    entry.ours,
                    theirs_stage,
                )?;
            }

            target_repo.write_index(&index)?;

            let merge_heads: Vec<ObjectId> = source_heads.iter().map(|(_, h)| *h).collect();
            let merge_msg = options.message.as_deref().unwrap_or("Converge conflict");
            let state_dir = merge_state_dir(&self.repo, &target_repo, &target);
            write_merge_state(&state_dir, &merge_heads, Some(merge_msg))?;

            return Ok(ConvergeOutcome::Conflict {
                target_dimension: target,
                conflicting_files,
            });
        }

        // Clean merge: build tree in CAS BEFORE creating target or modifying workspace.
        let merged_tree_oid = build_hierarchical_tree(cas.as_ref(), &clean_files)?;

        // If target did not exist yet, auto-create it now with RAII rollback guard and lock it.
        // Drop order: `_new_target_lock` unlocks BEFORE `auto_created_guard` removes dir on error.
        let mut auto_created_guard: Option<AutoCreatedDimGuard> = None;
        let _new_target_lock: Option<DimensionLockGuard>;
        if !target_existed {
            let _ = dim_mgr.create_dimension(&target, None, None)?;
            auto_created_guard = Some(AutoCreatedDimGuard::new(dims_dir.join(&target)));
            let lock = DimensionLockGuard::acquire_timeout(
                dims_dir,
                &target,
                None,
                "convergence",
                Duration::from_secs(5),
            )
            .map_err(|e| ConvergenceError::LockFailure(target.clone(), e.to_string()))?;
            _new_target_lock = Some(lock);
        } else {
            _new_target_lock = None;
        }

        let target_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), &target)?;
        let target_ws = target_repo.workdir();
        fs::create_dir_all(target_ws)?;

        // Checkout merged tree and update target index BEFORE creating/advancing HEAD or refs.
        let mut index = target_repo.index()?;
        checkout_tree(cas.as_ref(), &merged_tree_oid, target_ws, &mut index)?;
        target_repo.write_index(&index)?;

        let state_dir = merge_state_dir(&self.repo, &target_repo, &target);
        clear_merge_state(&state_dir);

        let mut commit_oid = None;
        if !options.no_commit {
            let sig = get_signature();
            let mut parents = Vec::new();
            if let Some(th) = target_head {
                parents.push(th);
            }
            for (_d, sh) in &source_heads {
                if !parents.contains(sh) {
                    parents.push(*sh);
                }
            }
            let msg = options.message.unwrap_or_else(|| {
                format!(
                    "Converge dimensions: {} into {}",
                    unique_dims.join(", "),
                    target
                )
            });
            let commit = Commit::new(merged_tree_oid, parents, sig.clone(), sig, &msg);
            let raw = RawObject::new(ObjectType::Commit, commit.serialize());
            let c_oid = cas.write_raw(&raw)?;
            commit_oid = Some(c_oid);

            update_dimension_head(&self.repo, &target_repo, &target, c_oid)?;
        }

        if let Some(mut guard) = auto_created_guard {
            guard.disarm();
        }

        Ok(ConvergeOutcome::Clean {
            target_dimension: target,
            commit_oid,
            merged_dimensions: unique_dims,
        })
    }
}
