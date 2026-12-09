use crate::error::AgentError;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

static MSG_COUNTER: AtomicU64 = AtomicU64::new(1);

const MAX_MESSAGE_ID_LEN: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentMessage {
    pub id: String,
    pub sender: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    pub timestamp: u64,
    pub timestamp_iso: String,
    pub subject: String,
    pub body: String,
    pub read: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
}

impl AgentMessage {
    /// Strictly validates a message ID so it cannot traverse or escape Maildir paths.
    ///
    /// Allowed grammar: `[A-Za-z0-9_-]{1,128}` (no `/`, `\`, `.`, `\0`, whitespace, or control chars).
    pub fn validate_id(id: &str) -> Result<(), AgentError> {
        if id.is_empty() || id.len() > MAX_MESSAGE_ID_LEN {
            return Err(AgentError::General(format!(
                "Invalid message ID '{}': length must be between 1 and {} bytes",
                id, MAX_MESSAGE_ID_LEN
            )));
        }

        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(AgentError::General(format!(
                "Invalid message ID '{}': must contain only [A-Za-z0-9_-] characters",
                id
            )));
        }

        Ok(())
    }

    pub fn new_broadcast(sender: &str, subject: &str, body: &str) -> Self {
        let now = Utc::now();
        let counter = MSG_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = now.timestamp_nanos_opt().unwrap_or(0).max(0);
        Self {
            id: format!("msg-{}-{}-{}", nanos, std::process::id(), counter),
            sender: sender.to_string(),
            recipient: None,
            timestamp: now.timestamp().max(0) as u64,
            timestamp_iso: now.to_rfc3339(),
            subject: subject.to_string(),
            body: body.to_string(),
            read: false,
            dimension: None,
            in_reply_to: None,
        }
    }

    pub fn new_direct(sender: &str, recipient: &str, subject: &str, body: &str) -> Self {
        let now = Utc::now();
        let counter = MSG_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = now.timestamp_nanos_opt().unwrap_or(0).max(0);
        Self {
            id: format!("msg-{}-{}-{}", nanos, std::process::id(), counter),
            sender: sender.to_string(),
            recipient: Some(recipient.to_string()),
            timestamp: now.timestamp().max(0) as u64,
            timestamp_iso: now.to_rfc3339(),
            subject: subject.to_string(),
            body: body.to_string(),
            read: false,
            dimension: None,
            in_reply_to: None,
        }
    }
}
