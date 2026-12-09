use crate::error::AgentError;
use crate::fs_util::{atomic_write_bytes, FileLockGuard};
use crate::heartbeat::{AgentLiveness, HeartbeatSubsystem};
use crate::identity::{AgentIdentity, AgentType};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RegistryStore {
    pub version: u32,
    pub agents: Vec<AgentIdentity>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct LegacyAgentRecord {
    pub name: String,
    pub agent_type: String,
    pub dimension: String,
    pub last_heartbeat: String,
}

pub struct AgentRegistry {
    agents_dir: PathBuf,
    dft_dir: PathBuf,
}

impl AgentRegistry {
    pub fn new(dft_dir: &Path) -> Self {
        Self {
            agents_dir: dft_dir.join("agents"),
            dft_dir: dft_dir.to_path_buf(),
        }
    }

    fn lock_path(&self) -> PathBuf {
        self.agents_dir.join(".lock")
    }

    fn registry_path(&self) -> PathBuf {
        self.agents_dir.join("registry.json")
    }

    fn legacy_agent_path(&self, name: &str) -> PathBuf {
        self.agents_dir.join(format!("{}.json", name))
    }

    fn load_registry_unlocked(&self) -> Result<RegistryStore, AgentError> {
        let mut store = match fs::read_to_string(self.registry_path()) {
            Ok(content) if content.trim().is_empty() => RegistryStore {
                version: 1,
                agents: Vec::new(),
            },
            Ok(content) => serde_json::from_str::<RegistryStore>(&content)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => RegistryStore {
                version: 1,
                agents: Vec::new(),
            },
            Err(e) => return Err(AgentError::Io(e)),
        };

        // Scan for any legacy individual agent json files to ensure complete sync
        if let Ok(entries) = fs::read_dir(&self.agents_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().map(|e| e == "json").unwrap_or(false) {
                    let file_name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    if file_name == "registry.json" || file_name == "global_inbox.json" {
                        continue;
                    }
                    let agent_name = file_name.trim_end_matches(".json");
                    if AgentIdentity::validate_name(agent_name).is_err() {
                        continue;
                    }
                    if !store.agents.iter().any(|a| a.name == agent_name) {
                        if let Ok(content) = fs::read_to_string(&path) {
                            if let Ok(rec) = serde_json::from_str::<LegacyAgentRecord>(&content) {
                                if AgentIdentity::validate_name(&rec.name).is_err() {
                                    continue;
                                }
                                let agent_type =
                                    rec.agent_type.parse::<AgentType>().unwrap_or(AgentType::Ai);
                                let registered_at =
                                    chrono::DateTime::parse_from_rfc3339(&rec.last_heartbeat)
                                        .map(|dt| dt.timestamp().max(0) as u64)
                                        .unwrap_or_else(|_| Utc::now().timestamp().max(0) as u64);
                                store.agents.push(AgentIdentity {
                                    id: format!("agent-{}", rec.name),
                                    name: rec.name,
                                    agent_type,
                                    registered_at,
                                    assigned_dimension: Some(rec.dimension),
                                    capabilities: Vec::new(),
                                    metadata: None,
                                });
                            }
                        }
                    }
                }
            }
        }

        Ok(store)
    }

    pub fn load_registry(&self) -> Result<RegistryStore, AgentError> {
        self.load_registry_unlocked()
    }

    fn write_registry_file_locked(&self, store: &RegistryStore) -> Result<(), AgentError> {
        for a in &store.agents {
            AgentIdentity::validate_name(&a.name)?;
        }
        fs::create_dir_all(&self.agents_dir)?;
        let json = serde_json::to_string_pretty(store)?;
        atomic_write_bytes(&self.registry_path(), json.as_bytes())
    }

    /// Writes or updates a single agent's legacy `<name>.json` atomically,
    /// preserving any existing `last_heartbeat` field instead of resetting it.
    fn write_legacy_agent_record_locked(&self, agent: &AgentIdentity) -> Result<(), AgentError> {
        AgentIdentity::validate_name(&agent.name)?;
        let leg_path = self.legacy_agent_path(&agent.name);
        let type_str = match agent.agent_type {
            AgentType::Human => "human",
            AgentType::Ai => "ai",
        };
        let dim = agent
            .assigned_dimension
            .as_deref()
            .unwrap_or("mainline")
            .to_string();

        if let Ok(content) = fs::read_to_string(&leg_path) {
            if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("name".to_string(), serde_json::json!(agent.name));
                    obj.insert("agent_type".to_string(), serde_json::json!(type_str));
                    obj.insert("dimension".to_string(), serde_json::json!(dim));
                    if obj.contains_key("assigned_dimension") {
                        obj.insert(
                            "assigned_dimension".to_string(),
                            serde_json::json!(agent
                                .assigned_dimension
                                .as_deref()
                                .unwrap_or("mainline")),
                        );
                    }
                    let serialized = serde_json::to_string_pretty(&val)?;
                    atomic_write_bytes(&leg_path, serialized.as_bytes())?;
                    return Ok(());
                }
            }
        }

        let legacy_rec = LegacyAgentRecord {
            name: agent.name.clone(),
            agent_type: type_str.to_string(),
            dimension: dim,
            last_heartbeat: String::new(),
        };
        let serialized = serde_json::to_string_pretty(&legacy_rec)?;
        atomic_write_bytes(&leg_path, serialized.as_bytes())?;
        Ok(())
    }

    fn cleanup_agent_disk_state_locked(&self, name: &str) -> Result<(), AgentError> {
        AgentIdentity::validate_name(name)?;

        let legacy_path = self.legacy_agent_path(name);
        if let Err(e) = fs::remove_file(&legacy_path) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(AgentError::Io(e));
            }
        }

        let agent_dir = self.agents_dir.join(name);
        let hb_path = agent_dir.join("heartbeat.json");
        if let Err(e) = fs::remove_file(&hb_path) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(AgentError::Io(e));
            }
        }

        // Remove the agent directory only if it is now empty
        let _ = fs::remove_dir(&agent_dir);
        Ok(())
    }

    pub fn save_registry(&self, store: &RegistryStore) -> Result<(), AgentError> {
        for a in &store.agents {
            AgentIdentity::validate_name(&a.name)?;
        }
        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        self.write_registry_file_locked(store)?;

        for a in &store.agents {
            let _ = self.write_legacy_agent_record_locked(a);
        }

        Ok(())
    }

    fn validate_dimension_exists(&self, dimension: &str) -> Result<(), AgentError> {
        daft_dimension::validate_dimension_name(dimension)?;
        if dimension == "mainline" {
            return Ok(());
        }
        let dim_dir = self.dft_dir.join("dimensions").join(dimension);
        if !dim_dir.is_dir() {
            return Err(AgentError::DimensionNotFound(dimension.to_string()));
        }
        Ok(())
    }

    pub fn register(
        &self,
        name: &str,
        agent_type: AgentType,
        capabilities: Vec<String>,
    ) -> Result<AgentIdentity, AgentError> {
        AgentIdentity::validate_name(name)?;

        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        let mut store = self.load_registry_unlocked()?;

        // Also check if legacy file exists
        if store.agents.iter().any(|a| a.name == name) || self.legacy_agent_path(name).exists() {
            return Err(AgentError::AgentAlreadyExists(name.to_string()));
        }

        let identity = AgentIdentity {
            id: format!("agent-{}", name),
            name: name.to_string(),
            agent_type,
            registered_at: Utc::now().timestamp().max(0) as u64,
            assigned_dimension: Some("mainline".to_string()),
            capabilities,
            metadata: None,
        };

        store.agents.push(identity.clone());
        self.write_registry_file_locked(&store)?;
        self.write_legacy_agent_record_locked(&identity)?;

        Ok(identity)
    }

    pub fn list(&self) -> Result<Vec<AgentIdentity>, AgentError> {
        let store = self.load_registry_unlocked()?;
        Ok(store.agents)
    }

    pub fn get(&self, name_or_id: &str) -> Result<AgentIdentity, AgentError> {
        AgentIdentity::validate_name(name_or_id)?;
        let store = self.load_registry_unlocked()?;
        store
            .agents
            .into_iter()
            .find(|a| a.name == name_or_id || a.id == name_or_id)
            .ok_or_else(|| AgentError::AgentNotFound(name_or_id.to_string()))
    }

    pub fn assign(&self, agent_name: &str, dimension: &str) -> Result<AgentIdentity, AgentError> {
        AgentIdentity::validate_name(agent_name)?;
        self.validate_dimension_exists(dimension)?;

        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        let mut store = self.load_registry_unlocked()?;
        let agent = store
            .agents
            .iter_mut()
            .find(|a| a.name == agent_name || a.id == agent_name)
            .ok_or_else(|| AgentError::AgentNotFound(agent_name.to_string()))?;

        agent.assigned_dimension = Some(dimension.to_string());
        let updated = agent.clone();

        self.write_registry_file_locked(&store)?;
        self.write_legacy_agent_record_locked(&updated)?;

        Ok(updated)
    }

    /// Removes an agent from `registry.json` and cleans up its legacy JSON,
    /// `heartbeat.json`, and empty agent directory on disk.
    pub fn deregister(&self, name: &str) -> Result<(), AgentError> {
        AgentIdentity::validate_name(name)?;

        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        let mut store = self.load_registry_unlocked()?;

        let canonical_name = if let Some(pos) = store
            .agents
            .iter()
            .position(|a| a.name == name || a.id == name)
        {
            let removed = store.agents.remove(pos);
            self.write_registry_file_locked(&store)?;
            removed.name
        } else if self.legacy_agent_path(name).exists() || self.agents_dir.join(name).exists() {
            name.to_string()
        } else {
            return Err(AgentError::AgentNotFound(name.to_string()));
        };

        self.cleanup_agent_disk_state_locked(&canonical_name)?;
        Ok(())
    }

    /// Prunes agents that are currently `Offline` and whose last heartbeat (or registration
    /// time if no heartbeat was ever recorded) is at least `max_offline_secs` seconds old.
    ///
    /// Returns the list of pruned agent names.
    pub fn prune_stale(&self, max_offline_secs: i64) -> Result<Vec<String>, AgentError> {
        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        let mut store = self.load_registry_unlocked()?;

        let heartbeats = HeartbeatSubsystem::new(&self.dft_dir);
        let now = Utc::now().timestamp();
        let now_u64 = now.max(0) as u64;
        let threshold = max_offline_secs.max(0);

        let mut kept = Vec::with_capacity(store.agents.len());
        let mut pruned = Vec::new();

        for agent in store.agents {
            let hb = heartbeats.get(&agent.name);
            let liveness = AgentLiveness::evaluate(hb.as_ref().map(|h| h.timestamp), now_u64);
            let last_seen = hb
                .as_ref()
                .map(|h| h.timestamp as i64)
                .unwrap_or(agent.registered_at as i64);
            let elapsed = now - last_seen;

            if liveness == AgentLiveness::Offline && elapsed >= threshold {
                pruned.push(agent.name);
            } else {
                kept.push(agent);
            }
        }

        if !pruned.is_empty() {
            store.agents = kept;
            self.write_registry_file_locked(&store)?;
            for name in &pruned {
                if AgentIdentity::validate_name(name).is_ok() {
                    let _ = self.cleanup_agent_disk_state_locked(name);
                }
            }
        }

        Ok(pruned)
    }
}
