use crate::error::SyncError;
use crate::io_util::{atomic_write_bytes, FileLockGuard};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const TOMBSTONE_RETENTION_DAYS: i64 = 30;
const MAX_RETAINED_TOMBSTONES: usize = 10_000;
const MAX_RETAINED_CONFLICTS: usize = 10_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileProvenance {
    pub path: String,
    pub content_hash: String,
    pub origin_dim: String,
    pub session_id: String,
    pub propagated_at: DateTime<Utc>,
    #[serde(default)]
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictState {
    pub dim_a: String,
    pub dim_b: String,
    pub path: String,
    pub hash_a: String,
    pub hash_b: String,
    pub recorded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProvenanceStore {
    pub entries: HashMap<String, FileProvenance>,
    /// Maps SHA-256 content hash -> CAS blob OID hex for true 3-way merge bases.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub cas_blobs: HashMap<String, String>,
    /// Tracks unresolved conflict pairs `(dim_a, dim_b, rel_path)` so repeated sync passes
    /// never recursively re-merge conflict markers or trigger exponential blowup.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub conflicts: HashMap<String, ConflictState>,
}

impl ProvenanceStore {
    fn entry_key(dim: &str, rel_path: &str) -> String {
        format!("{}:{}", dim, rel_path)
    }

    fn canonical_conflict_key(dim1: &str, dim2: &str, rel_path: &str) -> (String, String, String) {
        if dim1 <= dim2 {
            (
                dim1.to_string(),
                dim2.to_string(),
                format!("{}<->{}::{}", dim1, dim2, rel_path),
            )
        } else {
            (
                dim2.to_string(),
                dim1.to_string(),
                format!("{}<->{}::{}", dim2, dim1, rel_path),
            )
        }
    }

    pub fn get_last_synced_hash(&self, dim: &str, rel_path: &str) -> Option<&str> {
        let key = Self::entry_key(dim, rel_path);
        self.entries.get(&key).and_then(|p| {
            if p.deleted {
                None
            } else {
                Some(p.content_hash.as_str())
            }
        })
    }

    pub fn get_cas_blob_oid(&self, content_hash: &str) -> Option<&str> {
        self.cas_blobs.get(content_hash).map(String::as_str)
    }

    /// Checks whether propagating from `source_dim` to `target_dim` is an echo or no-op.
    ///
    /// Always returns `false` when `target_hash` is `None` so missing targets are properly
    /// evaluated for creation or deletion propagation.
    pub fn is_echo(
        &self,
        rel_path: &str,
        source_hash: &str,
        target_hash: Option<&str>,
        source_dim: &str,
        target_dim: &str,
    ) -> bool {
        let Some(th) = target_hash else {
            return false;
        };

        // Tier 1: Identical content hash between source and target means no propagation needed.
        if th == source_hash {
            return true;
        }

        // Tier 2: Check provenance registry.
        let target_key = Self::entry_key(target_dim, rel_path);
        if let Some(prov) = self.entries.get(&target_key) {
            // Target already received this exact content from source_dim (and may have local edits).
            if !prov.deleted && prov.content_hash == source_hash && prov.origin_dim == source_dim {
                return true;
            }
        }

        // If source_dim still has the exact content last synced with target_dim (source did NOT
        // modify the file) while target_dim moved ahead, do not bounce stale source back onto target.
        let source_key = Self::entry_key(source_dim, rel_path);
        if let (Some(source_prov), Some(target_prov)) =
            (self.entries.get(&source_key), self.entries.get(&target_key))
        {
            if !source_prov.deleted
                && !target_prov.deleted
                && source_prov.content_hash == source_hash
                && target_prov.content_hash == source_hash
                && th != source_hash
            {
                return true;
            }
        }

        false
    }

    pub fn is_unresolved_conflict(
        &self,
        source_dim: &str,
        target_dim: &str,
        rel_path: &str,
        source_hash: &str,
        target_hash: &str,
    ) -> bool {
        let (dim_a, _, key) = Self::canonical_conflict_key(source_dim, target_dim, rel_path);
        let Some(state) = self.conflicts.get(&key) else {
            return false;
        };
        if source_dim == dim_a {
            state.hash_a == source_hash && state.hash_b == target_hash
        } else {
            state.hash_b == source_hash && state.hash_a == target_hash
        }
    }

    /// Returns `true` if `source_dim` has changed away from its recorded conflicted hash while
    /// `target_dim` remains unchanged at its recorded conflicted hash (meaning the user resolved
    /// the conflict in `source_dim`).
    pub fn was_conflict_resolved_by_source(
        &self,
        source_dim: &str,
        target_dim: &str,
        rel_path: &str,
        source_hash: &str,
        target_hash: &str,
    ) -> bool {
        let (dim_a, _, key) = Self::canonical_conflict_key(source_dim, target_dim, rel_path);
        let Some(state) = self.conflicts.get(&key) else {
            return false;
        };
        if source_dim == dim_a {
            state.hash_a != source_hash && state.hash_b == target_hash
        } else {
            state.hash_b != source_hash && state.hash_a == target_hash
        }
    }

    pub fn record_conflict(
        &mut self,
        source_dim: &str,
        target_dim: &str,
        rel_path: &str,
        source_hash: &str,
        target_hash: &str,
    ) {
        let (dim_a, dim_b, key) = Self::canonical_conflict_key(source_dim, target_dim, rel_path);
        let (hash_a, hash_b) = if source_dim == dim_a {
            (source_hash.to_string(), target_hash.to_string())
        } else {
            (target_hash.to_string(), source_hash.to_string())
        };
        self.conflicts.insert(
            key,
            ConflictState {
                dim_a,
                dim_b,
                path: rel_path.to_string(),
                hash_a,
                hash_b,
                recorded_at: Utc::now(),
            },
        );
    }

    pub fn clear_conflict(&mut self, dim1: &str, dim2: &str, rel_path: &str) {
        let (_, _, key) = Self::canonical_conflict_key(dim1, dim2, rel_path);
        self.conflicts.remove(&key);
    }

    pub fn record_sync_with_blob(
        &mut self,
        rel_path: &str,
        content_hash: &str,
        cas_blob_oid: Option<&str>,
        origin_dim: &str,
        target_dim: &str,
        session_id: &str,
    ) {
        let now = Utc::now();

        self.entries.insert(
            Self::entry_key(target_dim, rel_path),
            FileProvenance {
                path: rel_path.to_string(),
                content_hash: content_hash.to_string(),
                origin_dim: origin_dim.to_string(),
                session_id: session_id.to_string(),
                propagated_at: now,
                deleted: false,
            },
        );

        self.entries.insert(
            Self::entry_key(origin_dim, rel_path),
            FileProvenance {
                path: rel_path.to_string(),
                content_hash: content_hash.to_string(),
                origin_dim: origin_dim.to_string(),
                session_id: session_id.to_string(),
                propagated_at: now,
                deleted: false,
            },
        );

        if let Some(blob_oid) = cas_blob_oid {
            self.cas_blobs
                .insert(content_hash.to_string(), blob_oid.to_string());
        }

        self.clear_conflict(origin_dim, target_dim, rel_path);
    }

    pub fn record_deletion(&mut self, rel_path: &str, dim1: &str, dim2: &str, session_id: &str) {
        let now = Utc::now();
        for dim in [dim1, dim2] {
            self.entries.insert(
                Self::entry_key(dim, rel_path),
                FileProvenance {
                    path: rel_path.to_string(),
                    content_hash: String::new(),
                    origin_dim: dim.to_string(),
                    session_id: session_id.to_string(),
                    propagated_at: now,
                    deleted: true,
                },
            );
        }
        self.clear_conflict(dim1, dim2, rel_path);
    }

    /// Prunes expired `deleted: true` tombstones, expired conflict states, and unreferenced
    /// CAS blob mappings so `provenance.json` stays bounded over time.
    pub fn prune_tombstones(&mut self) {
        let cutoff = Utc::now() - TimeDelta::days(TOMBSTONE_RETENTION_DAYS);

        self.entries
            .retain(|_, prov| !prov.deleted || prov.propagated_at >= cutoff);

        let mut tombstones: Vec<(String, DateTime<Utc>)> = self
            .entries
            .iter()
            .filter(|(_, p)| p.deleted)
            .map(|(k, p)| (k.clone(), p.propagated_at))
            .collect();

        if tombstones.len() > MAX_RETAINED_TOMBSTONES {
            tombstones.sort_by_key(|(_, ts)| *ts);
            let excess = tombstones.len() - MAX_RETAINED_TOMBSTONES;
            for (key, _) in tombstones.into_iter().take(excess) {
                self.entries.remove(&key);
            }
        }

        self.conflicts.retain(|_, c| c.recorded_at >= cutoff);
        if self.conflicts.len() > MAX_RETAINED_CONFLICTS {
            let mut conflict_keys: Vec<(String, DateTime<Utc>)> = self
                .conflicts
                .iter()
                .map(|(k, c)| (k.clone(), c.recorded_at))
                .collect();
            conflict_keys.sort_by_key(|(_, ts)| *ts);
            let excess = conflict_keys.len() - MAX_RETAINED_CONFLICTS;
            for (key, _) in conflict_keys.into_iter().take(excess) {
                self.conflicts.remove(&key);
            }
        }

        let live_hashes: HashSet<&str> = self
            .entries
            .values()
            .filter(|p| !p.deleted && !p.content_hash.is_empty())
            .map(|p| p.content_hash.as_str())
            .collect();
        self.cas_blobs
            .retain(|hash, _| live_hashes.contains(hash.as_str()));
    }
}

pub fn compute_hash(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub struct EchoCancellation {
    entangle_dir: PathBuf,
}

impl EchoCancellation {
    pub fn new(entangle_dir: &Path) -> Self {
        Self {
            entangle_dir: entangle_dir.to_path_buf(),
        }
    }

    fn provenance_file(&self) -> PathBuf {
        self.entangle_dir.join("provenance.json")
    }

    fn lock_file(&self) -> PathBuf {
        self.entangle_dir.join(".provenance.lock")
    }

    pub(crate) fn lock_provenance(&self) -> Result<FileLockGuard, SyncError> {
        fs::create_dir_all(&self.entangle_dir)?;
        FileLockGuard::acquire(&self.lock_file())
    }

    pub(crate) fn load_store_checked_unlocked(&self) -> Result<ProvenanceStore, SyncError> {
        let path = self.provenance_file();
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ProvenanceStore::default());
            }
            Err(e) => return Err(SyncError::Io(e)),
        };

        if content.trim().is_empty() {
            return Ok(ProvenanceStore::default());
        }

        Ok(serde_json::from_str(&content)?)
    }

    pub(crate) fn save_store_unlocked(&self, store: &ProvenanceStore) -> Result<(), SyncError> {
        fs::create_dir_all(&self.entangle_dir)?;
        let path = self.provenance_file();
        let json = serde_json::to_string_pretty(store)?;
        atomic_write_bytes(&path, json.as_bytes())?;
        Ok(())
    }

    /// Loads provenance while propagating JSON parse or I/O errors (defaults only on missing/empty file).
    pub fn load_store_checked(&self) -> Result<ProvenanceStore, SyncError> {
        if !self.entangle_dir.exists() {
            return Ok(ProvenanceStore::default());
        }
        let _lock = self.lock_provenance()?;
        self.load_store_checked_unlocked()
    }

    pub fn load_store(&self) -> ProvenanceStore {
        self.load_store_checked().unwrap_or_default()
    }

    pub fn save_store(&self, store: &ProvenanceStore) -> Result<(), SyncError> {
        let _lock = self.lock_provenance()?;
        self.save_store_unlocked(store)
    }

    /// Retrieve the last known synchronized content hash for a dimension and path.
    pub fn get_last_synced_hash(&self, dim: &str, rel_path: &str) -> Option<String> {
        let store = self.load_store();
        store
            .get_last_synced_hash(dim, rel_path)
            .map(str::to_string)
    }

    /// Check if a path was previously synchronized in this dimension.
    pub fn is_previously_synced(&self, dim: &str, rel_path: &str) -> bool {
        let store = self.load_store();
        let key = ProvenanceStore::entry_key(dim, rel_path);
        store.entries.contains_key(&key)
    }

    /// Checks if propagating a file from source_dim to target_dim constitutes an echo loop.
    pub fn is_echo(
        &self,
        rel_path: &str,
        source_hash: &str,
        target_hash: Option<&str>,
        source_dim: &str,
        target_dim: &str,
    ) -> bool {
        if target_hash.is_none() {
            return false;
        }
        if target_hash == Some(source_hash) {
            return true;
        }
        let store = self.load_store();
        store.is_echo(rel_path, source_hash, target_hash, source_dim, target_dim)
    }

    /// Records synchronized state for BOTH source and target dimensions.
    pub fn record_sync(
        &self,
        rel_path: &str,
        content_hash: &str,
        origin_dim: &str,
        target_dim: &str,
        session_id: &str,
    ) -> Result<(), SyncError> {
        let _lock = self.lock_provenance()?;
        let mut store = self.load_store_checked_unlocked()?;
        store.record_sync_with_blob(
            rel_path,
            content_hash,
            None,
            origin_dim,
            target_dim,
            session_id,
        );
        store.prune_tombstones();
        self.save_store_unlocked(&store)
    }

    /// Records tombstone deletion for both dimensions.
    pub fn record_deletion(
        &self,
        rel_path: &str,
        dim1: &str,
        dim2: &str,
        session_id: &str,
    ) -> Result<(), SyncError> {
        let _lock = self.lock_provenance()?;
        let mut store = self.load_store_checked_unlocked()?;
        store.record_deletion(rel_path, dim1, dim2, session_id);
        store.prune_tombstones();
        self.save_store_unlocked(&store)
    }

    /// Records provenance for a successfully propagated file (backward compatibility).
    pub fn record(
        &self,
        rel_path: &str,
        content_hash: &str,
        origin_dim: &str,
        target_dim: &str,
        session_id: &str,
    ) -> Result<(), SyncError> {
        self.record_sync(rel_path, content_hash, origin_dim, target_dim, session_id)
    }
}
