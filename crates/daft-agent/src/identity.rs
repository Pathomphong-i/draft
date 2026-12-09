use crate::error::AgentError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const MAX_AGENT_NAME_LEN: usize = 128;

const RESERVED_AGENT_NAMES: &[&str] =
    &["registry", "global_inbox", "broadcast", "tmp", "new", "cur"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentType {
    Human,
    Ai,
}

impl std::str::FromStr for AgentType {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "human" => Ok(AgentType::Human),
            "ai" => Ok(AgentType::Ai),
            other => Err(format!(
                "Unknown agent type: '{}'. Valid options: human, ai",
                other
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentIdentity {
    pub id: String,
    pub name: String,
    pub agent_type: AgentType,
    pub registered_at: u64,
    pub assigned_dimension: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, String>>,
}

impl AgentIdentity {
    /// Strictly validates an agent name against path traversal, reserved names,
    /// control/whitespace characters, and unsafe filesystem segments.
    ///
    /// Allowed grammar: `[A-Za-z0-9][A-Za-z0-9._-]{0,127}`, excluding reserved names
    /// (`registry`, `global_inbox`, `broadcast`, `tmp`, `new`, `cur`).
    pub fn validate_name(name: &str) -> Result<(), AgentError> {
        if name.is_empty() {
            return Err(AgentError::InvalidAgentName(
                name.to_string(),
                "Name cannot be empty".to_string(),
            ));
        }

        if name.len() > MAX_AGENT_NAME_LEN {
            return Err(AgentError::InvalidAgentName(
                name.to_string(),
                format!("Name cannot exceed {} bytes", MAX_AGENT_NAME_LEN),
            ));
        }

        if name == "." || name == ".." || name.starts_with('.') {
            return Err(AgentError::InvalidAgentName(
                name.to_string(),
                "Name cannot be '.', '..', or start with '.'".to_string(),
            ));
        }

        for ch in name.chars() {
            if ch == '/'
                || ch == '\\'
                || ch == '\0'
                || ch == ':'
                || ch.is_whitespace()
                || ch.is_control()
            {
                return Err(AgentError::InvalidAgentName(
                    name.to_string(),
                    format!("Name contains forbidden character {:?}", ch),
                ));
            }
        }

        let Some(first) = name.chars().next() else {
            return Err(AgentError::InvalidAgentName(
                name.to_string(),
                "Name cannot be empty".to_string(),
            ));
        };
        if !first.is_ascii_alphanumeric() {
            return Err(AgentError::InvalidAgentName(
                name.to_string(),
                "Name must start with an ASCII alphanumeric character [A-Za-z0-9]".to_string(),
            ));
        }

        let is_valid = name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-');
        if !is_valid {
            return Err(AgentError::InvalidAgentName(
                name.to_string(),
                "Name must contain only [A-Za-z0-9._-] characters".to_string(),
            ));
        }

        if RESERVED_AGENT_NAMES
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            return Err(AgentError::InvalidAgentName(
                name.to_string(),
                format!("'{}' is a reserved system name", name),
            ));
        }

        Ok(())
    }
}
