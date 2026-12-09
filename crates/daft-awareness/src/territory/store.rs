use crate::error::AwarenessError;
use crate::territory::claim::Claim;
use crate::territory::fence::Fence;
use crate::territory::lock::TerritoryLockGuard;
use daft_core::validate_safe_identifier;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::NamedTempFile;

pub struct TerritoryStore {
    territory_dir: PathBuf,
    claims_dir: PathBuf,
    fences_dir: PathBuf,
}

impl TerritoryStore {
    pub fn new(territory_dir: &Path) -> Self {
        let claims_dir = territory_dir.join("claims");
        let fences_dir = territory_dir.join("fences");
        Self {
            territory_dir: territory_dir.to_path_buf(),
            claims_dir,
            fences_dir,
        }
    }

    pub fn territory_dir(&self) -> &Path {
        &self.territory_dir
    }

    pub fn lock(
        &self,
        agent_id: Option<&str>,
        op: &str,
    ) -> Result<TerritoryLockGuard, AwarenessError> {
        TerritoryLockGuard::acquire(&self.territory_dir, agent_id, op, Duration::from_secs(5))
    }

    fn init_dirs(&self) -> Result<(), AwarenessError> {
        fs::create_dir_all(&self.claims_dir)?;
        fs::create_dir_all(&self.fences_dir)?;
        Ok(())
    }

    fn atomic_write_json(dir: &Path, target_path: &Path, json: &str) -> Result<(), AwarenessError> {
        fs::create_dir_all(dir)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(json.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(target_path)
            .map_err(|e| AwarenessError::Io(e.error))?;
        Ok(())
    }

    pub fn save_claim(&self, claim: &Claim) -> Result<(), AwarenessError> {
        validate_safe_identifier(&claim.id)?;
        self.init_dirs()?;
        let target_path = self.claims_dir.join(format!("{}.json", claim.id));
        let json = serde_json::to_string_pretty(claim)?;
        Self::atomic_write_json(&self.claims_dir, &target_path, &json)?;
        self.refresh_claims_cache()?;
        Ok(())
    }

    pub fn delete_claim(&self, claim_id: &str) -> Result<bool, AwarenessError> {
        validate_safe_identifier(claim_id)?;
        let path = self.claims_dir.join(format!("{}.json", claim_id));
        match fs::remove_file(&path) {
            Ok(()) => {
                self.refresh_claims_cache()?;
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(AwarenessError::Io(e)),
        }
    }

    /// Deletes multiple claims in a single batch and refreshes `claims.json` once.
    pub fn delete_claims_batch<S: AsRef<str>>(
        &self,
        claim_ids: &[S],
    ) -> Result<Vec<String>, AwarenessError> {
        // Validate all IDs up front before mutating disk state
        for id in claim_ids {
            validate_safe_identifier(id.as_ref())?;
        }

        let mut removed = Vec::new();
        for id in claim_ids {
            let id_str = id.as_ref();
            let path = self.claims_dir.join(format!("{}.json", id_str));
            match fs::remove_file(&path) {
                Ok(()) => removed.push(id_str.to_string()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(AwarenessError::Io(e)),
            }
        }

        if !removed.is_empty() {
            self.refresh_claims_cache()?;
        }

        Ok(removed)
    }

    pub fn load_all_claims(&self) -> Result<Vec<Claim>, AwarenessError> {
        let mut claims = Vec::new();
        if !self.claims_dir.exists() {
            return Ok(claims);
        }
        for entry in fs::read_dir(&self.claims_dir)?.flatten() {
            let p = entry.path();
            if p.extension().map(|e| e == "json").unwrap_or(false) {
                // Skip symlinks and non-regular files
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if !meta.file_type().is_file() {
                    continue;
                }
                let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if validate_safe_identifier(stem).is_err() {
                    continue;
                }
                if let Ok(content) = fs::read_to_string(&p) {
                    if let Ok(c) = serde_json::from_str::<Claim>(&content) {
                        if c.id == stem {
                            claims.push(c);
                        }
                    }
                }
            }
        }
        claims.sort_by_key(|a| a.created_at);
        Ok(claims)
    }

    pub fn refresh_claims_cache(&self) -> Result<(), AwarenessError> {
        let claims = self.load_all_claims()?;
        let cache_path = self.territory_dir.join("claims.json");
        let json = serde_json::to_string_pretty(&claims)?;
        Self::atomic_write_json(&self.territory_dir, &cache_path, &json)
    }

    pub fn save_fence(&self, fence: &Fence) -> Result<(), AwarenessError> {
        validate_safe_identifier(&fence.id)?;
        self.init_dirs()?;
        let target_path = self.fences_dir.join(format!("{}.json", fence.id));
        let json = serde_json::to_string_pretty(fence)?;
        Self::atomic_write_json(&self.fences_dir, &target_path, &json)?;
        self.refresh_fences_cache()?;
        Ok(())
    }

    pub fn delete_fence(&self, fence_id: &str) -> Result<bool, AwarenessError> {
        validate_safe_identifier(fence_id)?;
        let path = self.fences_dir.join(format!("{}.json", fence_id));
        match fs::remove_file(&path) {
            Ok(()) => {
                self.refresh_fences_cache()?;
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(AwarenessError::Io(e)),
        }
    }

    /// Deletes multiple fences in a single batch and refreshes `fences.json` once.
    pub fn delete_fences_batch<S: AsRef<str>>(
        &self,
        fence_ids: &[S],
    ) -> Result<Vec<String>, AwarenessError> {
        for id in fence_ids {
            validate_safe_identifier(id.as_ref())?;
        }

        let mut removed = Vec::new();
        for id in fence_ids {
            let id_str = id.as_ref();
            let path = self.fences_dir.join(format!("{}.json", id_str));
            match fs::remove_file(&path) {
                Ok(()) => removed.push(id_str.to_string()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(AwarenessError::Io(e)),
            }
        }

        if !removed.is_empty() {
            self.refresh_fences_cache()?;
        }

        Ok(removed)
    }

    pub fn load_all_fences(&self) -> Result<Vec<Fence>, AwarenessError> {
        let mut fences = Vec::new();
        if !self.fences_dir.exists() {
            return Ok(fences);
        }
        for entry in fs::read_dir(&self.fences_dir)?.flatten() {
            let p = entry.path();
            if p.extension().map(|e| e == "json").unwrap_or(false) {
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if !meta.file_type().is_file() {
                    continue;
                }
                let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if validate_safe_identifier(stem).is_err() {
                    continue;
                }
                if let Ok(content) = fs::read_to_string(&p) {
                    if let Ok(f) = serde_json::from_str::<Fence>(&content) {
                        if f.id == stem {
                            fences.push(f);
                        }
                    }
                }
            }
        }
        fences.sort_by_key(|a| a.created_at);
        Ok(fences)
    }

    pub fn refresh_fences_cache(&self) -> Result<(), AwarenessError> {
        let fences = self.load_all_fences()?;
        let cache_path = self.territory_dir.join("fences.json");
        let json = serde_json::to_string_pretty(&fences)?;
        Self::atomic_write_json(&self.territory_dir, &cache_path, &json)
    }
}
