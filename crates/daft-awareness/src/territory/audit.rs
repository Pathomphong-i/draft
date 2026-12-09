use crate::error::AwarenessError;
use crate::fs_util::{is_regular_file_modified, metadata_mtime};
use crate::territory::claim::Claim;
use crate::territory::glob::{matches_glob, patterns_overlap};
use crate::territory::store::TerritoryStore;
use chrono::Utc;
use daft_core::cas::ObjectId;
use daft_core::diff::tree::flatten_tree;
use daft_core::graph::{all_merge_bases, StoreCommitGraph};
use daft_core::index::{IndexEntry, Stage};
use daft_core::object::{Commit, FileMode};
use daft_core::Repository;
use daft_dimension::DimensionRepository;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimCollision {
    pub path_glob_a: String,
    pub claim_id_a: String,
    pub agent_a: Option<String>,
    pub dimension_a: String,
    pub path_glob_b: String,
    pub claim_id_b: String,
    pub agent_b: Option<String>,
    pub dimension_b: String,
    pub is_exclusive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FenceConflict {
    pub fence_path: String,
    pub fence_owner: Option<String>,
    pub claim_path: String,
    pub claim_owner_dim: String,
    pub claim_agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ViolationType {
    FenceBreach,
    ClaimBreach,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerritoryViolation {
    pub file_path: String,
    pub dimension: String,
    pub violation_type: ViolationType,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditReport {
    pub total_claims: usize,
    pub active_claims: usize,
    pub expired_claims: Vec<Claim>,
    pub total_fences: usize,
    pub collisions: Vec<ClaimCollision>,
    pub fence_conflicts: Vec<FenceConflict>,
    pub violations: Vec<TerritoryViolation>,
    pub fixed_pruned_claims: Vec<String>,
}

impl AuditReport {
    pub fn is_clean(&self) -> bool {
        self.collisions.is_empty()
            && self.fence_conflicts.is_empty()
            && self.violations.is_empty()
            && self.expired_claims.is_empty()
    }
}

pub struct AuditEngine<'a> {
    store: &'a TerritoryStore,
    dft_dir: &'a Path,
}

impl<'a> AuditEngine<'a> {
    pub fn new(store: &'a TerritoryStore, dft_dir: &'a Path) -> Self {
        Self { store, dft_dir }
    }

    fn load_commit_tree(
        repo: &Repository,
        commit_oid: &ObjectId,
    ) -> BTreeMap<String, (FileMode, ObjectId)> {
        let mut tree_files = BTreeMap::new();
        if let Ok(raw) = repo.cas().read_raw(commit_oid) {
            if let Ok(commit) = Commit::deserialize(&raw.data) {
                let _ = flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut tree_files);
            }
        }
        tree_files
    }

    /// Collects all files that are dirty (staged, unstaged, untracked) or committed-diverged
    /// from the dimension's base/mainline commit, avoiding false positives on untouched baseline files.
    fn collect_touched_files_for_dimension(
        repo: &Arc<Repository>,
        dim_name: &str,
        mainline_head: Option<ObjectId>,
    ) -> BTreeSet<String> {
        let mut touched = BTreeSet::new();
        let Ok(dim_repo) = DimensionRepository::for_dimension(Arc::clone(repo), dim_name) else {
            return touched;
        };

        let dim_head = dim_repo.head_commit();
        let head_files = dim_head
            .as_ref()
            .map(|oid| Self::load_commit_tree(repo.as_ref(), oid))
            .unwrap_or_default();

        // 1. Committed divergence from base/mainline (for non-mainline dimensions)
        if dim_name != "mainline" {
            if let Some(dh) = dim_head {
                if mainline_head != Some(dh) {
                    let base_oid = match mainline_head {
                        Some(mh) => {
                            let graph = StoreCommitGraph::new(repo.cas().as_ref());
                            all_merge_bases(&graph, &dh, &mh)
                                .ok()
                                .and_then(|v| v.into_iter().next())
                        }
                        None => None,
                    }
                    .or_else(|| {
                        let meta_path = repo
                            .dft_dir()
                            .join("dimensions")
                            .join(dim_name)
                            .join("dimension.json");
                        fs::read_to_string(meta_path)
                            .ok()
                            .and_then(|s| {
                                serde_json::from_str::<daft_dimension::DimensionMetadata>(&s).ok()
                            })
                            .and_then(|m| m.head_commit)
                    });

                    if base_oid != Some(dh) {
                        let base_files = base_oid
                            .as_ref()
                            .map(|oid| Self::load_commit_tree(repo.as_ref(), oid))
                            .unwrap_or_default();

                        for (path, (_, oid)) in &head_files {
                            if base_files.get(path).map(|(_, boid)| boid) != Some(oid) {
                                touched.insert(path.clone());
                            }
                        }
                        for path in base_files.keys() {
                            if !head_files.contains_key(path) {
                                touched.insert(path.clone());
                            }
                        }
                    }
                }
            }
        }

        // 2. Staged changes: index vs HEAD tree
        let index_exists = dim_repo.index_path().exists();
        let index_file_mtime = fs::metadata(dim_repo.index_path())
            .ok()
            .map(|m| metadata_mtime(&m));
        let index = dim_repo.index().unwrap_or_default();
        let mut index_map: HashMap<&str, &IndexEntry> =
            HashMap::with_capacity(index.entries().len());

        for entry in index.entries() {
            if entry.stage() != Stage::Normal {
                touched.insert(entry.path.clone());
                continue;
            }
            index_map.insert(entry.path.as_str(), entry);

            let is_staged_dirty = match head_files.get(&entry.path) {
                Some((_, head_oid)) => entry.oid != *head_oid,
                None => true,
            };
            if is_staged_dirty {
                touched.insert(entry.path.clone());
            }
        }

        if index_exists {
            for path in head_files.keys() {
                if !index_map.contains_key(path.as_str()) {
                    touched.insert(path.clone());
                }
            }
        }

        // 3. Unstaged modifications, unstaged deletions, and untracked files in workspace
        let workdir = dim_repo.workdir();
        if workdir != repo.dft_dir() && workdir.exists() {
            let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(workdir);
            for entry in WalkDir::new(workdir)
                .into_iter()
                .filter_entry(|e| !ignore.should_prune_entry(e, workdir))
                .filter_map(|e| e.ok())
            {
                if entry.file_type().is_file() {
                    if let Ok(rel) = entry.path().strip_prefix(workdir) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if ignore.is_ignored(&rel_str, false) {
                            continue;
                        }
                        if let Some(idx_entry) = index_map.get(rel_str.as_str()) {
                            if let Ok(meta) = entry.metadata() {
                                if is_regular_file_modified(
                                    entry.path(),
                                    &meta,
                                    idx_entry,
                                    index_file_mtime,
                                )
                                .unwrap_or(false)
                                {
                                    touched.insert(rel_str);
                                }
                            }
                        } else {
                            // Untracked file
                            touched.insert(rel_str);
                        }
                    }
                }
            }

            // Unstaged deletions
            for &path in index_map.keys() {
                if fs::symlink_metadata(workdir.join(path)).is_err() {
                    touched.insert(path.to_string());
                }
            }
        }

        touched
    }

    fn discover_dimension_names(&self) -> Vec<String> {
        let mut names = vec!["mainline".to_string()];
        let dims_dir = self.dft_dir.join("dimensions");
        if let Ok(entries) = fs::read_dir(&dims_dir) {
            for e in entries.flatten() {
                if e.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name == "mainline"
                        || name.starts_with('.')
                        || daft_dimension::validate_dimension_name(&name).is_err()
                    {
                        continue;
                    }
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
        }
        names.sort();
        names
    }

    fn read_current_dimension_fallback(&self) -> String {
        let file = self.dft_dir.join("current_dimension");
        if let Ok(c) = fs::read_to_string(file) {
            let trimmed = c.trim();
            if !trimmed.is_empty() && daft_dimension::validate_dimension_name(trimmed).is_ok() {
                return trimmed.to_string();
            }
        }
        "mainline".to_string()
    }

    pub fn audit(&self, fix: bool) -> Result<AuditReport, AwarenessError> {
        let _guard = if fix {
            Some(self.store.lock(None, "audit:fix")?)
        } else {
            None
        };

        let now = Utc::now();
        let claims = self.store.load_all_claims()?;
        let fences = self.store.load_all_fences()?;

        let mut active_claims = Vec::new();
        let mut expired_claims = Vec::new();
        for c in claims {
            if c.is_active(now) {
                active_claims.push(c);
            } else {
                expired_claims.push(c);
            }
        }

        let mut active_fences = Vec::new();
        let mut expired_fences = Vec::new();
        for f in fences {
            if f.is_active(now) {
                active_fences.push(f);
            } else {
                expired_fences.push(f);
            }
        }

        // Auto-fix pruning in batch (single cache refresh for claims and single for fences)
        let mut fixed_pruned_claims = Vec::new();
        if fix {
            if !expired_claims.is_empty() {
                let expired_claim_ids: Vec<&str> =
                    expired_claims.iter().map(|c| c.id.as_str()).collect();
                fixed_pruned_claims = self.store.delete_claims_batch(&expired_claim_ids)?;
            }
            if !expired_fences.is_empty() {
                let expired_fence_ids: Vec<&str> =
                    expired_fences.iter().map(|f| f.id.as_str()).collect();
                let _ = self.store.delete_fences_batch(&expired_fence_ids)?;
            }
        }

        // Detect claim collisions
        let mut collisions = Vec::new();
        for i in 0..active_claims.len() {
            for j in (i + 1)..active_claims.len() {
                let ca = &active_claims[i];
                let cb = &active_claims[j];

                if ca.dimension == cb.dimension && ca.agent_id == cb.agent_id {
                    continue;
                }

                if patterns_overlap(&ca.path_glob, &cb.path_glob) && (ca.exclusive || cb.exclusive)
                {
                    collisions.push(ClaimCollision {
                        path_glob_a: ca.path_glob.clone(),
                        claim_id_a: ca.id.clone(),
                        agent_a: ca.agent_id.clone(),
                        dimension_a: ca.dimension.clone(),
                        path_glob_b: cb.path_glob.clone(),
                        claim_id_b: cb.id.clone(),
                        agent_b: cb.agent_id.clone(),
                        dimension_b: cb.dimension.clone(),
                        is_exclusive: true,
                    });
                }
            }
        }

        // Detect fence vs claim conflicts (including global ownerless fences)
        let mut fence_conflicts = Vec::new();
        for fence in &active_fences {
            for claim in &active_claims {
                if patterns_overlap(&fence.path_glob, &claim.path_glob) {
                    let is_owner = fence
                        .owner_dimension
                        .as_deref()
                        .map(|owner| owner == claim.dimension)
                        .unwrap_or(false);
                    if !is_owner {
                        fence_conflicts.push(FenceConflict {
                            fence_path: fence.path_glob.clone(),
                            fence_owner: fence.owner_dimension.clone(),
                            claim_path: claim.path_glob.clone(),
                            claim_owner_dim: claim.dimension.clone(),
                            claim_agent: claim.agent_id.clone(),
                        });
                    }
                }
            }
        }

        // Detect cross-dimension workspace violations on dirty or diverged files
        let mut violations = Vec::new();
        let has_active_guards =
            active_fences.iter().any(|f| f.hard) || active_claims.iter().any(|c| c.exclusive);

        if has_active_guards {
            let dim_names = self.discover_dimension_names();

            if let Ok(repo) = Repository::open(self.dft_dir) {
                let repo = Arc::new(repo);
                let mainline_head =
                    DimensionRepository::for_dimension(Arc::clone(&repo), "mainline")
                        .ok()
                        .and_then(|dr| dr.head_commit());

                for dim_name in dim_names {
                    let touched_files =
                        Self::collect_touched_files_for_dimension(&repo, &dim_name, mainline_head);
                    for rel_str in touched_files {
                        self.check_path_violations(
                            &rel_str,
                            &dim_name,
                            &active_fences,
                            &active_claims,
                            &mut violations,
                        );
                    }
                }
            } else {
                // Fallback for synthetic `.dft` directories without initialized repo metadata
                let current_dim = self.read_current_dimension_fallback();
                let is_dot_dft = self
                    .dft_dir
                    .file_name()
                    .map(|n| n == ".dft" || n == ".draft")
                    .unwrap_or(false);
                let root_workdir = if is_dot_dft {
                    self.dft_dir.parent().map(|p| p.to_path_buf())
                } else {
                    None
                };

                for dim_name in dim_names {
                    let ws_path = if dim_name == current_dim {
                        match root_workdir.as_ref() {
                            Some(p) => p.clone(),
                            None => continue,
                        }
                    } else {
                        self.dft_dir
                            .join("dimensions")
                            .join(&dim_name)
                            .join("workspace")
                    };

                    if ws_path == self.dft_dir || !ws_path.exists() {
                        continue;
                    }

                    let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(&ws_path);
                    for entry in WalkDir::new(&ws_path)
                        .into_iter()
                        .filter_entry(|e| !ignore.should_prune_entry(e, &ws_path))
                        .filter_map(|e| e.ok())
                    {
                        if entry.file_type().is_file() {
                            if let Ok(rel) = entry.path().strip_prefix(&ws_path) {
                                let rel_str = rel.to_string_lossy().replace('\\', "/");
                                if ignore.is_ignored(&rel_str, false) {
                                    continue;
                                }
                                self.check_path_violations(
                                    &rel_str,
                                    &dim_name,
                                    &active_fences,
                                    &active_claims,
                                    &mut violations,
                                );
                            }
                        }
                    }
                }
            }
        }

        let total_claims = active_claims.len() + expired_claims.len();
        let total_fences = active_fences.len() + expired_fences.len();
        let active_count = active_claims.len();

        Ok(AuditReport {
            total_claims,
            active_claims: active_count,
            expired_claims,
            total_fences,
            collisions,
            fence_conflicts,
            violations,
            fixed_pruned_claims,
        })
    }

    fn check_path_violations(
        &self,
        rel_str: &str,
        dim_name: &str,
        active_fences: &[crate::territory::fence::Fence],
        active_claims: &[Claim],
        violations: &mut Vec<TerritoryViolation>,
    ) {
        for fence in active_fences {
            if fence.hard && fence.is_violated_by(rel_str, dim_name) {
                violations.push(TerritoryViolation {
                    file_path: rel_str.to_string(),
                    dimension: dim_name.to_string(),
                    violation_type: ViolationType::FenceBreach,
                    message: format!(
                        "File '{}' violates hard fence '{}'",
                        rel_str, fence.path_glob
                    ),
                });
            }
        }

        for claim in active_claims {
            if claim.exclusive
                && claim.dimension != dim_name
                && matches_glob(&claim.path_glob, rel_str)
            {
                violations.push(TerritoryViolation {
                    file_path: rel_str.to_string(),
                    dimension: dim_name.to_string(),
                    violation_type: ViolationType::ClaimBreach,
                    message: format!(
                        "File '{}' modified in dimension '{}' violates exclusive claim by '{}'",
                        rel_str, dim_name, claim.dimension
                    ),
                });
            }
        }
    }
}
