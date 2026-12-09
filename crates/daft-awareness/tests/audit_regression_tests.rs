use chrono::Utc;
use daft_awareness::entropy::EntropySubsystem;
use daft_awareness::foresee::{ConflictType, ForeseeSubsystem};
use daft_awareness::observe::ObserveSubsystem;
use daft_awareness::radar::RadarSubsystem;
use daft_awareness::territory::glob::{matches_glob, patterns_overlap};
use daft_awareness::territory::{
    parse_ttl_string, Claim, Fence, TerritoryManager, TerritoryStore, ViolationType,
};
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::init::{init, InitOptions};
use daft_core::object::{Commit, FileMode, Signature, Tree, TreeEntry};
use daft_core::refs::ReferenceTarget;
use daft_core::Repository;
use daft_dimension::DimensionManager;
use std::fs;
use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn helper_create_commit(
    repo: &Repository,
    parents: Vec<ObjectId>,
    files: &[(&str, &[u8])],
    msg: &str,
) -> ObjectId {
    let mut tree_entries = Vec::new();
    for (path, content) in files {
        let raw_blob = RawObject::new(ObjectType::Blob, content.to_vec());
        let blob_oid = repo.cas().write_raw(&raw_blob).unwrap();
        tree_entries.push(TreeEntry {
            mode: FileMode::REGULAR,
            name: path.to_string(),
            oid: blob_oid,
        });
    }
    let tree = Tree::from_entries(tree_entries).unwrap();
    let raw_tree = RawObject::new(ObjectType::Tree, tree.serialize());
    let tree_oid = repo.cas().write_raw(&raw_tree).unwrap();

    let sig = Signature::now("Audit Tester", "audit@example.com");
    let commit = Commit::new(tree_oid, parents, sig.clone(), sig, msg.to_string());
    let raw_commit = RawObject::new(ObjectType::Commit, commit.serialize());
    repo.cas().write_raw(&raw_commit).unwrap()
}

fn helper_create_nested_commit(
    repo: &Repository,
    parents: Vec<ObjectId>,
    dir_name: &str,
    file_name: &str,
    content: &[u8],
    msg: &str,
) -> ObjectId {
    let raw_blob = RawObject::new(ObjectType::Blob, content.to_vec());
    let blob_oid = repo.cas().write_raw(&raw_blob).unwrap();

    let sub_tree = Tree::from_entries(vec![TreeEntry {
        mode: FileMode::REGULAR,
        name: file_name.to_string(),
        oid: blob_oid,
    }])
    .unwrap();
    let sub_tree_oid = repo
        .cas()
        .write_raw(&RawObject::new(ObjectType::Tree, sub_tree.serialize()))
        .unwrap();

    let root_tree = Tree::from_entries(vec![TreeEntry {
        mode: FileMode::TREE,
        name: dir_name.to_string(),
        oid: sub_tree_oid,
    }])
    .unwrap();
    let root_tree_oid = repo
        .cas()
        .write_raw(&RawObject::new(ObjectType::Tree, root_tree.serialize()))
        .unwrap();

    let sig = Signature::now("Audit Tester", "audit@example.com");
    let commit = Commit::new(root_tree_oid, parents, sig.clone(), sig, msg.to_string());
    repo.cas()
        .write_raw(&RawObject::new(ObjectType::Commit, commit.serialize()))
        .unwrap()
}

// ============================================================================
// 1. Radar WatchHandle Drop, Bounded Channel, Unstaged Deletions & inspect_path
// ============================================================================

#[test]
fn test_radar_watch_drop_stops_and_joins_immediately_without_leak() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let radar = RadarSubsystem::new(Arc::clone(&repo));

    // Use a very long 60s poll interval to prove Drop interrupts wait via Condvar
    let (rx, handle) = radar.watch(Duration::from_secs(60), 2).unwrap();
    std::thread::sleep(Duration::from_millis(80));

    let t0 = Instant::now();
    drop(handle);
    let drop_elapsed = t0.elapsed();

    assert!(
        drop_elapsed < Duration::from_millis(500),
        "Dropping WatchHandle must wake Condvar and join thread immediately, took {:?}",
        drop_elapsed
    );

    // Background thread must have exited and dropped its SyncSender
    match rx.recv_timeout(Duration::from_millis(200)) {
        Err(RecvTimeoutError::Disconnected) => {}
        other => panic!(
            "Expected channel to be disconnected after WatchHandle drop, got {:?}",
            other
        ),
    }
}

#[test]
fn test_radar_watch_bounded_channel_and_zero_poll_clamp() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());

    // Create > 1050 untracked files to verify bounded sync_channel(1024) never hangs/blocks
    for i in 0..1060 {
        fs::write(dir.path().join(format!("f_{i:04}.txt")), "x").unwrap();
    }

    let radar = RadarSubsystem::new(Arc::clone(&repo));
    // Duration::ZERO must be clamped to >= 50ms (no 100% CPU busy spin)
    let (rx, handle) = radar.watch(Duration::ZERO, 1).unwrap();
    std::thread::sleep(Duration::from_millis(150));

    // Dropping receiver without draining must NOT block or panic the background thread
    drop(rx);

    let t0 = Instant::now();
    handle.stop();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "WatchHandle::stop() must not block on full/disconnected bounded channel"
    );
}

#[test]
fn test_radar_unstaged_deletion_and_inspect_path_trailing_slash() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());

    let base_commit = helper_create_nested_commit(
        &repo,
        vec![],
        "src",
        "app.rs",
        b"fn main() {}\n",
        "initial src/app.rs",
    );
    repo.refs()
        .write_ref(
            "refs/heads/mainline",
            &ReferenceTarget::Direct(base_commit),
            None,
            None,
        )
        .unwrap();

    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();
    dim_mgr
        .create_dimension("dim-del", Some(&base_commit.to_hex()), None)
        .unwrap();

    // Perform an unstaged deletion in dim-del workspace
    let ws_app = dir
        .path()
        .join(".dft/dimensions/dim-del/workspace/src/app.rs");
    assert!(ws_app.exists());
    fs::remove_file(&ws_app).unwrap();

    let radar = RadarSubsystem::new(Arc::clone(&repo));
    let report = radar.scan(1).unwrap();
    assert!(
        report
            .activities
            .iter()
            .any(|a| a.path == Path::new("src/app.rs")
                && a.dimensions.contains(&"dim-del".to_string())),
        "Radar must detect unstaged deletion of src/app.rs in dim-del: {:?}",
        report.activities
    );

    // Trailing slash in inspect_path ("src/") must match "src/app.rs" cleanly
    let inspected = radar.inspect_path(Path::new("src/")).unwrap();
    assert!(
        inspected.is_some(),
        "inspect_path(\"src/\") must trim trailing slash and match src/app.rs"
    );
    assert_eq!(inspected.unwrap().path, Path::new("src/app.rs"));
}

// ============================================================================
// 2. Glob Polynomial Time (No CPU DoS), Overlap DP & Lexical Normalization
// ============================================================================

#[test]
fn test_glob_pathological_patterns_finish_fast() {
    let long_a = format!("{}c", "a".repeat(40));
    let long_segments = vec!["a"; 20].join("/");

    let t0 = Instant::now();
    assert!(!matches_glob("**********b", &long_a));
    assert!(!matches_glob("**/**/**/**/**/**/**/**/b", &long_segments));
    assert!(!matches_glob("*a*a*a*a*a*a*a*a*a*a*b", &"a".repeat(50)));
    assert!(!patterns_overlap(
        "**/**/**/**/**/**/**/**/a",
        "**/**/**/**/**/**/**/**/b"
    ));
    let elapsed = t0.elapsed();

    assert!(
        elapsed < Duration::from_millis(50),
        "Pathological glob patterns must complete in <50ms, took {:?}",
        elapsed
    );

    // Wildcard trailing-slash directory globs
    assert!(matches_glob("src/*/sub/", "src/foo/sub/bar.rs"));
    assert!(matches_glob("src/*/sub/", "src/foo/sub"));
    assert!(!matches_glob("src/*/sub/", "src/foo/sub2/bar.rs"));
}

#[test]
fn test_glob_patterns_overlap_and_fence_path_normalization() {
    // Previously missed overlap cases
    assert!(patterns_overlap("src/*.rs", "**/main.rs"));
    assert!(patterns_overlap("src/*", "*/main.rs"));
    assert!(patterns_overlap("src/a*", "src/*b"));
    assert!(patterns_overlap("a/**/c.rs", "a/b/*.rs"));
    assert!(patterns_overlap("src/*/sub/", "src/foo/sub/mod.rs"));

    // True disjoint cases
    assert!(!patterns_overlap("src/*.rs", "src/*.ts"));
    assert!(!patterns_overlap("src/a*", "src/b*"));
    assert!(!patterns_overlap("**/a.rs", "**/b.rs"));

    // Lexical normalization must prevent fence bypass
    let dir = tempdir().unwrap();
    let dft_dir = dir.path().join(".dft");
    fs::create_dir_all(&dft_dir).unwrap();
    let tm = TerritoryManager::new(&dft_dir);

    tm.fence(
        "src/secret.rs",
        Some("dim-owner"),
        Some("agent-owner"),
        true,
        Some(3600),
        Some("protect secret"),
    )
    .unwrap();

    // Bypass attempts must ALL be blocked for non-owner
    for bypass in [
        "src/foo/../secret.rs",
        "src//secret.rs",
        "/src/secret.rs",
        "./src/./foo/../secret.rs",
        "../secret.rs",
        "src/../../secret.rs",
    ] {
        assert!(
            tm.check_stage_allowed("dim-rogue", &[Path::new(bypass)])
                .is_err(),
            "Fence bypass attempt '{}' must be blocked!",
            bypass
        );
    }

    // Owner is allowed on normalized in-tree path, but still blocked on escaping '..'
    assert!(tm
        .check_stage_allowed("dim-owner", &[Path::new("src/foo/../secret.rs")])
        .is_ok());
    assert!(tm
        .check_stage_allowed("dim-owner", &[Path::new("../secret.rs")])
        .is_err());
}

// ============================================================================
// 3. TerritoryStore ID Validation, TTL Overflow, Self-Claim, Unfence & Audit
// ============================================================================

#[test]
fn test_territory_store_rejects_traversal_ids_and_forged_stem() {
    let dir = tempdir().unwrap();
    let store = TerritoryStore::new(&dir.path().join("territory"));

    let mut bad_claim = Claim::new("src/**".into(), "dim1".into(), None, None, true);
    bad_claim.id = "../escape".into();
    assert!(store.save_claim(&bad_claim).is_err());
    assert!(store.delete_claim("../escape").is_err());
    assert!(store.delete_claim("a/b").is_err());

    let mut bad_fence = Fence::new("src/**".into(), None, None, true, None, None);
    bad_fence.id = "sub\\escape".into();
    assert!(store.save_fence(&bad_fence).is_err());
    assert!(store.delete_fence("../escape").is_err());

    // Forged claim file where filename stem does not match JSON `id` must be ignored
    let claims_dir = dir.path().join("territory/claims");
    fs::create_dir_all(&claims_dir).unwrap();
    let mut forged = Claim::new("src/**".into(), "dim1".into(), None, None, true);
    forged.id = "claim_real_inner_id".into();
    fs::write(
        claims_dir.join("claim_different_stem.json"),
        serde_json::to_string_pretty(&forged).unwrap(),
    )
    .unwrap();
    assert!(
        store.load_all_claims().unwrap().is_empty(),
        "load_all_claims must reject JSON files whose id != filename stem"
    );
}

#[test]
fn test_territory_ttl_overflow_and_large_ttl_safe() {
    assert!(parse_ttl_string("18446744073709551615d").is_err());
    assert!(parse_ttl_string("9999999999999999999h").is_err());
    assert!(parse_ttl_string("9999999999999999999m").is_err());

    let claim = Claim::new("src/**".into(), "dim1".into(), None, Some(u64::MAX), true);
    assert!(claim.is_active(Utc::now()));
    assert!(claim.expires_at.is_some());

    let fence = Fence::new("src/**".into(), None, None, true, Some(u64::MAX), None);
    assert!(fence.is_active(Utc::now()));
    assert!(fence.expires_at.is_some());
}

#[test]
fn test_territory_self_claim_unfence_all_and_audit_accuracy() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());

    let base_commit = helper_create_commit(
        &repo,
        vec![],
        &[("core.rs", b"pub fn stable() {}\n")],
        "base commit",
    );
    repo.refs()
        .write_ref(
            "refs/heads/mainline",
            &ReferenceTarget::Direct(base_commit),
            None,
            None,
        )
        .unwrap();

    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();
    dim_mgr
        .create_dimension("dim-sec", Some(&base_commit.to_hex()), None)
        .unwrap();
    dim_mgr
        .create_dimension("dim-feat", Some(&base_commit.to_hex()), None)
        .unwrap();

    let tm = TerritoryManager::new(repo.dft_dir());

    // Same (dimension, agent_id) can claim overlapping sub-globs without self-conflict
    tm.claim("src/**", "dim-sec", Some("agent-1"), Some(3600), true)
        .unwrap();
    tm.claim("src/auth/**", "dim-sec", Some("agent-1"), Some(3600), true)
        .unwrap();

    // Multiple fences on the same glob are all removed by unfence()
    tm.fence("tmp/**", Some("dim-a"), Some("a1"), true, Some(3600), None)
        .unwrap();
    tm.fence("tmp/**", Some("dim-b"), Some("a2"), true, Some(3600), None)
        .unwrap();
    assert_eq!(tm.list_fences().unwrap().len(), 2);
    assert!(tm.unfence("tmp/**").unwrap().is_some());
    assert!(tm.list_fences().unwrap().is_empty());

    // Expired fence is pruned by audit(true)
    tm.fence("expired/**", Some("dim-sec"), None, true, Some(0), None)
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let _ = tm.audit(true).unwrap();
    assert!(tm.store().load_all_fences().unwrap().is_empty());

    // Hard fence on baseline file core.rs: untouched dim-feat must NOT produce false positive
    tm.fence("core.rs", Some("dim-sec"), None, true, Some(3600), None)
        .unwrap();
    let clean_audit = tm.audit(false).unwrap();
    assert!(
        clean_audit.violations.is_empty(),
        "Untouched baseline file in dim-feat must NOT trigger false-positive FenceBreach: {:?}",
        clean_audit.violations
    );

    // Now dim-feat modifies core.rs -> audit MUST detect FenceBreach
    let feat_core = dir
        .path()
        .join(".dft/dimensions/dim-feat/workspace/core.rs");
    fs::write(&feat_core, "pub fn tampered() {}\n").unwrap();
    let dirty_audit = tm.audit(false).unwrap();
    assert!(
        dirty_audit
            .violations
            .iter()
            .any(|v| v.dimension == "dim-feat"
                && v.file_path == "core.rs"
                && matches!(v.violation_type, ViolationType::FenceBreach)),
        "Modified fenced file in dim-feat must trigger FenceBreach: {:?}",
        dirty_audit.violations
    );
}

// ============================================================================
// 4. Observe cat_file Security & Uncommitted Deletion Detection
// ============================================================================

#[test]
fn test_observe_cat_file_rejects_traversal_and_symlink_escapes() {
    let dir = tempdir().unwrap();
    let outside_dir = tempdir().unwrap();
    let secret_outside = outside_dir.path().join("outside_secret.txt");
    fs::write(&secret_outside, "TOP_SECRET").unwrap();

    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());
    let observe = ObserveSubsystem::new(Arc::clone(&repo));

    assert!(observe
        .cat_file("mainline", Path::new("/etc/passwd"))
        .is_err());
    assert!(observe
        .cat_file("mainline", Path::new("../../../../etc/passwd"))
        .is_err());
    assert!(observe
        .cat_file("mainline", Path::new(".dft/HEAD"))
        .is_err());
    assert!(observe
        .cat_file("../invalid", Path::new("hello.txt"))
        .is_err());

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret_outside, dir.path().join("escape_link.txt")).unwrap();
        assert!(
            observe
                .cat_file("mainline", Path::new("escape_link.txt"))
                .is_err(),
            "cat_file must refuse reading leaf symlinks pointing outside worktree"
        );
    }
}

#[test]
fn test_observe_diff_and_foresee_deletions_binary_add_add_and_overlapping_deletes() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());

    let base_text = (1..=8).map(|i| format!("line {i}\n")).collect::<String>();
    let base_commit = helper_create_commit(
        &repo,
        vec![],
        &[("doc.txt", base_text.as_bytes())],
        "base commit",
    );
    repo.refs()
        .write_ref(
            "refs/heads/mainline",
            &ReferenceTarget::Direct(base_commit),
            None,
            None,
        )
        .unwrap();

    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();
    dim_mgr
        .create_dimension("dim-del", Some(&base_commit.to_hex()), None)
        .unwrap();
    dim_mgr
        .create_dimension("dim-mod", Some(&base_commit.to_hex()), None)
        .unwrap();

    let ws_del = dir.path().join(".dft/dimensions/dim-del/workspace");
    let ws_mod = dir.path().join(".dft/dimensions/dim-mod/workspace");

    // 1. Uncommitted deletion in dim-del vs modification in dim-mod
    fs::remove_file(ws_del.join("doc.txt")).unwrap();
    fs::write(ws_mod.join("doc.txt"), "line 1 modified\nline 2\n").unwrap();

    let observe = ObserveSubsystem::new(Arc::clone(&repo));
    let patches = observe.diff("dim-mod", "dim-del", None).unwrap();
    assert_eq!(patches.len(), 1);
    assert!(patches[0].new_path.is_none(), "Diff must show deletion");

    let foresee = ForeseeSubsystem::new(Arc::clone(&repo));
    let del_mod_report = foresee.predict("dim-del", "dim-mod").unwrap();
    assert!(del_mod_report.has_conflicts);
    assert_eq!(
        del_mod_report.conflict_hunks[0].conflict_type,
        ConflictType::DeleteModifyConflict
    );
    // Range must be line count (2), NOT byte length (23)
    assert_eq!(del_mod_report.conflict_hunks[0].theirs_range, 0..2);

    // 2. Binary Add/Add collision must report BinaryCollision
    dim_mgr
        .create_dimension("dim-bin1", Some(&base_commit.to_hex()), None)
        .unwrap();
    dim_mgr
        .create_dimension("dim-bin2", Some(&base_commit.to_hex()), None)
        .unwrap();
    let ws_bin1 = dir.path().join(".dft/dimensions/dim-bin1/workspace");
    let ws_bin2 = dir.path().join(".dft/dimensions/dim-bin2/workspace");
    fs::write(ws_bin1.join("asset.bin"), b"\x00\x01\x02\xFFbinaryA").unwrap();
    fs::write(ws_bin2.join("asset.bin"), b"\x00\x01\x02\xFEbinaryB").unwrap();

    let bin_report = foresee.predict("dim-bin1", "dim-bin2").unwrap();
    assert!(bin_report.has_conflicts);
    assert_eq!(
        bin_report.conflict_hunks[0].conflict_type,
        ConflictType::BinaryCollision
    );

    // 3. Overlapping differing deletions (both have empty inserted_lines) MUST conflict
    dim_mgr
        .create_dimension("dim-ovdel1", Some(&base_commit.to_hex()), None)
        .unwrap();
    dim_mgr
        .create_dimension("dim-ovdel2", Some(&base_commit.to_hex()), None)
        .unwrap();
    let ws_ov1 = dir.path().join(".dft/dimensions/dim-ovdel1/workspace");
    let ws_ov2 = dir.path().join(".dft/dimensions/dim-ovdel2/workspace");
    // dim-ovdel1 deletes lines 3..=5; dim-ovdel2 deletes lines 4..=6
    let keep1 = [1, 2, 6, 7, 8]
        .iter()
        .map(|i| format!("line {i}\n"))
        .collect::<String>();
    let keep2 = [1, 2, 3, 7, 8]
        .iter()
        .map(|i| format!("line {i}\n"))
        .collect::<String>();
    fs::write(ws_ov1.join("doc.txt"), keep1).unwrap();
    fs::write(ws_ov2.join("doc.txt"), keep2).unwrap();

    let ovdel_report = foresee.predict("dim-ovdel1", "dim-ovdel2").unwrap();
    assert!(
        ovdel_report.has_conflicts,
        "Overlapping differing deletions must NOT be missed as clean!"
    );
    assert_eq!(
        ovdel_report.conflict_hunks[0].conflict_type,
        ConflictType::TextOverlap
    );
}

// ============================================================================
// 5. Entropy: Binary Safety, Deleted-File Churn & Exact Shortest Commit Distance
// ============================================================================

#[test]
fn test_entropy_binary_files_deleted_churn_and_shortest_commit_distance() {
    let dir = tempdir().unwrap();
    let repo = Arc::new(init(dir.path(), &InitOptions::default()).unwrap());

    // Build history before base: root -> pre1 -> base
    let root = helper_create_commit(&repo, vec![], &[("a.txt", b"1\n2\n3\n4\n5\n")], "root");
    let pre1 = helper_create_commit(&repo, vec![root], &[("a.txt", b"1\n2\n3\n4\n5\n")], "pre1");
    let base = helper_create_commit(&repo, vec![pre1], &[("a.txt", b"1\n2\n3\n4\n5\n")], "base");

    // Diamond merge graph from base:
    // Left branch (length 4): base -> l1 -> l2 -> l3 -> merge
    // Right branch (length 2): base -> r1 -> merge
    let l1 = helper_create_commit(&repo, vec![base], &[("a.txt", b"1\n2\n3\n4\n5\n")], "l1");
    let l2 = helper_create_commit(&repo, vec![l1], &[("a.txt", b"1\n2\n3\n4\n5\n")], "l2");
    let l3 = helper_create_commit(&repo, vec![l2], &[("a.txt", b"1\n2\n3\n4\n5\n")], "l3");
    let r1 = helper_create_commit(&repo, vec![base], &[("a.txt", b"1\n2\n3\n4\n5\n")], "r1");
    let merge = helper_create_commit(
        &repo,
        vec![l3, r1],
        &[("a.txt", b"1\n2\n3\n4\n5\n")],
        "merge",
    );

    repo.refs()
        .write_ref(
            "refs/heads/mainline",
            &ReferenceTarget::Direct(base),
            None,
            None,
        )
        .unwrap();

    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.init().unwrap();
    dim_mgr
        .create_dimension("dim-base", Some(&base.to_hex()), None)
        .unwrap();
    dim_mgr
        .create_dimension("dim-merge", Some(&merge.to_hex()), None)
        .unwrap();

    let entropy = EntropySubsystem::new(Arc::clone(&repo));
    let topo_metrics = entropy.calculate("dim-merge", "dim-base").unwrap();
    assert_eq!(
        topo_metrics.topological_commit_distance, 2,
        "Shortest path distance from merge to base via r1 must be exactly 2, got {}",
        topo_metrics.topological_commit_distance
    );

    // Deleted file must contribute its 5 lines to total_lines_churned
    fs::remove_file(dir.path().join(".dft/dimensions/dim-merge/workspace/a.txt")).unwrap();
    let del_metrics = entropy.calculate("dim-merge", "dim-base").unwrap();
    assert_eq!(
        del_metrics.total_lines_churned, 5,
        "Deleting a 5-line file must contribute 5 lines to total_lines_churned"
    );

    // Large binary files must NOT hang Myers diff
    let mut bin_a = vec![0u8; 256 * 1024];
    let mut bin_b = vec![0u8; 256 * 1024];
    for (idx, byte) in bin_a.iter_mut().enumerate() {
        *byte = if idx % 17 == 0 {
            b'\n'
        } else {
            ((idx * 31) & 0xFF) as u8
        };
    }
    for (idx, byte) in bin_b.iter_mut().enumerate() {
        *byte = if idx % 19 == 0 {
            b'\n'
        } else {
            ((idx * 37) & 0xFF) as u8
        };
    }
    bin_a[0] = 0; // NUL byte -> binary
    bin_b[0] = 0;

    fs::write(
        dir.path()
            .join(".dft/dimensions/dim-merge/workspace/large.bin"),
        &bin_a,
    )
    .unwrap();
    fs::write(
        dir.path()
            .join(".dft/dimensions/dim-base/workspace/large.bin"),
        &bin_b,
    )
    .unwrap();

    let t0 = Instant::now();
    let bin_metrics = entropy.calculate("dim-merge", "dim-base").unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "Entropy on 256KiB binary files must not hang in Myers diff, took {:?}",
        elapsed
    );
    assert!(bin_metrics.total_entropy >= 0.65);
}
