//! Audit Regression Tests for `daft-convergence`.
//!
//! Verifies all security, OS-safety, concurrency, memory, disk-usage, and correctness
//! fixes across `lock_order`, `converge`, `collapse`, `cascade`, `splice`, and `weave`.

use daft_convergence::cascade::CascadeOutcome;
use daft_convergence::collapse::{CollapseOptions, CollapseOutcome};
use daft_convergence::converge::{ConvergeOptions, ConvergeOutcome};
use daft_convergence::lock_order::{MultiDimensionLockGuard, MAX_SIMULTANEOUS_DIMENSION_LOCKS};
use daft_convergence::strategy::MergeStrategy;
use daft_convergence::*;
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::diff::tree::flatten_tree;
use daft_core::init::{init, InitOptions};
use daft_core::merge::{build_hierarchical_tree, checkout_tree};
use daft_core::object::{Commit, FileMode, Signature};
use daft_core::refs::ReferenceTarget;
use daft_core::Repository;
use daft_dimension::lock::DimensionLockGuard;
use daft_dimension::{DimensionManager, DimensionRepository};
use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use tempfile::tempdir;

/// Helper that commits files (preserving symbolic HEAD when updating mainline!).
fn commit_files_symbolic_safe(
    repo: &Arc<Repository>,
    dim_name: &str,
    files: &[(&str, FileMode, &[u8])],
    remove_paths: &[&str],
    parents: Vec<ObjectId>,
    message: &str,
    timestamp_secs: i64,
) -> ObjectId {
    let dim_repo = DimensionRepository::for_dimension(Arc::clone(repo), dim_name).unwrap();
    let mut file_map: BTreeMap<String, (FileMode, ObjectId)> = BTreeMap::new();

    if let Some(parent_oid) = parents.first() {
        let raw = repo.cas().read_raw(parent_oid).unwrap();
        let commit = Commit::deserialize(&raw.data).unwrap();
        flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut file_map).unwrap();
    }

    for rem in remove_paths {
        file_map.remove(*rem);
    }

    for (path, mode, bytes) in files {
        let blob_oid = repo
            .cas()
            .write_raw(&RawObject::blob(bytes.to_vec()))
            .unwrap();
        file_map.insert((*path).to_string(), (*mode, blob_oid));
    }

    let tree_oid = build_hierarchical_tree(repo.cas().as_ref(), &file_map).unwrap();
    let sig = Signature::new("AuditTester", "audit@daft-vcs.org", timestamp_secs, 0);
    let commit = Commit::new(tree_oid, parents, sig.clone(), sig, message);
    let commit_oid = repo
        .cas()
        .write_raw(&RawObject::new(ObjectType::Commit, commit.serialize()))
        .unwrap();

    let ws = dim_repo.workdir();
    fs::create_dir_all(ws).unwrap();
    let mut index = dim_repo.index().unwrap_or_default();
    checkout_tree(repo.cas().as_ref(), &tree_oid, ws, &mut index).unwrap();
    dim_repo.write_index(&index).unwrap();

    if dim_name == "mainline" {
        let head_content = fs::read_to_string(dim_repo.head_path()).unwrap();
        match ReferenceTarget::parse(&head_content).unwrap() {
            ReferenceTarget::Symbolic(sym) => {
                repo.refs()
                    .write_ref(&sym, &ReferenceTarget::Direct(commit_oid), None, None)
                    .unwrap();
            }
            ReferenceTarget::Direct(_) => {
                repo.set_head(&ReferenceTarget::Direct(commit_oid)).unwrap();
            }
        }
    } else {
        dim_repo.set_head(&commit_oid.to_hex()).unwrap();
    }

    commit_oid
}

fn commit_text(
    repo: &Arc<Repository>,
    dim_name: &str,
    files: &[(&str, &str)],
    parents: Vec<ObjectId>,
    message: &str,
    timestamp_secs: i64,
) -> ObjectId {
    let converted: Vec<(&str, FileMode, &[u8])> = files
        .iter()
        .map(|(p, s)| (*p, FileMode::REGULAR, s.as_bytes()))
        .collect();
    commit_files_symbolic_safe(
        repo,
        dim_name,
        &converted,
        &[],
        parents,
        message,
        timestamp_secs,
    )
}

// ============================================================================
// 1. MultiDimensionLockGuard: mainline locking, validation, missing dims, cap
// ============================================================================

#[test]
fn test_lock_guard_locks_mainline_and_rejects_missing_or_traversal_names() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();
    dim_mgr.create_dimension("alpha", None, None).unwrap();

    // 1. Acquiring lock on ["mainline", "alpha", "mainline"] must actually lock "mainline"
    //    and deduplicate without self-deadlock.
    {
        let _guard = MultiDimensionLockGuard::acquire(
            &dim_mgr,
            vec![
                "mainline".to_string(),
                "alpha".to_string(),
                "mainline".to_string(),
                "alpha".to_string(),
            ],
        )
        .expect("deduplicated lock acquisition including mainline must succeed");

        // Probe "mainline" lock via DimensionLockGuard::try_acquire -> MUST fail with contention!
        assert!(
            DimensionLockGuard::try_acquire(dim_mgr.dimensions_dir(), "mainline", None, "probe")
                .is_err(),
            "MultiDimensionLockGuard MUST hold a real OS lock on 'mainline'"
        );
        assert!(
            DimensionLockGuard::try_acquire(dim_mgr.dimensions_dir(), "alpha", None, "probe")
                .is_err(),
            "MultiDimensionLockGuard MUST hold a real OS lock on 'alpha'"
        );
    }

    // After drop, "mainline" lock must be released cleanly.
    assert!(
        DimensionLockGuard::try_acquire(dim_mgr.dimensions_dir(), "mainline", None, "probe")
            .is_ok(),
        "'mainline' lock must be released on guard drop"
    );

    // 2. Missing non-mainline dimension must return DimensionNotFound (never silently skip!).
    let missing_err = MultiDimensionLockGuard::acquire(
        &dim_mgr,
        vec!["mainline".to_string(), "does-not-exist".to_string()],
    );
    assert!(
        matches!(missing_err, Err(ConvergenceError::DimensionNotFound(ref d)) if d == "does-not-exist"),
        "Missing dimension must return DimensionNotFound, got: {:?}",
        missing_err.err()
    );

    // 3. Path traversal / invalid dimension names must be rejected.
    for bad in [
        "../escape",
        "..",
        ".",
        ".hidden",
        "foo/bar",
        "a\\b",
        "",
        "bad name",
    ] {
        let res = MultiDimensionLockGuard::acquire(&dim_mgr, vec![bad.to_string()]);
        assert!(
            res.is_err(),
            "Invalid/traversal dimension name {:?} must be rejected",
            bad
        );
    }

    // 4. Locking > MAX_SIMULTANEOUS_DIMENSION_LOCKS must be rejected cleanly before EMFILE.
    let too_many: Vec<String> = (0..=MAX_SIMULTANEOUS_DIMENSION_LOCKS)
        .map(|i| format!("dim-{}", i))
        .collect();
    let cap_res = MultiDimensionLockGuard::acquire(&dim_mgr, too_many);
    assert!(
        matches!(cap_res, Err(ConvergenceError::General(_))),
        "Exceeding MAX_SIMULTANEOUS_DIMENSION_LOCKS must be rejected"
    );
}

// ============================================================================
// 2. Converge: active worktree safety, symbolic HEAD, 3-way merge, Union, Binary
// ============================================================================

#[test]
fn test_converge_into_mainline_while_other_dimension_active_preserves_live_worktree() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    let base = commit_text(
        &repo,
        "mainline",
        &[("base.txt", "base\n")],
        vec![],
        "base",
        1000,
    );

    dim_mgr.create_dimension("feat-a", None, None).unwrap();
    dim_mgr.create_dimension("feat-b", None, None).unwrap();
    dim_mgr.create_dimension("feat-x", None, None).unwrap();

    commit_text(
        &repo,
        "feat-a",
        &[("only_a.txt", "from a\n")],
        vec![base],
        "a",
        1010,
    );
    commit_text(
        &repo,
        "feat-b",
        &[("only_b.txt", "from b\n")],
        vec![base],
        "b",
        1020,
    );
    let x_head = commit_text(
        &repo,
        "feat-x",
        &[("x_committed.txt", "from x\n")],
        vec![base],
        "x",
        1030,
    );

    // Switch active dimension to feat-x and make live uncommitted edits in root worktree!
    dim_mgr.switch_dimension("feat-x").unwrap();
    fs::write(
        dir.path().join("x_live_uncommitted.txt"),
        "precious live edits\n",
    )
    .unwrap();

    // Converge feat-a & feat-b into INACTIVE mainline!
    let engine = ConvergeEngine::new(Arc::clone(&repo));
    let outcome = engine
        .converge(
            &["feat-a".to_string(), "feat-b".to_string()],
            ConvergeOptions {
                into: Some("mainline".to_string()),
                strategy: MergeStrategy::ManualMarkers,
                message: Some("Converge into inactive mainline".to_string()),
                no_commit: false,
            },
        )
        .unwrap();

    let merge_oid = match outcome {
        ConvergeOutcome::Clean {
            target_dimension,
            commit_oid,
            ..
        } => {
            assert_eq!(target_dimension, "mainline");
            commit_oid.expect("merge commit must be created")
        }
        other => panic!("Expected Clean converge, got {:?}", other),
    };

    // CRITICAL: Active feat-x live root worktree MUST NOT be corrupted or polluted!
    assert_eq!(dim_mgr.current_dimension_name(), "feat-x");
    assert_eq!(
        fs::read_to_string(dir.path().join("x_live_uncommitted.txt")).unwrap(),
        "precious live edits\n"
    );
    assert!(dir.path().join("x_committed.txt").exists());
    assert!(
        !dir.path().join("only_a.txt").exists(),
        "feat-a files must NOT leak into active feat-x worktree"
    );
    assert!(
        !dir.path().join("only_b.txt").exists(),
        "feat-b files must NOT leak into active feat-x worktree"
    );
    // Active .dft/HEAD must still point to feat-x's commit!
    let x_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "feat-x").unwrap();
    assert_eq!(x_repo.head_commit(), Some(x_head));

    // Mainline symbolic HEAD must remain symbolic (`ref: refs/heads/main`) and point to `merge_oid`!
    let ml_head_raw = fs::read_to_string(repo.dft_dir().join("dimensions/mainline/HEAD")).unwrap();
    assert_eq!(ml_head_raw.trim(), "ref: refs/heads/main");
    assert_eq!(repo.refs().resolve("refs/heads/main").unwrap(), merge_oid);

    // Switching back to mainline must show the converged files cleanly!
    dim_mgr.switch_dimension("mainline").unwrap();
    assert!(dir.path().join("only_a.txt").exists());
    assert!(dir.path().join("only_b.txt").exists());
    assert!(!dir.path().join("x_live_uncommitted.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("HEAD"))
            .unwrap()
            .trim(),
        "ref: refs/heads/main"
    );
}

#[test]
fn test_converge_3way_disjoint_merge_union_braces_and_binary_protection() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    let base_code = "fn main() {\n    line1();\n    line2();\n    line3();\n    if true {\n        inner();\n    }\n}\n";
    let base_bin: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02, 0x03];
    let base_non_utf8: Vec<u8> = vec![0xFF, 0xFE, b'h', b'i', 0x80];
    let base_script = b"#!/bin/sh\necho base\nreturn 0\n";

    let base = commit_files_symbolic_safe(
        &repo,
        "mainline",
        &[
            ("disjoint.rs", FileMode::REGULAR, base_code.as_bytes()),
            ("braces.rs", FileMode::REGULAR, base_code.as_bytes()),
            ("run.sh", FileMode::EXECUTABLE, base_script),
            ("asset.bin", FileMode::REGULAR, &base_bin),
            ("latin1.dat", FileMode::REGULAR, &base_non_utf8),
        ],
        &[],
        vec![],
        "base",
        1000,
    );

    dim_mgr.create_dimension("dim-a", None, None).unwrap();
    dim_mgr.create_dimension("dim-b", None, None).unwrap();

    // Disjoint edits on disjoint.rs across mainline, dim-a, dim-b
    let main_disjoint = base_code.replace("line1();", "line1_main();");
    let a_disjoint = base_code.replace("line2();", "line2_a();");
    let b_disjoint = base_code.replace("line3();", "line3_b();");

    // Overlapping edits on braces.rs & run.sh for Union test
    let a_braces = base_code.replace("inner();", "inner_a();");
    let b_braces = base_code.replace("inner();", "inner_b();");
    let a_script = b"#!/bin/sh\necho from_a\nreturn 0\n";
    let b_script = b"#!/bin/sh\necho from_b\nreturn 0\n";

    // Conflicting binary and non-UTF-8 edits
    let a_bin: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x00, 0xAA, 0xBB];
    let b_bin: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x00, 0xCC, 0xDD];
    let a_non_utf8: Vec<u8> = vec![0xFF, 0xFE, b'A', 0x81];
    let b_non_utf8: Vec<u8> = vec![0xFF, 0xFE, b'B', 0x82];

    commit_files_symbolic_safe(
        &repo,
        "mainline",
        &[("disjoint.rs", FileMode::REGULAR, main_disjoint.as_bytes())],
        &[],
        vec![base],
        "mainline disjoint",
        1005,
    );
    commit_files_symbolic_safe(
        &repo,
        "dim-a",
        &[
            ("disjoint.rs", FileMode::REGULAR, a_disjoint.as_bytes()),
            ("braces.rs", FileMode::REGULAR, a_braces.as_bytes()),
            ("run.sh", FileMode::EXECUTABLE, a_script),
            ("asset.bin", FileMode::REGULAR, &a_bin),
            ("latin1.dat", FileMode::REGULAR, &a_non_utf8),
        ],
        &[],
        vec![base],
        "dim-a edits",
        1010,
    );
    commit_files_symbolic_safe(
        &repo,
        "dim-b",
        &[
            ("disjoint.rs", FileMode::REGULAR, b_disjoint.as_bytes()),
            ("braces.rs", FileMode::REGULAR, b_braces.as_bytes()),
            ("run.sh", FileMode::EXECUTABLE, b_script),
            ("asset.bin", FileMode::REGULAR, &b_bin),
            ("latin1.dat", FileMode::REGULAR, &b_non_utf8),
        ],
        &[],
        vec![base],
        "dim-b edits",
        1020,
    );

    let engine = ConvergeEngine::new(Arc::clone(&repo));

    // Self-convergence must fail with SelfConvergence
    let self_err = engine.converge(
        &["dim-a".to_string()],
        ConvergeOptions {
            into: Some("dim-a".to_string()),
            ..Default::default()
        },
    );
    assert!(matches!(self_err, Err(ConvergenceError::SelfConvergence(ref d)) if d == "dim-a"));

    // Auto-created target on conflict must NOT leave orphaned dimension directory behind!
    let orphan_outcome = engine
        .converge(
            &["dim-a".to_string(), "dim-b".to_string()],
            ConvergeOptions {
                into: Some("orphan-target".to_string()),
                strategy: MergeStrategy::ManualMarkers,
                message: None,
                no_commit: false,
            },
        )
        .unwrap();
    assert!(matches!(orphan_outcome, ConvergeOutcome::Conflict { .. }));
    assert!(
        !dim_mgr.dimensions_dir().join("orphan-target").exists(),
        "Conflicting converge into non-existent target must NOT leave orphaned dimension directory"
    );

    // 1. ManualMarkers into existing mainline:
    //    - disjoint.rs merges CLEANLY (NOT in conflicting_files!)
    //    - asset.bin & latin1.dat report conflict WITHOUT corrupting binary bytes with `<<<<<<<`!
    //    - Stage 1/2/3 index entries and MERGE_HEAD are written!
    let manual_res = engine
        .converge(
            &["dim-a".to_string(), "dim-b".to_string()],
            ConvergeOptions {
                into: Some("mainline".to_string()),
                strategy: MergeStrategy::ManualMarkers,
                message: None,
                no_commit: false,
            },
        )
        .unwrap();

    match manual_res {
        ConvergeOutcome::Conflict {
            conflicting_files, ..
        } => {
            assert!(
                !conflicting_files.contains(&"disjoint.rs".to_string()),
                "Disjoint line edits must merge cleanly without false conflict"
            );
            assert!(conflicting_files.contains(&"braces.rs".to_string()));
            assert!(conflicting_files.contains(&"asset.bin".to_string()));
            assert!(conflicting_files.contains(&"latin1.dat".to_string()));

            // Cleanly merged disjoint.rs must be materialized on disk
            let disjoint_disk = fs::read_to_string(dir.path().join("disjoint.rs")).unwrap();
            assert!(disjoint_disk.contains("line1_main();"));
            assert!(disjoint_disk.contains("line2_a();"));
            assert!(disjoint_disk.contains("line3_b();"));

            // Binary & non-UTF-8 files must NEVER be overwritten with `<<<<<<<` or lossy UTF-8!
            let bin_disk = fs::read(dir.path().join("asset.bin")).unwrap();
            assert_eq!(
                bin_disk, base_bin,
                "Binary file must stay intact on conflict"
            );
            let non_utf8_disk = fs::read(dir.path().join("latin1.dat")).unwrap();
            assert_eq!(
                non_utf8_disk, base_non_utf8,
                "Non-UTF-8 file must stay intact on conflict"
            );

            // Index must have conflict stages and MERGE_HEAD must exist
            let idx = repo.index().unwrap();
            assert!(idx.has_conflicts());
            assert!(repo.dft_dir().join("MERGE_HEAD").exists());
        }
        other => panic!("Expected Conflict, got {:?}", other),
    }

    // 2. Union into mainline:
    //    - Preserves duplicate `}` closing braces in braces.rs
    //    - Preserves FileMode::EXECUTABLE on run.sh
    //    - Preserves exact binary asset.bin and non-UTF-8 latin1.dat without corruption
    let union_res = engine
        .converge(
            &["dim-a".to_string(), "dim-b".to_string()],
            ConvergeOptions {
                into: Some("mainline".to_string()),
                strategy: MergeStrategy::Union,
                message: Some("Union converge".to_string()),
                no_commit: false,
            },
        )
        .unwrap();

    match union_res {
        ConvergeOutcome::Clean { commit_oid, .. } => {
            let oid = commit_oid.unwrap();
            let raw = repo.cas().read_raw(&oid).unwrap();
            let commit = Commit::deserialize(&raw.data).unwrap();
            let mut tree_files = BTreeMap::new();
            flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut tree_files).unwrap();

            // Verify duplicate closing braces are preserved in braces.rs!
            let braces_disk = fs::read_to_string(dir.path().join("braces.rs")).unwrap();
            assert!(braces_disk.contains("inner_a();"));
            assert!(braces_disk.contains("inner_b();"));
            assert_eq!(
                braces_disk.matches('}').count(),
                2,
                "Union merge must NEVER drop duplicate '}}' lines! Got:\n{}",
                braces_disk
            );

            // Verify FileMode::EXECUTABLE preserved on run.sh!
            let (script_mode, _) = tree_files.get("run.sh").unwrap();
            assert_eq!(
                *script_mode,
                FileMode::EXECUTABLE,
                "Union merge must preserve FileMode::EXECUTABLE"
            );

            // Binary & non-UTF-8 files preserved untouched
            assert_eq!(fs::read(dir.path().join("asset.bin")).unwrap(), base_bin);
            assert_eq!(
                fs::read(dir.path().join("latin1.dat")).unwrap(),
                base_non_utf8
            );

            // MERGE_HEAD cleaned up and HEAD remains symbolic
            assert!(!repo.dft_dir().join("MERGE_HEAD").exists());
            assert_eq!(
                fs::read_to_string(repo.dft_dir().join("HEAD"))
                    .unwrap()
                    .trim(),
                "ref: refs/heads/main"
            );
        }
        other => panic!("Expected Clean union converge, got {:?}", other),
    }
}

// ============================================================================
// 3. Collapse: true 3-way LCA, no Theirs revert, uncommitted deletions, exec mode
// ============================================================================

#[test]
fn test_collapse_true_3way_lca_no_false_conflict_no_theirs_revert_and_deletions() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    // Base C0 on mainline
    let c0 = commit_text(
        &repo,
        "mainline",
        &[
            ("main_updated.txt", "v0\n"),
            ("worker_edit.txt", "v0\n"),
            ("to_delete.txt", "obsolete\n"),
        ],
        vec![],
        "C0 base",
        1000,
    );

    // Fork worker from C0 BEFORE mainline advances
    dim_mgr.create_dimension("worker", None, None).unwrap();
    let worker_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "worker").unwrap();
    worker_repo.set_head(&c0.to_hex()).unwrap();

    // Mainline advances to C1: updates main_updated.txt & adds main_only.txt
    commit_text(
        &repo,
        "mainline",
        &[
            ("main_updated.txt", "v1_newer_mainline\n"),
            ("main_only.txt", "brand new on mainline\n"),
        ],
        vec![c0],
        "C1 mainline advance",
        1010,
    );

    // Worker edits worker_edit.txt, DELETES to_delete.txt (uncommitted!), adds executable script.sh,
    // and leaves main_updated.txt untouched at v0!
    fs::write(worker_repo.workdir().join("worker_edit.txt"), "v1_worker\n").unwrap();
    fs::remove_file(worker_repo.workdir().join("to_delete.txt")).unwrap();
    let script_path = worker_repo.workdir().join("script.sh");
    fs::write(&script_path, "#!/bin/sh\necho hi\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let collapse = CollapseEngine::new(Arc::clone(&repo));

    // Missing explicit dimension must return DimensionNotFound!
    let missing = collapse.collapse(
        &["no-such-dim".to_string()],
        CollapseOptions {
            into: Some("mainline".to_string()),
            strategy: Some(MergeStrategy::ManualMarkers),
            message: None,
        },
    );
    assert!(matches!(
        missing,
        Err(ConvergenceError::DimensionNotFound(ref d)) if d == "no-such-dim"
    ));

    // Collapse with ManualMarkers MUST succeed cleanly (zero false conflicts because LCA is C0!)
    // AND must preserve newer mainline files, honor uncommitted deletion, and preserve exec mode!
    let res = collapse
        .collapse(
            &["worker".to_string()],
            CollapseOptions {
                into: Some("mainline".to_string()),
                strategy: Some(MergeStrategy::ManualMarkers),
                message: Some("3-way collapse".to_string()),
            },
        )
        .unwrap();

    match res {
        CollapseOutcome::Clean { commit_oid, .. } => {
            assert_eq!(
                fs::read_to_string(dir.path().join("main_updated.txt")).unwrap(),
                "v1_newer_mainline\n"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("main_only.txt")).unwrap(),
                "brand new on mainline\n"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("worker_edit.txt")).unwrap(),
                "v1_worker\n"
            );
            assert!(
                !dir.path().join("to_delete.txt").exists(),
                "Uncommitted deletion in worker workspace must be honored in collapse"
            );

            let raw = repo.cas().read_raw(&commit_oid).unwrap();
            let commit = Commit::deserialize(&raw.data).unwrap();
            let mut tree_files = BTreeMap::new();
            flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut tree_files).unwrap();
            assert!(!tree_files.contains_key("to_delete.txt"));
            #[cfg(unix)]
            assert_eq!(tree_files.get("script.sh").unwrap().0, FileMode::EXECUTABLE);

            // Symbolic HEAD on mainline preserved!
            assert_eq!(
                fs::read_to_string(repo.dft_dir().join("HEAD"))
                    .unwrap()
                    .trim(),
                "ref: refs/heads/main"
            );
        }
        other => panic!("Expected Clean collapse, got {:?}", other),
    }

    // Now test MergeStrategy::Theirs NEVER reverts newer mainline edits when worker didn't touch them!
    let curr_ml = repo.refs().resolve("refs/heads/main").unwrap();
    commit_text(
        &repo,
        "mainline",
        &[("main_updated.txt", "v2_even_newer_mainline\n")],
        vec![curr_ml],
        "C2 mainline",
        1020,
    );
    fs::write(worker_repo.workdir().join("worker_extra.txt"), "extra\n").unwrap();

    let theirs_res = collapse
        .collapse(
            &["worker".to_string()],
            CollapseOptions {
                into: Some("mainline".to_string()),
                strategy: Some(MergeStrategy::Theirs),
                message: Some("Theirs collapse".to_string()),
            },
        )
        .unwrap();
    assert!(matches!(theirs_res, CollapseOutcome::Clean { .. }));
    assert_eq!(
        fs::read_to_string(dir.path().join("main_updated.txt")).unwrap(),
        "v2_even_newer_mainline\n",
        "MergeStrategy::Theirs MUST NOT revert untouched newer mainline files!"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("worker_extra.txt")).unwrap(),
        "extra\n"
    );
}

// ============================================================================
// 4. Cascade: sibling tree isolation & abort_on_conflict = false
// ============================================================================

#[test]
fn test_cascade_sibling_tree_isolation_and_non_abort_conflict() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    let base = commit_text(
        &repo,
        "mainline",
        &[("shared.txt", "base shared\n")],
        vec![],
        "base",
        1000,
    );

    // Fork tree:
    //   mainline -> feat-a -> feat-a-child
    //   mainline -> feat-b -> feat-b-child
    dim_mgr.fork_dimension("feat-a", "mainline").unwrap();
    dim_mgr.fork_dimension("feat-b", "mainline").unwrap();
    dim_mgr.fork_dimension("feat-a-child", "feat-a").unwrap();
    dim_mgr.fork_dimension("feat-b-child", "feat-b").unwrap();

    let a_head = commit_text(
        &repo,
        "feat-a",
        &[
            ("shared.txt", "conflicting edit in feat-a\n"),
            ("only_a.txt", "secret from feat-a\n"),
        ],
        vec![base],
        "feat-a commit",
        1010,
    );
    let a_child_head = commit_text(
        &repo,
        "feat-a-child",
        &[("a_child.txt", "child of a\n")],
        vec![a_head],
        "feat-a-child commit",
        1015,
    );
    let b_head = commit_text(
        &repo,
        "feat-b",
        &[("only_b.txt", "from feat-b\n")],
        vec![base],
        "feat-b commit",
        1020,
    );
    commit_text(
        &repo,
        "feat-b-child",
        &[("b_child.txt", "child of b\n")],
        vec![b_head],
        "feat-b-child commit",
        1025,
    );

    // Mainline advances with a conflicting edit to shared.txt (conflicts with feat-a, clean for feat-b!)
    commit_text(
        &repo,
        "mainline",
        &[
            ("shared.txt", "updated on mainline\n"),
            ("from_main.txt", "propagated from mainline\n"),
        ],
        vec![base],
        "mainline update",
        1030,
    );

    let cascade = CascadeEngine::new(Arc::clone(&repo));

    // abort_on_conflict = false: MUST NOT crash, MUST skip feat-a-child, MUST continue feat-b -> feat-b-child,
    // and MUST NEVER cross-merge feat-a into feat-b!
    let outcome = cascade.cascade("mainline", None, false).unwrap();
    match outcome {
        CascadeOutcome::Success {
            propagated_chain,
            steps,
        } => {
            assert!(propagated_chain.contains(&"mainline".to_string()));
            assert!(propagated_chain.contains(&"feat-b".to_string()));
            assert!(propagated_chain.contains(&"feat-b-child".to_string()));
            assert!(!propagated_chain.contains(&"feat-a".to_string()));
            assert!(!propagated_chain.contains(&"feat-a-child".to_string()));

            // Verify step edges: NO edge from feat-a -> feat-b!
            assert!(
                !steps
                    .iter()
                    .any(|s| s.from_dimension == "feat-a" && s.to_dimension == "feat-b"),
                "Sibling dimensions feat-a and feat-b must NEVER be merged into each other! Steps: {:?}",
                steps
            );
            assert!(steps
                .iter()
                .any(|s| s.to_dimension == "feat-a" && s.status.starts_with("Conflict")));
            assert!(steps
                .iter()
                .any(|s| s.to_dimension == "feat-a-child" && s.status == "Skipped"));

            // feat-a-child must be strictly untouched
            let a_child_repo =
                DimensionRepository::for_dimension(Arc::clone(&repo), "feat-a-child").unwrap();
            assert_eq!(a_child_repo.head_commit(), Some(a_child_head));
            assert!(!a_child_repo.workdir().join("from_main.txt").exists());

            // feat-b and feat-b-child must have from_main.txt and MUST NOT have only_a.txt!
            let b_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "feat-b").unwrap();
            let b_child_repo =
                DimensionRepository::for_dimension(Arc::clone(&repo), "feat-b-child").unwrap();
            assert!(b_repo.workdir().join("from_main.txt").exists());
            assert!(b_child_repo.workdir().join("from_main.txt").exists());
            assert!(
                !b_repo.workdir().join("only_a.txt").exists(),
                "feat-a file must NOT leak into sibling feat-b"
            );
            assert!(
                !b_child_repo.workdir().join("only_a.txt").exists(),
                "feat-a file must NOT leak into feat-b-child"
            );
        }
        other => panic!(
            "Expected Success with skipped conflicted branch for abort_on_conflict=false, got {:?}",
            other
        ),
    }

    // Cascading INTO mainline must preserve symbolic HEAD!
    let to_ml = cascade.cascade("feat-b", Some("mainline"), true).unwrap();
    assert!(matches!(to_ml, CascadeOutcome::Success { .. }));
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("HEAD"))
            .unwrap()
            .trim(),
        "ref: refs/heads/main",
        "Cascading into mainline must preserve symbolic HEAD"
    );
    assert!(dir.path().join("only_b.txt").exists());
}

// ============================================================================
// 5. Splice: typo rejection, merge DAG range, strategies, symbolic mainline ref
// ============================================================================

#[test]
fn test_splice_rejects_typo_in_left_range_and_preserves_symbolic_head() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    // Point mainline HEAD at custom branch `refs/heads/develop` to verify we don't hardcode `main`!
    repo.set_head(&ReferenceTarget::Symbolic("refs/heads/develop".to_string()))
        .unwrap();

    let ml_init = commit_text(
        &repo,
        "mainline",
        &[("core.txt", "core\n")],
        vec![],
        "ml init",
        1000,
    );

    dim_mgr.create_dimension("donor", None, None).unwrap();
    let d1 = commit_text(
        &repo,
        "donor",
        &[("noise.txt", "must not be spliced\n")],
        vec![ml_init],
        "D1 noise",
        1010,
    );
    let d2 = commit_text(
        &repo,
        "donor",
        &[("feat.txt", "wanted feature\n")],
        vec![d1],
        "D2 wanted",
        1020,
    );

    let splice = SpliceEngine::new(Arc::clone(&repo));

    // 1. Typo in `left..right` MUST return Err and NEVER silently splice full history!
    let typo_res = splice.splice("donor", "mainline", "typo_ref..HEAD", None);
    assert!(
        typo_res.is_err(),
        "Typo in left side of '..' range MUST return error"
    );
    assert_eq!(
        repo.refs().resolve("refs/heads/develop").unwrap(),
        ml_init,
        "Mainline must remain unchanged after failed splice"
    );
    assert!(!dir.path().join("noise.txt").exists());

    // 2. Nonexistent 64-hex OID in `left..right` MUST also fail!
    let fake_oid = "deadbeef".repeat(8);
    let bad_hex_res = splice.splice(
        "donor",
        "mainline",
        &format!("{}..{}", fake_oid, d2.to_hex()),
        None,
    );
    assert!(
        bad_hex_res.is_err(),
        "Nonexistent 64-hex OID in left..right MUST return error"
    );

    // 3. Valid range `d1..d2` into mainline updates `refs/heads/develop` and preserves symbolic HEAD!
    let ok = splice
        .splice(
            "donor",
            "mainline",
            &format!("{}..{}", d1.to_hex(), d2.to_hex()),
            None,
        )
        .unwrap();
    assert_eq!(ok.spliced_commits.len(), 1);
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("HEAD"))
            .unwrap()
            .trim(),
        "ref: refs/heads/develop"
    );
    assert_eq!(
        repo.refs().resolve("refs/heads/develop").unwrap(),
        ok.new_target_head
    );
    assert!(dir.path().join("feat.txt").exists());
    assert!(!dir.path().join("noise.txt").exists());
}

// ============================================================================
// 6. Weave: topological order under clock skew, lca == None, target protection
// ============================================================================

#[test]
fn test_weave_topological_order_under_clock_skew_and_lca_none_and_target_protection() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    // Part A: Clock skew (child A2 has EARLIER timestamp than parent A1!)
    let base = commit_text(
        &repo,
        "mainline",
        &[("base.txt", "base\n")],
        vec![],
        "base",
        1000,
    );
    dim_mgr.create_dimension("skew-a", None, None).unwrap();
    dim_mgr.create_dimension("skew-b", None, None).unwrap();

    let a1 = commit_text(
        &repo,
        "skew-a",
        &[("story.txt", "chapter 1\n")],
        vec![base],
        "A1 parent (later clock T=2000)",
        2000,
    );
    let a2 = commit_text(
        &repo,
        "skew-a",
        &[("story.txt", "chapter 1\nchapter 2\n")],
        vec![a1],
        "A2 child (earlier clock T=1500)",
        1500,
    );
    let b1 = commit_text(
        &repo,
        "skew-b",
        &[("side.txt", "side note\n")],
        vec![base],
        "B1 sibling (T=1600)",
        1600,
    );

    let weave = WeaveEngine::new(Arc::clone(&repo));
    let skew_out = weave
        .weave("skew-a", "skew-b", Some("woven-skew"), None)
        .expect("weave under clock skew must succeed in valid topological order");
    assert_eq!(skew_out.commit_count, 3);

    // Inspect commit order from oldest woven commit to tip:
    // B1 (ready, T=1600) -> A1 (ready, T=2000) -> A2 (unlocked by A1, T=1500)
    // Crucially: A1 MUST come strictly BEFORE A2!
    let msgs: Vec<String> = skew_out
        .woven_commits
        .iter()
        .map(|oid| {
            let raw = repo.cas().read_raw(oid).unwrap();
            Commit::deserialize(&raw.data).unwrap().message
        })
        .collect();
    let pos_a1 = msgs
        .iter()
        .position(|m| m.contains(&a1.to_hex()))
        .expect("A1 must be woven");
    let pos_a2 = msgs
        .iter()
        .position(|m| m.contains(&a2.to_hex()))
        .expect("A2 must be woven");
    let pos_b1 = msgs
        .iter()
        .position(|m| m.contains(&b1.to_hex()))
        .expect("B1 must be woven");
    assert!(
        pos_a1 < pos_a2,
        "Parent commit A1 MUST be replayed strictly before child A2 even when A2.time < A1.time! Order: {:?}",
        msgs
    );
    assert_eq!(pos_b1, 0, "Ready commit B1 (T=1600) precedes A1 (T=2000)");

    let woven_skew_repo =
        DimensionRepository::for_dimension(Arc::clone(&repo), "woven-skew").unwrap();
    assert_eq!(
        fs::read_to_string(woven_skew_repo.workdir().join("story.txt")).unwrap(),
        "chapter 1\nchapter 2\n"
    );
    assert!(woven_skew_repo.workdir().join("side.txt").exists());

    // Part B: Distinct pre-existing target with divergent history must NOT be clobbered!
    dim_mgr
        .create_dimension("precious-target", None, None)
        .unwrap();
    let precious_head = commit_text(
        &repo,
        "precious-target",
        &[("precious.txt", "do not destroy\n")],
        vec![base],
        "precious divergent commit",
        1050,
    );
    let clobber_res = weave.weave("skew-a", "skew-b", Some("precious-target"), None);
    assert!(
        clobber_res.is_err(),
        "Weave must refuse to clobber distinct existing target with divergent commits"
    );
    let precious_repo =
        DimensionRepository::for_dimension(Arc::clone(&repo), "precious-target").unwrap();
    assert_eq!(precious_repo.head_commit(), Some(precious_head));

    // Part C: `lca == None` (completely unrelated root commits) must NOT self-replay dim1!
    dim_mgr.create_dimension("root-1", None, None).unwrap();
    dim_mgr.create_dimension("root-2", None, None).unwrap();
    let r1 = commit_text(
        &repo,
        "root-1",
        &[("r1.txt", "root one\n")],
        vec![],
        "Unrelated root 1",
        3000,
    );
    let r2 = commit_text(
        &repo,
        "root-2",
        &[("r2.txt", "root two\n")],
        vec![],
        "Unrelated root 2",
        3010,
    );

    let unrelated_out = weave
        .weave("root-1", "root-2", Some("woven-unrelated"), None)
        .expect("weave with lca == None must succeed cleanly");
    assert_eq!(
        unrelated_out.commit_count, 2,
        "Unrelated weave must replay each root commit exactly once"
    );
    let first_commit = Commit::deserialize(
        &repo
            .cas()
            .read_raw(&unrelated_out.woven_commits[0])
            .unwrap()
            .data,
    )
    .unwrap();
    assert!(
        first_commit.parents.is_empty(),
        "When lca == None, first woven commit must start from empty base (0 parents), NOT h1!"
    );
    assert!(first_commit.message.contains(&r1.to_hex()));

    let second_commit = Commit::deserialize(
        &repo
            .cas()
            .read_raw(&unrelated_out.woven_commits[1])
            .unwrap()
            .data,
    )
    .unwrap();
    assert_eq!(second_commit.parents, vec![unrelated_out.woven_commits[0]]);
    assert!(second_commit.message.contains(&r2.to_hex()));

    let unrelated_repo =
        DimensionRepository::for_dimension(Arc::clone(&repo), "woven-unrelated").unwrap();
    assert_eq!(
        fs::read_to_string(unrelated_repo.workdir().join("r1.txt")).unwrap(),
        "root one\n"
    );
    assert_eq!(
        fs::read_to_string(unrelated_repo.workdir().join("r2.txt")).unwrap(),
        "root two\n"
    );

    // Part D: One-sided empty-commit fast path must respect `target_override`!
    // Create a fresh repo where dim_empty has NO commits.
    let dir2 = tempdir().unwrap();
    let repo2 = Arc::new(init(dir2.path(), &InitOptions::default()).unwrap());
    let dim_mgr2 = DimensionManager::new(Arc::clone(&repo2));
    dim_mgr2.init().unwrap();
    dim_mgr2.create_dimension("only-one", None, None).unwrap();
    dim_mgr2.create_dimension("empty-dim", None, None).unwrap();
    let only_oid = commit_text(
        &repo2,
        "only-one",
        &[("solo.txt", "solo\n")],
        vec![],
        "solo",
        1000,
    );
    let weave2 = WeaveEngine::new(Arc::clone(&repo2));
    let one_sided = weave2
        .weave("only-one", "empty-dim", Some("custom-target"), None)
        .unwrap();
    assert_eq!(one_sided.target_dimension, "custom-target");
    assert_eq!(one_sided.woven_head, only_oid);
    let custom_repo =
        DimensionRepository::for_dimension(Arc::clone(&repo2), "custom-target").unwrap();
    assert_eq!(custom_repo.head_commit(), Some(only_oid));
    assert!(custom_repo.workdir().join("solo.txt").exists());
}

#[test]
fn test_splice_merge_dag_range_and_conflict_strategies() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    let base = commit_text(
        &repo,
        "mainline",
        &[("shared.txt", "base\n")],
        vec![],
        "base",
        1000,
    );
    dim_mgr.create_dimension("donor-dag", None, None).unwrap();
    dim_mgr
        .create_dimension("recipient-dag", None, None)
        .unwrap();

    // Recipient edits shared.txt
    commit_text(
        &repo,
        "recipient-dag",
        &[("shared.txt", "recipient line\n")],
        vec![base],
        "recipient edit",
        1005,
    );

    // Donor builds diamond merge DAG: base -> d1 (noise) -> {d2, d3} -> d4 (merge)
    let d1 = commit_text(
        &repo,
        "donor-dag",
        &[("noise.txt", "skip me\n")],
        vec![base],
        "D1 noise",
        1010,
    );
    let d2 = commit_text(
        &repo,
        "donor-dag",
        &[("branch_a.txt", "from d2\n")],
        vec![d1],
        "D2 left branch",
        1020,
    );
    let d3 = commit_text(
        &repo,
        "donor-dag",
        &[("branch_b.txt", "from d3\n")],
        vec![d1],
        "D3 right branch",
        1025,
    );
    let d4 = commit_text(
        &repo,
        "donor-dag",
        &[
            ("branch_a.txt", "from d2\n"),
            ("branch_b.txt", "from d3\n"),
            ("shared.txt", "donor conflicting line\n"),
        ],
        vec![d2, d3],
        "D4 merge commit",
        1030,
    );

    let splice = SpliceEngine::new(Arc::clone(&repo));
    let range = format!("{}..{}", d1.to_hex(), d4.to_hex());

    // 1. Default ManualMarkers must return clean ConvergenceError::Conflict (not DaftError crash)
    let conflict_err = splice.splice("donor-dag", "recipient-dag", &range, None);
    assert!(
        matches!(conflict_err, Err(ConvergenceError::Conflict(1, ref files)) if files == &vec!["shared.txt".to_string()]),
        "Expected structured ConvergenceError::Conflict, got {:?}",
        conflict_err
    );

    // 2. With MergeStrategy::Theirs inside an outer MultiDimensionLockGuard (mirroring daft-sync)
    //    must resolve cleanly without self-deadlock and splice all 3 commits {d2, d3, d4} without d1!
    let _outer_lock = MultiDimensionLockGuard::acquire(
        &dim_mgr,
        vec!["donor-dag".to_string(), "recipient-dag".to_string()],
    )
    .unwrap();
    let ok = splice
        .splice(
            "donor-dag",
            "recipient-dag",
            &range,
            Some(MergeStrategy::Theirs),
        )
        .unwrap();
    assert_eq!(ok.spliced_commits.len(), 3);

    let rec_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "recipient-dag").unwrap();
    assert!(rec_repo.workdir().join("branch_a.txt").exists());
    assert!(rec_repo.workdir().join("branch_b.txt").exists());
    assert!(!rec_repo.workdir().join("noise.txt").exists());
    assert_eq!(
        fs::read_to_string(rec_repo.workdir().join("shared.txt")).unwrap(),
        "donor conflicting line\n"
    );
}

#[test]
fn test_collapse_binary_conflict_dedup_and_no_speculative_cas_bloat() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    let base_bin = vec![0x00u8, 0x11, 0x22, 0x33, 0x44];
    let c0 = commit_files_symbolic_safe(
        &repo,
        "mainline",
        &[
            ("blob.bin", FileMode::REGULAR, &base_bin),
            ("shared.txt", FileMode::REGULAR, b"base\n"),
        ],
        &[],
        vec![],
        "C0",
        1000,
    );

    dim_mgr.create_dimension("w1", None, None).unwrap();
    dim_mgr.create_dimension("w2", None, None).unwrap();

    // Advance mainline on both blob.bin and shared.txt
    let ml_bin = vec![0x00u8, 0xAA, 0xBB, 0xCC];
    commit_files_symbolic_safe(
        &repo,
        "mainline",
        &[
            ("blob.bin", FileMode::REGULAR, &ml_bin),
            ("shared.txt", FileMode::REGULAR, b"mainline line\n"),
        ],
        &[],
        vec![c0],
        "ml advance",
        1010,
    );

    // Both w1 and w2 modify blob.bin and shared.txt differently (creating multi-dim conflicts)
    let w1_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "w1").unwrap();
    let w2_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "w2").unwrap();
    w1_repo.set_head(&c0.to_hex()).unwrap();
    w2_repo.set_head(&c0.to_hex()).unwrap();

    let w1_uncommitted_only = b"speculative discarded blob from w1\n";
    let w1_discarded_oid = RawObject::blob(w1_uncommitted_only.to_vec()).compute_id();
    fs::write(w1_repo.workdir().join("blob.bin"), [0x00u8, 0x55, 0x66]).unwrap();
    fs::write(w1_repo.workdir().join("shared.txt"), "w1 line\n").unwrap();
    fs::write(w1_repo.workdir().join("discarded.txt"), w1_uncommitted_only).unwrap();

    fs::write(w2_repo.workdir().join("blob.bin"), [0x00u8, 0x77, 0x88]).unwrap();
    fs::write(w2_repo.workdir().join("shared.txt"), "w2 line\n").unwrap();

    let collapse = CollapseEngine::new(Arc::clone(&repo));

    // ManualMarkers: conflicting_files must be deduplicated AND binary file must stay intact!
    let conf = collapse
        .collapse(
            &["w1".to_string(), "w2".to_string()],
            CollapseOptions {
                into: Some("mainline".to_string()),
                strategy: Some(MergeStrategy::ManualMarkers),
                message: None,
            },
        )
        .unwrap();
    match conf {
        CollapseOutcome::Conflict {
            conflicting_files, ..
        } => {
            assert_eq!(
                conflicting_files,
                vec!["blob.bin".to_string(), "shared.txt".to_string()],
                "conflicting_files must be sorted and deduplicated across dimensions"
            );
            assert_eq!(
                fs::read(dir.path().join("blob.bin")).unwrap(),
                ml_bin,
                "Binary file must never be corrupted with UTF-8 conflict markers during collapse"
            );
        }
        other => panic!("Expected Conflict, got {:?}", other),
    }

    // Verify speculative uncommitted blob in w1 was NOT written to CAS when Ours discards it
    // (fresh repo check where Ours keeps mainline without writing w1's modified blob).
    let dir2 = tempdir().unwrap();
    let repo2 = Arc::new(init(dir2.path(), &InitOptions::default()).unwrap());
    let dim_mgr2 = DimensionManager::new(Arc::clone(&repo2));
    dim_mgr2.init().unwrap();
    let b0 = commit_text(
        &repo2,
        "mainline",
        &[("f.txt", "base\n")],
        vec![],
        "b0",
        1000,
    );
    dim_mgr2.create_dimension("w-spec", None, None).unwrap();
    let ws_repo = DimensionRepository::for_dimension(Arc::clone(&repo2), "w-spec").unwrap();
    ws_repo.set_head(&b0.to_hex()).unwrap();
    commit_text(
        &repo2,
        "mainline",
        &[("f.txt", "mainline wins\n")],
        vec![b0],
        "ml",
        1010,
    );
    fs::write(ws_repo.workdir().join("f.txt"), w1_uncommitted_only).unwrap();

    let collapse2 = CollapseEngine::new(Arc::clone(&repo2));
    let noop = collapse2
        .collapse(
            &["w-spec".to_string()],
            CollapseOptions {
                into: Some("mainline".to_string()),
                strategy: Some(MergeStrategy::Ours),
                message: None,
            },
        )
        .unwrap();
    assert!(matches!(noop, CollapseOutcome::NoOp { .. }));
    assert!(
        !repo2.cas().has_object(&w1_discarded_oid),
        "Discarded uncommitted workspace blob must NOT bloat CAS on NoOp/Ours collapse"
    );
}

#[test]
fn test_weave_conflict_strategy_and_symbolic_mainline_head() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();

    let base = commit_text(
        &repo,
        "mainline",
        &[("doc.txt", "line 1\n}\n}\n")],
        vec![],
        "base",
        1000,
    );
    dim_mgr.create_dimension("s1", None, None).unwrap();
    dim_mgr.create_dimension("s2", None, None).unwrap();

    commit_text(
        &repo,
        "s1",
        &[("doc.txt", "line 1 from s1\n}\n}\n")],
        vec![base],
        "s1 edit",
        1010,
    );
    commit_text(
        &repo,
        "s2",
        &[("doc.txt", "line 1 from s2\n}\n}\n")],
        vec![base],
        "s2 edit",
        1020,
    );

    let weave = WeaveEngine::new(Arc::clone(&repo));

    // ManualMarkers must return ConvergenceError::Conflict cleanly
    let err = weave.weave(
        "s1",
        "s2",
        Some("mainline"),
        Some(MergeStrategy::ManualMarkers),
    );
    assert!(
        matches!(err, Err(ConvergenceError::Conflict(1, ref f)) if f == &vec!["doc.txt".to_string()]),
        "Expected structured Conflict error, got {:?}",
        err
    );

    // Union strategy into mainline must succeed, preserve duplicate `}`, AND keep symbolic HEAD!
    let ok = weave
        .weave("s1", "s2", Some("mainline"), Some(MergeStrategy::Union))
        .unwrap();
    assert_eq!(ok.commit_count, 2);
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("HEAD"))
            .unwrap()
            .trim(),
        "ref: refs/heads/main",
        "Weaving into mainline must preserve symbolic HEAD"
    );
    assert_eq!(
        repo.refs().resolve("refs/heads/main").unwrap(),
        ok.woven_head
    );

    let doc_disk = fs::read_to_string(dir.path().join("doc.txt")).unwrap();
    assert!(doc_disk.contains("line 1 from s1"));
    assert!(doc_disk.contains("line 1 from s2"));
    assert_eq!(doc_disk.matches('}').count(), 2);
}
