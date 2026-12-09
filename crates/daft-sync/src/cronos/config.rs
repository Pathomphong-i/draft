use crate::error::SyncError;
use crate::io_util::{atomic_write_bytes, FileLockGuard};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncStrategy {
    #[default]
    Merge,
    Rebase,
    Theirs,
    Ours,
}

impl std::str::FromStr for SyncStrategy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "merge" => Ok(SyncStrategy::Merge),
            "rebase" => Ok(SyncStrategy::Rebase),
            "theirs" => Ok(SyncStrategy::Theirs),
            "ours" => Ok(SyncStrategy::Ours),
            other => Err(format!(
                "Unknown sync strategy: '{}'. Valid options: merge, rebase, theirs, ours",
                other
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WatchedDimension {
    pub dimension: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<SyncStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_commit: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronosConfig {
    pub interval_secs: u64,
    pub default_strategy: SyncStrategy,
    #[serde(default)]
    pub watched_dimensions: Vec<WatchedDimension>,
    #[serde(default = "default_auto_entangle")]
    pub auto_entangle: bool,
}

fn default_auto_entangle() -> bool {
    true
}

impl Default for CronosConfig {
    fn default() -> Self {
        Self {
            interval_secs: 30,
            default_strategy: SyncStrategy::Merge,
            watched_dimensions: Vec::new(),
            auto_entangle: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SyncPairState {
    pub last_source_oid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_target_oid: Option<String>,
    pub synced_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct SyncStateStore {
    #[serde(default)]
    pub pairs: HashMap<String, SyncPairState>,
}

impl SyncStateStore {
    pub(crate) fn pair_key(source_dim: &str, target_dim: &str) -> String {
        format!("{}->{}", source_dim, target_dim)
    }
}

pub(crate) struct SyncProgressUpdate {
    pub dimension: String,
    pub target: String,
    pub synced_at: DateTime<Utc>,
    pub source_oid: String,
    pub target_oid: Option<String>,
}

pub struct ConfigStorage;

impl ConfigStorage {
    fn config_lock_path(cronos_dir: &Path) -> PathBuf {
        cronos_dir.join(".config.lock")
    }

    fn sync_state_path(cronos_dir: &Path) -> PathBuf {
        cronos_dir.join("sync_state.json")
    }

    fn load_config_unlocked(cronos_dir: &Path) -> Result<CronosConfig, SyncError> {
        let path = cronos_dir.join("config.json");
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CronosConfig::default());
            }
            Err(e) => return Err(SyncError::Io(e)),
        };

        if content.trim().is_empty() {
            return Ok(CronosConfig::default());
        }

        let cfg = serde_json::from_str(&content)?;
        Ok(cfg)
    }

    fn save_config_unlocked(cronos_dir: &Path, config: &CronosConfig) -> Result<(), SyncError> {
        fs::create_dir_all(cronos_dir)?;
        let path = cronos_dir.join("config.json");
        let json = serde_json::to_string_pretty(config)?;
        atomic_write_bytes(&path, json.as_bytes())?;
        Ok(())
    }

    fn load_sync_state_unlocked(cronos_dir: &Path) -> Result<SyncStateStore, SyncError> {
        let path = Self::sync_state_path(cronos_dir);
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SyncStateStore::default());
            }
            Err(e) => return Err(SyncError::Io(e)),
        };

        if content.trim().is_empty() {
            return Ok(SyncStateStore::default());
        }

        Ok(serde_json::from_str(&content)?)
    }

    fn save_sync_state_unlocked(
        cronos_dir: &Path,
        state: &SyncStateStore,
    ) -> Result<(), SyncError> {
        fs::create_dir_all(cronos_dir)?;
        let path = Self::sync_state_path(cronos_dir);
        let json = serde_json::to_string_pretty(state)?;
        atomic_write_bytes(&path, json.as_bytes())?;
        Ok(())
    }

    pub fn load_config(cronos_dir: &Path) -> Result<CronosConfig, SyncError> {
        if !cronos_dir.exists() {
            return Ok(CronosConfig::default());
        }
        let _lock = FileLockGuard::acquire(&Self::config_lock_path(cronos_dir))?;
        Self::load_config_unlocked(cronos_dir)
    }

    pub fn save_config(cronos_dir: &Path, config: &CronosConfig) -> Result<(), SyncError> {
        fs::create_dir_all(cronos_dir)?;
        let _lock = FileLockGuard::acquire(&Self::config_lock_path(cronos_dir))?;
        Self::save_config_unlocked(cronos_dir, config)
    }

    pub(crate) fn update_config<F>(cronos_dir: &Path, f: F) -> Result<CronosConfig, SyncError>
    where
        F: FnOnce(&mut CronosConfig),
    {
        fs::create_dir_all(cronos_dir)?;
        let _lock = FileLockGuard::acquire(&Self::config_lock_path(cronos_dir))?;
        let mut cfg = Self::load_config_unlocked(cronos_dir)?;
        f(&mut cfg);
        Self::save_config_unlocked(cronos_dir, &cfg)?;
        Ok(cfg)
    }

    pub(crate) fn load_config_and_sync_state(
        cronos_dir: &Path,
    ) -> Result<(CronosConfig, SyncStateStore), SyncError> {
        if !cronos_dir.exists() {
            return Ok((CronosConfig::default(), SyncStateStore::default()));
        }
        let _lock = FileLockGuard::acquire(&Self::config_lock_path(cronos_dir))?;
        let cfg = Self::load_config_unlocked(cronos_dir)?;
        let state = Self::load_sync_state_unlocked(cronos_dir)?;
        Ok((cfg, state))
    }

    /// Reloads the latest `config.json` under `.config.lock` and merges only `last_synced_at`
    /// and `last_synced_commit` for completed ticks, preserving concurrent `pause`/`set_config` updates.
    pub(crate) fn record_sync_updates(
        cronos_dir: &Path,
        updates: &[SyncProgressUpdate],
    ) -> Result<(), SyncError> {
        if updates.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(cronos_dir)?;
        let _lock = FileLockGuard::acquire(&Self::config_lock_path(cronos_dir))?;

        let mut cfg = Self::load_config_unlocked(cronos_dir)?;
        let mut state = Self::load_sync_state_unlocked(cronos_dir)?;

        let mut cfg_modified = false;
        for upd in updates {
            for wd in &mut cfg.watched_dimensions {
                if wd.dimension == upd.dimension && wd.target == upd.target {
                    wd.last_synced_at = Some(upd.synced_at);
                    wd.last_synced_commit = Some(upd.source_oid.clone());
                    cfg_modified = true;
                }
            }

            let key = SyncStateStore::pair_key(&upd.dimension, &upd.target);
            state.pairs.insert(
                key,
                SyncPairState {
                    last_source_oid: upd.source_oid.clone(),
                    last_target_oid: upd.target_oid.clone(),
                    synced_at: upd.synced_at,
                },
            );
        }

        if cfg_modified {
            Self::save_config_unlocked(cronos_dir, &cfg)?;
        }
        Self::save_sync_state_unlocked(cronos_dir, &state)?;
        Ok(())
    }

    pub fn set_paused(cronos_dir: &Path, dimension: &str, paused: bool) -> Result<(), SyncError> {
        fs::create_dir_all(cronos_dir)?;
        let _lock = FileLockGuard::acquire(&Self::config_lock_path(cronos_dir))?;
        let mut cfg = Self::load_config_unlocked(cronos_dir)?;
        let mut found = false;
        for wd in &mut cfg.watched_dimensions {
            if wd.dimension == dimension {
                wd.paused = paused;
                found = true;
            }
        }
        if !found {
            // Add as watched dimension with paused state
            cfg.watched_dimensions.push(WatchedDimension {
                dimension: dimension.to_string(),
                target: "mainline".to_string(),
                strategy: None,
                interval_secs: None,
                paths: Vec::new(),
                paused,
                last_synced_at: None,
                last_synced_commit: None,
            });
        }
        Self::save_config_unlocked(cronos_dir, &cfg)?;
        Ok(())
    }
}
