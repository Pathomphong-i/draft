use crate::error::AgentError;
use crate::fs_util::{atomic_write_bytes, FileLockGuard};
use crate::identity::AgentIdentity;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentLiveness {
    Active,
    Idle,
    Offline,
}

impl AgentLiveness {
    pub const ACTIVE_THRESHOLD_SECS: u64 = 60;
    pub const IDLE_THRESHOLD_SECS: u64 = 300;
    /// Maximum tolerated backward clock skew (e.g. small NTP adjustment) in seconds.
    /// Small future skew within this window is clamped to 0 elapsed seconds (`Active`),
    /// while far-future timestamps beyond this threshold are treated as `Offline`.
    pub const MAX_CLOCK_SKEW_SECS: u64 = 30;

    pub fn evaluate(last_heartbeat: Option<u64>, now: u64) -> Self {
        let Some(ts) = last_heartbeat else {
            return AgentLiveness::Offline;
        };

        let elapsed = i128::from(now) - i128::from(ts);
        if elapsed < -(i128::from(Self::MAX_CLOCK_SKEW_SECS)) {
            return AgentLiveness::Offline;
        }

        let delta = elapsed.max(0) as u64;
        if delta < Self::ACTIVE_THRESHOLD_SECS {
            AgentLiveness::Active
        } else if delta <= Self::IDLE_THRESHOLD_SECS {
            AgentLiveness::Idle
        } else {
            AgentLiveness::Offline
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRecord {
    pub agent_name: String,
    pub timestamp: u64,
    pub timestamp_iso: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

pub struct HeartbeatSubsystem {
    agents_dir: PathBuf,
}

impl HeartbeatSubsystem {
    pub fn new(dft_dir: &Path) -> Self {
        Self {
            agents_dir: dft_dir.join("agents"),
        }
    }

    fn lock_path(&self) -> PathBuf {
        self.agents_dir.join(".lock")
    }

    fn agent_dir(&self, agent_name: &str) -> PathBuf {
        self.agents_dir.join(agent_name)
    }

    fn heartbeat_file(&self, agent_name: &str) -> PathBuf {
        self.agent_dir(agent_name).join("heartbeat.json")
    }

    fn legacy_agent_file(&self, agent_name: &str) -> PathBuf {
        self.agents_dir.join(format!("{}.json", agent_name))
    }

    pub fn record(
        &self,
        agent_name: &str,
        dimension: Option<&str>,
        message: Option<&str>,
    ) -> Result<HeartbeatRecord, AgentError> {
        AgentIdentity::validate_name(agent_name)?;

        let dir = self.agent_dir(agent_name);
        fs::create_dir_all(&dir)?;

        let now = Utc::now();
        let record = HeartbeatRecord {
            agent_name: agent_name.to_string(),
            timestamp: now.timestamp().max(0) as u64,
            timestamp_iso: now.to_rfc3339(),
            pid: std::process::id(),
            dimension: dimension.map(|s| s.to_string()),
            message: message.map(|s| s.to_string()),
        };

        let json = serde_json::to_string_pretty(&record)?;
        atomic_write_bytes(&self.heartbeat_file(agent_name), json.as_bytes())?;

        // Dual-update legacy agent record if present, serialized with registry lock
        let legacy_file = self.legacy_agent_file(agent_name);
        if legacy_file.exists() {
            let _lock = FileLockGuard::acquire(&self.lock_path())?;
            if legacy_file.exists() {
                if let Ok(content) = fs::read_to_string(&legacy_file) {
                    if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&content) {
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert(
                                "last_heartbeat".to_string(),
                                serde_json::json!(now.to_rfc3339()),
                            );
                            if let Some(dim) = dimension {
                                obj.insert("dimension".to_string(), serde_json::json!(dim));
                            }
                            if let Ok(serialized) = serde_json::to_string_pretty(&val) {
                                let _ = atomic_write_bytes(&legacy_file, serialized.as_bytes());
                            }
                        }
                    }
                }
            }
        }

        Ok(record)
    }

    pub fn get(&self, agent_name: &str) -> Option<HeartbeatRecord> {
        if AgentIdentity::validate_name(agent_name).is_err() {
            return None;
        }

        let path = self.heartbeat_file(agent_name);
        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(record) = serde_json::from_str::<HeartbeatRecord>(&content) {
                return Some(record);
            }
        }

        // Fallback: check legacy agent record
        let legacy_file = self.legacy_agent_file(agent_name);
        if let Ok(content) = fs::read_to_string(&legacy_file) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(obj) = val.as_object() {
                    if let Some(ts_str) = obj.get("last_heartbeat").and_then(|v| v.as_str()) {
                        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str) {
                            return Some(HeartbeatRecord {
                                agent_name: agent_name.to_string(),
                                timestamp: dt.timestamp().max(0) as u64,
                                timestamp_iso: ts_str.to_string(),
                                pid: 0,
                                dimension: obj
                                    .get("dimension")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string()),
                                message: None,
                            });
                        }
                    }
                }
            }
        }

        None
    }

    pub fn liveness(&self, agent_name: &str) -> AgentLiveness {
        if AgentIdentity::validate_name(agent_name).is_err() {
            return AgentLiveness::Offline;
        }
        let record = self.get(agent_name);
        let now = Utc::now().timestamp().max(0) as u64;
        AgentLiveness::evaluate(record.map(|r| r.timestamp), now)
    }
}
