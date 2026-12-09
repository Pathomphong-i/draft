use crate::cronos::config::SyncStrategy;
use crate::cronos::update_dimension_head;
use crate::error::SyncError;
use crate::io_util::{atomic_write_bytes, FileLockGuard};
use chrono::{DateTime, Utc};
use daft_core::cas::ObjectId;
use daft_core::merge::checkout_tree;
use daft_core::object::Commit;
use daft_core::Repository;
use daft_dimension::{validate_dimension_name, DimensionRepository};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Maximum number of completed-transaction WAL records retained after compaction.
pub const MAX_RETAINED_COMPLETED_RECORDS: usize = 1000;

static WAL_SEQ_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum WalStep {
    TxBegin {
        source_dim: String,
        target_dim: String,
        strategy: SyncStrategy,
        source_head: String,
        target_head: String,
    },
    LocksAcquired {
        dimensions: Vec<String>,
    },
    TreePrepared {
        base_commit: Option<String>,
        result_tree_oid: String,
    },
    CommitCreated {
        commit_oid: String,
    },
    HeadUpdated {
        target_dim: String,
        old_oid: String,
        new_oid: String,
    },
    WorkspaceUpdated {
        files_updated: usize,
    },
    TxCommit {
        completion_time: DateTime<Utc>,
    },
    TxAbort {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalRecord {
    pub seq: u64,
    pub tx_id: String,
    pub timestamp: DateTime<Utc>,
    pub step: WalStep,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecoveryReport {
    pub transactions_analyzed: usize,
    pub recovered_transactions: usize,
    pub rolled_back: usize,
    pub errors: Vec<String>,
}

pub struct WalEngine {
    wal_path: PathBuf,
}

impl WalEngine {
    pub fn new(cronos_dir: &Path) -> Self {
        Self {
            wal_path: cronos_dir.join("wal.log"),
        }
    }

    fn cronos_dir(&self) -> &Path {
        self.wal_path.parent().unwrap_or_else(|| Path::new("."))
    }

    fn lock_path(&self) -> PathBuf {
        self.cronos_dir().join(".wal.lock")
    }

    fn seq_file_path(&self) -> PathBuf {
        self.cronos_dir().join(".wal.seq")
    }

    fn read_disk_max_seq_unlocked(&self) -> u64 {
        let mut max_seq = fs::read_to_string(self.seq_file_path())
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);

        if max_seq == 0 && self.wal_path.exists() {
            if let Ok(file) = fs::File::open(&self.wal_path) {
                let reader = BufReader::new(file);
                for line in reader.lines().map_while(Result::ok) {
                    if let Ok(rec) = serde_json::from_str::<WalRecord>(&line) {
                        if rec.seq > max_seq {
                            max_seq = rec.seq;
                        }
                    }
                }
            }
        }

        max_seq
    }

    fn next_seq_unlocked(&self) -> Result<u64, SyncError> {
        let disk_max = self.read_disk_max_seq_unlocked();
        let mut cur = WAL_SEQ_COUNTER.load(Ordering::SeqCst);
        let next = loop {
            let candidate = cur.max(disk_max).saturating_add(1);
            match WAL_SEQ_COUNTER.compare_exchange_weak(
                cur,
                candidate,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break candidate,
                Err(actual) => cur = actual,
            }
        };

        let seq_path = self.seq_file_path();
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&seq_path)
        {
            let _ = writeln!(f, "{}", next);
        }

        Ok(next)
    }

    fn read_records_unlocked(
        &self,
        allow_corrupt_trailing: bool,
    ) -> Result<(Vec<WalRecord>, bool), SyncError> {
        if !self.wal_path.exists() {
            return Ok((Vec::new(), false));
        }

        let file = fs::File::open(&self.wal_path)?;
        let reader = BufReader::new(file);
        let mut non_empty_lines: Vec<(usize, String)> = Vec::new();

        for (idx, line) in reader.lines().enumerate() {
            let line = line?;
            if !line.trim().is_empty() {
                non_empty_lines.push((idx + 1, line));
            }
        }

        let total = non_empty_lines.len();
        let mut records = Vec::with_capacity(total);
        let mut had_corrupt_trailing = false;

        for (pos, (line_no, line)) in non_empty_lines.into_iter().enumerate() {
            match serde_json::from_str::<WalRecord>(&line) {
                Ok(rec) => records.push(rec),
                Err(e) => {
                    let is_last = pos + 1 == total;
                    if is_last && allow_corrupt_trailing {
                        had_corrupt_trailing = true;
                    } else {
                        return Err(SyncError::WalError(format!(
                            "Malformed WAL record at line {}: {}",
                            line_no, e
                        )));
                    }
                }
            }
        }

        Ok((records, had_corrupt_trailing))
    }

    fn rewrite_wal_unlocked(&self, records: &[WalRecord]) -> Result<(), SyncError> {
        let mut buf = String::new();
        for rec in records {
            let line = serde_json::to_string(rec)?;
            buf.push_str(&line);
            buf.push('\n');
        }
        atomic_write_bytes(&self.wal_path, buf.as_bytes())?;
        Ok(())
    }

    fn compact_records_in_memory(
        records: Vec<WalRecord>,
        max_completed_records: usize,
    ) -> (Vec<WalRecord>, usize) {
        let mut tx_completed: HashMap<String, bool> = HashMap::new();
        for rec in &records {
            let entry = tx_completed.entry(rec.tx_id.clone()).or_insert(false);
            if matches!(rec.step, WalStep::TxCommit { .. } | WalStep::TxAbort { .. }) {
                *entry = true;
            }
        }

        let mut completed_indices = Vec::new();
        for (idx, rec) in records.iter().enumerate() {
            if tx_completed.get(&rec.tx_id).copied().unwrap_or(false) {
                completed_indices.push(idx);
            }
        }

        if completed_indices.len() <= max_completed_records {
            return (records, 0);
        }

        let drop_count = completed_indices.len() - max_completed_records;
        let drop_set: HashSet<usize> = completed_indices.into_iter().take(drop_count).collect();
        let kept: Vec<WalRecord> = records
            .into_iter()
            .enumerate()
            .filter_map(|(idx, rec)| {
                if drop_set.contains(&idx) {
                    None
                } else {
                    Some(rec)
                }
            })
            .collect();
        (kept, drop_count)
    }

    pub fn append(&self, tx_id: &str, step: WalStep) -> Result<u64, SyncError> {
        fs::create_dir_all(self.cronos_dir())?;
        let _lock = FileLockGuard::acquire(&self.lock_path())?;

        // O(1) check: if a truncated partial trailing record (missing trailing newline) exists
        // from a prior crash, clean it up before appending so the new record is on its own line.
        if let Ok(mut existing_file) = fs::File::open(&self.wal_path) {
            let len = existing_file.metadata().map(|m| m.len()).unwrap_or(0);
            if len > 0 {
                let mut last_byte = [0u8; 1];
                if existing_file.seek(SeekFrom::End(-1)).is_ok()
                    && existing_file.read_exact(&mut last_byte).is_ok()
                    && last_byte[0] != b'\n'
                {
                    let (existing, had_corrupt_trailing) = self.read_records_unlocked(true)?;
                    if had_corrupt_trailing {
                        self.rewrite_wal_unlocked(&existing)?;
                    }
                }
            }
        }

        let seq = self.next_seq_unlocked()?;
        let record = WalRecord {
            seq,
            tx_id: tx_id.to_string(),
            timestamp: Utc::now(),
            step,
        };

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.wal_path)?;

        let json = serde_json::to_string(&record)?;
        writeln!(file, "{}", json)?;
        file.sync_data()?;
        Ok(seq)
    }

    pub fn read_all(&self) -> Result<Vec<WalRecord>, SyncError> {
        if !self.wal_path.exists() {
            return Ok(Vec::new());
        }
        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        let (records, _) = self.read_records_unlocked(true)?;
        Ok(records)
    }

    /// Strictly verifies WAL integrity, returning an error if ANY line (mid-file or trailing)
    /// is corrupted or unparseable.
    pub fn verify(&self) -> Result<usize, SyncError> {
        if !self.wal_path.exists() {
            return Ok(0);
        }
        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        let (records, _) = self.read_records_unlocked(false)?;
        Ok(records.len())
    }

    /// Compacts completed WAL records down to at most `max_completed_records` while retaining
    /// all in-flight (uncommitted and unaborted) transactions. Returns the number of records dropped.
    pub fn compact(&self, max_completed_records: usize) -> Result<usize, SyncError> {
        if !self.wal_path.exists() {
            return Ok(0);
        }
        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        let (records, had_corrupt_trailing) = self.read_records_unlocked(true)?;
        let (compacted, dropped) = Self::compact_records_in_memory(records, max_completed_records);
        if dropped > 0 || had_corrupt_trailing {
            self.rewrite_wal_unlocked(&compacted)?;
        }
        Ok(dropped)
    }

    /// Backward-compatible WAL log recovery without repository rollback context.
    pub fn recover(&self) -> Result<RecoveryReport, SyncError> {
        self.recover_internal(None)
    }

    /// Full crash recovery with repository rollback:
    /// - Restores `old_oid` on `target_dim` (both dimension HEAD and symbolic mainline ref)
    ///   and checks out `old_oid`'s tree into the target workspace whenever an interrupted
    ///   transaction updated HEAD without completing workspace checkout (or vice versa).
    /// - Compacts completed WAL records once they exceed `MAX_RETAINED_COMPLETED_RECORDS`.
    pub fn recover_with_repo(&self, repo: &Repository) -> Result<RecoveryReport, SyncError> {
        self.recover_internal(Some(repo))
    }

    fn rollback_dimension_state(
        repo: &Repository,
        target_dim: &str,
        old_oid_hex: &str,
        restore_head: bool,
    ) -> Result<(), SyncError> {
        validate_dimension_name(target_dim)?;
        if old_oid_hex.trim().is_empty() {
            return Ok(());
        }

        let old_oid = ObjectId::from_hex(old_oid_hex.trim()).map_err(|e| {
            SyncError::WalError(format!(
                "Invalid rollback commit OID '{}' for dimension '{}': {}",
                old_oid_hex, target_dim, e
            ))
        })?;

        let repo_arc = Arc::new(repo.clone());
        let target_repo = DimensionRepository::for_dimension(Arc::clone(&repo_arc), target_dim)?;

        let cas = repo.cas().as_ref();
        let raw = cas.read_raw(&old_oid).map_err(daft_core::DaftError::from)?;
        let old_commit = Commit::deserialize(&raw.data).map_err(daft_core::DaftError::from)?;

        let workdir = target_repo.workdir();
        fs::create_dir_all(workdir)?;
        let mut idx = target_repo.index().unwrap_or_default();
        checkout_tree(cas, &old_commit.tree, workdir, &mut idx)?;
        target_repo
            .write_index(&idx)
            .map_err(daft_core::DaftError::from)?;

        if restore_head {
            update_dimension_head(repo, &target_repo, target_dim, old_oid)?;
        }

        Ok(())
    }

    fn recover_internal(&self, repo: Option<&Repository>) -> Result<RecoveryReport, SyncError> {
        if !self.wal_path.exists() {
            return Ok(RecoveryReport::default());
        }

        let _lock = FileLockGuard::acquire(&self.lock_path())?;
        let (mut records, had_corrupt_trailing) = self.read_records_unlocked(true)?;
        let mut report = RecoveryReport::default();

        let mut tx_order: Vec<String> = Vec::new();
        let mut tx_steps: HashMap<String, Vec<WalStep>> = HashMap::new();

        for r in &records {
            if !tx_steps.contains_key(&r.tx_id) {
                tx_order.push(r.tx_id.clone());
            }
            tx_steps
                .entry(r.tx_id.clone())
                .or_default()
                .push(r.step.clone());
        }

        report.transactions_analyzed = tx_order.len();
        let mut new_records: Vec<WalRecord> = Vec::new();

        for tx_id in tx_order {
            let Some(steps) = tx_steps.get(&tx_id) else {
                continue;
            };
            let has_commit = steps.iter().any(|s| matches!(s, WalStep::TxCommit { .. }));
            let has_abort = steps.iter().any(|s| matches!(s, WalStep::TxAbort { .. }));

            if !has_commit && !has_abort {
                let has_head_updated = steps
                    .iter()
                    .any(|s| matches!(s, WalStep::HeadUpdated { .. }));
                let has_ws_updated = steps
                    .iter()
                    .any(|s| matches!(s, WalStep::WorkspaceUpdated { .. }));

                if has_head_updated && has_ws_updated {
                    let seq = self.next_seq_unlocked()?;
                    new_records.push(WalRecord {
                        seq,
                        tx_id: tx_id.clone(),
                        timestamp: Utc::now(),
                        step: WalStep::TxCommit {
                            completion_time: Utc::now(),
                        },
                    });
                    report.recovered_transactions += 1;
                } else {
                    let mut abort_reason =
                        "Interrupted transaction rolled back on startup".to_string();

                    if let Some(repo) = repo {
                        if has_head_updated && !has_ws_updated {
                            if let Some(WalStep::HeadUpdated {
                                target_dim,
                                old_oid,
                                ..
                            }) = steps
                                .iter()
                                .rev()
                                .find(|s| matches!(s, WalStep::HeadUpdated { .. }))
                            {
                                if let Err(e) =
                                    Self::rollback_dimension_state(repo, target_dim, old_oid, true)
                                {
                                    let msg = format!(
                                        "Failed to roll back tx '{}' on '{}': {}",
                                        tx_id, target_dim, e
                                    );
                                    report.errors.push(msg.clone());
                                    abort_reason = msg;
                                } else {
                                    abort_reason = format!(
                                        "Interrupted transaction rolled back '{}' to {}",
                                        target_dim, old_oid
                                    );
                                }
                            }
                        } else if !has_head_updated && has_ws_updated {
                            if let Some(WalStep::TxBegin {
                                target_dim,
                                target_head,
                                ..
                            }) = steps.iter().find(|s| matches!(s, WalStep::TxBegin { .. }))
                            {
                                if !target_head.is_empty() {
                                    if let Err(e) = Self::rollback_dimension_state(
                                        repo,
                                        target_dim,
                                        target_head,
                                        false,
                                    ) {
                                        let msg = format!(
                                            "Failed to restore workspace for tx '{}' on '{}': {}",
                                            tx_id, target_dim, e
                                        );
                                        report.errors.push(msg.clone());
                                        abort_reason = msg;
                                    } else {
                                        abort_reason = format!(
                                            "Interrupted workspace update restored '{}' to {}",
                                            target_dim, target_head
                                        );
                                    }
                                }
                            }
                        }
                    }

                    let seq = self.next_seq_unlocked()?;
                    new_records.push(WalRecord {
                        seq,
                        tx_id: tx_id.clone(),
                        timestamp: Utc::now(),
                        step: WalStep::TxAbort {
                            reason: abort_reason,
                        },
                    });
                    report.rolled_back += 1;
                }
            }
        }

        records.extend(new_records.iter().cloned());

        let (compacted, dropped) =
            Self::compact_records_in_memory(records, MAX_RETAINED_COMPLETED_RECORDS);

        if had_corrupt_trailing || dropped > 0 {
            self.rewrite_wal_unlocked(&compacted)?;
        } else if !new_records.is_empty() {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.wal_path)?;
            for rec in &new_records {
                let json = serde_json::to_string(rec)?;
                writeln!(file, "{}", json)?;
            }
            file.sync_data()?;
        }

        Ok(report)
    }
}
