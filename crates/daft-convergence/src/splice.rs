use crate::common::{
    collect_commit_range_topo, read_commit, resolve_tree_merge_with_strategy,
    update_dimension_head, AutoCreatedDimGuard,
};
use crate::error::ConvergenceError;
use crate::lock_order::MultiDimensionLockGuard;
use crate::strategy::MergeStrategy;
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::merge::{checkout_tree, get_signature};
use daft_core::object::Commit;
use daft_core::worktree::resolve_commit;
use daft_core::Repository;
use daft_dimension::{
    validate_dimension_name, DimensionLockGuard, DimensionManager, DimensionRepository,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpliceOutcome {
    pub donor_dim: String,
    pub target_dim: String,
    pub spliced_commits: Vec<ObjectId>,
    pub new_target_head: ObjectId,
}

pub struct SpliceEngine {
    repo: Arc<Repository>,
}

impl SpliceEngine {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    fn resolve_dim_commit(&self, dim: &str, rev: &str) -> Result<ObjectId, ConvergenceError> {
        let rev = rev.trim();
        if rev.is_empty() {
            return Err(ConvergenceError::InvalidCommitRange {
                range: rev.to_string(),
                reason: "Empty revision specifier".to_string(),
            });
        }

        let dim_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), dim)?;
        let cas = self.repo.cas();

        if rev == "HEAD" || rev.starts_with("HEAD~") || rev.starts_with("HEAD^") {
            let mut curr = dim_repo.head_commit().ok_or_else(|| {
                ConvergenceError::CommitNotFound(rev.to_string(), dim.to_string())
            })?;
            if rev == "HEAD" {
                return Ok(curr);
            }

            let steps: usize = if let Some(rest) = rev.strip_prefix("HEAD~") {
                if rest.is_empty() {
                    1
                } else {
                    rest.parse::<usize>()
                        .map_err(|_| ConvergenceError::InvalidCommitRange {
                            range: rev.to_string(),
                            reason: format!("Invalid ancestor offset '{}'", rest),
                        })?
                }
            } else if let Some(rest) = rev.strip_prefix("HEAD^") {
                if rest.is_empty() {
                    1
                } else if rest.chars().all(|c| c == '^') {
                    1 + rest.len()
                } else {
                    let parent_idx = rest.parse::<usize>().map_err(|_| {
                        ConvergenceError::InvalidCommitRange {
                            range: rev.to_string(),
                            reason: format!("Invalid parent selector '^{}'", rest),
                        }
                    })?;
                    if parent_idx == 0 {
                        return Ok(curr);
                    }
                    let c = read_commit(cas.as_ref(), &curr)?;
                    return c.parents.get(parent_idx - 1).copied().ok_or_else(|| {
                        ConvergenceError::CommitNotFound(rev.to_string(), dim.to_string())
                    });
                }
            } else {
                unreachable!()
            };

            for _ in 0..steps {
                let c = read_commit(cas.as_ref(), &curr)?;
                curr = *c.parents.first().ok_or_else(|| {
                    ConvergenceError::CommitNotFound(rev.to_string(), dim.to_string())
                })?;
            }
            return Ok(curr);
        }

        if let Ok(oid) = ObjectId::from_hex(rev) {
            // Verify commit object actually exists in CAS (reject typos in 64-hex OIDs).
            if !cas.has_object(&oid) {
                return Err(ConvergenceError::CommitNotFound(
                    rev.to_string(),
                    dim.to_string(),
                ));
            }
            let _ = read_commit(cas.as_ref(), &oid)?;
            return Ok(oid);
        }

        let oid = resolve_commit(self.repo.as_ref(), rev)
            .map_err(|_| ConvergenceError::CommitNotFound(rev.to_string(), dim.to_string()))?;
        let _ = read_commit(cas.as_ref(), &oid)?;
        Ok(oid)
    }

    pub fn splice(
        &self,
        donor: &str,
        target: &str,
        range_spec: &str,
        strategy: Option<MergeStrategy>,
    ) -> Result<SpliceOutcome, ConvergenceError> {
        validate_dimension_name(donor)?;
        validate_dimension_name(target)?;

        let dim_mgr = DimensionManager::new(Arc::clone(&self.repo));
        let dims_dir = dim_mgr.dimensions_dir();

        if donor != "mainline" && !dims_dir.join(donor).exists() {
            return Err(ConvergenceError::DimensionNotFound(donor.to_string()));
        }

        let target_existed = target == "mainline" || dims_dir.join(target).exists();

        // Acquire deadlock-free canonical locks over `[donor, target]` (or `[donor, "mainline"]`
        // while deferring target creation until range resolution & commit replay succeed).
        let lock_dims = if target_existed {
            vec![donor.to_string(), target.to_string()]
        } else {
            vec![donor.to_string(), "mainline".to_string()]
        };
        let _guard = MultiDimensionLockGuard::acquire_internal(&dim_mgr, lock_dims)?;

        let cas = self.repo.cas();
        let range_trimmed = range_spec.trim();
        if range_trimmed.is_empty() {
            return Err(ConvergenceError::InvalidCommitRange {
                range: range_spec.to_string(),
                reason: "Commit range cannot be empty".to_string(),
            });
        }

        // Resolve exact commit range `ancestors(right) \ ancestors(left)` using bounded traversal.
        let commits_to_splice: Vec<(ObjectId, Commit)> =
            if let Some((left, right)) = range_trimmed.split_once("..") {
                let left = left.trim();
                let right = right.trim();
                if right.is_empty() || right.contains("..") {
                    return Err(ConvergenceError::InvalidCommitRange {
                        range: range_spec.to_string(),
                        reason: "Malformed '..' commit range".to_string(),
                    });
                }

                // Propagate errors on non-empty `left` — NEVER silently fall back to full history!
                let left_oid = if left.is_empty() {
                    None
                } else {
                    Some(self.resolve_dim_commit(donor, left)?)
                };
                let right_oid = self.resolve_dim_commit(donor, right)?;

                let exclude = match left_oid {
                    Some(l) => vec![l],
                    None => Vec::new(),
                };
                collect_commit_range_topo(cas.as_ref(), &[right_oid], &exclude)?
                    .into_iter()
                    .map(|(_, oid, commit)| (oid, commit))
                    .collect()
            } else {
                let oid = self.resolve_dim_commit(donor, range_trimmed)?;
                let commit = read_commit(cas.as_ref(), &oid)?;
                vec![(oid, commit)]
            };

        let initial_target_head = if target_existed {
            let target_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), target)?;
            target_repo.head_commit()
        } else {
            let mainline_repo =
                DimensionRepository::for_dimension(Arc::clone(&self.repo), "mainline")?;
            mainline_repo.head_commit()
        };

        if commits_to_splice.is_empty() {
            if target_existed {
                if let Some(tip) = initial_target_head {
                    return Ok(SpliceOutcome {
                        donor_dim: donor.to_string(),
                        target_dim: target.to_string(),
                        spliced_commits: Vec::new(),
                        new_target_head: tip,
                    });
                }
            }
            return Err(ConvergenceError::InvalidCommitRange {
                range: range_spec.to_string(),
                reason: "Commit range resolved to zero commits".to_string(),
            });
        }

        let strat = strategy.unwrap_or(MergeStrategy::ManualMarkers);
        let mut current_tip: Option<ObjectId> = initial_target_head;
        let mut spliced_oids = Vec::with_capacity(commits_to_splice.len());

        for (oid, commit) in commits_to_splice {
            let (new_tree, parents) = if let Some(tip_oid) = current_tip {
                let parent_tree = match commit.parents.first() {
                    Some(p) => Some(read_commit(cas.as_ref(), p)?.tree),
                    None => None,
                };
                let tip_commit = read_commit(cas.as_ref(), &tip_oid)?;

                let tree = resolve_tree_merge_with_strategy(
                    cas.as_ref(),
                    parent_tree.as_ref(),
                    &tip_commit.tree,
                    &commit.tree,
                    target,
                    donor,
                    strat,
                )?;
                (tree, vec![tip_oid])
            } else {
                (commit.tree, Vec::new())
            };

            let sig = get_signature();
            let msg = format!(
                "{}\n\n[spliced from {}:{}]",
                commit.message.trim(),
                donor,
                oid.to_hex()
            );

            let new_commit = Commit::new(new_tree, parents, commit.author.clone(), sig, &msg);
            let raw = RawObject::new(ObjectType::Commit, new_commit.serialize());
            let new_oid = cas.write_raw(&raw)?;

            current_tip = Some(new_oid);
            spliced_oids.push(new_oid);
        }

        let final_tip =
            current_tip.ok_or_else(|| ConvergenceError::General("No commits spliced".into()))?;
        let final_commit = read_commit(cas.as_ref(), &final_tip)?;

        // Auto-create target only AFTER all commits spliced cleanly; clean up on error.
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

        // Synchronize target workspace and index BEFORE updating target HEAD/ref.
        let target_ws = target_repo.workdir();
        fs::create_dir_all(target_ws)?;
        let mut index = target_repo.index()?;
        checkout_tree(cas.as_ref(), &final_commit.tree, target_ws, &mut index)?;
        target_repo.write_index(&index)?;

        // Update target HEAD/symbolic ref cleanly (propagating all errors).
        update_dimension_head(&self.repo, &target_repo, target, final_tip)?;

        if let Some(mut guard) = auto_created_guard {
            guard.disarm();
        }

        Ok(SpliceOutcome {
            donor_dim: donor.to_string(),
            target_dim: target.to_string(),
            spliced_commits: spliced_oids,
            new_target_head: final_tip,
        })
    }
}
