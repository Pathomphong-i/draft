pub mod audit;
pub mod claim;
pub mod fence;
pub mod glob;
pub mod lock;
pub mod store;

pub use audit::{AuditReport, ClaimCollision, FenceConflict, TerritoryViolation, ViolationType};
pub use claim::{parse_ttl_string, Claim};
pub use fence::Fence;
pub use glob::{matches_glob, normalize_glob, patterns_overlap};
pub use lock::{TerritoryLockGuard, TerritoryLockInfo};
pub use store::TerritoryStore;

use crate::error::AwarenessError;
use chrono::Utc;
use std::path::{Path, PathBuf};

pub struct TerritoryManager {
    dft_dir: PathBuf,
    store: TerritoryStore,
}

impl TerritoryManager {
    pub fn new(dft_dir: &Path) -> Self {
        let territory_dir = dft_dir.join("territory");
        Self {
            dft_dir: dft_dir.to_path_buf(),
            store: TerritoryStore::new(&territory_dir),
        }
    }

    pub fn store(&self) -> &TerritoryStore {
        &self.store
    }

    /// Primary entry point for registering a territory claim.
    pub fn claim(
        &self,
        path_glob: &str,
        dimension: &str,
        agent_id: Option<&str>,
        ttl_seconds: Option<u64>,
        exclusive: bool,
    ) -> Result<Claim, AwarenessError> {
        let _guard = self.store.lock(agent_id, &format!("claim:{}", path_glob))?;

        let now = Utc::now();
        let claims = self.store.load_all_claims()?;
        let mut stale_overlapping_ids: Vec<String> = Vec::new();

        for existing in &claims {
            if !existing.is_active(now) {
                // Prune expired claims overlapping the requested glob so stale records don't linger
                if patterns_overlap(&existing.path_glob, path_glob) {
                    stale_overlapping_ids.push(existing.id.clone());
                }
                continue;
            }

            // Skip self-conflict for same (dimension, agent_id), matching audit.rs
            if existing.dimension == dimension && existing.agent_id.as_deref() == agent_id {
                continue;
            }

            if patterns_overlap(&existing.path_glob, path_glob) && (exclusive || existing.exclusive)
            {
                return Err(AwarenessError::TerritoryConflict(format!(
                    "Path '{}' conflicts with active claim '{}' held by dimension '{}' (agent: {:?})",
                    path_glob, existing.id, existing.dimension, existing.agent_id
                )));
            }
        }

        if !stale_overlapping_ids.is_empty() {
            let _ = self.store.delete_claims_batch(&stale_overlapping_ids)?;
        }

        let new_claim = Claim::new(
            path_glob.to_string(),
            dimension.to_string(),
            agent_id.map(|s| s.to_string()),
            ttl_seconds,
            exclusive,
        );

        self.store.save_claim(&new_claim)?;
        Ok(new_claim)
    }

    /// Releases claims matching a path or glob.
    pub fn yield_path(
        &self,
        path_glob: &str,
        agent_id: Option<&str>,
        dimension: Option<&str>,
    ) -> Result<Vec<Claim>, AwarenessError> {
        let _guard = self.store.lock(agent_id, &format!("yield:{}", path_glob))?;
        let claims = self.store.load_all_claims()?;
        let mut released = Vec::new();
        let mut to_delete = Vec::new();

        for claim in claims {
            let matches_path = claim.path_glob == path_glob
                || matches_glob(&claim.path_glob, path_glob)
                || matches_glob(path_glob, &claim.path_glob);

            if matches_path {
                if let Some(ag) = agent_id {
                    if claim.agent_id.as_deref() != Some(ag) {
                        continue;
                    }
                }
                if let Some(dim) = dimension {
                    if claim.dimension != dim {
                        continue;
                    }
                }
                to_delete.push(claim.id.clone());
                released.push(claim);
            }
        }

        if !to_delete.is_empty() {
            self.store.delete_claims_batch(&to_delete)?;
        }

        Ok(released)
    }

    /// Releases all claims for an agent.
    pub fn yield_agent(
        &self,
        agent_id: &str,
        dimension: Option<&str>,
    ) -> Result<Vec<Claim>, AwarenessError> {
        let _guard = self.store.lock(Some(agent_id), "yield_agent")?;
        let claims = self.store.load_all_claims()?;
        let mut released = Vec::new();
        let mut to_delete = Vec::new();

        for claim in claims {
            if claim.agent_id.as_deref() == Some(agent_id) {
                if let Some(dim) = dimension {
                    if claim.dimension != dim {
                        continue;
                    }
                }
                to_delete.push(claim.id.clone());
                released.push(claim);
            }
        }

        if !to_delete.is_empty() {
            self.store.delete_claims_batch(&to_delete)?;
        }

        Ok(released)
    }

    /// Releases all claims in one batch.
    pub fn yield_all(&self) -> Result<Vec<Claim>, AwarenessError> {
        let _guard = self.store.lock(None, "yield_all")?;
        let claims = self.store.load_all_claims()?;
        if !claims.is_empty() {
            let ids: Vec<&str> = claims.iter().map(|c| c.id.as_str()).collect();
            self.store.delete_claims_batch(&ids)?;
        }
        Ok(claims)
    }

    /// Creates an exclusionary write barrier (fence).
    pub fn fence(
        &self,
        path_glob: &str,
        owner_dimension: Option<&str>,
        agent_id: Option<&str>,
        hard: bool,
        ttl_seconds: Option<u64>,
        reason: Option<&str>,
    ) -> Result<Fence, AwarenessError> {
        let _guard = self.store.lock(agent_id, &format!("fence:{}", path_glob))?;
        let now = Utc::now();
        let existing = self.store.load_all_fences()?;
        let norm_target = normalize_glob(path_glob);
        let stale_ids: Vec<String> = existing
            .into_iter()
            .filter(|f| !f.is_active(now) && normalize_glob(&f.path_glob) == norm_target)
            .map(|f| f.id)
            .collect();
        if !stale_ids.is_empty() {
            let _ = self.store.delete_fences_batch(&stale_ids)?;
        }

        let new_fence = Fence::new(
            path_glob.to_string(),
            owner_dimension.map(|s| s.to_string()),
            agent_id.map(|s| s.to_string()),
            hard,
            ttl_seconds,
            reason.map(|s| s.to_string()),
        );
        self.store.save_fence(&new_fence)?;
        Ok(new_fence)
    }

    /// Removes all fences matching `path_glob` in one batch (refreshing cache once)
    /// and returns the first removed fence if any existed.
    pub fn unfence(&self, path_glob: &str) -> Result<Option<Fence>, AwarenessError> {
        let removed = self.unfence_by_owner(path_glob, None)?;
        Ok(removed.into_iter().next())
    }

    /// Removes all fences matching `path_glob` (and optionally `owner_dimension`) in one batch,
    /// refreshing the fences cache once.
    pub fn unfence_by_owner(
        &self,
        path_glob: &str,
        owner_dimension: Option<&str>,
    ) -> Result<Vec<Fence>, AwarenessError> {
        let _guard = self.store.lock(None, &format!("unfence:{}", path_glob))?;
        let fences = self.store.load_all_fences()?;
        let norm_target = normalize_glob(path_glob);

        let mut removed = Vec::new();
        let mut to_delete = Vec::new();

        for fence in fences {
            let glob_matches =
                fence.path_glob == path_glob || normalize_glob(&fence.path_glob) == norm_target;
            if !glob_matches {
                continue;
            }
            if let Some(owner) = owner_dimension {
                if fence.owner_dimension.as_deref() != Some(owner) {
                    continue;
                }
            }
            to_delete.push(fence.id.clone());
            removed.push(fence);
        }

        if !to_delete.is_empty() {
            self.store.delete_fences_batch(&to_delete)?;
        }

        Ok(removed)
    }

    /// Lists active claims.
    pub fn list_claims(&self) -> Result<Vec<Claim>, AwarenessError> {
        let now = Utc::now();
        let claims = self.store.load_all_claims()?;
        Ok(claims.into_iter().filter(|c| c.is_active(now)).collect())
    }

    /// Lists active fences.
    pub fn list_fences(&self) -> Result<Vec<Fence>, AwarenessError> {
        let now = Utc::now();
        let fences = self.store.load_all_fences()?;
        Ok(fences.into_iter().filter(|f| f.is_active(now)).collect())
    }

    /// Runs forensic audit over claims, fences, and workspaces.
    pub fn audit(&self, fix: bool) -> Result<AuditReport, AwarenessError> {
        let engine = audit::AuditEngine::new(&self.store, &self.dft_dir);
        engine.audit(fix)
    }

    /// Checks if staging the given paths is allowed.
    ///
    /// Lexically normalizes all paths and rejects escaping `..` traversals or NUL bytes
    /// before checking against active hard fences.
    pub fn check_stage_allowed(
        &self,
        dimension: &str,
        paths: &[&Path],
    ) -> Result<(), AwarenessError> {
        let fences = self.list_fences()?;
        for path in paths {
            let raw = path.to_string_lossy();
            let path_str = glob::normalize_worktree_path(&raw).map_err(|reason| {
                AwarenessError::General(format!(
                    "Operation blocked by territory fence policy: unsafe path '{}': {}",
                    raw, reason
                ))
            })?;
            for fence in &fences {
                if fence.hard && fence.is_violated_by(&path_str, dimension) {
                    return Err(AwarenessError::General(format!(
                        "Operation blocked by territory fence: FENCE on '{}'",
                        path_str
                    )));
                }
            }
        }
        Ok(())
    }

    /// Checks if committing the given staged paths is allowed.
    pub fn check_commit_allowed(
        &self,
        dimension: &str,
        paths: &[&Path],
    ) -> Result<(), AwarenessError> {
        self.check_stage_allowed(dimension, paths)
    }
}
