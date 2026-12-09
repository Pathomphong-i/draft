use crate::error::AgentError;
use crate::fs_util::{atomic_write_bytes, atomic_write_bytes_via_dir, FileLockGuard};
use crate::identity::AgentIdentity;
use crate::message::AgentMessage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const BROADCAST_BOX: &str = "broadcast";
const MAX_LEGACY_INBOX_ENTRIES: usize = 500;
const DEFAULT_MAX_CUR_MESSAGES: usize = 1000;

#[derive(Serialize, Deserialize, Debug, Clone)]
struct LegacyInboxMessage {
    pub sender: String,
    pub content: String,
    pub timestamp: String,
}

pub struct MailboxManager {
    messages_dir: PathBuf,
    agents_dir: PathBuf,
}

impl MailboxManager {
    pub fn new(dft_dir: &Path) -> Self {
        Self {
            messages_dir: dft_dir.join("messages"),
            agents_dir: dft_dir.join("agents"),
        }
    }

    fn init_maildir(&self, box_name: &str) -> Result<PathBuf, AgentError> {
        let box_dir = self.messages_dir.join(box_name);
        fs::create_dir_all(box_dir.join("tmp"))?;
        fs::create_dir_all(box_dir.join("new"))?;
        fs::create_dir_all(box_dir.join("cur"))?;
        Ok(box_dir)
    }

    fn deliver_to_maildir(&self, box_name: &str, msg: &AgentMessage) -> Result<(), AgentError> {
        let box_dir = self.init_maildir(box_name)?;
        let new_path = box_dir.join("new").join(format!("{}.json", msg.id));
        let json = serde_json::to_string_pretty(msg)?;
        atomic_write_bytes_via_dir(&box_dir.join("tmp"), &new_path, json.as_bytes())
    }

    fn broadcast_read_path(&self, agent_name: &str) -> PathBuf {
        self.messages_dir
            .join(agent_name)
            .join("broadcast_read.json")
    }

    fn broadcast_read_lock_path(&self, agent_name: &str) -> PathBuf {
        self.messages_dir
            .join(agent_name)
            .join(".broadcast_read.lock")
    }

    fn load_broadcast_read_set(&self, agent_name: &str) -> HashSet<String> {
        let path = self.broadcast_read_path(agent_name);
        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(ids) = serde_json::from_str::<HashSet<String>>(&content) {
                return ids;
            }
        }
        HashSet::new()
    }

    fn record_broadcast_read(&self, agent_name: &str, message_id: &str) -> Result<(), AgentError> {
        let agent_box = self.messages_dir.join(agent_name);
        fs::create_dir_all(&agent_box)?;

        let _lock = FileLockGuard::acquire(&self.broadcast_read_lock_path(agent_name))?;
        let read_path = self.broadcast_read_path(agent_name);

        let mut read_ids: BTreeSet<String> = match fs::read_to_string(&read_path) {
            Ok(content) if !content.trim().is_empty() => {
                serde_json::from_str::<BTreeSet<String>>(&content).unwrap_or_default()
            }
            _ => BTreeSet::new(),
        };

        read_ids.insert(message_id.to_string());
        let json = serde_json::to_string_pretty(&read_ids)?;
        atomic_write_bytes(&read_path, json.as_bytes())
    }

    fn dual_write_legacy_inbox(&self, sender: &str, content: &str, timestamp_iso: &str) {
        let lock_path = self.agents_dir.join(".global_inbox.lock");
        let Ok(_lock) = FileLockGuard::acquire(&lock_path) else {
            return;
        };

        let inbox_file = self.agents_dir.join("global_inbox.json");
        let mut messages: Vec<LegacyInboxMessage> = fs::read_to_string(&inbox_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        messages.push(LegacyInboxMessage {
            sender: sender.to_string(),
            content: content.to_string(),
            timestamp: timestamp_iso.to_string(),
        });

        if messages.len() > MAX_LEGACY_INBOX_ENTRIES {
            let excess = messages.len() - MAX_LEGACY_INBOX_ENTRIES;
            messages.drain(..excess);
        }

        if let Ok(serialized) = serde_json::to_string_pretty(&messages) {
            let _ = atomic_write_bytes(&inbox_file, serialized.as_bytes());
        }
    }

    pub fn broadcast(
        &self,
        sender: &str,
        subject: &str,
        body: &str,
    ) -> Result<AgentMessage, AgentError> {
        AgentIdentity::validate_name(sender)?;
        let msg = AgentMessage::new_broadcast(sender, subject, body);
        self.deliver_to_maildir(BROADCAST_BOX, &msg)?;
        self.dual_write_legacy_inbox(sender, body, &msg.timestamp_iso);
        Ok(msg)
    }

    pub fn send(
        &self,
        sender: &str,
        recipient: &str,
        subject: &str,
        body: &str,
    ) -> Result<AgentMessage, AgentError> {
        AgentIdentity::validate_name(sender)?;
        AgentIdentity::validate_name(recipient)?;
        let msg = AgentMessage::new_direct(sender, recipient, subject, body);
        self.deliver_to_maildir(recipient, &msg)?;
        Ok(msg)
    }

    fn read_dir_messages(&self, dir: &Path, is_cur: bool) -> Vec<AgentMessage> {
        let mut msgs = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().map(|e| e == "json").unwrap_or(false) {
                    if let Ok(content) = fs::read_to_string(&path) {
                        if let Ok(mut msg) = serde_json::from_str::<AgentMessage>(&content) {
                            msg.read = is_cur;
                            msgs.push(msg);
                        }
                    }
                }
            }
        }
        msgs
    }

    pub fn inbox(
        &self,
        recipient: Option<&str>,
        unread_only: bool,
    ) -> Result<Vec<AgentMessage>, AgentError> {
        if let Some(agent) = recipient {
            AgentIdentity::validate_name(agent)?;
        }

        let agent_read_broadcasts: HashSet<String> = recipient
            .map(|agent| self.load_broadcast_read_set(agent))
            .unwrap_or_default();

        let mut results = Vec::new();
        let mut seen_broadcast_keys: HashSet<(String, String)> = HashSet::new();

        // 1. Read broadcast box (both new/ and cur/ so deduplication never resurrects read broadcasts)
        let broadcast_dir = self.messages_dir.join(BROADCAST_BOX);
        if broadcast_dir.exists() {
            for mut msg in self.read_dir_messages(&broadcast_dir.join("new"), false) {
                if agent_read_broadcasts.contains(&msg.id) {
                    msg.read = true;
                }
                seen_broadcast_keys.insert((msg.sender.clone(), msg.body.clone()));
                if !unread_only || !msg.read {
                    results.push(msg);
                }
            }
            for msg in self.read_dir_messages(&broadcast_dir.join("cur"), true) {
                seen_broadcast_keys.insert((msg.sender.clone(), msg.body.clone()));
                if !unread_only {
                    results.push(msg);
                }
            }
        }

        // 2. Read recipient-specific box if provided
        if let Some(agent) = recipient {
            let agent_box = self.messages_dir.join(agent);
            if agent_box.exists() {
                results.extend(self.read_dir_messages(&agent_box.join("new"), false));
                if !unread_only {
                    results.extend(self.read_dir_messages(&agent_box.join("cur"), true));
                }
            }
        }

        // 3. Fallback / legacy messages in global_inbox.json
        let legacy_file = self.agents_dir.join("global_inbox.json");
        if let Ok(content) = fs::read_to_string(&legacy_file) {
            if let Ok(legacy_msgs) = serde_json::from_str::<Vec<LegacyInboxMessage>>(&content) {
                for (i, lm) in legacy_msgs.into_iter().enumerate() {
                    if seen_broadcast_keys.contains(&(lm.sender.clone(), lm.content.clone())) {
                        continue;
                    }
                    let id = format!("legacy-{}", i);
                    let is_read = agent_read_broadcasts.contains(&id);
                    if unread_only && is_read {
                        continue;
                    }
                    let timestamp = chrono::DateTime::parse_from_rfc3339(&lm.timestamp)
                        .map(|dt| dt.timestamp().max(0) as u64)
                        .unwrap_or(0);
                    results.push(AgentMessage {
                        id,
                        sender: lm.sender,
                        recipient: None,
                        timestamp,
                        timestamp_iso: lm.timestamp,
                        subject: "broadcast".to_string(),
                        body: lm.content,
                        read: is_read,
                        dimension: None,
                        in_reply_to: None,
                    });
                }
            }
        }

        if unread_only {
            results.retain(|m| !m.read);
        }

        // Sort chronologically ascending (with deterministic ID tiebreaker)
        results.sort_by(|a, b| {
            a.timestamp_iso
                .cmp(&b.timestamp_iso)
                .then_with(|| a.id.cmp(&b.id))
        });

        Ok(results)
    }

    fn move_maildir_new_to_cur(&self, box_dir: &Path, message_id: &str) -> Result<(), AgentError> {
        let new_path = box_dir.join("new").join(format!("{}.json", message_id));
        let cur_path = box_dir.join("cur").join(format!("{}.json", message_id));
        let tmp_dir = box_dir.join("tmp");

        let content = fs::read_to_string(&new_path)?;
        let mut msg = serde_json::from_str::<AgentMessage>(&content)?;
        msg.read = true;
        let json = serde_json::to_string_pretty(&msg)?;

        // Write atomically via tmp/ + sync_all() + persist() to cur/, then remove new/
        atomic_write_bytes_via_dir(&tmp_dir, &cur_path, json.as_bytes())?;
        if let Err(e) = fs::remove_file(&new_path) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(AgentError::Io(e));
            }
        }

        Ok(())
    }

    fn legacy_message_exists(&self, message_id: &str) -> bool {
        let Some(idx_str) = message_id.strip_prefix("legacy-") else {
            return false;
        };
        let Ok(idx) = idx_str.parse::<usize>() else {
            return false;
        };
        let legacy_file = self.agents_dir.join("global_inbox.json");
        fs::read_to_string(&legacy_file)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<LegacyInboxMessage>>(&s).ok())
            .map(|msgs| idx < msgs.len())
            .unwrap_or(false)
    }

    pub fn mark_read(&self, message_id: &str, recipient: Option<&str>) -> Result<(), AgentError> {
        AgentMessage::validate_id(message_id)?;
        if let Some(agent) = recipient {
            AgentIdentity::validate_name(agent)?;
        }

        if let Some(agent) = recipient {
            // 1. Check direct mailbox for this agent
            let agent_box = self.messages_dir.join(agent);
            let direct_new = agent_box.join("new").join(format!("{}.json", message_id));
            let direct_cur = agent_box.join("cur").join(format!("{}.json", message_id));

            if direct_new.is_file() {
                self.move_maildir_new_to_cur(&agent_box, message_id)?;
                let _ = self.prune_messages(agent, DEFAULT_MAX_CUR_MESSAGES);
                return Ok(());
            }
            if direct_cur.is_file() {
                return Ok(());
            }

            // 2. Check shared broadcast mailbox — record per-agent read state without mutating
            // the shared broadcast/new/<id>.json for other agents.
            let broadcast_dir = self.messages_dir.join(BROADCAST_BOX);
            let bcast_new = broadcast_dir
                .join("new")
                .join(format!("{}.json", message_id));
            let bcast_cur = broadcast_dir
                .join("cur")
                .join(format!("{}.json", message_id));

            if bcast_new.is_file() || bcast_cur.is_file() || self.legacy_message_exists(message_id)
            {
                self.record_broadcast_read(agent, message_id)?;
                return Ok(());
            }

            return Err(AgentError::MessageNotFound(message_id.to_string()));
        }

        // Global mark_read (recipient = None): operates on broadcast box
        let broadcast_dir = self.messages_dir.join(BROADCAST_BOX);
        let bcast_new = broadcast_dir
            .join("new")
            .join(format!("{}.json", message_id));
        let bcast_cur = broadcast_dir
            .join("cur")
            .join(format!("{}.json", message_id));

        if bcast_new.is_file() {
            self.move_maildir_new_to_cur(&broadcast_dir, message_id)?;
            return Ok(());
        }
        if bcast_cur.is_file() {
            return Ok(());
        }

        Err(AgentError::MessageNotFound(message_id.to_string()))
    }

    /// Prunes read messages in `messages/<agent_name>/cur/`, keeping at most
    /// `max_read_messages` newest messages and deleting older ones.
    ///
    /// Returns the number of message files removed.
    pub fn prune_messages(
        &self,
        agent_name: &str,
        max_read_messages: usize,
    ) -> Result<usize, AgentError> {
        AgentIdentity::validate_name(agent_name)?;

        let cur_dir = self.messages_dir.join(agent_name).join("cur");
        if !cur_dir.is_dir() {
            return Ok(0);
        }

        let mut entries: Vec<(String, u64, String, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&cur_dir)?.flatten() {
            let path = entry.path();
            if path.extension().map(|e| e == "json").unwrap_or(false) {
                let file_name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();

                let (ts_iso, seq) = fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<AgentMessage>(&s).ok())
                    .map(|msg| {
                        let seq = msg
                            .id
                            .rsplit('-')
                            .next()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        (msg.timestamp_iso, seq)
                    })
                    .unwrap_or_else(|| (String::new(), 0));

                entries.push((ts_iso, seq, file_name, path));
            }
        }

        if entries.len() <= max_read_messages {
            return Ok(0);
        }

        // Sort oldest first
        entries.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        let to_remove = entries.len() - max_read_messages;
        let mut removed = 0usize;
        for (_, _, _, path) in entries.into_iter().take(to_remove) {
            match fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(AgentError::Io(e)),
            }
        }

        Ok(removed)
    }
}
