use crate::common::{
    as_valid_text, clear_merge_state, flatten_commit_tree, is_binary_or_non_utf8,
    materialize_clean_file_entry, merge_file_mode, merge_state_dir, merge_text_3way_union,
    preserve_binary_ours_on_disk, record_conflict_stages, remove_deleted_paths_on_conflict,
    stream_conflict_markers_to_file, update_dimension_head, write_merge_state,
};
use crate::error::ConvergenceError;
use crate::lock_order::MultiDimensionLockGuard;
use crate::strategy::MergeStrategy;
use daft_core::cas::{ObjectId, ObjectStore, ObjectType, RawObject};
use daft_core::graph::{merge_base, StoreCommitGraph};
use daft_core::merge::{build_hierarchical_tree, checkout_tree, get_signature, merge_text_3way};
use daft_core::object::{Commit, FileMode};
use daft_core::path_safety::is_reserved_vcs_component;
use daft_core::worktree::DaftIgnore;
use daft_core::Repository;
use daft_dimension::{validate_dimension_name, DimensionManager, DimensionRepository};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollapseOptions {
    pub into: Option<String>,
    pub strategy: Option<MergeStrategy>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CollapseOutcome {
    Clean {
        target_dimension: String,
        commit_oid: ObjectId,
        collapsed_dimensions: Vec<String>,
    },
    NoOp {
        target_dimension: String,
    },
    Conflict {
        target_dimension: String,
        conflicting_files: Vec<String>,
    },
}

/// Deferred file entry so uncommitted workspace files and synthesized merges are NOT
/// speculatively written into CAS unless they actually survive into a clean tree (or stage).
#[derive(Clone)]
enum FileSource {
    Cas(FileMode, ObjectId),
    UncommittedFile {
        mode: FileMode,
        oid: ObjectId,
        disk_path: PathBuf,
    },
    UncommittedSymlink {
        oid: ObjectId,
        target_bytes: Vec<u8>,
    },
    Synthesized {
        mode: FileMode,
        oid: ObjectId,
        bytes: Vec<u8>,
    },
}

impl FileSource {
    fn identity(&self) -> (FileMode, ObjectId) {
        match self {
            Self::Cas(m, id) => (*m, *id),
            Self::UncommittedFile { mode, oid, .. } => (*mode, *oid),
            Self::UncommittedSymlink { oid, .. } => (FileMode::SYMLINK, *oid),
            Self::Synthesized { mode, oid, .. } => (*mode, *oid),
        }
    }

    fn read_bytes(&self, cas: &ObjectStore) -> Result<Vec<u8>, ConvergenceError> {
        match self {
            Self::Cas(_, oid) => Ok(cas.read_raw(oid)?.data),
            Self::UncommittedFile { disk_path, .. } => Ok(fs::read(disk_path)?),
            Self::UncommittedSymlink { target_bytes, .. } => Ok(target_bytes.clone()),
            Self::Synthesized { bytes, .. } => Ok(bytes.clone()),
        }
    }

    fn persist_to_cas(&self, cas: &ObjectStore) -> Result<(FileMode, ObjectId), ConvergenceError> {
        match self {
            Self::Cas(m, oid) => Ok((*m, *oid)),
            Self::UncommittedFile {
                mode, disk_path, ..
            } => {
                let data = fs::read(disk_path)?;
                let oid = cas.write_raw(&RawObject::blob(data))?;
                Ok((*mode, oid))
            }
            Self::UncommittedSymlink { target_bytes, .. } => {
                let oid = cas.write_raw(&RawObject::blob(target_bytes.clone()))?;
                Ok((FileMode::SYMLINK, oid))
            }
            Self::Synthesized { mode, bytes, .. } => {
                let oid = cas.write_raw(&RawObject::blob(bytes.clone()))?;
                Ok((*mode, oid))
            }
        }
    }
}

struct CollapseConflict {
    base: Option<(FileMode, ObjectId)>,
    ours: Option<FileSource>,
    theirs_list: Vec<(String, Option<FileSource>)>,
    is_binary: bool,
}

fn has_reserved_component(rel: &Path) -> bool {
    rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .map(is_reserved_vcs_component)
            .unwrap_or(false)
    })
}

/// Authoritatively scans a dimension's live workspace (respecting `DaftIgnore`, preserving
/// executable and symlink modes, honoring uncommitted deletions, and avoiding speculative CAS writes).
fn scan_dimension_live_state(
    cas: &ObjectStore,
    dim_repo: &DimensionRepository,
) -> Result<(Option<ObjectId>, BTreeMap<String, FileSource>), ConvergenceError> {
    let head_oid = dim_repo.head_commit();
    let head_files = match head_oid {
        Some(h) => flatten_commit_tree(cas, &h)?,
        None => BTreeMap::new(),
    };

    let workdir = dim_repo.workdir();
    if !workdir.exists() {
        let map = head_files
            .into_iter()
            .map(|(k, (m, id))| (k, FileSource::Cas(m, id)))
            .collect();
        return Ok((head_oid, map));
    }

    // If a dimension has commits but its workspace was never materialized (no index and empty dir),
    // fall back to its HEAD tree rather than interpreting an uninitialized directory as deleting everything.
    let ws_has_entries = fs::read_dir(workdir)
        .map(|mut it| it.next().is_some())
        .unwrap_or(false);
    if !head_files.is_empty() && !dim_repo.index_path().exists() && !ws_has_entries {
        let map = head_files
            .into_iter()
            .map(|(k, (m, id))| (k, FileSource::Cas(m, id)))
            .collect();
        return Ok((head_oid, map));
    }

    let ignore = DaftIgnore::load_from_workdir(workdir);
    let mut live_files: BTreeMap<String, FileSource> = BTreeMap::new();

    for entry_res in WalkDir::new(workdir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if let Some(name) = e.file_name().to_str() {
                if is_reserved_vcs_component(name) {
                    return false;
                }
            }
            !ignore.should_prune_entry(e, workdir)
        })
    {
        let entry = entry_res.map_err(|e| {
            ConvergenceError::General(format!("Failed walking dimension workspace: {}", e))
        })?;
        if entry.depth() == 0 {
            continue;
        }

        let ft = entry.file_type();
        if !ft.is_file() && !ft.is_symlink() {
            continue;
        }

        let rel = entry
            .path()
            .strip_prefix(workdir)
            .map_err(|e| ConvergenceError::General(e.to_string()))?;
        if has_reserved_component(rel) {
            continue;
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");

        // Skip ignored untracked files, but never drop files explicitly tracked in HEAD.
        if !head_files.contains_key(&rel_str) && ignore.is_ignored(&rel_str, false) {
            continue;
        }

        if ft.is_symlink() {
            let link_target = fs::read_link(entry.path())?;
            let target_bytes = link_target.to_string_lossy().into_owned().into_bytes();
            let oid = RawObject::blob(target_bytes.clone()).compute_id();
            let unchanged_in_cas = head_files
                .get(&rel_str)
                .map(|(_, h_oid)| *h_oid == oid)
                .unwrap_or(false)
                || cas.has_object(&oid);
            if unchanged_in_cas {
                live_files.insert(rel_str, FileSource::Cas(FileMode::SYMLINK, oid));
            } else {
                live_files.insert(
                    rel_str,
                    FileSource::UncommittedSymlink { oid, target_bytes },
                );
            }
            continue;
        }

        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            let meta = entry.metadata().map_err(|e| {
                ConvergenceError::General(format!("Failed reading file metadata: {}", e))
            })?;
            if (meta.permissions().mode() & 0o111) != 0 {
                FileMode::EXECUTABLE
            } else {
                FileMode::REGULAR
            }
        };
        #[cfg(not(unix))]
        let mode = FileMode::REGULAR;

        let data = fs::read(entry.path())?;
        let oid = RawObject::blob(data).compute_id();

        let unchanged_in_cas = head_files
            .get(&rel_str)
            .map(|(_, h_oid)| *h_oid == oid)
            .unwrap_or(false)
            || cas.has_object(&oid);

        if unchanged_in_cas {
            live_files.insert(rel_str, FileSource::Cas(mode, oid));
        } else {
            live_files.insert(
                rel_str,
                FileSource::UncommittedFile {
                    mode,
                    oid,
                    disk_path: entry.path().to_path_buf(),
                },
            );
        }
    }

    Ok((head_oid, live_files))
}

pub struct CollapseEngine {
    repo: Arc<Repository>,
}

impl CollapseEngine {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    pub fn collapse(
        &self,
        dimensions: &[String],
        options: CollapseOptions,
    ) -> Result<CollapseOutcome, ConvergenceError> {
        let dim_mgr = DimensionManager::new(Arc::clone(&self.repo));
        let dims_dir = dim_mgr.dimensions_dir();

        let target = options
            .into
            .clone()
            .unwrap_or_else(|| "mainline".to_string());
        validate_dimension_name(&target)?;

        if target != "mainline" && !dims_dir.join(&target).exists() {
            return Err(ConvergenceError::DimensionNotFound(target));
        }

        // Resolve and validate source dimensions.
        let source_dims = if dimensions.is_empty() {
            let mut dims = Vec::new();
            if dims_dir.exists() {
                for entry_res in fs::read_dir(dims_dir)? {
                    let entry = entry_res?;
                    let meta = fs::symlink_metadata(entry.path())?;
                    if !meta.file_type().is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name == target || name.starts_with('.') {
                        continue;
                    }
                    if validate_dimension_name(&name).is_err() {
                        continue;
                    }
                    if !dims.contains(&name) {
                        dims.push(name);
                    }
                }
            }
            dims.sort();
            dims
        } else {
            let mut unique = Vec::with_capacity(dimensions.len());
            let mut seen = HashSet::with_capacity(dimensions.len());
            for dim in dimensions {
                validate_dimension_name(dim)?;
                if dim == &target {
                    return Err(ConvergenceError::SelfConvergence(target));
                }
                if dim != "mainline" && !dims_dir.join(dim).exists() {
                    return Err(ConvergenceError::DimensionNotFound(dim.clone()));
                }
                if seen.insert(dim.clone()) {
                    unique.push(dim.clone());
                }
            }
            unique
        };

        if source_dims.is_empty() {
            return Ok(CollapseOutcome::NoOp {
                target_dimension: target,
            });
        }

        // Acquire canonical deadlock-free locks over `[target, ...source_dims]`.
        let mut lock_dims = Vec::with_capacity(1 + source_dims.len());
        lock_dims.push(target.clone());
        lock_dims.extend(source_dims.iter().cloned());
        let _guard = MultiDimensionLockGuard::acquire_internal(&dim_mgr, lock_dims)?;

        let cas = self.repo.cas();
        let target_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), &target)?;
        let target_head = target_repo.head_commit();

        let target_files = match target_head {
            Some(th) => flatten_commit_tree(cas.as_ref(), &th)?,
            None => BTreeMap::new(),
        };

        let strategy = options.strategy.unwrap_or(MergeStrategy::ManualMarkers);
        let graph = StoreCommitGraph::new(cas.as_ref());

        let mut accumulated_files: BTreeMap<String, FileSource> = target_files
            .iter()
            .map(|(k, (m, id))| (k.clone(), FileSource::Cas(*m, *id)))
            .collect();
        let mut conflicts: BTreeMap<String, CollapseConflict> = BTreeMap::new();
        let mut source_heads_for_merge: Vec<ObjectId> = Vec::new();

        // Sequentially 3-way merge each dimension's authoritative live state into `accumulated_files`
        // using the proper LCA between `target_head` and `dim_head`.
        for dim in &source_dims {
            let dim_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dim)?;
            let (dim_head, dim_files) = scan_dimension_live_state(cas.as_ref(), &dim_repo)?;

            if let Some(dh) = dim_head {
                if !source_heads_for_merge.contains(&dh) {
                    source_heads_for_merge.push(dh);
                }
            }

            let lca = match (target_head, dim_head) {
                (Some(th), Some(dh)) => merge_base(&graph, &th, &dh)?,
                _ => None,
            };
            let base_files = match lca {
                Some(b_oid) => flatten_commit_tree(cas.as_ref(), &b_oid)?,
                None => BTreeMap::new(),
            };

            let mut all_paths: BTreeSet<String> = BTreeSet::new();
            all_paths.extend(base_files.keys().cloned());
            all_paths.extend(accumulated_files.keys().cloned());
            all_paths.extend(dim_files.keys().cloned());

            for path in all_paths {
                let v_base = base_files.get(&path).copied();
                let v_theirs = dim_files.get(&path).cloned();
                let theirs_id = v_theirs.as_ref().map(FileSource::identity);

                // If `path` is already recorded as conflicted from an earlier dimension,
                // append this dimension's change if it also diverged from base.
                if let Some(existing_conf) = conflicts.get_mut(&path) {
                    if theirs_id != v_base {
                        if let Some(ref ts) = v_theirs {
                            let bytes = ts.read_bytes(cas.as_ref())?;
                            if is_binary_or_non_utf8(&bytes) {
                                existing_conf.is_binary = true;
                            }
                        }
                        existing_conf.theirs_list.push((dim.clone(), v_theirs));
                    }
                    continue;
                }

                let v_ours = accumulated_files.get(&path).cloned();
                let ours_id = v_ours.as_ref().map(FileSource::identity);

                // Case 1: Identical in ours and theirs (including both absent / deleted).
                if ours_id == theirs_id {
                    continue;
                }

                // Case 2: Untouched in theirs relative to base -> keep ours (including ours deletions!).
                // Even under `MergeStrategy::Theirs`, an untouched file in `dim` must NEVER revert
                // newer changes in `mainline`/`accumulated_files`.
                if theirs_id == v_base {
                    continue;
                }

                // Case 3: Untouched in ours relative to base, changed in theirs -> cleanly apply theirs!
                // Honors additions, modifications, mode updates, AND deletions with zero false conflicts.
                if ours_id == v_base {
                    match v_theirs {
                        Some(ts) => {
                            accumulated_files.insert(path, ts);
                        }
                        None => {
                            accumulated_files.remove(&path);
                        }
                    }
                    continue;
                }

                // Case 4: Both ours and theirs diverged from base differently!
                // Attempt clean 3-way line-level text merge before declaring conflict.
                if let (Some((b_mode, b_oid)), Some(ref os), Some(ref ts)) =
                    (v_base, &v_ours, &v_theirs)
                {
                    let (o_mode, _) = os.identity();
                    let (t_mode, _) = ts.identity();
                    if let Some(merged_mode) = merge_file_mode(Some(b_mode), o_mode, t_mode) {
                        let base_raw = cas.read_raw(&b_oid)?;
                        let ours_bytes = os.read_bytes(cas.as_ref())?;
                        let theirs_bytes = ts.read_bytes(cas.as_ref())?;
                        if let (Some(b_str), Some(o_str), Some(t_str)) = (
                            as_valid_text(&base_raw.data),
                            as_valid_text(&ours_bytes),
                            as_valid_text(&theirs_bytes),
                        ) {
                            let res = merge_text_3way(b_str, o_str, t_str, &target, dim);
                            if !res.has_conflicts {
                                let merged_bytes = res.content.into_bytes();
                                let merged_oid = RawObject::blob(merged_bytes.clone()).compute_id();
                                accumulated_files.insert(
                                    path,
                                    FileSource::Synthesized {
                                        mode: merged_mode,
                                        oid: merged_oid,
                                        bytes: merged_bytes,
                                    },
                                );
                                continue;
                            }
                        }
                    }
                }

                // True conflict: resolve according to strategy.
                match strategy {
                    MergeStrategy::Ours => {
                        // Keep `accumulated_files` as-is.
                    }
                    MergeStrategy::Theirs => match v_theirs {
                        Some(ts) => {
                            accumulated_files.insert(path, ts);
                        }
                        None => {
                            accumulated_files.remove(&path);
                        }
                    },
                    MergeStrategy::Union => match (&v_ours, &v_theirs) {
                        (Some(os), Some(ts)) => {
                            let base_raw = match v_base {
                                Some((_, b_oid)) => Some(cas.read_raw(&b_oid)?),
                                None => None,
                            };
                            let ours_bytes = os.read_bytes(cas.as_ref())?;
                            let theirs_bytes = ts.read_bytes(cas.as_ref())?;

                            let base_text = match &base_raw {
                                Some(r) => as_valid_text(&r.data),
                                None => Some(""),
                            };

                            if let (Some(b_str), Some(o_str), Some(t_str)) = (
                                base_text,
                                as_valid_text(&ours_bytes),
                                as_valid_text(&theirs_bytes),
                            ) {
                                let unioned = merge_text_3way_union(b_str, o_str, t_str);
                                let bytes = unioned.into_bytes();
                                let oid = RawObject::blob(bytes.clone()).compute_id();
                                let (o_mode, _) = os.identity();
                                let (t_mode, _) = ts.identity();
                                let mode = merge_file_mode(v_base.map(|(m, _)| m), o_mode, t_mode)
                                    .unwrap_or(o_mode);
                                accumulated_files
                                    .insert(path, FileSource::Synthesized { mode, oid, bytes });
                            }
                            // If binary / non-UTF-8: preserve `ours` intact.
                        }
                        (Some(_), None) => {
                            // Keep ours on modify/delete under Union.
                        }
                        (None, Some(ts)) => {
                            accumulated_files.insert(path, ts.clone());
                        }
                        (None, None) => {}
                    },
                    MergeStrategy::ManualMarkers => {
                        let mut is_bin = false;
                        if let Some((_, b_oid)) = v_base {
                            let raw = cas.read_raw(&b_oid)?;
                            if is_binary_or_non_utf8(&raw.data) {
                                is_bin = true;
                            }
                        }
                        if !is_bin {
                            if let Some(ref os) = v_ours {
                                if is_binary_or_non_utf8(&os.read_bytes(cas.as_ref())?) {
                                    is_bin = true;
                                }
                            }
                        }
                        if !is_bin {
                            if let Some(ref ts) = v_theirs {
                                if is_binary_or_non_utf8(&ts.read_bytes(cas.as_ref())?) {
                                    is_bin = true;
                                }
                            }
                        }

                        accumulated_files.remove(&path);
                        conflicts.insert(
                            path,
                            CollapseConflict {
                                base: v_base,
                                ours: v_ours,
                                theirs_list: vec![(dim.clone(), v_theirs)],
                                is_binary: is_bin,
                            },
                        );
                    }
                }
            }
        }

        // Detect Directory/File (D/F) prefix collisions across accumulated_files and conflicts.
        let mut dir_prefixes: HashSet<String> = HashSet::new();
        for p in accumulated_files.keys().chain(conflicts.keys()) {
            let mut cursor = p.as_str();
            while let Some(slash) = cursor.rfind('/') {
                let prefix = &cursor[..slash];
                dir_prefixes.insert(prefix.to_string());
                cursor = prefix;
            }
        }
        let colliding_files: Vec<String> = accumulated_files
            .keys()
            .filter(|p| dir_prefixes.contains(p.as_str()))
            .cloned()
            .collect();
        for file_path in colliding_files {
            let dir_prefix = format!("{}/", file_path);
            let descendants: Vec<String> = accumulated_files
                .keys()
                .filter(|p| p.starts_with(&dir_prefix))
                .cloned()
                .collect();
            match strategy {
                MergeStrategy::ManualMarkers => {
                    let removed_file = accumulated_files.remove(&file_path);
                    conflicts.insert(
                        file_path.clone(),
                        CollapseConflict {
                            base: None,
                            ours: target_files
                                .get(&file_path)
                                .copied()
                                .map(|(m, id)| FileSource::Cas(m, id)),
                            theirs_list: vec![("collapse".to_string(), removed_file)],
                            is_binary: true,
                        },
                    );
                    for desc in descendants {
                        let removed_desc = accumulated_files.remove(&desc);
                        conflicts.insert(
                            desc.clone(),
                            CollapseConflict {
                                base: None,
                                ours: target_files
                                    .get(&desc)
                                    .copied()
                                    .map(|(m, id)| FileSource::Cas(m, id)),
                                theirs_list: vec![("collapse".to_string(), removed_desc)],
                                is_binary: true,
                            },
                        );
                    }
                }
                MergeStrategy::Ours | MergeStrategy::Union => {
                    if target_files.contains_key(&file_path) {
                        for desc in descendants {
                            accumulated_files.remove(&desc);
                        }
                    } else {
                        accumulated_files.remove(&file_path);
                    }
                }
                MergeStrategy::Theirs => {
                    if target_files.contains_key(&file_path) {
                        accumulated_files.remove(&file_path);
                    } else {
                        for desc in descendants {
                            accumulated_files.remove(&desc);
                        }
                    }
                }
            }
        }

        // Also move any accumulated descendant whose ancestor directory is a conflicted file.
        if !conflicts.is_empty() {
            let blocked: Vec<String> = accumulated_files
                .keys()
                .filter(|p| {
                    let mut cursor = p.as_str();
                    while let Some(slash) = cursor.rfind('/') {
                        let prefix = &cursor[..slash];
                        if conflicts.contains_key(prefix) {
                            return true;
                        }
                        cursor = prefix;
                    }
                    false
                })
                .cloned()
                .collect();
            for desc in blocked {
                let removed = accumulated_files.remove(&desc);
                conflicts.insert(
                    desc.clone(),
                    CollapseConflict {
                        base: None,
                        ours: target_files
                            .get(&desc)
                            .copied()
                            .map(|(m, id)| FileSource::Cas(m, id)),
                        theirs_list: vec![("collapse".to_string(), removed)],
                        is_binary: true,
                    },
                );
            }
        }

        let target_ws = target_repo.workdir();
        fs::create_dir_all(target_ws)?;

        if !conflicts.is_empty() {
            let mut index = target_repo.index()?;
            let conflict_path_set: BTreeSet<String> = conflicts.keys().cloned().collect();

            remove_deleted_paths_on_conflict(
                target_ws,
                &mut index,
                &accumulated_files,
                &conflict_path_set,
            )?;

            // Materialize cleanly merged files and persist only their blobs if needed.
            for (path, src) in &accumulated_files {
                let (mode, oid) = src.persist_to_cas(cas.as_ref())?;
                materialize_clean_file_entry(cas.as_ref(), target_ws, &mut index, path, mode, oid)?;
            }

            // Stream conflicted files one by one to disk and record Stage 1/2/3 entries.
            for (path, conf) in &conflicts {
                let ours_persisted = match &conf.ours {
                    Some(os) => Some(os.persist_to_cas(cas.as_ref())?),
                    None => None,
                };
                let theirs_persisted = match conf
                    .theirs_list
                    .iter()
                    .rev()
                    .find_map(|(_, ts)| ts.as_ref())
                {
                    Some(ts) => Some(ts.persist_to_cas(cas.as_ref())?),
                    None => None,
                };

                if conf.is_binary {
                    // Never corrupt binary / non-UTF-8 files with UTF-8 conflict markers!
                    preserve_binary_ours_on_disk(cas.as_ref(), target_ws, path, ours_persisted)?;
                } else {
                    let dims_footer: Vec<&str> =
                        conf.theirs_list.iter().map(|(d, _)| d.as_str()).collect();
                    stream_conflict_markers_to_file(target_ws, path, |bw| {
                        writeln!(bw, "<<<<<<< ours ({})", target)?;
                        if let Some(ref os) = conf.ours {
                            let bytes = os.read_bytes(cas.as_ref())?;
                            bw.write_all(&bytes)?;
                            if !bytes.ends_with(b"\n") {
                                bw.write_all(b"\n")?;
                            }
                        }
                        if let Some((_, b_oid)) = conf.base {
                            writeln!(bw, "||||||| base")?;
                            let raw = cas.read_raw(&b_oid)?;
                            bw.write_all(&raw.data)?;
                            if !raw.data.ends_with(b"\n") {
                                bw.write_all(b"\n")?;
                            }
                        }
                        writeln!(bw, "=======")?;
                        for (d, ts_opt) in &conf.theirs_list {
                            if let Some(ts) = ts_opt {
                                if conf.theirs_list.len() > 1 {
                                    writeln!(bw, "// [{}]", d)?;
                                }
                                let bytes = ts.read_bytes(cas.as_ref())?;
                                bw.write_all(&bytes)?;
                                if !bytes.ends_with(b"\n") {
                                    bw.write_all(b"\n")?;
                                }
                            }
                        }
                        writeln!(bw, ">>>>>>> {}", dims_footer.join(","))?;
                        Ok(())
                    })?;
                }

                record_conflict_stages(
                    &mut index,
                    path,
                    conf.base,
                    ours_persisted,
                    theirs_persisted,
                )?;
            }

            target_repo.write_index(&index)?;

            let state_dir = merge_state_dir(&self.repo, &target_repo, &target);
            write_merge_state(
                &state_dir,
                &source_heads_for_merge,
                options.message.as_deref(),
            )?;

            let conflicting_files: Vec<String> = conflicts.keys().cloned().collect();
            return Ok(CollapseOutcome::Conflict {
                target_dimension: target,
                conflicting_files,
            });
        }

        // Check NoOp BEFORE writing any uncommitted blobs to CAS!
        let accumulated_identities: BTreeMap<String, (FileMode, ObjectId)> = accumulated_files
            .iter()
            .map(|(k, src)| (k.clone(), src.identity()))
            .collect();
        if accumulated_identities == target_files && target_head.is_some() {
            return Ok(CollapseOutcome::NoOp {
                target_dimension: target,
            });
        }

        // Persist surviving uncommitted/synthesized blobs to CAS now that collapse is clean & non-NoOp.
        let mut final_files: BTreeMap<String, (FileMode, ObjectId)> = BTreeMap::new();
        for (path, src) in &accumulated_files {
            let (mode, oid) = src.persist_to_cas(cas.as_ref())?;
            final_files.insert(path.clone(), (mode, oid));
        }

        let tree_oid = build_hierarchical_tree(cas.as_ref(), &final_files)?;

        // Checkout merged tree and update target index BEFORE advancing HEAD/refs.
        let mut index = target_repo.index()?;
        checkout_tree(cas.as_ref(), &tree_oid, target_ws, &mut index)?;
        target_repo.write_index(&index)?;

        let state_dir = merge_state_dir(&self.repo, &target_repo, &target);
        clear_merge_state(&state_dir);

        // Atomic single-parent synthesis commit.
        let sig = get_signature();
        let mut parents = Vec::new();
        if let Some(th) = target_head {
            parents.push(th);
        }
        let msg = options.message.unwrap_or_else(|| {
            format!(
                "Collapse: synthesis commit merging parallel dimensions into {}",
                target
            )
        });
        let commit = Commit::new(tree_oid, parents, sig.clone(), sig, &msg);
        let raw = RawObject::new(ObjectType::Commit, commit.serialize());
        let commit_oid = cas.write_raw(&raw)?;

        update_dimension_head(&self.repo, &target_repo, &target, commit_oid)?;

        Ok(CollapseOutcome::Clean {
            target_dimension: target,
            commit_oid,
            collapsed_dimensions: source_dims,
        })
    }
}
