use crate::error::SyncError;
use crate::io_util::{atomic_write_bytes, FileLockGuard};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EntangleDirection {
    #[default]
    Bidirectional,
    Unidirectional,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EntangleRule {
    pub id: String,
    pub dim1: String,
    pub dim2: String,
    #[serde(default)]
    pub direction: EntangleDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default = "default_active")]
    pub active: bool,
}

fn default_active() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EntangleRuleStore {
    pub version: u32,
    pub rules: Vec<EntangleRule>,
}

pub struct RuleStorage;

impl RuleStorage {
    fn lock_path(entangle_dir: &Path) -> PathBuf {
        entangle_dir.join(".rules.lock")
    }

    fn load_rules_unlocked(entangle_dir: &Path) -> Result<Vec<EntangleRule>, SyncError> {
        let rules_path = entangle_dir.join("rules.json");
        let content = match fs::read_to_string(&rules_path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(SyncError::Io(e)),
        };

        if content.trim().is_empty() {
            return Ok(Vec::new());
        }

        // Handle EntangleRuleStore, raw Vec<EntangleRule>, and legacy schema; propagate parse errors.
        let primary_err = match serde_json::from_str::<EntangleRuleStore>(&content) {
            Ok(store) => return Ok(store.rules),
            Err(e) => e,
        };
        if let Ok(rules) = serde_json::from_str::<Vec<EntangleRule>>(&content) {
            return Ok(rules);
        }

        #[derive(Deserialize)]
        struct LegacyRule {
            dim1: String,
            dim2: String,
            paths: Option<String>,
        }
        if let Ok(legacy) = serde_json::from_str::<Vec<LegacyRule>>(&content) {
            let converted = legacy
                .into_iter()
                .enumerate()
                .map(|(idx, r)| EntangleRule {
                    id: format!("rule-{:08x}", idx + 1),
                    dim1: r.dim1,
                    dim2: r.dim2,
                    direction: EntangleDirection::Bidirectional,
                    paths: r.paths,
                    created_at: Utc::now(),
                    active: true,
                })
                .collect();
            return Ok(converted);
        }

        Err(SyncError::Json(primary_err))
    }

    fn save_rules_unlocked(entangle_dir: &Path, rules: &[EntangleRule]) -> Result<(), SyncError> {
        fs::create_dir_all(entangle_dir)?;
        let rules_path = entangle_dir.join("rules.json");

        let store = EntangleRuleStore {
            version: 1,
            rules: rules.to_vec(),
        };

        let json = serde_json::to_string_pretty(&store)?;
        atomic_write_bytes(&rules_path, json.as_bytes())?;
        Ok(())
    }

    pub fn load_rules(entangle_dir: &Path) -> Result<Vec<EntangleRule>, SyncError> {
        if !entangle_dir.exists() {
            return Ok(Vec::new());
        }
        let _lock = FileLockGuard::acquire(&Self::lock_path(entangle_dir))?;
        Self::load_rules_unlocked(entangle_dir)
    }

    pub fn save_rules(entangle_dir: &Path, rules: &[EntangleRule]) -> Result<(), SyncError> {
        fs::create_dir_all(entangle_dir)?;
        let _lock = FileLockGuard::acquire(&Self::lock_path(entangle_dir))?;
        Self::save_rules_unlocked(entangle_dir, rules)
    }

    pub(crate) fn update_rules<T, F>(entangle_dir: &Path, f: F) -> Result<T, SyncError>
    where
        F: FnOnce(&mut Vec<EntangleRule>) -> Result<(T, bool), SyncError>,
    {
        fs::create_dir_all(entangle_dir)?;
        let _lock = FileLockGuard::acquire(&Self::lock_path(entangle_dir))?;
        let mut rules = Self::load_rules_unlocked(entangle_dir)?;
        let (out, should_save) = f(&mut rules)?;
        if should_save {
            Self::save_rules_unlocked(entangle_dir, &rules)?;
        }
        Ok(out)
    }
}
