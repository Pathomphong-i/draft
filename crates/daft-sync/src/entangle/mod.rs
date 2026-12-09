pub mod echo;
pub mod log;
pub mod propagate;
pub mod rule;

pub use echo::{compute_hash, EchoCancellation, FileProvenance};
pub use log::{AuditLogger, EntangleEvent};
pub use propagate::{PropagationResult, Propagator};
pub use rule::{EntangleDirection, EntangleRule, RuleStorage};

use crate::error::SyncError;
use chrono::Utc;
use daft_core::Repository;
use daft_dimension::validate_dimension_name;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static RULE_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
static SESSION_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

pub struct EntangleEngine {
    repo: Arc<Repository>,
    entangle_dir: PathBuf,
}

impl EntangleEngine {
    pub fn new(repo: Arc<Repository>) -> Self {
        let entangle_dir = repo.dft_dir().join("entangle");
        Self { repo, entangle_dir }
    }

    fn validate_dimension(&self, dim: &str) -> Result<(), SyncError> {
        validate_dimension_name(dim)?;
        if dim == "mainline" {
            return Ok(());
        }
        let dim_dir = self.repo.dft_dir().join("dimensions").join(dim);
        match fs::symlink_metadata(&dim_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SyncError::InvalidRule(format!(
                        "Dimension '{}' cannot be a symbolic link",
                        dim
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(SyncError::DimensionNotFound(dim.to_string()));
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(SyncError::DimensionNotFound(dim.to_string()))
            }
            Err(e) => Err(SyncError::Io(e)),
        }
    }

    fn generate_rule_id() -> String {
        let seq = RULE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = Utc::now()
            .timestamp_nanos_opt()
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or(0);
        format!("rule-{:016x}-{:x}-{}", nanos, std::process::id(), seq)
    }

    fn generate_session_id() -> String {
        let seq = SESSION_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(
            "sess-{}-{}-{}",
            Utc::now().timestamp_millis(),
            std::process::id(),
            seq
        )
    }

    pub fn link(
        &self,
        dim1: &str,
        dim2: &str,
        paths: Option<&str>,
        direction: EntangleDirection,
    ) -> Result<EntangleRule, SyncError> {
        validate_dimension_name(dim1)?;
        validate_dimension_name(dim2)?;

        if dim1 == dim2 {
            return Err(SyncError::InvalidRule(
                "Cannot entangle a dimension with itself".into(),
            ));
        }

        self.validate_dimension(dim1)?;
        self.validate_dimension(dim2)?;

        let new_rule = EntangleRule {
            id: Self::generate_rule_id(),
            dim1: dim1.to_string(),
            dim2: dim2.to_string(),
            direction,
            paths: paths.map(|s| s.to_string()),
            created_at: Utc::now(),
            active: true,
        };

        let dim1_owned = dim1.to_string();
        let dim2_owned = dim2.to_string();
        let rule_clone = new_rule.clone();

        RuleStorage::update_rules(&self.entangle_dir, |rules| {
            // Remove previous links between these two dimensions
            rules.retain(|r| {
                !((r.dim1 == dim1_owned && r.dim2 == dim2_owned)
                    || (r.dim1 == dim2_owned && r.dim2 == dim1_owned))
            });
            rules.push(rule_clone);
            Ok(((), true))
        })?;

        Ok(new_rule)
    }

    pub fn list(&self) -> Result<Vec<EntangleRule>, SyncError> {
        RuleStorage::load_rules(&self.entangle_dir)
    }

    pub fn sever(&self, dim1: &str, dim2: &str) -> Result<bool, SyncError> {
        validate_dimension_name(dim1)?;
        validate_dimension_name(dim2)?;

        let dim1_owned = dim1.to_string();
        let dim2_owned = dim2.to_string();

        RuleStorage::update_rules(&self.entangle_dir, |rules| {
            let initial_len = rules.len();
            rules.retain(|r| {
                !((r.dim1 == dim1_owned && r.dim2 == dim2_owned)
                    || (r.dim1 == dim2_owned && r.dim2 == dim1_owned))
            });
            let changed = rules.len() != initial_len;
            Ok((changed, changed))
        })
    }

    pub fn propagate_rule(&self, rule_id: &str) -> Result<Vec<PropagationResult>, SyncError> {
        let rules = self.list()?;
        let rule = rules
            .iter()
            .find(|r| r.id == rule_id)
            .ok_or_else(|| SyncError::RuleNotFound(rule_id.to_string()))?;

        let session_id = Self::generate_session_id();
        let propagator = Propagator::new(Arc::clone(&self.repo));
        propagator.propagate_rule(rule, &session_id)
    }

    pub fn propagate_all(&self) -> Result<Vec<PropagationResult>, SyncError> {
        let rules = self.list()?;
        let session_id = Self::generate_session_id();
        let propagator = Propagator::new(Arc::clone(&self.repo));
        let mut all_results = Vec::new();
        let mut wave_visited: HashSet<(String, String, String)> = HashSet::new();

        for rule in &rules {
            if rule.active {
                match propagator.propagate_rule_with_visited(rule, &session_id, &mut wave_visited) {
                    Ok(results) => all_results.extend(results),
                    Err(SyncError::DimensionNotFound(_)) => continue,
                    Err(e) => return Err(e),
                }
            }
        }

        Ok(all_results)
    }

    pub fn read_log(&self, limit: Option<usize>) -> Result<Vec<EntangleEvent>, SyncError> {
        AuditLogger::read_events(&self.entangle_dir, limit)
    }
}
