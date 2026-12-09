//! Comprehensive Audit Regression Tests for `daft-dimension`.
//!
//! Covers all security, OS-safety, memory, disk-usage, concurrency, and correctness fixes:
//! 1. CoW engine: no silent hardlink fallback, no premature `probe_dir` creation, no leaked probes,
//!    `NotFound` on missing `src_dir`, symlink preservation, nested destination & ignore pruning.
//! 2. Strict dimension & snapshot name validation across all public entrypoints.
//! 3. `create_dimension` honoring `from_ref` (checking out commit tree, not dirty mainline) and
//!    leaving zero orphaned directories on error.
//! 4. `switch_dimension`: no zombie file resurrection, empty workspace preservation, `.dft/HEAD` swap,
//!    and deadlock-free concurrent switching.
//! 5. `delete_dimension` restoring mainline cleanly when deleting active dimension & cleaning snapshots.
//! 6. `rename_dimension` updating active pointer, snapshots, and child `parent` references.
//! 7. `fork_dimension`: capturing active index symmetrically, zero cross-contamination with mainline,
//!    no `.dft/HEAD` fallback for missing non-mainline HEAD, real `head_commit` & dirty `status`.
//! 8. `SnapshotManager`: strict isolation for inactive `"mainline"`, dirty guard on inactive dimensions,
//!    post-snapshot file removal, `.tmp_*` filtering, and `prune_snapshots`.
//! 9. `is_dimension_dirty`: detecting same-size content edits and staged-but-uncommitted changes.
//! 10. `DimensionRepository`: rejecting bare repos, fixing workspace discovery aliasing, peeling
//!     chained symbolic refs, and atomic `set_head`.

use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::index::{Index, IndexEntry, Stage};
use daft_core::init::{init, InitOptions};
use daft_core::merge::build_hierarchical_tree;
use daft_core::object::{Commit, FileMode, Signature};
use daft_core::refs::ReferenceTarget;
use daft_core::Repository;
use daft_dimension::cow::{detect_best_strategy, CowEngine, CowStrategy};
use daft_dimension::lock::DimensionLockGuard;
use daft_dimension::snapshot::SnapshotManager;
use daft_dimension::{
    validate_dimension_name, DimensionError, DimensionManager, DimensionRepository,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};
use tempfile::tempdir;

/// Helper to create a commit directly in CAS, update `refs/heads/main`, and materialize worktree+index.
fn commit_files(
    repo: &Repository,
    workdir: &Path,
    files: &[(&str, &str)],
    parents: Vec<ObjectId>,
    message: &str,
) -> ObjectId {
    let mut tree_files = BTreeMap::new();
    let mut index = Index::new();

    for (rel, content) in files {
        let full = workdir.join(rel);
        if let Some(p) = full.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&full, content).unwrap();

        let blob_oid = repo.cas().write_blob(content.as_bytes()).unwrap();
        tree_files.insert((*rel).to_string(), (FileMode(0o100644), blob_oid));

        let entry = IndexEntry::new(
            *rel,
            blob_oid,
            0o100644,
            Stage::Normal,
            content.len() as u32,
        )
        .unwrap();
        index.add_entry(entry);
    }

    let tree_oid = build_hierarchical_tree(repo.cas().as_ref(), &tree_files).unwrap();
    let sig = Signature::now("Audit Tester", "audit@daft.test");
    let commit = Commit::new(tree_oid, parents, sig.clone(), sig, message.to_string());
    let raw = RawObject::new(ObjectType::Commit, commit.serialize());
    let commit_oid = repo.cas().write_raw(&raw).unwrap();

    repo.refs()
        .write_ref(
            "refs/heads/main",
            &ReferenceTarget::Direct(commit_oid),
            None,
            None,
        )
        .unwrap();
    repo.set_head(&ReferenceTarget::Symbolic("refs/heads/main".to_string()))
        .unwrap();
    index.write_to(&repo.index_path()).unwrap();

    commit_oid
}

#[test]
fn test_cow_no_silent_hardlink_fallback_and_safe_probe() {
    let tmp = tempdir().unwrap();

    // 1. detect_best_strategy must NOT create non-existent probe_dir and must NEVER select Hardlink
    let uncreated_dst = tmp.path().join("future_clone_target/nested");
    let strategy = detect_best_strategy(&uncreated_dst);
    assert_ne!(
        strategy,
        CowStrategy::Hardlink,
        "Auto-detected strategy must NEVER select Hardlink"
    );
    assert!(
        !uncreated_dst.exists(),
        "detect_best_strategy must NOT pre-create non-existent probe_dir"
    );
    // Verify zero leaked `.dft_probe_*` files in ancestor directory
    for entry in fs::read_dir(tmp.path()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(
            !name.starts_with(".dft_probe_"),
            "Leaked probe file detected: {}",
            name
        );
    }

    // 2. Non-reflink fallback (Copy or cross-OS fallback strategy) must NOT hardlink
    let src = tmp.path().join("src.txt");
    let dst_copy = tmp.path().join("dst_copy.txt");
    let dst_fallback = tmp.path().join("dst_fallback.txt");
    fs::write(&src, "immutable mainline data").unwrap();

    CowEngine::clone_file(&src, &dst_copy, CowStrategy::Copy).unwrap();
    // Pick a strategy guaranteed to fall back on the current OS
    #[cfg(target_os = "macos")]
    let fallback_strat = CowStrategy::Ficlone;
    #[cfg(not(target_os = "macos"))]
    let fallback_strat = CowStrategy::Clonefile;
    CowEngine::clone_file(&src, &dst_fallback, fallback_strat).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::symlink_metadata(&src).unwrap().nlink(), 1);
        assert_eq!(fs::symlink_metadata(&dst_copy).unwrap().nlink(), 1);
        assert_eq!(fs::symlink_metadata(&dst_fallback).unwrap().nlink(), 1);
    }

    // Direct mutation without BoW unlink must NEVER mutate source
    fs::write(&dst_copy, "edited copy").unwrap();
    fs::write(&dst_fallback, "edited fallback").unwrap();
    assert_eq!(
        fs::read_to_string(&src).unwrap(),
        "immutable mainline data",
        "Source file was corrupted via silent hardlink fallback!"
    );

    // 3. clone_dir must return NotFound for nonexistent src_dir
    let err = CowEngine::clone_dir(
        &tmp.path().join("does_not_exist"),
        &tmp.path().join("out"),
        CowStrategy::Copy,
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

    // 4. clone_workspace preserves symlinks and prunes nested dst + ignored dirs
    let ws_src = tmp.path().join("ws_src");
    fs::create_dir_all(ws_src.join("target/debug")).unwrap();
    fs::create_dir_all(ws_src.join(".dft/objects")).unwrap();
    fs::write(ws_src.join("main.rs"), "fn main() {}").unwrap();
    fs::write(ws_src.join("target/debug/huge.bin"), "ignored").unwrap();
    fs::write(ws_src.join(".dft/objects/obj"), "vcs").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("main.rs", ws_src.join("link.rs")).unwrap();

    let nested_dst = ws_src.join("nested_clone_out");
    CowEngine::clone_workspace(&ws_src, &nested_dst, CowStrategy::Copy, None).unwrap();
    assert!(nested_dst.join("main.rs").exists());
    assert!(!nested_dst.join("target").exists());
    assert!(!nested_dst.join(".dft").exists());
    assert!(!nested_dst.join("nested_clone_out").exists());
    #[cfg(unix)]
    {
        let meta = fs::symlink_metadata(nested_dst.join("link.rs")).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(
            fs::read_link(nested_dst.join("link.rs")).unwrap(),
            Path::new("main.rs")
        );
    }
}

#[test]
fn test_path_traversal_rejected_across_all_entrypoints() {
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    manager.init().unwrap();
    manager.create_dimension("valid-dim", None, None).unwrap();

    let long_name = "a".repeat(129);
    let bad_names: Vec<&str> = vec![
        "",
        ".",
        "..",
        "../escape",
        "..\\escape",
        ".hidden",
        "a/b",
        "a\\b",
        "bad\0name",
        "bad name",
        "bad\tname",
        "bad\nname",
        "C:drive",
        &long_name,
    ];

    for bad in bad_names {
        assert!(
            validate_dimension_name(bad).is_err(),
            "validate_dimension_name must reject {:?}",
            bad
        );
        assert!(
            manager.create_dimension(bad, None, None).is_err(),
            "create_dimension must reject {:?}",
            bad
        );
        assert!(
            manager.switch_dimension(bad).is_err(),
            "switch_dimension must reject {:?}",
            bad
        );
        assert!(
            manager.delete_dimension(bad, true).is_err(),
            "delete_dimension must reject {:?}",
            bad
        );
        assert!(
            manager.rename_dimension(bad, "target-ok").is_err(),
            "rename_dimension(old) must reject {:?}",
            bad
        );
        assert!(
            manager.rename_dimension("valid-dim", bad).is_err(),
            "rename_dimension(new) must reject {:?}",
            bad
        );
        assert!(
            manager.fork_dimension(bad, "mainline").is_err(),
            "fork_dimension(new) must reject {:?}",
            bad
        );
        assert!(
            manager.fork_dimension("fork-ok", bad).is_err(),
            "fork_dimension(source) must reject {:?}",
            bad
        );
        assert!(
            manager.read_dimension_metadata(bad).is_err(),
            "read_dimension_metadata must reject {:?}",
            bad
        );
        assert!(
            DimensionLockGuard::try_acquire(manager.dimensions_dir(), bad, None, "test").is_err(),
            "DimensionLockGuard::try_acquire must reject {:?}",
            bad
        );
        assert!(
            DimensionLockGuard::acquire(manager.dimensions_dir(), bad, None, "test").is_err(),
            "DimensionLockGuard::acquire must reject {:?}",
            bad
        );
        assert!(
            DimensionRepository::for_dimension(Arc::clone(&repo), bad).is_err(),
            "DimensionRepository::for_dimension must reject {:?}",
            bad
        );
        assert!(
            SnapshotManager::create_snapshot(&repo, bad, "snap-ok", None).is_err(),
            "SnapshotManager::create_snapshot(dim) must reject {:?}",
            bad
        );
        assert!(
            SnapshotManager::create_snapshot(&repo, "mainline", bad, None).is_err(),
            "SnapshotManager::create_snapshot(name) must reject {:?}",
            bad
        );
        assert!(
            SnapshotManager::list_snapshots(&repo, Some(bad)).is_err(),
            "SnapshotManager::list_snapshots must reject {:?}",
            bad
        );
        assert!(
            SnapshotManager::restore_snapshot(&repo, bad, "snap-ok", true).is_err(),
            "SnapshotManager::restore_snapshot(dim) must reject {:?}",
            bad
        );
        assert!(
            SnapshotManager::restore_snapshot(&repo, "mainline", bad, true).is_err(),
            "SnapshotManager::restore_snapshot(name) must reject {:?}",
            bad
        );
        assert!(
            SnapshotManager::delete_snapshot(&repo, bad, "snap-ok").is_err(),
            "SnapshotManager::delete_snapshot(dim) must reject {:?}",
            bad
        );
        assert!(
            SnapshotManager::delete_snapshot(&repo, "mainline", bad).is_err(),
            "SnapshotManager::delete_snapshot(name) must reject {:?}",
            bad
        );
        assert!(
            SnapshotManager::prune_snapshots(&repo, bad, 1).is_err(),
            "SnapshotManager::prune_snapshots must reject {:?}",
            bad
        );
    }
}

#[test]
fn test_create_dimension_honors_from_ref_and_zero_orphans_on_error() {
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    manager.init().unwrap();

    let c1 = commit_files(&repo, &repo_root, &[("app.rs", "v1\n")], vec![], "C1");
    let _c2 = commit_files(
        &repo,
        &repo_root,
        &[("app.rs", "v2\n"), ("later.rs", "only in c2\n")],
        vec![c1],
        "C2",
    );

    // Dirty mainline worktree & index
    fs::write(repo_root.join("app.rs"), "DIRTY MAINLINE EDIT\n").unwrap();
    fs::write(repo_root.join("untracked.tmp"), "untracked junk").unwrap();

    // 1. Partial failure (bad ref) must leave ZERO directories or temp files
    let bad_res = manager.create_dimension("should-not-exist", Some("nonexistent-ref"), None);
    assert!(bad_res.is_err());
    assert!(!manager.dimensions_dir().join("should-not-exist").exists());
    for entry in fs::read_dir(manager.dimensions_dir()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(
            !name.starts_with(".tmp_"),
            "Orphaned staging directory leaked: {}",
            name
        );
    }

    // 2. Valid `from_ref` must check out C1's exact commit tree, NOT dirty mainline
    let meta = manager
        .create_dimension("from-c1", Some(&c1.to_hex()), Some("auditor"))
        .unwrap();
    assert_eq!(meta.head_commit, Some(c1));
    assert_eq!(meta.status, "clean");

    let ws = manager.dimensions_dir().join("from-c1/workspace");
    assert_eq!(fs::read_to_string(ws.join("app.rs")).unwrap(), "v1\n");
    assert!(
        !ws.join("later.rs").exists(),
        "C2 file must not appear in dimension created from C1"
    );
    assert!(
        !ws.join("untracked.tmp").exists(),
        "Dirty untracked mainline file must not leak into from_ref dimension"
    );
    assert!(
        !manager.is_dimension_dirty("from-c1"),
        "Dimension freshly materialized from_ref must be clean"
    );
}

#[test]
fn test_switch_dimension_no_zombie_resurrection_empty_ws_and_head_swap() {
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    manager.init().unwrap();

    let c1 = commit_files(
        &repo,
        &repo_root,
        &[("keep.txt", "c1-keep"), ("remove_me.txt", "c1-remove")],
        vec![],
        "C1",
    );
    let c2 = commit_files(
        &repo,
        &repo_root,
        &[("keep.txt", "c2-keep"), ("remove_me.txt", "c2-remove")],
        vec![c1],
        "C2",
    );

    manager
        .create_dimension("dim-a", Some(&c1.to_hex()), None)
        .unwrap();

    // Switch to dim-a -> `.dft/HEAD` swaps to C1
    manager.switch_dimension("dim-a").unwrap();
    assert_eq!(manager.current_dimension_name(), "dim-a");
    assert_eq!(
        fs::read_to_string(repo_root.join("keep.txt")).unwrap(),
        "c1-keep"
    );
    assert_eq!(
        DimensionRepository::for_dimension(Arc::clone(&repo), "dim-a")
            .unwrap()
            .head_commit(),
        Some(c1)
    );
    assert_eq!(
        DimensionRepository::for_dimension(Arc::clone(&repo), "mainline")
            .unwrap()
            .head_commit(),
        Some(c2)
    );
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("HEAD"))
            .unwrap()
            .trim(),
        c1.to_hex()
    );

    // Delete `remove_me.txt` in active dim-a
    fs::remove_file(repo_root.join("remove_me.txt")).unwrap();

    // Switch back to mainline -> mainline's files and HEAD restored
    manager.switch_dimension("mainline").unwrap();
    assert_eq!(
        fs::read_to_string(repo_root.join("keep.txt")).unwrap(),
        "c2-keep"
    );
    assert!(repo_root.join("remove_me.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("HEAD"))
            .unwrap()
            .trim(),
        "ref: refs/heads/main"
    );

    // Switch back to dim-a -> `remove_me.txt` must NOT be resurrected as a zombie!
    manager.switch_dimension("dim-a").unwrap();
    assert!(
        !repo_root.join("remove_me.txt").exists(),
        "Deleted file was resurrected as a zombie after switching dimensions!"
    );
    assert_eq!(
        fs::read_to_string(repo_root.join("keep.txt")).unwrap(),
        "c1-keep"
    );

    // Delete ALL remaining files in dim-a (legitimately empty workspace)
    fs::remove_file(repo_root.join("keep.txt")).unwrap();
    manager.switch_dimension("mainline").unwrap();
    manager.switch_dimension("dim-a").unwrap();
    assert!(
        !repo_root.join("keep.txt").exists(),
        "Legitimately empty workspace was erroneously overwritten from HEAD!"
    );
}

#[test]
fn test_switch_dimension_concurrent_no_abba_deadlock() {
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = Arc::new(DimensionManager::new(Arc::clone(&repo)));
    manager.init().unwrap();

    commit_files(&repo, &repo_root, &[("shared.txt", "base")], vec![], "Base");
    manager.create_dimension("dim-a", None, None).unwrap();
    manager.create_dimension("dim-b", None, None).unwrap();

    fs::write(manager.dimensions_dir().join("dim-a/workspace/a.txt"), "A").unwrap();
    fs::write(manager.dimensions_dir().join("dim-b/workspace/b.txt"), "B").unwrap();

    let barrier = Arc::new(Barrier::new(3));
    let start = Instant::now();

    std::thread::scope(|s| {
        for (idx, order) in [
            vec!["dim-a", "dim-b", "mainline"],
            vec!["dim-b", "dim-a", "mainline"],
            vec!["mainline", "dim-b", "dim-a"],
        ]
        .into_iter()
        .enumerate()
        {
            let b = Arc::clone(&barrier);
            let mgr = Arc::clone(&manager);
            s.spawn(move || {
                b.wait();
                for round in 0..8 {
                    let target = order[(round + idx) % order.len()];
                    mgr.switch_dimension(target)
                        .expect("Concurrent switch must succeed without AB-BA deadlock");
                }
            });
        }
    });

    assert!(
        start.elapsed() < Duration::from_secs(15),
        "Concurrent switch took too long (possible livelock/deadlock)"
    );

    // Final active workspace must match `current_dimension_name()`
    let active = manager.current_dimension_name();
    assert!(repo_root.join("shared.txt").exists());
    match active.as_str() {
        "dim-a" => assert!(repo_root.join("a.txt").exists()),
        "dim-b" => assert!(repo_root.join("b.txt").exists()),
        "mainline" => {
            assert!(!repo_root.join("a.txt").exists());
            assert!(!repo_root.join("b.txt").exists());
        }
        other => panic!("Unexpected active dimension: {}", other),
    }
}

#[test]
fn test_delete_active_dimension_restores_mainline_and_rename_updates_lineage() {
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    manager.init().unwrap();

    commit_files(
        &repo,
        &repo_root,
        &[("main.txt", "pristine-mainline")],
        vec![],
        "Initial",
    );

    // 1. Rename updates snapshots + child parent + active pointer
    manager.create_dimension("parent-old", None, None).unwrap();
    manager.fork_dimension("child-dim", "parent-old").unwrap();
    SnapshotManager::create_snapshot(&repo, "parent-old", "snap-1", None).unwrap();
    manager.switch_dimension("parent-old").unwrap();

    manager
        .rename_dimension("parent-old", "parent-new")
        .unwrap();
    assert_eq!(manager.current_dimension_name(), "parent-new");
    let child_meta = manager.read_dimension_metadata("child-dim").unwrap();
    assert_eq!(child_meta.parent.as_deref(), Some("parent-new"));
    let snaps = SnapshotManager::list_snapshots(&repo, Some("parent-new")).unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].dimension_id, "parent-new");

    // 2. Delete active dimension with force must restore mainline without polluting it
    fs::write(repo_root.join("main.txt"), "mutated-in-parent-new").unwrap();
    fs::write(repo_root.join("polluter.txt"), "must-not-leak-to-mainline").unwrap();

    assert!(matches!(
        manager.delete_dimension("parent-new", false),
        Err(DimensionError::CannotDestroyActive(_))
    ));
    manager.delete_dimension("parent-new", true).unwrap();

    assert_eq!(manager.current_dimension_name(), "mainline");
    assert_eq!(
        fs::read_to_string(repo_root.join("main.txt")).unwrap(),
        "pristine-mainline"
    );
    assert!(
        !repo_root.join("polluter.txt").exists(),
        "Deleted active dimension's files polluted mainline!"
    );
    assert!(!manager.dimensions_dir().join("parent-new").exists());
    assert!(!SnapshotManager::dimension_snapshots_dir(repo.dft_dir(), "parent-new").exists());
}

#[test]
fn test_fork_dimension_active_index_symmetry_and_no_cross_contamination() {
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    manager.init().unwrap();

    let base_oid = commit_files(&repo, &repo_root, &[("base.txt", "base")], vec![], "Base");

    manager.create_dimension("feat-a", None, None).unwrap();
    manager.switch_dimension("feat-a").unwrap();

    // Stage a new file into the ACTIVE `.dft/index` while `feat-a` is active
    fs::write(repo_root.join("live_staged.rs"), "pub fn live() {}").unwrap();
    let blob_oid = repo.cas().write_blob(b"pub fn live() {}").unwrap();
    let mut active_idx = repo.index().unwrap();
    active_idx.add_entry(
        IndexEntry::new("live_staged.rs", blob_oid, 0o100644, Stage::Normal, 16).unwrap(),
    );
    active_idx.write_to(&repo.index_path()).unwrap();

    // 1. Forking active `feat-a` must capture its LIVE active index (not stale `dimensions/feat-a/index`)
    let fork_meta = manager.fork_dimension("feat-b", "feat-a").unwrap();
    assert_eq!(fork_meta.head_commit, Some(base_oid));
    assert_eq!(fork_meta.status, "dirty");

    let feat_b_idx = Index::read_from(&manager.dimensions_dir().join("feat-b/index")).unwrap();
    assert!(
        feat_b_idx
            .find_entry("live_staged.rs", Stage::Normal)
            .is_some(),
        "Fork of active dimension missed live active index entry!"
    );

    // 2. Forking INACTIVE `mainline` while `feat-a` is active must NOT pick up `feat-a`'s index or files
    let ml_fork_meta = manager.fork_dimension("ml-clone", "mainline").unwrap();
    assert_eq!(ml_fork_meta.parent.as_deref(), Some("mainline"));
    let ml_clone_idx = Index::read_from(&manager.dimensions_dir().join("ml-clone/index")).unwrap();
    assert!(
        ml_clone_idx
            .find_entry("live_staged.rs", Stage::Normal)
            .is_none(),
        "Fork of inactive mainline was cross-contaminated by active dimension's index!"
    );
    assert!(
        !manager
            .dimensions_dir()
            .join("ml-clone/workspace/live_staged.rs")
            .exists(),
        "Fork of inactive mainline was cross-contaminated by active dimension's worktree!"
    );

    // 3. Inactive non-mainline dimension missing HEAD must error instead of copying `.dft/HEAD`
    manager.create_dimension("broken-dim", None, None).unwrap();
    fs::remove_file(manager.dimensions_dir().join("broken-dim/HEAD")).unwrap();
    assert!(
        manager.fork_dimension("from-broken", "broken-dim").is_err(),
        "Forking non-mainline dimension with missing HEAD must fail"
    );
    assert!(!manager.dimensions_dir().join("from-broken").exists());
}

#[test]
fn test_snapshot_mainline_isolated_when_other_dimension_active_and_prune() {
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    manager.init().unwrap();

    commit_files(
        &repo,
        &repo_root,
        &[("main_only.txt", "mainline-v1")],
        vec![],
        "Mainline commit",
    );

    manager.create_dimension("other-dim", None, None).unwrap();
    manager.switch_dimension("other-dim").unwrap();

    // Mutate active `other-dim` worktree
    fs::remove_file(repo_root.join("main_only.txt")).unwrap();
    fs::write(repo_root.join("other_only.txt"), "active-other-content").unwrap();

    // 1. Snapshot inactive `mainline` -> must capture `mainline`'s saved workspace, NOT active `other-dim`!
    let snap = SnapshotManager::create_snapshot(&repo, "mainline", "ml-snap-1", None).unwrap();
    assert_eq!(snap.file_count, 1);

    // Verify `.tmp_*.json` files in snapshots dir are ignored by list_snapshots
    let ml_snap_dir = SnapshotManager::dimension_snapshots_dir(repo.dft_dir(), "mainline");
    fs::write(ml_snap_dir.join(".tmp_partial.json"), "{ invalid json").unwrap();
    let listed = SnapshotManager::list_snapshots(&repo, Some("mainline")).unwrap();
    assert_eq!(listed.len(), 1);

    // 2. Dirty inactive `mainline` workspace and verify dirty guard + forced restore isolation
    let ml_ws = manager.dimensions_dir().join("mainline/workspace");
    fs::write(ml_ws.join("main_only.txt"), "corrupted-ml").unwrap();
    fs::write(ml_ws.join("extra_post_snap.txt"), "should-be-removed").unwrap();

    assert!(
        SnapshotManager::restore_snapshot(&repo, "mainline", "ml-snap-1", false).is_err(),
        "Restore over dirty inactive dimension must fail without force"
    );

    SnapshotManager::restore_snapshot(&repo, "mainline", "ml-snap-1", true).unwrap();
    assert_eq!(
        fs::read_to_string(ml_ws.join("main_only.txt")).unwrap(),
        "mainline-v1"
    );
    assert!(
        !ml_ws.join("extra_post_snap.txt").exists(),
        "Files created after snapshot must be removed on restore"
    );

    // Active `other-dim` worktree MUST be 100% untouched!
    assert_eq!(
        fs::read_to_string(repo_root.join("other_only.txt")).unwrap(),
        "active-other-content"
    );
    assert!(
        !repo_root.join("main_only.txt").exists(),
        "Restoring inactive mainline overwrote active dimension's root workdir!"
    );

    // 3. Test same-ms snapshot creation + prune_snapshots
    SnapshotManager::create_snapshot(&repo, "mainline", "ml-snap-2", None).unwrap();
    SnapshotManager::create_snapshot(&repo, "mainline", "ml-snap-3", None).unwrap();
    let all_before = SnapshotManager::list_snapshots(&repo, Some("mainline")).unwrap();
    assert_eq!(all_before.len(), 3);

    let pruned = SnapshotManager::prune_snapshots(&repo, "mainline", 1).unwrap();
    assert_eq!(pruned.len(), 2);
    let remaining = SnapshotManager::list_snapshots(&repo, Some("mainline")).unwrap();
    assert_eq!(remaining.len(), 1);
}

#[test]
fn test_is_dimension_dirty_detects_same_size_edit_and_staged_changes() {
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    manager.init().unwrap();

    commit_files(&repo, &repo_root, &[("data.txt", "alpha")], vec![], "Base");
    manager.create_dimension("dim-check", None, None).unwrap();

    assert!(
        !manager.is_dimension_dirty("dim-check"),
        "Fresh dimension matching HEAD must be clean"
    );

    // 1. Same-size content modification ("alpha" -> "omega", both 5 bytes)
    let dim_ws = manager.dimensions_dir().join("dim-check/workspace");
    fs::write(dim_ws.join("data.txt"), "omega").unwrap();
    assert!(
        manager.is_dimension_dirty("dim-check"),
        "is_dimension_dirty must detect same-size content edits!"
    );

    // Restore original content -> clean again
    fs::write(dim_ws.join("data.txt"), "alpha").unwrap();
    assert!(!manager.is_dimension_dirty("dim-check"));

    // 2. Staged-but-uncommitted change (worktree == index, but index != HEAD)
    fs::write(dim_ws.join("staged.txt"), "staged payload").unwrap();
    let blob_oid = repo.cas().write_blob(b"staged payload").unwrap();
    let dim_idx_path = manager.dimensions_dir().join("dim-check/index");
    let mut dim_idx = Index::read_from(&dim_idx_path).unwrap();
    dim_idx
        .add_entry(IndexEntry::new("staged.txt", blob_oid, 0o100644, Stage::Normal, 14).unwrap());
    dim_idx.write_to(&dim_idx_path).unwrap();

    assert!(
        manager.is_dimension_dirty("dim-check"),
        "is_dimension_dirty must detect staged-but-uncommitted changes!"
    );
}

#[test]
fn test_worktree_bare_repo_aliasing_and_chained_symref() {
    // 1. Bare repository must be rejected by DimensionRepository::for_dimension
    let bare_tmp = tempdir().unwrap();
    let bare_dir = bare_tmp.path().join("bare.dft");
    fs::create_dir_all(&bare_dir).unwrap();
    init(
        &bare_dir,
        &InitOptions {
            bare: true,
            ..InitOptions::default()
        },
    )
    .unwrap();
    let bare_repo = Arc::new(Repository::open(&bare_dir).unwrap());
    assert!(matches!(
        DimensionRepository::for_dimension(bare_repo, "mainline"),
        Err(DimensionError::BareRepository)
    ));

    // 2. Workspace discovery aliasing + chained symbolic ref peeling + atomic set_head
    let tmp = tempdir().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();
    init(&repo_root, &InitOptions::default()).unwrap();

    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    manager.init().unwrap();
    let commit_oid = commit_files(&repo, &repo_root, &[("f.txt", "ok")], vec![], "Root");
    manager.create_dimension("dim-sub", None, None).unwrap();

    let sub_ws = repo_root.join(".dft/dimensions/dim-sub/workspace");
    let discovered = Arc::new(Repository::discover(&sub_ws).unwrap());
    assert_eq!(discovered.dimension_name(), Some("dim-sub"));

    let mainline_repo =
        DimensionRepository::for_dimension(Arc::clone(&discovered), "mainline").unwrap();
    assert_eq!(
        mainline_repo.workdir().canonicalize().unwrap(),
        repo_root.canonicalize().unwrap(),
        "Discovered dimension repo must resolve mainline workdir to true repo root, not dim-sub/workspace!"
    );
    assert_eq!(
        mainline_repo.index_path(),
        discovered.dft_dir().join("index"),
        "Discovered dimension repo must resolve mainline index to .dft/index!"
    );

    // Chained symbolic ref: refs/heads/alias -> refs/heads/main -> commit_oid
    repo.refs()
        .write_ref(
            "refs/heads/alias",
            &ReferenceTarget::Symbolic("refs/heads/main".to_string()),
            None,
            None,
        )
        .unwrap();
    let dim_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "dim-sub").unwrap();
    dim_repo.set_head("ref: refs/heads/alias").unwrap();
    assert_eq!(
        dim_repo.head_commit(),
        Some(commit_oid),
        "head_commit must peel chained symbolic refs!"
    );
}
