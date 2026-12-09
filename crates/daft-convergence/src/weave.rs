use crate::common::{
    collect_commit_range_topo, read_commit, resolve_tree_merge_with_strategy,
    update_dimension_head, AutoCreatedDimGuard,
};
use crate::error::ConvergenceError;
use crate::lock_order::MultiDimensionLockGuard;
use crate::strategy::MergeStrategy;
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::graph::{is_ancestor, merge_base, StoreCommitGraph};
use daft_core::merge::{checkout_tree, get_signature};
use daft_core::object::Commit;
use daft_core::Repository;
use daft_dimension::{
    validate_dimension_name, DimensionLockGuard, DimensionManager, DimensionRepository,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeaveOutcome {
    pub target_dimension: String,
    pub woven_head: ObjectId,
    pub commit_count: usize,
    pub woven_commits: Vec<ObjectId>,
}

pub struct WeaveEngine {
    repo: Arc<Repository>,
}

impl WeaveEngine {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    pub fn weave(
        &self,
        dim1: &str,
        dim2: &str,
        target_override: Option<&str>,
        strategy: Option<MergeStrategy>,
    ) -> Result<WeaveOutcome, ConvergenceError> {
        validate_dimension_name(dim1)?;
        validate_dimension_name(dim2)?;
        if let Some(t) = target_override {
            validate_dimension_name(t)?;
        }

        let dim_mgr = DimensionManager::new(Arc::clone(&self.repo));
        let dims_dir = dim_mgr.dimensions_dir();

        if dim1 != "mainline" && !dims_dir.join(dim1).exists() {
            return Err(ConvergenceError::DimensionNotFound(dim1.to_string()));
        }
        if dim2 != "mainline" && !dims_dir.join(dim2).exists() {
            return Err(ConvergenceError::DimensionNotFound(dim2.to_string()));
        }

        let target_candidate = target_override.unwrap_or(dim1);
        let target_existed =
            target_candidate == "mainline" || dims_dir.join(target_candidate).exists();

        // Acquire canonical deadlock-free locks over `[dim1, dim2, target]` (or `"mainline"`
        // if target will be auto-created after weaving succeeds).
        let mut lock_dims = vec![dim1.to_string(), dim2.to_string()];
        if target_existed {
            lock_dims.push(target_candidate.to_string());
        } else {
            lock_dims.push("mainline".to_string());
        }
        let _guard = MultiDimensionLockGuard::acquire_internal(&dim_mgr, lock_dims)?;

        let cas = self.repo.cas();
        let graph = StoreCommitGraph::new(cas.as_ref());

        let dim1_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dim1)?;
        let dim2_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dim2)?;

        let h1 = dim1_repo.head_commit();
        let h2 = dim2_repo.head_commit();

        let (c1, c2) = match (h1, h2) {
            (Some(a), Some(b)) => (a, b),
            (Some(a), None) => {
                let effective_target = target_override.unwrap_or(dim1);
                return self.materialize_one_sided_target(
                    &dim_mgr,
                    &graph,
                    dim1,
                    dim2,
                    effective_target,
                    a,
                );
            }
            (None, Some(b)) => {
                let effective_target = target_override.unwrap_or(dim2);
                return self.materialize_one_sided_target(
                    &dim_mgr,
                    &graph,
                    dim1,
                    dim2,
                    effective_target,
                    b,
                );
            }
            (None, None) => {
                return Err(ConvergenceError::General(
                    "Both dimensions have no commits".into(),
                ));
            }
        };

        let target = target_candidate;
        let lca = merge_base(&graph, &c1, &c2)?;

        // Guard against clobbering divergent history on a distinct pre-existing target dimension.
        if target_existed && target != dim1 && target != dim2 {
            let existing_target_repo =
                DimensionRepository::for_dimension(Arc::clone(&self.repo), target)?;
            if let Some(th) = existing_target_repo.head_commit() {
                match lca {
                    Some(base) => {
                        if th != base && !is_ancestor(&graph, &th, &base)? {
                            return Err(ConvergenceError::General(format!(
                                "Target dimension '{}' has divergent commits ({}) not in the weave base; refusing to clobber its history",
                                target,
                                th.to_hex()
                            )));
                        }
                    }
                    None => {
                        return Err(ConvergenceError::General(format!(
                            "Target dimension '{}' already has commits ({}) and sources have no common ancestor; refusing to clobber its history",
                            target,
                            th.to_hex()
                        )));
                    }
                }
            }
        }

        // Compute exact subgraph `(ancestors(c1) ∪ ancestors(c2)) \ ancestors(lca)` in strict
        // topological order (Kahn's algorithm, parent before child) with `(committer.time, oid)`
        // min-heap tie-breaking among ready commits.
        let exclude = match lca {
            Some(base) => vec![base],
            None => Vec::new(),
        };
        let ordered_commits = collect_commit_range_topo(cas.as_ref(), &[c1, c2], &exclude)?;

        let strat = strategy.unwrap_or(MergeStrategy::ManualMarkers);
        // When `lca == None`, start from an empty base (`None`) rather than `h1` so `dim1`'s
        // commits are never replayed a second time onto themselves!
        let mut current_tip: Option<ObjectId> = lca;
        let mut woven_oids = Vec::with_capacity(ordered_commits.len());

        for (origin_idx, orig_oid, orig_commit) in &ordered_commits {
            let origin_dim = if *origin_idx == 0 { dim1 } else { dim2 };

            let (new_tree, parents) = if let Some(tip_oid) = current_tip {
                let tip_commit = read_commit(cas.as_ref(), &tip_oid)?;
                let parent_tree = match orig_commit.parents.first() {
                    Some(p) => Some(read_commit(cas.as_ref(), p)?.tree),
                    None => None,
                };

                let tree = resolve_tree_merge_with_strategy(
                    cas.as_ref(),
                    parent_tree.as_ref(),
                    &tip_commit.tree,
                    &orig_commit.tree,
                    target,
                    origin_dim,
                    strat,
                )?;
                (tree, vec![tip_oid])
            } else {
                (orig_commit.tree, Vec::new())
            };

            let sig = get_signature();
            let msg = format!(
                "{}\n\n[woven from {}:{}]",
                orig_commit.message.trim(),
                origin_dim,
                orig_oid.to_hex()
            );

            let new_commit = Commit::new(new_tree, parents, orig_commit.author.clone(), sig, &msg);
            let raw = RawObject::new(ObjectType::Commit, new_commit.serialize());
            let new_oid = cas.write_raw(&raw)?;

            current_tip = Some(new_oid);
            woven_oids.push(new_oid);
        }

        let final_tip = current_tip
            .ok_or_else(|| ConvergenceError::General("No commits produced during weave".into()))?;
        let final_commit = read_commit(cas.as_ref(), &final_tip)?;

        // Auto-create target only AFTER all woven commits succeed cleanly; clean up on failure.
        let mut auto_created_guard: Option<AutoCreatedDimGuard> = None;
        let _new_target_lock: Option<DimensionLockGuard>;
        if !target_existed {
            let _ = dim_mgr.create_dimension(target, None, None)?;
            auto_created_guard = Some(AutoCreatedDimGuard::new(dims_dir.join(target)));
            let lock = DimensionLockGuard::acquire_timeout(
                dims_dir,
                target,
                None,
                "convergence",
                Duration::from_secs(5),
            )
            .map_err(|e| ConvergenceError::LockFailure(target.to_string(), e.to_string()))?;
            _new_target_lock = Some(lock);
        } else {
            _new_target_lock = None;
        }

        let target_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), target)?;

        // Checkout workspace and write index BEFORE advancing target HEAD/ref.
        let target_ws = target_repo.workdir();
        fs::create_dir_all(target_ws)?;
        let mut index = target_repo.index()?;
        checkout_tree(cas.as_ref(), &final_commit.tree, target_ws, &mut index)?;
        target_repo.write_index(&index)?;

        update_dimension_head(&self.repo, &target_repo, target, final_tip)?;

        if let Some(mut guard) = auto_created_guard {
            guard.disarm();
        }

        Ok(WeaveOutcome {
            target_dimension: target.to_string(),
            woven_head: final_tip,
            commit_count: woven_oids.len(),
            woven_commits: woven_oids,
        })
    }

    /// Handles the one-sided fast path (only one source dimension has commits) while respecting
    /// `target_override`, protecting divergent target history, and updating target workspace/HEAD.
    fn materialize_one_sided_target(
        &self,
        dim_mgr: &DimensionManager,
        graph: &StoreCommitGraph<'_>,
        dim1: &str,
        dim2: &str,
        target: &str,
        winner_head: ObjectId,
    ) -> Result<WeaveOutcome, ConvergenceError> {
        let dims_dir = dim_mgr.dimensions_dir();
        let target_existed = target == "mainline" || dims_dir.join(target).exists();

        if target_existed {
            let target_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), target)?;
            if target_repo.head_commit() == Some(winner_head) {
                return Ok(WeaveOutcome {
                    target_dimension: target.to_string(),
                    woven_head: winner_head,
                    commit_count: 0,
                    woven_commits: Vec::new(),
                });
            }

            if target != dim1 && target != dim2 {
                if let Some(th) = target_repo.head_commit() {
                    if !is_ancestor(graph, &th, &winner_head)? {
                        return Err(ConvergenceError::General(format!(
                            "Target dimension '{}' has divergent commits ({}); refusing to clobber its history",
                            target,
                            th.to_hex()
                        )));
                    }
                }
            }

            let winner_commit = read_commit(self.repo.cas().as_ref(), &winner_head)?;
            let target_ws = target_repo.workdir();
            fs::create_dir_all(target_ws)?;
            let mut index = target_repo.index()?;
            checkout_tree(
                self.repo.cas().as_ref(),
                &winner_commit.tree,
                target_ws,
                &mut index,
            )?;
            target_repo.write_index(&index)?;
            update_dimension_head(&self.repo, &target_repo, target, winner_head)?;

            return Ok(WeaveOutcome {
                target_dimension: target.to_string(),
                woven_head: winner_head,
                commit_count: 0,
                woven_commits: Vec::new(),
            });
        }

        // Auto-create target cleanly with RAII rollback guard.
        let winner_commit = read_commit(self.repo.cas().as_ref(), &winner_head)?;
        let _ = dim_mgr.create_dimension(target, None, None)?;
        let mut auto_created_guard = AutoCreatedDimGuard::new(dims_dir.join(target));
        let _new_target_lock = DimensionLockGuard::acquire_timeout(
            dims_dir,
            target,
            None,
            "convergence",
            Duration::from_secs(5),
        )
        .map_err(|e| ConvergenceError::LockFailure(target.to_string(), e.to_string()))?;

        let target_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), target)?;
        let target_ws = target_repo.workdir();
        fs::create_dir_all(target_ws)?;
        let mut index = target_repo.index()?;
        checkout_tree(
            self.repo.cas().as_ref(),
            &winner_commit.tree,
            target_ws,
            &mut index,
        )?;
        target_repo.write_index(&index)?;
        update_dimension_head(&self.repo, &target_repo, target, winner_head)?;

        auto_created_guard.disarm();

        Ok(WeaveOutcome {
            target_dimension: target.to_string(),
            woven_head: winner_head,
            commit_count: 0,
            woven_commits: Vec::new(),
        })
    }
}
