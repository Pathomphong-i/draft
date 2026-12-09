use crate::cronos::conflict::{ConflictLogger, ConflictRecord, SyncLogEntry};
use crate::entangle::echo::{compute_hash, EchoCancellation, ProvenanceStore};
use crate::entangle::log::{AuditLogger, EntangleEvent};
use crate::entangle::rule::{EntangleDirection, EntangleRule};
use crate::error::SyncError;
use chrono::Utc;
use daft_awareness::matches_glob;
use daft_core::cas::ObjectId;
use daft_core::index::{IndexEntry, IndexTime};
use daft_core::merge::merge_text_3way;
use daft_core::{safe_resolve_worktree_path, write_file_nofollow, Repository};
use daft_dimension::{validate_dimension_name, DimensionError, DimensionRepository};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PropagationResult {
    pub rule_id: String,
    pub source_dim: String,
    pub target_dim: String,
    pub files_propagated: Vec<String>,
    pub files_skipped: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    pub errors: Vec<String>,
}

pub struct Propagator {
    repo: Arc<Repository>,
    entangle_dir: PathBuf,
}

impl Propagator {
    pub fn new(repo: Arc<Repository>) -> Self {
        let entangle_dir = repo.dft_dir().join("entangle");
        Self { repo, entangle_dir }
    }

    fn resolve_workdir(&self, dim: &str) -> Result<PathBuf, SyncError> {
        validate_dimension_name(dim)?;
        let dim_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dim).map_err(
            |e| match e {
                DimensionError::NotFound(d) => SyncError::DimensionNotFound(d),
                other => SyncError::Dimension(other),
            },
        )?;
        Ok(dim_repo.workdir().to_path_buf())
    }

    fn matches_rule_paths(rule: &EntangleRule, rel_path: &str) -> bool {
        let patterns = match &rule.paths {
            Some(p) => p,
            None => return true,
        };

        for pat in patterns.split(',') {
            let trimmed = pat.trim();
            if trimmed.is_empty() {
                continue;
            }
            if matches_glob(trimmed, rel_path) {
                return true;
            }
        }
        false
    }

    /// Unconditionally excludes conflict backup sidecar files (`*.conflict.*`) from propagation.
    fn is_conflict_sidecar(rel_path: &str) -> bool {
        let file_name = Path::new(rel_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(rel_path);
        file_name.contains(".conflict.")
    }

    /// Returns `true` if `bytes` is UTF-8 text containing standard 3-way conflict markers.
    fn contains_conflict_markers(bytes: &[u8]) -> bool {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return false;
        };
        let mut has_open = false;
        let mut has_sep = false;
        let mut has_close = false;
        for line in text.lines() {
            if line.starts_with("<<<<<<< ") {
                has_open = true;
            } else if line == "=======" {
                has_sep = true;
            } else if line.starts_with(">>>>>>> ") {
                has_close = true;
            }
            if has_open && has_sep && has_close {
                return true;
            }
        }
        false
    }

    fn resolve_base_text(
        &self,
        prov_store: &ProvenanceStore,
        last_synced_hash: Option<&str>,
    ) -> String {
        let Some(hash) = last_synced_hash else {
            return String::new();
        };
        let Some(oid_hex) = prov_store.get_cas_blob_oid(hash) else {
            return String::new();
        };
        let Ok(oid) = ObjectId::from_hex(oid_hex) else {
            return String::new();
        };
        let Ok(raw) = self.repo.cas().read_raw(&oid) else {
            return String::new();
        };
        String::from_utf8(raw.data).unwrap_or_default()
    }

    fn normalized_file_mode(entry: &walkdir::DirEntry) -> u32 {
        entry
            .metadata()
            .map(|m| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if m.permissions().mode() & 0o111 != 0 {
                        0o100755
                    } else {
                        0o100644
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = m;
                    0o100644
                }
            })
            .unwrap_or(0o100644)
    }

    pub fn propagate_between(
        &self,
        rule: &EntangleRule,
        source_dim: &str,
        target_dim: &str,
        session_id: &str,
    ) -> Result<PropagationResult, SyncError> {
        let mut visited = HashSet::new();
        self.propagate_between_with_visited(rule, source_dim, target_dim, session_id, &mut visited)
    }

    pub(crate) fn propagate_between_with_visited(
        &self,
        rule: &EntangleRule,
        source_dim: &str,
        target_dim: &str,
        session_id: &str,
        wave_visited: &mut HashSet<(String, String, String)>,
    ) -> Result<PropagationResult, SyncError> {
        validate_dimension_name(source_dim)?;
        validate_dimension_name(target_dim)?;

        let source_workdir = self.resolve_workdir(source_dim)?;
        let target_workdir = self.resolve_workdir(target_dim)?;

        let mut result = PropagationResult {
            rule_id: rule.id.clone(),
            source_dim: source_dim.to_string(),
            target_dim: target_dim.to_string(),
            files_propagated: Vec::new(),
            files_skipped: Vec::new(),
            conflicts: Vec::new(),
            errors: Vec::new(),
        };

        if !source_workdir.exists() && !target_workdir.exists() {
            return Ok(result);
        }

        let echo = EchoCancellation::new(&self.entangle_dir);
        let cronos_dir = self.repo.dft_dir().join("cronos");

        // Acquire provenance lock ONCE and load ProvenanceStore ONCE per propagation pass.
        let _prov_lock = echo.lock_provenance()?;
        let mut prov_store = echo.load_store_checked_unlocked()?;
        let mut prov_dirty = false;
        let mut pending_events: Vec<EntangleEvent> = Vec::new();

        // Optional target/source repos for index sync
        let target_dim_repo =
            DimensionRepository::for_dimension(Arc::clone(&self.repo), target_dim).ok();
        let mut target_index = target_dim_repo
            .as_ref()
            .and_then(|r| r.index().ok())
            .unwrap_or_default();
        let mut target_index_modified = false;

        let source_dim_repo =
            DimensionRepository::for_dimension(Arc::clone(&self.repo), source_dim).ok();
        let mut source_index = source_dim_repo
            .as_ref()
            .and_then(|r| r.index().ok())
            .unwrap_or_default();
        let mut source_index_modified = false;

        let mut visited_source_paths = HashSet::new();

        // --------------------------------------------------------------------
        // Phase 1: Forward File Propagation (Creations & Updates in Source)
        // --------------------------------------------------------------------
        if source_workdir.exists() {
            let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(&source_workdir);
            for entry in WalkDir::new(&source_workdir)
                .into_iter()
                .filter_entry(|e| {
                    !e.path_is_symlink() && !ignore.should_prune_entry(e, &source_workdir)
                })
                .flatten()
            {
                if entry.path_is_symlink() || !entry.file_type().is_file() {
                    continue;
                }

                let rel_path = match entry.path().strip_prefix(&source_workdir) {
                    Ok(p) => p.to_string_lossy().replace('\\', "/"),
                    Err(_) => continue,
                };

                if ignore.is_ignored(&rel_path, false) {
                    continue;
                }

                if Self::is_conflict_sidecar(&rel_path) {
                    continue;
                }

                if !Self::matches_rule_paths(rule, &rel_path) {
                    continue;
                }

                let (clean_rel, source_file_path) =
                    match safe_resolve_worktree_path(&source_workdir, Path::new(&rel_path)) {
                        Ok(v) => v,
                        Err(e) => {
                            result
                                .errors
                                .push(format!("Rejected unsafe source path {}: {}", rel_path, e));
                            continue;
                        }
                    };

                let (_, target_file_path) =
                    match safe_resolve_worktree_path(&target_workdir, Path::new(&clean_rel)) {
                        Ok(v) => v,
                        Err(e) => {
                            result
                                .errors
                                .push(format!("Rejected unsafe target path {}: {}", clean_rel, e));
                            continue;
                        }
                    };

                visited_source_paths.insert(clean_rel.clone());

                let source_bytes = match fs::read(&source_file_path) {
                    Ok(b) => b,
                    Err(e) => {
                        result
                            .errors
                            .push(format!("Failed to read {}: {}", clean_rel, e));
                        continue;
                    }
                };

                let source_hash = compute_hash(&source_bytes);

                // Circular wave cycle detection: if target already handled this exact (path, hash)
                // during this propagation wave, refuse to bounce it back into target.
                if wave_visited.contains(&(
                    target_dim.to_string(),
                    clean_rel.clone(),
                    source_hash.clone(),
                )) {
                    result.files_skipped.push(clean_rel);
                    continue;
                }
                wave_visited.insert((
                    source_dim.to_string(),
                    clean_rel.clone(),
                    source_hash.clone(),
                ));

                // Inspect target path via symlink_metadata so symlinks are NEVER read or overwritten.
                let (target_exists, target_bytes, target_hash) =
                    match fs::symlink_metadata(&target_file_path) {
                        Ok(meta) => {
                            if meta.file_type().is_symlink() {
                                result.errors.push(format!(
                                    "Refusing to access symlink target '{}' in dimension '{}'",
                                    clean_rel, target_dim
                                ));
                                continue;
                            }
                            if !meta.file_type().is_file() {
                                result.errors.push(format!(
                                    "Target path '{}' in dimension '{}' is not a regular file",
                                    clean_rel, target_dim
                                ));
                                continue;
                            }
                            match fs::read(&target_file_path) {
                                Ok(bytes) => {
                                    let h = compute_hash(&bytes);
                                    (true, bytes, Some(h))
                                }
                                Err(e) => {
                                    result.errors.push(format!(
                                        "Failed to read target {} in {}: {}",
                                        clean_rel, target_dim, e
                                    ));
                                    continue;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            (false, Vec::new(), None)
                        }
                        Err(e) => {
                            result.errors.push(format!(
                                "Failed to inspect target {} in {}: {}",
                                clean_rel, target_dim, e
                            ));
                            continue;
                        }
                    };

                // Tier 1 & 2: Check Echo Loop (returns false when target_hash is None).
                if prov_store.is_echo(
                    &clean_rel,
                    &source_hash,
                    target_hash.as_deref(),
                    source_dim,
                    target_dim,
                ) {
                    result.files_skipped.push(clean_rel);
                    continue;
                }

                // Check if target was previously synced and has now been deleted in target.
                if !target_exists && rule.direction == EntangleDirection::Bidirectional {
                    if let Some(last_synced_h) =
                        prov_store.get_last_synced_hash(target_dim, &clean_rel)
                    {
                        if source_hash == last_synced_h {
                            // Verify source is still not a symlink before deleting.
                            match fs::symlink_metadata(&source_file_path) {
                                Ok(meta) if meta.file_type().is_symlink() => {
                                    result.errors.push(format!(
                                        "Refusing to remove symlink source '{}'",
                                        clean_rel
                                    ));
                                    continue;
                                }
                                Err(e) => {
                                    result.errors.push(format!(
                                        "Failed to inspect source {} before deletion: {}",
                                        clean_rel, e
                                    ));
                                    continue;
                                }
                                Ok(_) => {}
                            }

                            if let Err(e) = fs::remove_file(&source_file_path) {
                                result.errors.push(format!(
                                    "Failed to remove deleted file {} from {}: {}",
                                    clean_rel, source_dim, e
                                ));
                                continue;
                            }

                            source_index.remove_path(&clean_rel);
                            source_index_modified = true;
                            prov_store
                                .record_deletion(&clean_rel, source_dim, target_dim, session_id);
                            prov_dirty = true;

                            pending_events.push(EntangleEvent {
                                event_id: format!(
                                    "evt-{}-del-{}",
                                    Utc::now().timestamp_millis(),
                                    pending_events.len()
                                ),
                                timestamp: Utc::now(),
                                rule_id: rule.id.clone(),
                                source_dim: target_dim.to_string(),
                                target_dim: source_dim.to_string(),
                                path: clean_rel.clone(),
                                source_hash: String::new(),
                                target_previous_hash: source_hash,
                                action: "deleted".to_string(),
                                session_id: session_id.to_string(),
                                status: "success".to_string(),
                            });
                            result
                                .files_propagated
                                .push(format!("deleted: {}", clean_rel));
                            continue;
                        }
                    }
                }

                // Never propagate files that currently contain unresolved conflict markers.
                if Self::contains_conflict_markers(&source_bytes) {
                    result.files_skipped.push(clean_rel);
                    continue;
                }

                // Conflict Detection: Target exists and differs from source
                if let Some(target_h) = target_hash.clone() {
                    // Already recorded as an unresolved conflict with unchanged sides -> skip!
                    if prov_store.is_unresolved_conflict(
                        source_dim,
                        target_dim,
                        &clean_rel,
                        &source_hash,
                        &target_h,
                    ) {
                        result.files_skipped.push(clean_rel);
                        continue;
                    }

                    // If source resolved a previous conflict (changed away from conflicted hash
                    // without markers while target stayed at its conflicted hash), allow clean propagation.
                    let resolved_by_source = prov_store.was_conflict_resolved_by_source(
                        source_dim,
                        target_dim,
                        &clean_rel,
                        &source_hash,
                        &target_h,
                    );

                    if !resolved_by_source {
                        let last_synced_h = prov_store
                            .get_last_synced_hash(target_dim, &clean_rel)
                            .map(str::to_string);
                        let has_uncommitted_target_edits = match last_synced_h.as_deref() {
                            Some(lsh) => target_h != lsh,
                            None => true, // Target exists without prior sync provenance
                        };

                        if has_uncommitted_target_edits {
                            // If target already has unresolved conflict markers, never nest markers again!
                            if Self::contains_conflict_markers(&target_bytes) {
                                prov_store.record_conflict(
                                    source_dim,
                                    target_dim,
                                    &clean_rel,
                                    &source_hash,
                                    &target_h,
                                );
                                prov_dirty = true;
                                result.files_skipped.push(clean_rel);
                                continue;
                            }

                            // CONFLICT DETECTED!
                            // 1. Queue audit log entry for .dft/entangle/log.jsonl
                            pending_events.push(EntangleEvent {
                                event_id: format!(
                                    "evt-{}-conf-{}",
                                    Utc::now().timestamp_millis(),
                                    pending_events.len()
                                ),
                                timestamp: Utc::now(),
                                rule_id: rule.id.clone(),
                                source_dim: source_dim.to_string(),
                                target_dim: target_dim.to_string(),
                                path: clean_rel.clone(),
                                source_hash: source_hash.clone(),
                                target_previous_hash: target_h.clone(),
                                action: "conflict".to_string(),
                                session_id: session_id.to_string(),
                                status: "conflict_detected".to_string(),
                            });

                            // 2. Conflict log in .dft/cronos/sync.log
                            let sync_entry = SyncLogEntry {
                                timestamp: Utc::now(),
                                level: "WARN".to_string(),
                                tx_id: session_id.to_string(),
                                source_dim: source_dim.to_string(),
                                target_dim: target_dim.to_string(),
                                strategy: "entangle".to_string(),
                                action: "conflict_detected".to_string(),
                                conflicts: vec![ConflictRecord {
                                    path: clean_rel.clone(),
                                    reason:
                                        "Concurrent uncommitted modifications in entangled dimension"
                                            .to_string(),
                                    base_hash: last_synced_h.clone(),
                                    source_hash: source_hash.clone(),
                                    target_hash: target_h.clone(),
                                }],
                                message: format!(
                                    "Conflict detected on {} between {} and {}",
                                    clean_rel, source_dim, target_dim
                                ),
                            };
                            let _ = ConflictLogger::append(&cronos_dir, &sync_entry);

                            // 3. Safe Content Synthesis: 3-way merge using actual last-synced CAS base + sidecar backup
                            let mut post_conflict_target_hash = target_h.clone();
                            if let (Ok(t_text), Ok(s_text)) = (
                                std::str::from_utf8(&target_bytes),
                                std::str::from_utf8(&source_bytes),
                            ) {
                                let base_text =
                                    self.resolve_base_text(&prov_store, last_synced_h.as_deref());
                                let merge_res = merge_text_3way(
                                    &base_text, t_text, s_text, target_dim, source_dim,
                                );
                                match write_file_nofollow(
                                    &target_file_path,
                                    merge_res.content.as_bytes(),
                                ) {
                                    Ok(()) => {
                                        post_conflict_target_hash =
                                            compute_hash(merge_res.content.as_bytes());
                                    }
                                    Err(e) => {
                                        result.errors.push(format!(
                                            "Failed to write conflict merge for {}: {}",
                                            clean_rel, e
                                        ));
                                    }
                                }
                            }

                            let backup_rel = format!("{}.conflict.{}", clean_rel, source_dim);
                            match safe_resolve_worktree_path(
                                &target_workdir,
                                Path::new(&backup_rel),
                            ) {
                                Ok((_, backup_path)) => {
                                    let backup_is_symlink = fs::symlink_metadata(&backup_path)
                                        .map(|m| m.file_type().is_symlink())
                                        .unwrap_or(false);
                                    if backup_is_symlink {
                                        result.errors.push(format!(
                                            "Refusing to overwrite symlink conflict backup '{}'",
                                            backup_rel
                                        ));
                                    } else {
                                        if let Some(parent) = backup_path.parent() {
                                            let _ = fs::create_dir_all(parent);
                                        }
                                        if let Err(e) =
                                            write_file_nofollow(&backup_path, &source_bytes)
                                        {
                                            result.errors.push(format!(
                                                "Failed to write conflict backup {}: {}",
                                                backup_rel, e
                                            ));
                                        }
                                    }
                                }
                                Err(e) => {
                                    result.errors.push(format!(
                                        "Rejected unsafe conflict backup path {}: {}",
                                        backup_rel, e
                                    ));
                                }
                            }

                            prov_store.record_conflict(
                                source_dim,
                                target_dim,
                                &clean_rel,
                                &source_hash,
                                &post_conflict_target_hash,
                            );
                            prov_dirty = true;

                            result.conflicts.push(clean_rel.clone());
                            result.files_skipped.push(clean_rel);
                            continue;
                        }
                    }
                }

                // Clean propagation
                let file_size = match u32::try_from(source_bytes.len()) {
                    Ok(sz) => sz,
                    Err(_) => {
                        result.errors.push(format!(
                            "File {} exceeds maximum indexable size ({} bytes)",
                            clean_rel,
                            source_bytes.len()
                        ));
                        continue;
                    }
                };

                if let Some(parent) = target_file_path.parent() {
                    if let Err(e) = fs::create_dir_all(parent) {
                        result.errors.push(format!(
                            "Failed to create dir for {}: {}",
                            target_file_path.display(),
                            e
                        ));
                        continue;
                    }
                }

                if let Err(e) = write_file_nofollow(&target_file_path, &source_bytes) {
                    result
                        .errors
                        .push(format!("Failed to write {}: {}", clean_rel, e));
                    continue;
                }

                let mode = Self::normalized_file_mode(&entry);
                #[cfg(unix)]
                if mode == 0o100755 {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        fs::set_permissions(&target_file_path, fs::Permissions::from_mode(0o755));
                }

                // Sync index and persist CAS blob for future 3-way merge base lookups
                let blob_oid_hex = match self.repo.cas().write_blob(&source_bytes) {
                    Ok(blob_oid) => {
                        target_index.add_entry(IndexEntry {
                            ctime: IndexTime::default(),
                            mtime: IndexTime::default(),
                            dev: 0,
                            ino: 0,
                            mode,
                            uid: 0,
                            gid: 0,
                            file_size,
                            oid: blob_oid,
                            flags: 0,
                            path: clean_rel.clone(),
                        });
                        target_index_modified = true;
                        Some(blob_oid.to_hex())
                    }
                    Err(e) => {
                        result
                            .errors
                            .push(format!("Failed to write CAS blob for {}: {}", clean_rel, e));
                        None
                    }
                };

                // Record provenance in memory for BOTH dimensions
                prov_store.record_sync_with_blob(
                    &clean_rel,
                    &source_hash,
                    blob_oid_hex.as_deref(),
                    source_dim,
                    target_dim,
                    session_id,
                );
                prov_dirty = true;

                pending_events.push(EntangleEvent {
                    event_id: format!(
                        "evt-{}-{}",
                        Utc::now().timestamp_millis(),
                        pending_events.len()
                    ),
                    timestamp: Utc::now(),
                    rule_id: rule.id.clone(),
                    source_dim: source_dim.to_string(),
                    target_dim: target_dim.to_string(),
                    path: clean_rel.clone(),
                    source_hash,
                    target_previous_hash: target_hash.unwrap_or_default(),
                    action: "propagated".to_string(),
                    session_id: session_id.to_string(),
                    status: "success".to_string(),
                });

                result.files_propagated.push(clean_rel);
            }
        }

        // --------------------------------------------------------------------
        // Phase 2: Deletion Reconciliation (Deleted in Source -> Remove in Target)
        // --------------------------------------------------------------------
        if target_workdir.exists() {
            let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(&target_workdir);
            for entry in WalkDir::new(&target_workdir)
                .into_iter()
                .filter_entry(|e| {
                    !e.path_is_symlink() && !ignore.should_prune_entry(e, &target_workdir)
                })
                .flatten()
            {
                if entry.path_is_symlink() || !entry.file_type().is_file() {
                    continue;
                }

                let rel_path = match entry.path().strip_prefix(&target_workdir) {
                    Ok(p) => p.to_string_lossy().replace('\\', "/"),
                    Err(_) => continue,
                };

                if ignore.is_ignored(&rel_path, false) {
                    continue;
                }

                if Self::is_conflict_sidecar(&rel_path) {
                    continue;
                }

                if !Self::matches_rule_paths(rule, &rel_path) {
                    continue;
                }

                let (clean_rel, target_full_path) =
                    match safe_resolve_worktree_path(&target_workdir, Path::new(&rel_path)) {
                        Ok(v) => v,
                        Err(e) => {
                            result.errors.push(format!(
                                "Rejected unsafe target path {} during deletion reconciliation: {}",
                                rel_path, e
                            ));
                            continue;
                        }
                    };

                // If file was already visited in source, it's present in source
                if visited_source_paths.contains(&clean_rel) {
                    continue;
                }

                // Check if file previously existed and was synced
                if let Some(last_synced_h) = prov_store
                    .get_last_synced_hash(target_dim, &clean_rel)
                    .map(str::to_string)
                {
                    let target_bytes = match fs::read(&target_full_path) {
                        Ok(b) => b,
                        Err(e) => {
                            result.errors.push(format!(
                                "Failed to read {} for deletion check: {}",
                                clean_rel, e
                            ));
                            continue;
                        }
                    };
                    let target_h = compute_hash(&target_bytes);

                    if target_h == last_synced_h {
                        match fs::symlink_metadata(&target_full_path) {
                            Ok(meta) if meta.file_type().is_symlink() => {
                                result.errors.push(format!(
                                    "Refusing to remove symlink target '{}'",
                                    clean_rel
                                ));
                                continue;
                            }
                            Err(e) => {
                                result.errors.push(format!(
                                    "Failed to inspect {} before deletion: {}",
                                    clean_rel, e
                                ));
                                continue;
                            }
                            Ok(_) => {}
                        }

                        if let Err(e) = fs::remove_file(&target_full_path) {
                            result.errors.push(format!(
                                "Failed to remove deleted file {} from {}: {}",
                                clean_rel, target_dim, e
                            ));
                            continue;
                        }

                        target_index.remove_path(&clean_rel);
                        target_index_modified = true;
                        prov_store.record_deletion(&clean_rel, source_dim, target_dim, session_id);
                        prov_dirty = true;

                        pending_events.push(EntangleEvent {
                            event_id: format!(
                                "evt-{}-del-{}",
                                Utc::now().timestamp_millis(),
                                pending_events.len()
                            ),
                            timestamp: Utc::now(),
                            rule_id: rule.id.clone(),
                            source_dim: source_dim.to_string(),
                            target_dim: target_dim.to_string(),
                            path: clean_rel.clone(),
                            source_hash: String::new(),
                            target_previous_hash: target_h,
                            action: "deleted".to_string(),
                            session_id: session_id.to_string(),
                            status: "success".to_string(),
                        });
                        result
                            .files_propagated
                            .push(format!("deleted: {}", clean_rel));
                    } else {
                        // Delete-Modify conflict: target modified, source deleted
                        pending_events.push(EntangleEvent {
                            event_id: format!(
                                "evt-{}-delconf-{}",
                                Utc::now().timestamp_millis(),
                                pending_events.len()
                            ),
                            timestamp: Utc::now(),
                            rule_id: rule.id.clone(),
                            source_dim: source_dim.to_string(),
                            target_dim: target_dim.to_string(),
                            path: clean_rel.clone(),
                            source_hash: String::new(),
                            target_previous_hash: target_h,
                            action: "conflict".to_string(),
                            session_id: session_id.to_string(),
                            status: "delete_modify_conflict".to_string(),
                        });
                        result.conflicts.push(clean_rel);
                    }
                }
            }
        }

        // Persist updated ProvenanceStore ONCE atomically under lock.
        if prov_dirty {
            prov_store.prune_tombstones();
            echo.save_store_unlocked(&prov_store)?;
        }

        // Flush audit events in a single batched write + sync_data().
        if let Err(e) = AuditLogger::append_batch(&self.entangle_dir, &pending_events) {
            result
                .errors
                .push(format!("Failed to write entanglement audit log: {}", e));
        }

        if target_index_modified {
            if let Some(dim_repo) = &target_dim_repo {
                if let Err(e) = dim_repo.write_index(&target_index) {
                    result
                        .errors
                        .push(format!("Failed to write target index: {}", e));
                }
            }
        }

        if source_index_modified {
            if let Some(dim_repo) = &source_dim_repo {
                if let Err(e) = dim_repo.write_index(&source_index) {
                    result
                        .errors
                        .push(format!("Failed to write source index: {}", e));
                }
            }
        }

        Ok(result)
    }

    pub(crate) fn propagate_rule_with_visited(
        &self,
        rule: &EntangleRule,
        session_id: &str,
        wave_visited: &mut HashSet<(String, String, String)>,
    ) -> Result<Vec<PropagationResult>, SyncError> {
        let mut results = Vec::new();

        // 1. source -> target (dim1 -> dim2)
        results.push(self.propagate_between_with_visited(
            rule,
            &rule.dim1,
            &rule.dim2,
            session_id,
            wave_visited,
        )?);

        // 2. if bidirectional: target -> source (dim2 -> dim1)
        if rule.direction == EntangleDirection::Bidirectional {
            results.push(self.propagate_between_with_visited(
                rule,
                &rule.dim2,
                &rule.dim1,
                session_id,
                wave_visited,
            )?);
        }

        Ok(results)
    }

    pub fn propagate_rule(
        &self,
        rule: &EntangleRule,
        session_id: &str,
    ) -> Result<Vec<PropagationResult>, SyncError> {
        let mut visited = HashSet::new();
        self.propagate_rule_with_visited(rule, session_id, &mut visited)
    }
}
