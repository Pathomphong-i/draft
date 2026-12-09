pub mod config;
pub mod conflict;
pub mod daemon;
pub mod wal;

pub use config::{ConfigStorage, CronosConfig, SyncStrategy, WatchedDimension};
pub use conflict::{ConflictLogger, ConflictRecord, SyncLogEntry};
pub use daemon::{DaemonInfo, DaemonManager, StopResult};
pub use wal::{RecoveryReport, WalEngine, WalRecord, WalStep};

use crate::cronos::config::SyncProgressUpdate;
use crate::entangle::EntangleEngine;
use crate::error::SyncError;
use chrono::{DateTime, TimeDelta, Utc};
use daft_core::cas::{ObjectId, ObjectStore, ObjectType, RawObject};
use daft_core::error::RefError;
use daft_core::graph::{is_ancestor, merge_base, StoreCommitGraph};
use daft_core::merge::{build_hierarchical_tree, checkout_tree, get_signature, merge_trees_3way};
use daft_core::object::{Commit, FileMode};
use daft_core::refs::ReferenceTarget;
use daft_core::{safe_resolve_worktree_path, DaftError, Repository};
use daft_dimension::{validate_dimension_name, DimensionManager, DimensionRepository};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

static TX_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Updates the target dimension's HEAD without detaching `mainline`'s symbolic `.dft/HEAD`.
pub(crate) fn update_dimension_head(
    repo: &Repository,
    target_repo: &DimensionRepository,
    target_dim: &str,
    new_commit_oid: ObjectId,
) -> Result<(), SyncError> {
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
                        return Err(SyncError::Core(DaftError::Ref(RefError::SymbolicRefLoop(
                            leaf_ref,
                        ))));
                    }
                    match repo.refs().read_ref(&leaf_ref) {
                        Ok(r) => match r.target {
                            ReferenceTarget::Symbolic(next) => leaf_ref = next,
                            ReferenceTarget::Direct(_) => break,
                        },
                        Err(RefError::RefNotFound(_)) => break, // unborn branch
                        Err(e) => return Err(SyncError::Core(DaftError::Ref(e))),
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

fn compute_blob_oid(data: &[u8]) -> ObjectId {
    let mut hasher = Sha256::new();
    hasher.update(format!("blob {}\0", data.len()).as_bytes());
    hasher.update(data);
    ObjectId::from_bytes(hasher.finalize().into())
}

/// Checks whether the target workspace has unstaged edits to tracked files that would be
/// overwritten or deleted by checking out `new_tree_oid`.
fn ensure_target_workspace_safe_to_checkout(
    cas: &ObjectStore,
    target_repo: &DimensionRepository,
    new_tree_oid: &ObjectId,
) -> Result<(), String> {
    let workdir = target_repo.workdir();
    if !workdir.exists() {
        return Ok(());
    }

    let idx = match target_repo.index() {
        Ok(i) => i,
        Err(_) => return Ok(()),
    };
    if idx.entries().is_empty() {
        return Ok(());
    }

    let mut new_tree_files = BTreeMap::new();
    if let Err(e) = daft_core::diff::tree::flatten_tree(cas, new_tree_oid, "", &mut new_tree_files)
    {
        return Err(format!("Failed to inspect target tree: {}", e));
    }

    for entry in idx.entries() {
        let Ok((_, full_path)) = safe_resolve_worktree_path(workdir, Path::new(&entry.path)) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(&full_path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&full_path) else {
            continue;
        };
        let disk_oid = compute_blob_oid(&bytes);
        if disk_oid != entry.oid {
            let new_oid = new_tree_files.get(&entry.path).map(|(_, oid)| *oid);
            if new_oid != Some(disk_oid) {
                return Err(format!(
                    "Target workspace '{}' has uncommitted modifications to '{}'",
                    target_repo.dimension_name(),
                    entry.path
                ));
            }
        }
    }

    Ok(())
}

fn rollback_workspace_to_commit(
    cas: &ObjectStore,
    target_repo: &DimensionRepository,
    old_head: Option<ObjectId>,
) {
    let Some(old_oid) = old_head else {
        return;
    };
    if let Ok(raw) = cas.read_raw(&old_oid) {
        if let Ok(old_commit) = Commit::deserialize(&raw.data) {
            let mut idx = target_repo.index().unwrap_or_default();
            if checkout_tree(cas, &old_commit.tree, target_repo.workdir(), &mut idx).is_ok() {
                let _ = target_repo.write_index(&idx);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronosStatus {
    pub is_running: bool,
    pub pid: Option<u32>,
    pub interval_secs: u64,
    pub default_strategy: SyncStrategy,
    pub watched_dimensions: Vec<WatchedDimension>,
    pub next_sync_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TickResult {
    pub synced_dimensions: usize,
    pub entanglements_propagated: usize,
    pub conflicts_detected: usize,
}

pub struct CronosDaemon {
    repo: Arc<Repository>,
    cronos_dir: PathBuf,
    daemon_mgr: DaemonManager,
    wal_engine: WalEngine,
}

impl CronosDaemon {
    pub fn new(repo: Arc<Repository>) -> Self {
        let cronos_dir = repo.dft_dir().join("cronos");
        let daemon_mgr = DaemonManager::new(repo.dft_dir());
        let wal_engine = WalEngine::new(&cronos_dir);
        Self {
            repo,
            cronos_dir,
            daemon_mgr,
            wal_engine,
        }
    }

    pub fn status(&self) -> Result<CronosStatus, SyncError> {
        let pid = self.daemon_mgr.get_running_pid();
        let is_running = pid.is_some();
        let cfg = ConfigStorage::load_config(&self.cronos_dir)?;

        let next_sync_time = if is_running {
            let secs = i64::try_from(cfg.interval_secs).unwrap_or(i64::MAX);
            TimeDelta::try_seconds(secs).and_then(|delta| Utc::now().checked_add_signed(delta))
        } else {
            None
        };

        Ok(CronosStatus {
            is_running,
            pid,
            interval_secs: cfg.interval_secs,
            default_strategy: cfg.default_strategy,
            watched_dimensions: cfg.watched_dimensions,
            next_sync_time,
        })
    }

    pub fn is_running(&self) -> bool {
        self.daemon_mgr.is_running()
    }

    pub fn get_running_pid(&self) -> Option<u32> {
        self.daemon_mgr.get_running_pid()
    }

    pub fn start(
        &self,
        interval: Option<Duration>,
        strategy: Option<SyncStrategy>,
    ) -> Result<DaemonInfo, SyncError> {
        // Acquire exclusive daemon lock FIRST so a second caller fails immediately with
        // DaemonAlreadyRunning without mutating config or interfering with an active daemon's WAL.
        let info = self.daemon_mgr.start()?;

        if interval.is_some() || strategy.is_some() {
            if let Err(e) = ConfigStorage::update_config(&self.cronos_dir, |cfg| {
                if let Some(i) = interval {
                    cfg.interval_secs = i.as_secs();
                }
                if let Some(s) = strategy {
                    cfg.default_strategy = s;
                }
            }) {
                let _ = self.daemon_mgr.stop();
                return Err(e);
            }
        }

        // Execute full WAL crash recovery with repository rollback under the exclusive daemon lock.
        let _ = self.wal_engine.recover_with_repo(&self.repo);

        Ok(info)
    }

    pub fn stop(&self) -> Result<StopResult, SyncError> {
        self.daemon_mgr.stop()
    }

    pub fn pause(&self, dimension: &str) -> Result<(), SyncError> {
        ConfigStorage::set_paused(&self.cronos_dir, dimension, true)
    }

    pub fn resume(&self, dimension: &str) -> Result<(), SyncError> {
        ConfigStorage::set_paused(&self.cronos_dir, dimension, false)
    }

    pub fn get_config(&self) -> Result<CronosConfig, SyncError> {
        ConfigStorage::load_config(&self.cronos_dir)
    }

    pub fn set_config(&self, config: CronosConfig) -> Result<(), SyncError> {
        ConfigStorage::save_config(&self.cronos_dir, &config)
    }

    pub fn verify_wal(&self) -> Result<usize, SyncError> {
        self.wal_engine.verify()
    }

    pub fn recover(&self) -> Result<RecoveryReport, SyncError> {
        self.wal_engine.recover_with_repo(&self.repo)
    }

    pub fn read_sync_log(&self, limit: Option<usize>) -> Result<Vec<SyncLogEntry>, SyncError> {
        ConflictLogger::read_entries(&self.cronos_dir, limit)
    }
}

#[allow(dead_code)]
enum SyncExecutionResult {
    Success {
        new_target_head: ObjectId,
        files_updated: usize,
        auto_resolved: usize,
    },
    UpToDate {
        target_head: Option<ObjectId>,
    },
    Conflict(Vec<ConflictRecord>),
    Aborted(String),
}

impl CronosDaemon {
    fn path_matches_watched(paths: &[String], rel_path: &str) -> bool {
        if paths.is_empty() {
            return true;
        }
        for pat in paths {
            let trimmed = pat.trim();
            if !trimmed.is_empty() && daft_awareness::matches_glob(trimmed, rel_path) {
                return true;
            }
        }
        false
    }

    fn apply_commit_safely(
        &self,
        tx_id: &str,
        watched: &WatchedDimension,
        target_repo: &DimensionRepository,
        old_target_head: Option<ObjectId>,
        new_commit_oid: ObjectId,
        new_tree_oid: &ObjectId,
    ) -> Result<usize, String> {
        let cas = self.repo.cas().as_ref();

        ensure_target_workspace_safe_to_checkout(cas, target_repo, new_tree_oid)?;

        // Checkout tree and write index BEFORE advancing HEAD / branch refs.
        let mut idx = target_repo.index().unwrap_or_default();
        if let Err(e) = checkout_tree(cas, new_tree_oid, target_repo.workdir(), &mut idx) {
            rollback_workspace_to_commit(cas, target_repo, old_target_head);
            return Err(format!("Checkout failed: {}", e));
        }
        if let Err(e) = target_repo.write_index(&idx) {
            rollback_workspace_to_commit(cas, target_repo, old_target_head);
            return Err(format!("Failed to write target index: {}", e));
        }

        let files_count = idx.entries().len();
        if let Err(e) = self.wal_engine.append(
            tx_id,
            WalStep::WorkspaceUpdated {
                files_updated: files_count,
            },
        ) {
            rollback_workspace_to_commit(cas, target_repo, old_target_head);
            return Err(format!("WAL WorkspaceUpdated append failed: {}", e));
        }

        if let Err(e) =
            update_dimension_head(&self.repo, target_repo, &watched.target, new_commit_oid)
        {
            rollback_workspace_to_commit(cas, target_repo, old_target_head);
            return Err(format!("Failed to update target head: {}", e));
        }

        if let Err(e) = self.wal_engine.append(
            tx_id,
            WalStep::HeadUpdated {
                target_dim: watched.target.clone(),
                old_oid: old_target_head.map(|o| o.to_hex()).unwrap_or_default(),
                new_oid: new_commit_oid.to_hex(),
            },
        ) {
            return Err(format!("WAL HeadUpdated append failed: {}", e));
        }

        if let Err(e) = self.wal_engine.append(
            tx_id,
            WalStep::TxCommit {
                completion_time: Utc::now(),
            },
        ) {
            return Err(format!("WAL TxCommit append failed: {}", e));
        }

        Ok(files_count)
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_dimension_pair(
        &self,
        tx_id: &str,
        watched: &WatchedDimension,
        strategy: SyncStrategy,
        _source_repo: &DimensionRepository,
        target_repo: &DimensionRepository,
        s_oid: ObjectId,
        target_head: Option<ObjectId>,
    ) -> SyncExecutionResult {
        let cas = self.repo.cas().as_ref();
        let graph = StoreCommitGraph::new(cas);

        // Read source commit
        let s_raw = match cas.read_raw(&s_oid) {
            Ok(r) => r,
            Err(e) => {
                return SyncExecutionResult::Aborted(format!("Failed to read source commit: {}", e))
            }
        };
        let s_commit = match Commit::deserialize(&s_raw.data) {
            Ok(c) => c,
            Err(e) => {
                return SyncExecutionResult::Aborted(format!(
                    "Failed to deserialize source commit: {}",
                    e
                ))
            }
        };

        // Check if fast-forward is possible (only when watched.paths is empty)
        let can_fast_forward = watched.paths.is_empty()
            && match target_head {
                None => true,
                Some(t_oid) => is_ancestor(&graph, &t_oid, &s_oid).unwrap_or(false),
            };

        if can_fast_forward {
            if let Err(e) = self.wal_engine.append(
                tx_id,
                WalStep::TreePrepared {
                    base_commit: target_head.map(|o| o.to_hex()),
                    result_tree_oid: s_commit.tree.to_hex(),
                },
            ) {
                return SyncExecutionResult::Aborted(format!(
                    "WAL TreePrepared append failed: {}",
                    e
                ));
            }

            if let Err(e) = self.wal_engine.append(
                tx_id,
                WalStep::CommitCreated {
                    commit_oid: s_oid.to_hex(),
                },
            ) {
                return SyncExecutionResult::Aborted(format!(
                    "WAL CommitCreated append failed: {}",
                    e
                ));
            }

            let files_count = match self.apply_commit_safely(
                tx_id,
                watched,
                target_repo,
                target_head,
                s_oid,
                &s_commit.tree,
            ) {
                Ok(n) => n,
                Err(reason) => return SyncExecutionResult::Aborted(reason),
            };

            let entry = SyncLogEntry {
                timestamp: Utc::now(),
                level: "INFO".to_string(),
                tx_id: tx_id.to_string(),
                source_dim: watched.dimension.clone(),
                target_dim: watched.target.clone(),
                strategy: format!("{:?}", strategy).to_lowercase(),
                action: "fast_forward".to_string(),
                conflicts: vec![],
                message: format!(
                    "Fast-forward synchronized {} into {}",
                    watched.dimension, watched.target
                ),
            };
            let _ = ConflictLogger::append(&self.cronos_dir, &entry);

            return SyncExecutionResult::Success {
                new_target_head: s_oid,
                files_updated: files_count,
                auto_resolved: 0,
            };
        }

        // Empty target with path filtering: copy only matched files from source with single parent `[s_oid]`.
        let Some(t_oid) = target_head else {
            let mut source_files = BTreeMap::new();
            if let Err(e) =
                daft_core::diff::tree::flatten_tree(cas, &s_commit.tree, "", &mut source_files)
            {
                return SyncExecutionResult::Aborted(format!(
                    "Failed to flatten source tree: {}",
                    e
                ));
            }

            let final_files: BTreeMap<String, (FileMode, ObjectId)> = source_files
                .into_iter()
                .filter(|(path, _)| Self::path_matches_watched(&watched.paths, path))
                .collect();

            if final_files.is_empty() {
                let _ = self.wal_engine.append(
                    tx_id,
                    WalStep::TxCommit {
                        completion_time: Utc::now(),
                    },
                );
                return SyncExecutionResult::UpToDate { target_head: None };
            }

            let new_tree_oid = match build_hierarchical_tree(cas, &final_files) {
                Ok(oid) => oid,
                Err(e) => {
                    return SyncExecutionResult::Aborted(format!(
                        "Failed to build filtered tree: {}",
                        e
                    ))
                }
            };

            if let Err(e) = self.wal_engine.append(
                tx_id,
                WalStep::TreePrepared {
                    base_commit: None,
                    result_tree_oid: new_tree_oid.to_hex(),
                },
            ) {
                return SyncExecutionResult::Aborted(format!(
                    "WAL TreePrepared append failed: {}",
                    e
                ));
            }

            let sig = get_signature();
            let commit = Commit::new(
                new_tree_oid,
                vec![s_oid],
                sig.clone(),
                sig,
                format!(
                    "Cronos sync: filtered {} into {}",
                    watched.dimension, watched.target
                ),
            );
            let raw_commit = RawObject::new(ObjectType::Commit, commit.serialize());
            let commit_oid = match self.repo.cas().write_raw(&raw_commit) {
                Ok(oid) => oid,
                Err(e) => {
                    return SyncExecutionResult::Aborted(format!("Failed to write commit: {}", e))
                }
            };

            if let Err(e) = self.wal_engine.append(
                tx_id,
                WalStep::CommitCreated {
                    commit_oid: commit_oid.to_hex(),
                },
            ) {
                return SyncExecutionResult::Aborted(format!(
                    "WAL CommitCreated append failed: {}",
                    e
                ));
            }

            let files_count = match self.apply_commit_safely(
                tx_id,
                watched,
                target_repo,
                None,
                commit_oid,
                &new_tree_oid,
            ) {
                Ok(n) => n,
                Err(reason) => return SyncExecutionResult::Aborted(reason),
            };

            let entry = SyncLogEntry {
                timestamp: Utc::now(),
                level: "INFO".to_string(),
                tx_id: tx_id.to_string(),
                source_dim: watched.dimension.clone(),
                target_dim: watched.target.clone(),
                strategy: format!("{:?}", strategy).to_lowercase(),
                action: "filtered_sync".to_string(),
                conflicts: vec![],
                message: format!(
                    "Synced filtered paths from {} into {}",
                    watched.dimension, watched.target
                ),
            };
            let _ = ConflictLogger::append(&self.cronos_dir, &entry);

            return SyncExecutionResult::Success {
                new_target_head: commit_oid,
                files_updated: files_count,
                auto_resolved: 0,
            };
        };

        // Rebase strategy (when no path filtering is configured)
        if strategy == SyncStrategy::Rebase && watched.paths.is_empty() {
            let lca = merge_base(&graph, &t_oid, &s_oid).ok().flatten();
            let splice_engine = daft_convergence::SpliceEngine::new(Arc::clone(&self.repo));
            let lca_hex = lca.unwrap_or(t_oid).to_hex();
            let range = format!("{}..{}", lca_hex, s_oid.to_hex());
            match splice_engine.splice(&watched.dimension, &watched.target, &range, None) {
                Ok(outcome) => {
                    if outcome.spliced_commits.is_empty() {
                        let _ = self.wal_engine.append(
                            tx_id,
                            WalStep::TxCommit {
                                completion_time: Utc::now(),
                            },
                        );
                        return SyncExecutionResult::UpToDate {
                            target_head: Some(outcome.new_target_head),
                        };
                    }

                    let new_head = outcome.new_target_head;
                    let _ = self.wal_engine.append(
                        tx_id,
                        WalStep::WorkspaceUpdated {
                            files_updated: outcome.spliced_commits.len(),
                        },
                    );
                    let _ = self.wal_engine.append(
                        tx_id,
                        WalStep::HeadUpdated {
                            target_dim: watched.target.clone(),
                            old_oid: t_oid.to_hex(),
                            new_oid: new_head.to_hex(),
                        },
                    );
                    let _ = self.wal_engine.append(
                        tx_id,
                        WalStep::TxCommit {
                            completion_time: Utc::now(),
                        },
                    );
                    let entry = SyncLogEntry {
                        timestamp: Utc::now(),
                        level: "INFO".to_string(),
                        tx_id: tx_id.to_string(),
                        source_dim: watched.dimension.clone(),
                        target_dim: watched.target.clone(),
                        strategy: "rebase".to_string(),
                        action: "rebase".to_string(),
                        conflicts: vec![],
                        message: format!("Rebased {} onto {}", watched.dimension, watched.target),
                    };
                    let _ = ConflictLogger::append(&self.cronos_dir, &entry);
                    return SyncExecutionResult::Success {
                        new_target_head: new_head,
                        files_updated: outcome.spliced_commits.len(),
                        auto_resolved: 0,
                    };
                }
                Err(e) => {
                    let rec = ConflictRecord {
                        path: format!("rebase {}..{}", watched.dimension, watched.target),
                        reason: format!("Rebase conflict: {}", e),
                        base_hash: lca.map(|o| o.to_hex()),
                        source_hash: s_oid.to_hex(),
                        target_hash: t_oid.to_hex(),
                    };
                    return SyncExecutionResult::Conflict(vec![rec]);
                }
            }
        }

        // Read target commit
        let t_raw = match cas.read_raw(&t_oid) {
            Ok(r) => r,
            Err(e) => {
                return SyncExecutionResult::Aborted(format!("Failed to read target commit: {}", e))
            }
        };
        let t_commit = match Commit::deserialize(&t_raw.data) {
            Ok(c) => c,
            Err(e) => {
                return SyncExecutionResult::Aborted(format!(
                    "Failed to deserialize target commit: {}",
                    e
                ))
            }
        };

        let mut target_orig_files = BTreeMap::new();
        if let Err(e) =
            daft_core::diff::tree::flatten_tree(cas, &t_commit.tree, "", &mut target_orig_files)
        {
            return SyncExecutionResult::Aborted(format!("Failed to flatten target tree: {}", e));
        }

        let mut source_orig_files = BTreeMap::new();
        if let Err(e) =
            daft_core::diff::tree::flatten_tree(cas, &s_commit.tree, "", &mut source_orig_files)
        {
            return SyncExecutionResult::Aborted(format!("Failed to flatten source tree: {}", e));
        }

        let lca = merge_base(&graph, &t_oid, &s_oid).ok().flatten();
        let base_tree_oid = lca
            .and_then(|lca_oid| cas.read_raw(&lca_oid).ok())
            .and_then(|raw| Commit::deserialize(&raw.data).ok())
            .map(|c| c.tree);

        let merge_res = match merge_trees_3way(
            cas,
            base_tree_oid.as_ref(),
            &t_commit.tree,
            &s_commit.tree,
            &watched.target,
            &watched.dimension,
        ) {
            Ok(res) => res,
            Err(e) => {
                return SyncExecutionResult::Aborted(format!("3-way tree merge failed: {}", e))
            }
        };

        // Filter conflicts to watched.paths BEFORE conflict detection and auto-resolution!
        let relevant_conflicts: Vec<(&String, &daft_core::merge::ConflictedFile)> = merge_res
            .conflicted_files
            .iter()
            .filter(|(path, _)| Self::path_matches_watched(&watched.paths, path))
            .collect();

        let mut auto_resolved_count = 0;
        let mut clean_files = merge_res.clean_files.clone();

        if !relevant_conflicts.is_empty() {
            match strategy {
                SyncStrategy::Theirs => {
                    let mut conflict_records = Vec::new();
                    for (path, c) in &relevant_conflicts {
                        conflict_records.push(ConflictRecord {
                            path: (*path).clone(),
                            reason: "Auto-resolved using 'theirs' strategy".to_string(),
                            base_hash: c.base.map(|o| o.to_hex()),
                            source_hash: c.theirs.map(|o| o.to_hex()).unwrap_or_default(),
                            target_hash: c.ours.map(|o| o.to_hex()).unwrap_or_default(),
                        });
                        if let Some(theirs_oid) = c.theirs {
                            let mode = source_orig_files
                                .get(*path)
                                .map(|(m, _)| *m)
                                .unwrap_or(FileMode::REGULAR);
                            clean_files.insert((*path).clone(), (mode, theirs_oid));
                        } else {
                            clean_files.remove(*path);
                        }
                    }
                    auto_resolved_count = conflict_records.len();
                    let entry = SyncLogEntry {
                        timestamp: Utc::now(),
                        level: "INFO".to_string(),
                        tx_id: tx_id.to_string(),
                        source_dim: watched.dimension.clone(),
                        target_dim: watched.target.clone(),
                        strategy: "theirs".to_string(),
                        action: "auto_resolved".to_string(),
                        conflicts: conflict_records,
                        message: format!(
                            "Auto-resolved {} conflicts using 'theirs' strategy",
                            auto_resolved_count
                        ),
                    };
                    let _ = ConflictLogger::append(&self.cronos_dir, &entry);
                }
                SyncStrategy::Ours => {
                    let mut conflict_records = Vec::new();
                    for (path, c) in &relevant_conflicts {
                        conflict_records.push(ConflictRecord {
                            path: (*path).clone(),
                            reason: "Auto-resolved using 'ours' strategy".to_string(),
                            base_hash: c.base.map(|o| o.to_hex()),
                            source_hash: c.theirs.map(|o| o.to_hex()).unwrap_or_default(),
                            target_hash: c.ours.map(|o| o.to_hex()).unwrap_or_default(),
                        });
                        if let Some(ours_oid) = c.ours {
                            let mode = target_orig_files
                                .get(*path)
                                .map(|(m, _)| *m)
                                .unwrap_or(FileMode::REGULAR);
                            clean_files.insert((*path).clone(), (mode, ours_oid));
                        } else {
                            clean_files.remove(*path);
                        }
                    }
                    auto_resolved_count = conflict_records.len();
                    let entry = SyncLogEntry {
                        timestamp: Utc::now(),
                        level: "INFO".to_string(),
                        tx_id: tx_id.to_string(),
                        source_dim: watched.dimension.clone(),
                        target_dim: watched.target.clone(),
                        strategy: "ours".to_string(),
                        action: "auto_resolved".to_string(),
                        conflicts: conflict_records,
                        message: format!(
                            "Auto-resolved {} conflicts using 'ours' strategy",
                            auto_resolved_count
                        ),
                    };
                    let _ = ConflictLogger::append(&self.cronos_dir, &entry);
                }
                _ => {
                    let mut conflict_records = Vec::new();
                    for (path, c) in &relevant_conflicts {
                        conflict_records.push(ConflictRecord {
                            path: (*path).clone(),
                            reason: "3-way merge conflict".to_string(),
                            base_hash: c.base.map(|o| o.to_hex()),
                            source_hash: c.theirs.map(|o| o.to_hex()).unwrap_or_default(),
                            target_hash: c.ours.map(|o| o.to_hex()).unwrap_or_default(),
                        });
                    }
                    return SyncExecutionResult::Conflict(conflict_records);
                }
            }
        }

        // Apply path filtering if watched.paths is specified
        let mut final_files = BTreeMap::new();
        for (path, (mode, oid)) in &clean_files {
            if Self::path_matches_watched(&watched.paths, path) {
                final_files.insert(path.clone(), (*mode, *oid));
            } else if let Some(orig) = target_orig_files.get(path) {
                final_files.insert(path.clone(), *orig);
            }
        }
        for (path, orig) in &target_orig_files {
            if !Self::path_matches_watched(&watched.paths, path) {
                final_files.insert(path.clone(), *orig);
            }
        }

        let new_tree_oid = match build_hierarchical_tree(cas, &final_files) {
            Ok(oid) => oid,
            Err(e) => {
                return SyncExecutionResult::Aborted(format!("Failed to build merged tree: {}", e))
            }
        };

        // Avoid writing redundant no-op commits when path filtering yields no change to target tree
        // or source is already merged into target.
        let already_merged = is_ancestor(&graph, &s_oid, &t_oid).unwrap_or(false);
        if new_tree_oid == t_commit.tree && (!watched.paths.is_empty() || already_merged) {
            let _ = self.wal_engine.append(
                tx_id,
                WalStep::TxCommit {
                    completion_time: Utc::now(),
                },
            );
            return SyncExecutionResult::UpToDate {
                target_head: Some(t_oid),
            };
        }

        if let Err(e) = self.wal_engine.append(
            tx_id,
            WalStep::TreePrepared {
                base_commit: lca.map(|o| o.to_hex()),
                result_tree_oid: new_tree_oid.to_hex(),
            },
        ) {
            return SyncExecutionResult::Aborted(format!("WAL TreePrepared append failed: {}", e));
        }

        let parents = if t_oid == s_oid {
            vec![t_oid]
        } else {
            vec![t_oid, s_oid]
        };
        let sig = get_signature();
        let commit = Commit::new(
            new_tree_oid,
            parents,
            sig.clone(),
            sig,
            format!(
                "Cronos sync: merge {} into {}",
                watched.dimension, watched.target
            ),
        );
        let raw_commit = RawObject::new(ObjectType::Commit, commit.serialize());
        let commit_oid = match self.repo.cas().write_raw(&raw_commit) {
            Ok(oid) => oid,
            Err(e) => {
                return SyncExecutionResult::Aborted(format!("Failed to write commit: {}", e))
            }
        };

        if let Err(e) = self.wal_engine.append(
            tx_id,
            WalStep::CommitCreated {
                commit_oid: commit_oid.to_hex(),
            },
        ) {
            return SyncExecutionResult::Aborted(format!("WAL CommitCreated append failed: {}", e));
        }

        let files_count = match self.apply_commit_safely(
            tx_id,
            watched,
            target_repo,
            Some(t_oid),
            commit_oid,
            &new_tree_oid,
        ) {
            Ok(n) => n,
            Err(reason) => return SyncExecutionResult::Aborted(reason),
        };

        let entry = SyncLogEntry {
            timestamp: Utc::now(),
            level: "INFO".to_string(),
            tx_id: tx_id.to_string(),
            source_dim: watched.dimension.clone(),
            target_dim: watched.target.clone(),
            strategy: format!("{:?}", strategy).to_lowercase(),
            action: if auto_resolved_count > 0 {
                "auto_resolved".to_string()
            } else {
                "merge".to_string()
            },
            conflicts: vec![],
            message: format!("Merged {} into {}", watched.dimension, watched.target),
        };
        let _ = ConflictLogger::append(&self.cronos_dir, &entry);

        SyncExecutionResult::Success {
            new_target_head: commit_oid,
            files_updated: files_count,
            auto_resolved: auto_resolved_count,
        }
    }

    pub fn run_tick(&self) -> Result<TickResult, SyncError> {
        let (cfg, sync_state) = ConfigStorage::load_config_and_sync_state(&self.cronos_dir)?;
        let mut entanglements_propagated = 0;
        let mut conflicts_detected = 0;

        if cfg.auto_entangle {
            let entangle_engine = EntangleEngine::new(Arc::clone(&self.repo));
            if let Ok(res) = entangle_engine.propagate_all() {
                for r in res {
                    entanglements_propagated += r.files_propagated.len();
                    conflicts_detected += r.conflicts.len();
                }
            }
        }

        let cas = self.repo.cas().as_ref();
        let graph = StoreCommitGraph::new(cas);
        let mut synced_dimensions = 0;
        let mut sync_updates: Vec<SyncProgressUpdate> = Vec::new();

        for watched in &cfg.watched_dimensions {
            if watched.paused {
                continue;
            }

            // Respect per-dimension interval_secs when configured.
            if let (Some(interval), Some(last_at)) = (watched.interval_secs, watched.last_synced_at)
            {
                if interval > 0 {
                    let elapsed = Utc::now().signed_duration_since(last_at);
                    let required = i64::try_from(interval)
                        .ok()
                        .and_then(TimeDelta::try_seconds);
                    match required {
                        Some(req) if elapsed < req => continue,
                        None => continue,
                        _ => {}
                    }
                }
            }

            if validate_dimension_name(&watched.dimension).is_err()
                || validate_dimension_name(&watched.target).is_err()
            {
                continue;
            }

            let source_repo = match DimensionRepository::for_dimension(
                Arc::clone(&self.repo),
                &watched.dimension,
            ) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let target_repo =
                match DimensionRepository::for_dimension(Arc::clone(&self.repo), &watched.target) {
                    Ok(r) => r,
                    Err(_) => continue,
                };

            let source_head = source_repo.head_commit();
            let target_head = target_repo.head_commit();

            let s_oid = match source_head {
                Some(oid) => oid,
                None => continue,
            };
            let s_oid_hex = s_oid.to_hex();

            if target_head == Some(s_oid) {
                continue; // Already identical HEAD
            }

            // Skip if source commit is already merged (ancestor of target HEAD).
            if let Some(t_oid) = target_head {
                if is_ancestor(&graph, &s_oid, &t_oid).unwrap_or(false) {
                    continue;
                }
            }

            // Skip if this exact source commit was already synced (critical for Rebase and path-filtered syncs)
            // and the target still contains the synced state (was not reset backward).
            let pair_key = config::SyncStateStore::pair_key(&watched.dimension, &watched.target);
            let pair_state = sync_state.pairs.get(&pair_key);
            if watched.last_synced_commit.as_deref() == Some(s_oid_hex.as_str()) {
                let target_still_synced = match (target_head, pair_state) {
                    (Some(t_oid), Some(st)) => match st.last_target_oid.as_deref() {
                        Some(lt_hex) => match ObjectId::from_hex(lt_hex) {
                            Ok(lt_oid) => {
                                t_oid == lt_oid
                                    || is_ancestor(&graph, &lt_oid, &t_oid).unwrap_or(false)
                            }
                            Err(_) => true,
                        },
                        None => true,
                    },
                    (None, Some(st)) => st.last_target_oid.is_none(),
                    (_, None) => true,
                };
                if target_still_synced {
                    continue;
                }
            }

            let strategy = watched.strategy.unwrap_or(cfg.default_strategy);
            let tx_seq = TX_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tx_id = format!(
                "tx-{}-{}-{}-{}",
                Utc::now().timestamp_millis(),
                std::process::id(),
                tx_seq,
                watched.dimension
            );

            // Propagate WAL write failures before mutating repository state.
            self.wal_engine.append(
                &tx_id,
                WalStep::TxBegin {
                    source_dim: watched.dimension.clone(),
                    target_dim: watched.target.clone(),
                    strategy,
                    source_head: s_oid_hex.clone(),
                    target_head: target_head.map(|o| o.to_hex()).unwrap_or_default(),
                },
            )?;

            let dim_mgr = DimensionManager::new(Arc::clone(&self.repo));
            let lock_dims = vec![watched.dimension.clone(), watched.target.clone()];
            let _lock_guard =
                match daft_convergence::MultiDimensionLockGuard::acquire(&dim_mgr, lock_dims) {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = self.wal_engine.append(
                            &tx_id,
                            WalStep::TxAbort {
                                reason: format!("Lock acquisition failed: {}", e),
                            },
                        );
                        continue;
                    }
                };

            if let Err(e) = self.wal_engine.append(
                &tx_id,
                WalStep::LocksAcquired {
                    dimensions: vec![watched.dimension.clone(), watched.target.clone()],
                },
            ) {
                let _ = self.wal_engine.append(
                    &tx_id,
                    WalStep::TxAbort {
                        reason: format!("WAL LocksAcquired append failed: {}", e),
                    },
                );
                return Err(e);
            }

            match self.sync_dimension_pair(
                &tx_id,
                watched,
                strategy,
                &source_repo,
                &target_repo,
                s_oid,
                target_head,
            ) {
                SyncExecutionResult::Success {
                    new_target_head,
                    files_updated: _,
                    auto_resolved,
                } => {
                    synced_dimensions += 1;
                    conflicts_detected += auto_resolved;
                    sync_updates.push(SyncProgressUpdate {
                        dimension: watched.dimension.clone(),
                        target: watched.target.clone(),
                        synced_at: Utc::now(),
                        source_oid: s_oid_hex,
                        target_oid: Some(new_target_head.to_hex()),
                    });
                }
                SyncExecutionResult::UpToDate { target_head } => {
                    sync_updates.push(SyncProgressUpdate {
                        dimension: watched.dimension.clone(),
                        target: watched.target.clone(),
                        synced_at: Utc::now(),
                        source_oid: s_oid_hex,
                        target_oid: target_head.map(|o| o.to_hex()),
                    });
                }
                SyncExecutionResult::Conflict(conflict_records) => {
                    conflicts_detected += conflict_records.len();
                    let entry = SyncLogEntry {
                        timestamp: Utc::now(),
                        level: "WARN".to_string(),
                        tx_id: tx_id.clone(),
                        source_dim: watched.dimension.clone(),
                        target_dim: watched.target.clone(),
                        strategy: format!("{:?}", strategy).to_lowercase(),
                        action: "conflict".to_string(),
                        conflicts: conflict_records,
                        message: format!(
                            "Sync conflict between {} and {}",
                            watched.dimension, watched.target
                        ),
                    };
                    let _ = ConflictLogger::append(&self.cronos_dir, &entry);
                    let _ = self.wal_engine.append(
                        &tx_id,
                        WalStep::TxAbort {
                            reason: "Merge conflicts detected".to_string(),
                        },
                    );
                }
                SyncExecutionResult::Aborted(reason) => {
                    let _ = self.wal_engine.append(&tx_id, WalStep::TxAbort { reason });
                }
            }
        }

        if !sync_updates.is_empty() {
            ConfigStorage::record_sync_updates(&self.cronos_dir, &sync_updates)?;
        }

        Ok(TickResult {
            synced_dimensions,
            entanglements_propagated,
            conflicts_detected,
        })
    }
}
