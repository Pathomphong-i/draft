use crate::error::AwarenessError;
use crate::fs_util::{is_regular_file_modified, metadata_mtime};
use chrono::{DateTime, Utc};
use daft_core::diff::tree::flatten_tree;
use daft_core::index::{IndexEntry, Stage};
use daft_core::object::Commit;
use daft_core::Repository;
use daft_dimension::DimensionRepository;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const WATCH_CHANNEL_CAPACITY: usize = 1024;
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathActivity {
    pub path: PathBuf,
    pub dimensions: Vec<String>,
    pub touch_count: usize,
    pub is_hot: bool,
    pub last_modified: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RadarReport {
    pub scanned_dimensions: Vec<String>,
    pub total_active_files: usize,
    pub hot_zones: Vec<PathActivity>,
    pub activities: Vec<PathActivity>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RadarEvent {
    HotZoneEntered {
        path: PathBuf,
        dimensions: Vec<String>,
        touch_count: usize,
    },
    HotZoneCleared {
        path: PathBuf,
        remaining_dimensions: Vec<String>,
    },
    FileModified {
        dimension: String,
        path: PathBuf,
    },
    FileReverted {
        dimension: String,
        path: PathBuf,
    },
}

pub struct WatchHandle {
    stop_state: Arc<(Mutex<bool>, Condvar)>,
    thread_handle: Option<JoinHandle<()>>,
}

impl WatchHandle {
    fn shutdown(&mut self) {
        {
            let (lock, cvar) = &*self.stop_state;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(h) = self.thread_handle.take() {
            let _ = h.join();
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct RadarSubsystem {
    repo: Arc<Repository>,
}

impl RadarSubsystem {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    /// Discovers all available dimensions including mainline.
    pub fn discover_dimensions(&self) -> Vec<String> {
        let mut dims = vec!["mainline".to_string()];
        let dims_dir = self.repo.dft_dir().join("dimensions");
        if let Ok(entries) = fs::read_dir(dims_dir) {
            for entry in entries.flatten() {
                if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name == "mainline"
                        || name.starts_with('.')
                        || daft_dimension::validate_dimension_name(&name).is_err()
                    {
                        continue;
                    }
                    if !dims.contains(&name) {
                        dims.push(name);
                    }
                }
            }
        }
        dims.sort();
        dims
    }

    /// Scans a single dimension for dirty or active files.
    fn scan_dimension(
        repo: &Arc<Repository>,
        dimension: &str,
    ) -> Result<(String, HashMap<String, DateTime<Utc>>), AwarenessError> {
        let dim_repo = DimensionRepository::for_dimension(Arc::clone(repo), dimension)?;
        let mut active_files: HashMap<String, DateTime<Utc>> = HashMap::new();

        // 1. Get HEAD tree files
        let mut head_files = BTreeMap::new();
        if let Some(head_oid) = dim_repo.head_commit() {
            if let Ok(raw) = repo.cas().read_raw(&head_oid) {
                if let Ok(commit) = Commit::deserialize(&raw.data) {
                    let _ = flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut head_files);
                }
            }
        }

        // 2. Check staged index and build O(1) lookup map for Stage::Normal entries
        let index_exists = dim_repo.index_path().exists();
        let index_file_mtime = fs::metadata(dim_repo.index_path())
            .ok()
            .map(|m| metadata_mtime(&m));
        let index = dim_repo.index().unwrap_or_default();
        let mut index_map: HashMap<&str, &IndexEntry> =
            HashMap::with_capacity(index.entries().len());

        for entry in index.entries() {
            if entry.stage() != Stage::Normal {
                // Unmerged conflict entries are always active
                let mtime =
                    DateTime::<Utc>::from_timestamp(entry.mtime.sec as i64, entry.mtime.nsec)
                        .unwrap_or_else(Utc::now);
                active_files.insert(entry.path.clone(), mtime);
                continue;
            }

            index_map.insert(entry.path.as_str(), entry);

            let is_dirty = match head_files.get(&entry.path) {
                Some((_mode, head_oid)) => entry.oid != *head_oid,
                None => true,
            };
            if is_dirty {
                let mtime =
                    DateTime::<Utc>::from_timestamp(entry.mtime.sec as i64, entry.mtime.nsec)
                        .unwrap_or_else(Utc::now);
                active_files.insert(entry.path.clone(), mtime);
            }
        }

        // Detect staged deletions (present in HEAD tree, removed from existing index)
        if index_exists {
            let now = Utc::now();
            for head_path in head_files.keys() {
                if !index_map.contains_key(head_path.as_str()) {
                    active_files.entry(head_path.clone()).or_insert(now);
                }
            }
        }

        // 3. Check workspace directory (skip bare repositories where workdir == dft_dir)
        let workdir = dim_repo.workdir();
        if workdir != repo.dft_dir() && workdir.exists() {
            let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(workdir);
            for entry in WalkDir::new(workdir)
                .into_iter()
                .filter_entry(|e| !ignore.should_prune_entry(e, workdir))
                .filter_map(|e| e.ok())
            {
                if entry.file_type().is_file() {
                    if let Ok(rel) = entry.path().strip_prefix(workdir) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if ignore.is_ignored(&rel_str, false) {
                            continue;
                        }

                        if let Some(idx_entry) = index_map.get(rel_str.as_str()) {
                            if let Ok(meta) = entry.metadata() {
                                if is_regular_file_modified(
                                    entry.path(),
                                    &meta,
                                    idx_entry,
                                    index_file_mtime,
                                )
                                .unwrap_or(false)
                                {
                                    let mtime = meta
                                        .modified()
                                        .ok()
                                        .map(DateTime::<Utc>::from)
                                        .unwrap_or_else(Utc::now);
                                    active_files.insert(rel_str, mtime);
                                }
                            }
                        } else {
                            // Untracked file
                            let mtime = entry
                                .metadata()
                                .ok()
                                .and_then(|m| m.modified().ok())
                                .map(DateTime::<Utc>::from)
                                .unwrap_or_else(Utc::now);
                            active_files.insert(rel_str, mtime);
                        }
                    }
                }
            }

            // Detect unstaged deletions: tracked Stage::Normal entries missing on disk
            for (&path, idx_entry) in &index_map {
                let full_path = workdir.join(path);
                if fs::symlink_metadata(&full_path).is_err() {
                    let mtime = DateTime::<Utc>::from_timestamp(
                        idx_entry.mtime.sec as i64,
                        idx_entry.mtime.nsec,
                    )
                    .unwrap_or_else(Utc::now);
                    active_files.entry(path.to_string()).or_insert(mtime);
                }
            }
        }

        Ok((dimension.to_string(), active_files))
    }

    /// Executes a parallel concurrency scan across all dimensions.
    pub fn scan(&self, threshold: usize) -> Result<RadarReport, AwarenessError> {
        let dimensions = self.discover_dimensions();

        let results: Vec<(String, HashMap<String, DateTime<Utc>>)> = dimensions
            .par_iter()
            .filter_map(|dim| Self::scan_dimension(&self.repo, dim).ok())
            .collect();

        let mut path_map: BTreeMap<String, (Vec<String>, DateTime<Utc>)> = BTreeMap::new();

        for (dim, active_files) in results {
            for (path, mtime) in active_files {
                let entry = path_map.entry(path).or_insert_with(|| (Vec::new(), mtime));
                entry.0.push(dim.clone());
                if mtime > entry.1 {
                    entry.1 = mtime;
                }
            }
        }

        let mut activities = Vec::new();
        let mut hot_zones = Vec::new();

        for (path_str, (mut dims, last_mod)) in path_map {
            dims.sort();
            dims.dedup();
            let touch_count = dims.len();
            let is_hot = touch_count >= threshold;

            let act = PathActivity {
                path: PathBuf::from(path_str),
                dimensions: dims,
                touch_count,
                is_hot,
                last_modified: last_mod,
            };

            if is_hot {
                hot_zones.push(act.clone());
            }
            activities.push(act);
        }

        hot_zones.sort_by(|a, b| {
            b.touch_count
                .cmp(&a.touch_count)
                .then_with(|| a.path.cmp(&b.path))
        });
        activities.sort_by(|a, b| {
            b.touch_count
                .cmp(&a.touch_count)
                .then_with(|| a.path.cmp(&b.path))
        });

        let total_active_files = activities.len();

        Ok(RadarReport {
            scanned_dimensions: dimensions,
            total_active_files,
            hot_zones,
            activities,
        })
    }

    /// Checks if a specific path is being touched in any dimension.
    pub fn inspect_path(&self, target_path: &Path) -> Result<Option<PathActivity>, AwarenessError> {
        let report = self.scan(1)?;
        let normalized = crate::territory::glob::normalize_glob(&target_path.to_string_lossy());
        let target_str = normalized.trim_end_matches('/');

        if target_str.is_empty() || target_str == "." {
            return Ok(report.activities.into_iter().next());
        }

        let dir_prefix = format!("{}/", target_str);
        for act in report.activities {
            let act_str = act.path.to_string_lossy().replace('\\', "/");
            if act_str == target_str || act_str.starts_with(&dir_prefix) {
                return Ok(Some(act));
            }
        }

        Ok(None)
    }

    /// Starts a live watch polling loop streaming events via a bounded channel.
    pub fn watch(
        &self,
        poll_interval: Duration,
        threshold: usize,
    ) -> Result<(Receiver<RadarEvent>, WatchHandle), AwarenessError> {
        let (tx, rx): (SyncSender<RadarEvent>, Receiver<RadarEvent>) =
            sync_channel(WATCH_CHANNEL_CAPACITY);
        let stop_state = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_clone = Arc::clone(&stop_state);
        let effective_interval = poll_interval.max(MIN_POLL_INTERVAL);

        let repo_clone = Arc::clone(&self.repo);

        let thread_handle = thread::spawn(move || {
            let radar = RadarSubsystem::new(repo_clone);
            let mut prev_state: HashMap<PathBuf, Vec<String>> = HashMap::new();
            let (lock, cvar) = &*stop_clone;

            loop {
                {
                    let stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *stopped {
                        break;
                    }
                }

                let mut disconnected = false;

                if let Ok(report) = radar.scan(threshold) {
                    let mut current_state: HashMap<PathBuf, Vec<String>> = HashMap::new();

                    for act in &report.activities {
                        current_state.insert(act.path.clone(), act.dimensions.clone());
                    }

                    // Check newly entered hot zones
                    for act in &report.hot_zones {
                        let prev_dims = prev_state.get(&act.path);
                        let was_hot = prev_dims.map(|d| d.len() >= threshold).unwrap_or(false);
                        if !was_hot {
                            match tx.try_send(RadarEvent::HotZoneEntered {
                                path: act.path.clone(),
                                dimensions: act.dimensions.clone(),
                                touch_count: act.touch_count,
                            }) {
                                Ok(()) | Err(TrySendError::Full(_)) => {}
                                Err(TrySendError::Disconnected(_)) => {
                                    disconnected = true;
                                    break;
                                }
                            }
                        }
                    }

                    // Check cleared hot zones
                    if !disconnected {
                        for (prev_path, prev_dims) in &prev_state {
                            if prev_dims.len() >= threshold {
                                let curr_dims = current_state.get(prev_path);
                                let is_still_hot =
                                    curr_dims.map(|d| d.len() >= threshold).unwrap_or(false);
                                if !is_still_hot {
                                    match tx.try_send(RadarEvent::HotZoneCleared {
                                        path: prev_path.clone(),
                                        remaining_dimensions: curr_dims
                                            .cloned()
                                            .unwrap_or_default(),
                                    }) {
                                        Ok(()) | Err(TrySendError::Full(_)) => {}
                                        Err(TrySendError::Disconnected(_)) => {
                                            disconnected = true;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    prev_state = current_state;
                }

                if disconnected {
                    break;
                }

                // Interruptible wait that wakes immediately on stop()/Drop
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                let deadline = Instant::now() + effective_interval;
                while !*stopped {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let (guard, timeout_res) = cvar
                        .wait_timeout(stopped, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                    if timeout_res.timed_out() {
                        break;
                    }
                }
                if *stopped {
                    break;
                }
            }
        });

        Ok((
            rx,
            WatchHandle {
                stop_state,
                thread_handle: Some(thread_handle),
            },
        ))
    }
}
