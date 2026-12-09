use crate::error::AgentError;
use crate::heartbeat::{AgentLiveness, HeartbeatSubsystem};
use crate::identity::{AgentIdentity, AgentType};
use crate::registry::AgentRegistry;
use chrono::Utc;
use daft_core::cas::ObjectId;
use daft_core::index::{IndexTime, Stage};
use daft_core::object::{Commit, FileMode};
use daft_core::Repository;
use daft_dimension::DimensionRepository;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentActivity {
    pub agent_id: String,
    pub name: String,
    pub agent_type: AgentType,
    pub assigned_dimension: String,
    pub liveness: AgentLiveness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds_since_heartbeat: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_timestamp: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit_message: Option<String>,
    pub staged_files: Vec<String>,
    pub modified_files: Vec<String>,
    pub untracked_files: Vec<String>,
    pub total_dirty_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmStatusReport {
    pub timestamp: u64,
    pub total_agents: usize,
    pub active_agents: usize,
    pub idle_agents: usize,
    pub offline_agents: usize,
    pub agents: Vec<AgentActivity>,
}

#[derive(Debug, Clone, Default)]
struct DimensionScan {
    last_commit_oid: Option<String>,
    last_commit_msg: Option<String>,
    staged_files: Vec<String>,
    modified_files: Vec<String>,
    untracked_files: Vec<String>,
}

fn metadata_mtime(meta: &fs::Metadata) -> IndexTime {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| IndexTime {
            sec: d.as_secs() as u32,
            nsec: d.subsec_nanos(),
        })
        .unwrap_or_default()
}

fn is_not_racily_clean(file_mtime: IndexTime, index_mtime: Option<IndexTime>) -> bool {
    let Some(idx_mt) = index_mtime else {
        return false;
    };
    if file_mtime.sec == 0 {
        return false;
    }
    file_mtime.sec < idx_mt.sec
        || (file_mtime.sec == idx_mt.sec && file_mtime.nsec != 0 && file_mtime.nsec < idx_mt.nsec)
}

/// Stream-hashes a regular file on disk as a Daft blob (`blob <len>\0<bytes>`)
/// without loading large files into memory.
fn hash_file_as_blob(path: &Path) -> io::Result<ObjectId> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let header = format!("blob {}\0", len);

    let mut hasher = Sha256::new();
    hasher.update(header.as_bytes());

    let mut buf = [0u8; 8192];
    let mut total_read: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_read += n as u64;
    }

    if total_read != len {
        let data = fs::read(path)?;
        let mut h = Sha256::new();
        h.update(format!("blob {}\0", data.len()).as_bytes());
        h.update(&data);
        return Ok(ObjectId::from_bytes(h.finalize().into()));
    }

    Ok(ObjectId::from_bytes(hasher.finalize().into()))
}

fn hash_bytes_as_blob(data: &[u8]) -> ObjectId {
    let mut hasher = Sha256::new();
    hasher.update(format!("blob {}\0", data.len()).as_bytes());
    hasher.update(data);
    ObjectId::from_bytes(hasher.finalize().into())
}

pub struct StatusAggregator {
    repo: Arc<Repository>,
    dft_dir: std::path::PathBuf,
}

impl StatusAggregator {
    pub fn new(repo: Arc<Repository>) -> Self {
        let dft_dir = repo.dft_dir().to_path_buf();
        Self { repo, dft_dir }
    }

    fn scan_dimension(&self, dim_name: &str) -> DimensionScan {
        let mut scan = DimensionScan::default();

        let Ok(dim_repo) = DimensionRepository::for_dimension(Arc::clone(&self.repo), dim_name)
        else {
            return scan;
        };

        let mut head_tree_files = BTreeMap::new();
        if let Some(oid) = dim_repo.head_commit() {
            scan.last_commit_oid = Some(oid.to_hex());
            if let Ok(raw) = self.repo.cas().read_raw(&oid) {
                if let Ok(commit) = Commit::deserialize(&raw.data) {
                    let first_line = commit.message.lines().next().unwrap_or("").to_string();
                    scan.last_commit_msg = Some(first_line);
                    let _ = daft_core::diff::tree::flatten_tree(
                        self.repo.cas().as_ref(),
                        &commit.tree,
                        "",
                        &mut head_tree_files,
                    );
                }
            }
        }

        let index_file_mtime = fs::metadata(dim_repo.index_path())
            .ok()
            .map(|m| metadata_mtime(&m));

        if let Ok(index) = dim_repo.index() {
            let mut index_files = BTreeMap::new();
            for entry in index.entries() {
                if entry.stage() == Stage::Normal {
                    index_files.insert(entry.path.clone(), entry);
                }
            }

            // 1. Staged Changes: Compare HEAD Tree vs Staging Index
            let mut all_staged_paths = BTreeSet::new();
            for p in head_tree_files.keys() {
                all_staged_paths.insert(p.clone());
            }
            for p in index_files.keys() {
                all_staged_paths.insert(p.clone());
            }

            for p in all_staged_paths {
                let in_head = head_tree_files.get(&p);
                let in_index = index_files.get(&p);

                match (in_head, in_index) {
                    (Some((_, head_oid)), Some(entry)) => {
                        if head_oid != &entry.oid {
                            scan.staged_files.push(p);
                        }
                    }
                    (None, Some(_)) => {
                        scan.staged_files.push(p);
                    }
                    (Some(_), None) => {
                        scan.staged_files.push(format!("deleted: {}", p));
                    }
                    (None, None) => {}
                }
            }

            // 2. Unstaged Working Tree Changes: Compare Stage::Normal Index entries vs Disk
            let workdir = dim_repo.workdir();
            for entry in index_files.values() {
                let fpath = workdir.join(&entry.path);
                let meta = match fs::symlink_metadata(&fpath) {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        scan.modified_files.push(format!("deleted: {}", entry.path));
                        continue;
                    }
                    Err(_) => continue,
                };

                let ft = meta.file_type();
                if ft.is_dir() {
                    if entry.mode != FileMode::GITLINK.0 {
                        scan.modified_files.push(entry.path.clone());
                    }
                    continue;
                }

                if ft.is_symlink() {
                    if entry.mode != FileMode::SYMLINK.0 {
                        scan.modified_files.push(entry.path.clone());
                    } else if let Ok(target) = fs::read_link(&fpath) {
                        let target_oid = hash_bytes_as_blob(target.as_os_str().as_encoded_bytes());
                        if target_oid != entry.oid {
                            scan.modified_files.push(entry.path.clone());
                        }
                    }
                    continue;
                }

                if ft.is_file() {
                    if meta.len() != entry.file_size as u64 {
                        scan.modified_files.push(entry.path.clone());
                        continue;
                    }

                    let disk_mtime = metadata_mtime(&meta);
                    if entry.mtime.sec != 0
                        && disk_mtime == entry.mtime
                        && is_not_racily_clean(disk_mtime, index_file_mtime)
                    {
                        continue;
                    }

                    if let Ok(disk_oid) = hash_file_as_blob(&fpath) {
                        if disk_oid != entry.oid {
                            scan.modified_files.push(entry.path.clone());
                        }
                    }
                }
            }

            // 3. Untracked files
            if workdir.exists() {
                let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(workdir);
                for entry in WalkDir::new(workdir)
                    .into_iter()
                    .filter_entry(|e| !ignore.should_prune_entry(e, workdir))
                    .flatten()
                {
                    if entry.file_type().is_file() {
                        if let Ok(rel) = entry.path().strip_prefix(workdir) {
                            let rel_str = rel.to_string_lossy().replace('\\', "/");
                            if ignore.is_ignored(&rel_str, false) {
                                continue;
                            }
                            if !index_files.contains_key(&rel_str) {
                                scan.untracked_files.push(rel_str);
                            }
                        }
                    }
                }
            }
        }

        scan
    }

    pub fn aggregate(&self, target_agent: Option<&str>) -> Result<SwarmStatusReport, AgentError> {
        if let Some(name) = target_agent {
            AgentIdentity::validate_name(name)?;
        }

        let registry = AgentRegistry::new(&self.dft_dir);
        let heartbeats = HeartbeatSubsystem::new(&self.dft_dir);
        let now = Utc::now().timestamp().max(0) as u64;

        let mut agents = registry.list()?;
        if let Some(name) = target_agent {
            agents.retain(|a| a.name == name || a.id == name);
        }

        let mut dim_cache: HashMap<String, DimensionScan> = HashMap::new();
        let mut activities = Vec::with_capacity(agents.len());
        let mut active_count = 0;
        let mut idle_count = 0;
        let mut offline_count = 0;

        for agent in agents {
            let dim_name = agent.assigned_dimension.as_deref().unwrap_or("mainline");

            let hb = heartbeats.get(&agent.name);
            let liveness = AgentLiveness::evaluate(hb.as_ref().map(|h| h.timestamp), now);
            let seconds_since = hb.as_ref().map(|h| now.saturating_sub(h.timestamp));

            match liveness {
                AgentLiveness::Active => active_count += 1,
                AgentLiveness::Idle => idle_count += 1,
                AgentLiveness::Offline => offline_count += 1,
            }

            let scan = dim_cache
                .entry(dim_name.to_string())
                .or_insert_with(|| self.scan_dimension(dim_name));

            let total_dirty =
                scan.staged_files.len() + scan.modified_files.len() + scan.untracked_files.len();

            activities.push(AgentActivity {
                agent_id: agent.id,
                name: agent.name,
                agent_type: agent.agent_type,
                assigned_dimension: dim_name.to_string(),
                liveness,
                seconds_since_heartbeat: seconds_since,
                last_heartbeat_timestamp: hb.map(|h| h.timestamp),
                last_commit_oid: scan.last_commit_oid.clone(),
                last_commit_message: scan.last_commit_msg.clone(),
                staged_files: scan.staged_files.clone(),
                modified_files: scan.modified_files.clone(),
                untracked_files: scan.untracked_files.clone(),
                total_dirty_files: total_dirty,
            });
        }

        Ok(SwarmStatusReport {
            timestamp: now,
            total_agents: activities.len(),
            active_agents: active_count,
            idle_agents: idle_count,
            offline_agents: offline_count,
            agents: activities,
        })
    }
}
