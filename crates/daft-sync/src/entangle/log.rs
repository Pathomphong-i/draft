use crate::error::SyncError;
use crate::io_util::{rotate_log_if_needed, FileLockGuard, MAX_LOG_SIZE_BYTES};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntangleEvent {
    pub event_id: String,
    pub timestamp: DateTime<Utc>,
    pub rule_id: String,
    pub source_dim: String,
    pub target_dim: String,
    pub path: String,
    pub source_hash: String,
    pub target_previous_hash: String,
    pub action: String,
    pub session_id: String,
    pub status: String,
}

pub struct AuditLogger;

impl AuditLogger {
    pub fn append(entangle_dir: &Path, event: &EntangleEvent) -> Result<(), SyncError> {
        Self::append_batch(entangle_dir, std::slice::from_ref(event))
    }

    /// Appends a batch of events under an exclusive lock, rotating `log.jsonl` at 10 MiB
    /// and issuing a single `sync_data()` at the end of the batch.
    pub fn append_batch(entangle_dir: &Path, events: &[EntangleEvent]) -> Result<(), SyncError> {
        if events.is_empty() {
            return Ok(());
        }

        fs::create_dir_all(entangle_dir)?;
        let _lock = FileLockGuard::acquire(&entangle_dir.join(".log.jsonl.lock"))?;
        let log_file = entangle_dir.join("log.jsonl");
        rotate_log_if_needed(&log_file, MAX_LOG_SIZE_BYTES)?;

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file)?;
        let mut writer = BufWriter::new(file);

        for event in events {
            let line = serde_json::to_string(event)?;
            writeln!(writer, "{}", line)?;
        }

        writer.flush()?;
        writer.get_ref().sync_data()?;
        Ok(())
    }

    pub fn read_events(
        entangle_dir: &Path,
        limit: Option<usize>,
    ) -> Result<Vec<EntangleEvent>, SyncError> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }

        let log_file = entangle_dir.join("log.jsonl");
        if !log_file.exists() {
            return Ok(Vec::new());
        }

        let file = fs::File::open(&log_file)?;
        let reader = BufReader::new(file);

        if let Some(n) = limit {
            let mut ring: VecDeque<EntangleEvent> = VecDeque::with_capacity(n.min(1024));
            for line in reader.lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<EntangleEvent>(&line) {
                    if ring.len() == n {
                        ring.pop_front();
                    }
                    ring.push_back(ev);
                }
            }
            Ok(ring.into_iter().collect())
        } else {
            let mut events = Vec::new();
            for line in reader.lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<EntangleEvent>(&line) {
                    events.push(ev);
                }
            }
            Ok(events)
        }
    }
}
