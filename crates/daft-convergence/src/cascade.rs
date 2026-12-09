use crate::common::{read_commit, update_dimension_head};
use crate::error::ConvergenceError;
use crate::lock_order::MultiDimensionLockGuard;
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::graph::{is_ancestor, merge_base, StoreCommitGraph};
use daft_core::index::Index;
use daft_core::merge::{checkout_tree, get_signature, merge_trees_3way};
use daft_core::object::Commit;
use daft_core::Repository;
use daft_dimension::{
    validate_dimension_name, DimensionManager, DimensionMetadata, DimensionRepository,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CascadeStep {
    pub from_dimension: String,
    pub to_dimension: String,
    pub commit_oid: Option<ObjectId>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CascadeOutcome {
    Success {
        propagated_chain: Vec<String>,
        steps: Vec<CascadeStep>,
    },
    AbortedOnConflict {
        at_dimension: String,
        conflicting_files: Vec<String>,
        completed_chain: Vec<String>,
    },
}

fn read_dimension_meta(dim_dir: &Path) -> Option<DimensionMetadata> {
    // Prefer canonical `dimension.json`, falling back to legacy `meta.json`.
    for fname in ["dimension.json", "meta.json"] {
        let path = dim_dir.join(fname);
        if path.exists() {
            if let Ok(content) = fs::read_to_string(&path) {
                if let Ok(meta) = serde_json::from_str::<DimensionMetadata>(&content) {
                    return Some(meta);
                }
            }
        }
    }
    None
}

pub struct CascadeEngine {
    repo: Arc<Repository>,
}

impl CascadeEngine {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    fn build_children_map(&self) -> Result<HashMap<String, Vec<String>>, ConvergenceError> {
        let dims_dir = self.repo.dft_dir().join("dimensions");
        let mut children_map: HashMap<String, Vec<String>> = HashMap::new();

        if dims_dir.exists() {
            for entry_res in fs::read_dir(&dims_dir)? {
                let entry = entry_res?;
                let meta = fs::symlink_metadata(entry.path())?;
                if !meta.file_type().is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || validate_dimension_name(&name).is_err() {
                    continue;
                }
                if let Some(dim_meta) = read_dimension_meta(&entry.path()) {
                    if let Some(parent) = dim_meta.parent {
                        if parent != name {
                            children_map.entry(parent).or_default().push(name);
                        }
                    }
                }
            }
        }

        for children in children_map.values_mut() {
            children.sort();
            children.dedup();
        }

        Ok(children_map)
    }

    /// Resolves directed `(parent_dimension, child_dimension)` propagation edges via BFS
    /// from `source`, preserving the true fork tree structure without cross-contaminating siblings.
    fn resolve_edges(
        &self,
        source: &str,
        target: Option<&str>,
    ) -> Result<Vec<(String, String)>, ConvergenceError> {
        validate_dimension_name(source)?;
        let dims_dir = self.repo.dft_dir().join("dimensions");
        if source != "mainline" && !dims_dir.join(source).exists() {
            return Err(ConvergenceError::DimensionNotFound(source.to_string()));
        }

        if let Some(t) = target {
            validate_dimension_name(t)?;
            if t == source {
                return Err(ConvergenceError::SelfConvergence(source.to_string()));
            }
            if t != "mainline" && !dims_dir.join(t).exists() {
                return Err(ConvergenceError::DimensionNotFound(t.to_string()));
            }
            return Ok(vec![(source.to_string(), t.to_string())]);
        }

        let mut children_map = self.build_children_map()?;
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(source.to_string());

        let mut queue = VecDeque::new();
        queue.push_back(source.to_string());

        let mut edges = Vec::new();
        while let Some(curr) = queue.pop_front() {
            if let Some(children) = children_map.remove(&curr) {
                for child in children {
                    if visited.insert(child.clone()) {
                        edges.push((curr.clone(), child.clone()));
                        queue.push_back(child);
                    }
                }
            }
        }

        Ok(edges)
    }

    /// Resolves the sequence of dimensions reachable from `source` in BFS order.
    pub fn resolve_chain(
        &self,
        source: &str,
        target: Option<&str>,
    ) -> Result<Vec<String>, ConvergenceError> {
        let edges = self.resolve_edges(source, target)?;
        let mut chain = Vec::with_capacity(1 + edges.len());
        chain.push(source.to_string());
        for (_, child) in edges {
            if !chain.contains(&child) {
                chain.push(child);
            }
        }
        Ok(chain)
    }

    pub fn cascade(
        &self,
        source: &str,
        target: Option<&str>,
        abort_on_conflict: bool,
    ) -> Result<CascadeOutcome, ConvergenceError> {
        let edges = self.resolve_edges(source, target)?;
        if edges.is_empty() {
            return Ok(CascadeOutcome::Success {
                propagated_chain: vec![source.to_string()],
                steps: Vec::new(),
            });
        }

        // Acquire canonical deadlock-free locks across ALL dimensions in the cascade tree.
        let dim_mgr = DimensionManager::new(Arc::clone(&self.repo));
        let mut lock_dims = Vec::with_capacity(1 + edges.len());
        lock_dims.push(source.to_string());
        for (from_dim, to_dim) in &edges {
            lock_dims.push(from_dim.clone());
            lock_dims.push(to_dim.clone());
        }
        let _guard = MultiDimensionLockGuard::acquire_internal(&dim_mgr, lock_dims)?;

        let cas = self.repo.cas();
        let graph = StoreCommitGraph::new(cas.as_ref());

        let mut completed_chain = vec![source.to_string()];
        let mut steps = Vec::with_capacity(edges.len());
        let mut failed_nodes: HashSet<String> = HashSet::new();

        for (from_dim, to_dim) in &edges {
            // If parent failed/conflicted when `abort_on_conflict == false`, skip its entire subtree.
            if failed_nodes.contains(from_dim) {
                failed_nodes.insert(to_dim.clone());
                steps.push(CascadeStep {
                    from_dimension: from_dim.clone(),
                    to_dimension: to_dim.clone(),
                    commit_oid: None,
                    status: "Skipped".to_string(),
                });
                continue;
            }

            let from_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), from_dim)?;
            let to_repo = DimensionRepository::for_dimension(Arc::clone(&self.repo), to_dim)?;

            let from_head = match from_repo.head_commit() {
                Some(h) => h,
                None => {
                    steps.push(CascadeStep {
                        from_dimension: from_dim.clone(),
                        to_dimension: to_dim.clone(),
                        commit_oid: None,
                        status: "UpToDate".to_string(),
                    });
                    completed_chain.push(to_dim.clone());
                    continue;
                }
            };

            let to_head = to_repo.head_commit();
            let to_ws = to_repo.workdir();
            fs::create_dir_all(to_ws)?;

            if to_head.is_none() {
                let from_commit = read_commit(cas.as_ref(), &from_head)?;
                let mut index = Index::new();
                checkout_tree(cas.as_ref(), &from_commit.tree, to_ws, &mut index)?;
                to_repo.write_index(&index)?;
                update_dimension_head(&self.repo, &to_repo, to_dim, from_head)?;

                steps.push(CascadeStep {
                    from_dimension: from_dim.clone(),
                    to_dimension: to_dim.clone(),
                    commit_oid: Some(from_head),
                    status: "FastForward".to_string(),
                });
                completed_chain.push(to_dim.clone());
                continue;
            }

            let th = to_head.expect("checked is_some");
            if th == from_head || is_ancestor(&graph, &from_head, &th)? {
                steps.push(CascadeStep {
                    from_dimension: from_dim.clone(),
                    to_dimension: to_dim.clone(),
                    commit_oid: None,
                    status: "UpToDate".to_string(),
                });
                completed_chain.push(to_dim.clone());
                continue;
            }

            // Find merge base and read commits (propagating ALL errors).
            let lca = merge_base(&graph, &th, &from_head)?;
            let base_tree = match lca {
                Some(b_oid) => Some(read_commit(cas.as_ref(), &b_oid)?.tree),
                None => None,
            };

            let to_commit = read_commit(cas.as_ref(), &th)?;
            let from_commit = read_commit(cas.as_ref(), &from_head)?;

            let merge_res = merge_trees_3way(
                cas.as_ref(),
                base_tree.as_ref(),
                &to_commit.tree,
                &from_commit.tree,
                to_dim,
                from_dim,
            )?;

            if merge_res.has_conflicts() {
                let mut conflicts: Vec<String> =
                    merge_res.conflicted_files.keys().cloned().collect();
                conflicts.sort();
                if abort_on_conflict {
                    return Ok(CascadeOutcome::AbortedOnConflict {
                        at_dimension: to_dim.clone(),
                        conflicting_files: conflicts,
                        completed_chain,
                    });
                }

                // Do NOT fall through to `write_clean_tree`: record conflicted step and
                // skip descendants of `to_dim` while allowing sibling branches to proceed.
                failed_nodes.insert(to_dim.clone());
                steps.push(CascadeStep {
                    from_dimension: from_dim.clone(),
                    to_dimension: to_dim.clone(),
                    commit_oid: None,
                    status: format!("Conflict: {}", conflicts.join(", ")),
                });
                continue;
            }

            let new_tree_oid = merge_res.write_clean_tree(cas.as_ref())?;

            // Create cascade commit in CAS.
            let sig = get_signature();
            let mut parents = vec![th];
            if !parents.contains(&from_head) {
                parents.push(from_head);
            }

            let msg = format!(
                "Cascade: propagated changes from '{}' into '{}'",
                from_dim, to_dim
            );
            let commit = Commit::new(new_tree_oid, parents, sig.clone(), sig, &msg);
            let raw = RawObject::new(ObjectType::Commit, commit.serialize());
            let c_oid = cas.write_raw(&raw)?;

            // Checkout tree and write index BEFORE advancing HEAD/ref.
            let mut index = to_repo.index()?;
            checkout_tree(cas.as_ref(), &new_tree_oid, to_ws, &mut index)?;
            to_repo.write_index(&index)?;

            update_dimension_head(&self.repo, &to_repo, to_dim, c_oid)?;

            steps.push(CascadeStep {
                from_dimension: from_dim.clone(),
                to_dimension: to_dim.clone(),
                commit_oid: Some(c_oid),
                status: "Success".to_string(),
            });
            completed_chain.push(to_dim.clone());
        }

        Ok(CascadeOutcome::Success {
            propagated_chain: completed_chain,
            steps,
        })
    }
}
