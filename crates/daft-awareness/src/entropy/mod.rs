use crate::error::AwarenessError;
use crate::foresee::ForeseeSubsystem;
use crate::observe::VirtualFileEntry;
use daft_core::cas::ObjectId;
use daft_core::diff::binary::is_binary;
use daft_core::diff::myers::{myers_diff, EditOpKind};
use daft_core::graph::{CommitAccessor, StoreCommitGraph};
use daft_core::Repository;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntropyMetrics {
    pub hunk_collision_score: f64,
    pub file_overlap_score: f64,
    pub topological_drift_score: f64,
    pub line_churn_score: f64,
    pub total_entropy: f64,
    pub topological_commit_distance: usize,
    pub shared_modified_files: Vec<PathBuf>,
    pub disjoint_modified_files: Vec<PathBuf>,
    pub total_lines_churned: usize,
    pub risk_tier: String,
    pub recommended_action: String,
}

pub struct EntropySubsystem {
    repo: Arc<Repository>,
}

impl EntropySubsystem {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    /// Computes line churn between an optional base blob and an optional dimension blob,
    /// handling additions, modifications, deletions, and binary files safely without running
    /// Myers diff on binary payloads.
    fn compute_side_churn(base: Option<&[u8]>, side: Option<&[u8]>) -> usize {
        match (base, side) {
            (Some(b), Some(s)) => {
                if is_binary(b) || is_binary(s) {
                    usize::from(b != s)
                } else {
                    let base_text = String::from_utf8_lossy(b);
                    let side_text = String::from_utf8_lossy(s);
                    myers_diff(&base_text, &side_text)
                        .into_iter()
                        .filter(|op| op.kind != EditOpKind::Equal)
                        .count()
                }
            }
            (None, Some(s)) => {
                if is_binary(s) {
                    1
                } else {
                    String::from_utf8_lossy(s).lines().count()
                }
            }
            (Some(b), None) => {
                // Deleted file: every line removed contributes to churn
                if is_binary(b) {
                    1
                } else {
                    String::from_utf8_lossy(b).lines().count()
                }
            }
            (None, None) => 0,
        }
    }

    /// Computes quantitative mathematical divergence entropy H(D1, D2).
    pub fn calculate(&self, dim1: &str, dim2: &str) -> Result<EntropyMetrics, AwarenessError> {
        let foresee = ForeseeSubsystem::new(Arc::clone(&self.repo));

        // Reuse the lazy tree & virtual projections already collected by Foresee
        let ctx = foresee.predict_with_context(dim1, dim2)?;
        let report = ctx.report;
        let h1 = ctx.h1;
        let h2 = ctx.h2;
        let base_oids = ctx.base_oids;
        let entries1 = ctx.entries1;
        let entries2 = ctx.entries2;

        // Find modified paths in D1 relative to base (pure OID comparison, zero blob reads)
        let mut m1: HashSet<String> = HashSet::new();
        for (p, e1) in &entries1 {
            if base_oids.get(p).copied() != Some(e1.oid()) {
                m1.insert(p.clone());
            }
        }
        for p in base_oids.keys() {
            if !entries1.contains_key(p) {
                m1.insert(p.clone());
            }
        }

        // Find modified paths in D2 relative to base (pure OID comparison, zero blob reads)
        let mut m2: HashSet<String> = HashSet::new();
        for (p, e2) in &entries2 {
            if base_oids.get(p).copied() != Some(e2.oid()) {
                m2.insert(p.clone());
            }
        }
        for p in base_oids.keys() {
            if !entries2.contains_key(p) {
                m2.insert(p.clone());
            }
        }

        // Sets: intersection and union
        let m_intersect: HashSet<String> = m1.intersection(&m2).cloned().collect();
        let m_union: HashSet<String> = m1.union(&m2).cloned().collect();

        let mut shared_modified_files: Vec<PathBuf> =
            m_intersect.iter().map(PathBuf::from).collect();
        shared_modified_files.sort();

        let mut disjoint_modified_files: Vec<PathBuf> =
            m1.symmetric_difference(&m2).map(PathBuf::from).collect();
        disjoint_modified_files.sort();

        // Sub-metric 1: C (Hunk collision score)
        let mut total_conflict_lines = 0;
        for hunk in &report.conflict_hunks {
            total_conflict_lines += hunk.ours_lines.len() + hunk.theirs_lines.len();
        }

        // Compute churn across modified/added/deleted files (skipping binary diffs safely)
        let cas = self.repo.cas().as_ref();
        let mut total_lines_churned = 0;
        for p in &m_union {
            let base_bytes = match base_oids.get(p) {
                Some(oid) => cas.read_raw(oid).ok().map(|raw| raw.data),
                None => None,
            };

            if m1.contains(p) {
                let side1 = match entries1.get(p) {
                    Some(e) => e.read_bytes(cas).ok(),
                    None => None,
                };
                total_lines_churned +=
                    Self::compute_side_churn(base_bytes.as_deref(), side1.as_deref());
            }

            if m2.contains(p) {
                let side2 = match entries2.get(p) {
                    Some(e) => e.read_bytes(cas).ok(),
                    None => None,
                };
                total_lines_churned +=
                    Self::compute_side_churn(base_bytes.as_deref(), side2.as_deref());
            }
        }

        let c_score = if report.has_conflicts {
            let gamma = 0.60;
            let ratio = (total_conflict_lines as f64) / (total_lines_churned.max(1) as f64);
            (gamma + (1.0 - gamma) * ratio).min(1.0)
        } else {
            0.0
        };

        // Sub-metric 2: F (File overlap Jaccard score)
        let f_score = if m_union.is_empty() {
            0.0
        } else {
            (m_intersect.len() as f64) / (m_union.len() as f64)
        };

        // Sub-metric 3: T (Topological commit distance via bounded shortest-path BFS)
        let graph = StoreCommitGraph::new(self.repo.cas().as_ref());
        let d1 = if let (Some(head), Some(base)) = (h1, report.lca_commit) {
            Self::commit_distance(&graph, &base, &head)
        } else {
            0
        };
        let d2 = if let (Some(head), Some(base)) = (h2, report.lca_commit) {
            Self::commit_distance(&graph, &base, &head)
        } else {
            0
        };
        let d_topo = d1 + d2;
        let t_score = 1.0 - (-0.08 * (d_topo as f64)).exp();

        // Sub-metric 4: L (Line churn)
        let l_score = ((total_lines_churned as f64) / 500.0).tanh();

        // Weighted sum: 0.50 C + 0.25 F + 0.15 T + 0.10 L
        let mut total_entropy = 0.50 * c_score + 0.25 * f_score + 0.15 * t_score + 0.10 * l_score;

        // Identity check: identical dimensions (compare HEAD commits and projected OIDs)
        let trees_identical = entries1.len() == entries2.len()
            && entries1
                .iter()
                .all(|(p, e1)| entries2.get(p).map(VirtualFileEntry::oid) == Some(e1.oid()));
        let is_identical = h1 == h2 && trees_identical;
        if is_identical {
            total_entropy = 0.0;
        } else if report.has_conflicts {
            // Collision monotonicity
            total_entropy = total_entropy.max(0.65);
        }

        // Clamp to [0.0, 1.0]
        total_entropy = total_entropy.clamp(0.0, 1.0);

        let (risk_tier, recommended_action) = if total_entropy == 0.0 {
            (
                "Clean".to_string(),
                "Fast-forward or no-op merge".to_string(),
            )
        } else if total_entropy <= 0.15 {
            ("Negligible".to_string(), "Automatic fast-merge".to_string())
        } else if total_entropy <= 0.35 {
            (
                "Low".to_string(),
                "Automated merge with standard tests".to_string(),
            )
        } else if total_entropy <= 0.64 {
            (
                "Moderate".to_string(),
                "Automated merge with review recommended".to_string(),
            )
        } else if total_entropy <= 0.85 {
            (
                "High".to_string(),
                "Interactive conflict resolution required".to_string(),
            )
        } else {
            (
                "Critical".to_string(),
                "Hard block; structural reconciliation required".to_string(),
            )
        };

        Ok(EntropyMetrics {
            hunk_collision_score: c_score,
            file_overlap_score: f_score,
            topological_drift_score: t_score,
            line_churn_score: l_score,
            total_entropy,
            topological_commit_distance: d_topo,
            shared_modified_files,
            disjoint_modified_files,
            total_lines_churned,
            risk_tier,
            recommended_action,
        })
    }

    /// Computes exact shortest topological commit distance from `head` back to `base`
    /// using bounded BFS (stops immediately upon reaching `base` without walking to root).
    fn commit_distance(graph: &StoreCommitGraph, base: &ObjectId, head: &ObjectId) -> usize {
        if base == head {
            return 0;
        }

        const MAX_VISITED: usize = 100_000;
        let mut visited: HashSet<ObjectId> = HashSet::new();
        let mut queue: VecDeque<(ObjectId, usize)> = VecDeque::new();

        visited.insert(*head);
        queue.push_back((*head, 0));

        while let Some((curr, dist)) = queue.pop_front() {
            if let Ok(commit) = graph.get_commit(&curr) {
                for parent in &commit.parents {
                    if parent == base {
                        return dist + 1;
                    }
                    if visited.len() < MAX_VISITED && visited.insert(*parent) {
                        queue.push_back((*parent, dist + 1));
                    }
                }
            }
        }

        visited.len().saturating_sub(1)
    }
}
