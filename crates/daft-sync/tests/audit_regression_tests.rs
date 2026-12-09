//! Security, OS-safety, memory, disk-usage, concurrency, and correctness regression tests
//! for `crates/daft-sync/`.

use chrono::Utc;
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::init::{init, InitOptions};
use daft_core::object::{Commit, FileMode, Signature};
use daft_core::refs::ReferenceTarget;
use daft_core::Repository;
use daft_dimension::{DimensionManager, DimensionRepository};
use daft_sync::{
    AuditLogger, ConflictLogger, CronosDaemon, DaemonManager, EchoCancellation, EntangleDirection,
    EntangleEngine, EntangleEvent, EntangleRule, Propagator, RuleStorage, SyncLogEntry,
    SyncStrategy, WalEngine, WalStep, WatchedDimension,
};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use walkdir::WalkDir;

fn setup_repo() -> (TempDir, Arc<Repository>) {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();

    init(&repo_root, &InitOptions::default()).unwrap();
    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(Arc::clone(&repo));
    let _ = manager.init();
    (tmp, repo)
}

fn commit_files_with_modes(
    repo: &Arc<Repository>,
    dim_name: &str,
    files: &[(&str, &str, FileMode)],
    parents: Vec<ObjectId>,
    message: &str,
) -> ObjectId {
    let dim_repo =
        DimensionRepository::for_dimension(Arc::clone(repo), dim_name).expect("open dim repo");

    let mut file_map: BTreeMap<String, (FileMode, ObjectId)> = BTreeMap::new();
    if let Some(parent_oid) = parents.first() {
        if let Ok(raw) = repo.cas().read_raw(parent_oid) {
            if let Ok(commit) = Commit::deserialize(&raw.data) {
                let _ = daft_core::diff::tree::flatten_tree(
                    repo.cas().as_ref(),
                    &commit.tree,
                    "",
                    &mut file_map,
                );
            }
        }
    }

    for (path, content, mode) in files {
        let raw = RawObject::new(ObjectType::Blob, content.as_bytes().to_vec());
        let blob_oid = repo.cas().write_raw(&raw).expect("write blob");
        file_map.insert(path.to_string(), (*mode, blob_oid));
    }

    let tree_oid = daft_core::merge::build_hierarchical_tree(repo.cas().as_ref(), &file_map)
        .expect("build tree");

    let sig = Signature::now("AuditTester", "audit@daft-vcs.org");
    let commit = Commit::new(tree_oid, parents, sig.clone(), sig, message);
    let raw_commit = RawObject::new(ObjectType::Commit, commit.serialize());
    let commit_oid = repo.cas().write_raw(&raw_commit).expect("write commit");

    if dim_name == "mainline" {
        repo.refs()
            .write_ref(
                "refs/heads/main",
                &ReferenceTarget::Direct(commit_oid),
                None,
                None,
            )
            .expect("write refs/heads/main");
        repo.set_head(&ReferenceTarget::Symbolic("refs/heads/main".to_string()))
            .expect("preserve symbolic HEAD");
    } else {
        dim_repo
            .set_head(&commit_oid.to_hex())
            .expect("set dim head");
    }

    let ws = dim_repo.workdir();
    fs::create_dir_all(ws).unwrap();
    let mut idx = dim_repo.index().unwrap_or_default();
    daft_core::merge::checkout_tree(repo.cas().as_ref(), &tree_oid, ws, &mut idx).unwrap();
    dim_repo.write_index(&idx).unwrap();

    commit_oid
}

fn commit_files(
    repo: &Arc<Repository>,
    dim_name: &str,
    files: &[(&str, &str)],
    parents: Vec<ObjectId>,
    message: &str,
) -> ObjectId {
    let with_modes: Vec<(&str, &str, FileMode)> = files
        .iter()
        .map(|(p, c)| (*p, *c, FileMode::REGULAR))
        .collect();
    commit_files_with_modes(repo, dim_name, &with_modes, parents, message)
}

fn count_cas_objects(repo: &Repository) -> usize {
    let objects_dir = repo.dft_dir().join("objects");
    if !objects_dir.exists() {
        return 0;
    }
    WalkDir::new(objects_dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .count()
}

fn count_files_in_dir(dir: &Path) -> usize {
    if !dir.exists() {
        return 0;
    }
    WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .count()
}

// ============================================================================
// 1. DaemonManager OS Safety: PID Validation, Recycled PIDs, Persistent Lock
// ============================================================================

#[test]
fn test_daemon_is_pid_alive_rejects_dangerous_pids() {
    assert!(
        !DaemonManager::is_pid_alive(0),
        "PID 0 must NEVER be treated as alive or passed to kill(0)"
    );
    assert!(
        !DaemonManager::is_pid_alive(1),
        "PID 1 (init/launchd) must NEVER be treated as alive or passed to kill(1)"
    );
    assert!(
        !DaemonManager::is_pid_alive(u32::MAX),
        "u32::MAX wraps to -1 (kill all processes) and must return false"
    );
    assert!(
        !DaemonManager::is_pid_alive(i32::MAX as u32 + 1),
        "Values > i32::MAX wrap to negative process groups and must return false"
    );
    assert!(
        DaemonManager::is_pid_alive(std::process::id()),
        "Current process PID must be reported alive"
    );
}

#[test]
fn test_daemon_stop_never_signals_invalid_or_stale_recycled_pids_and_keeps_lock_inode() {
    let (_tmp, repo) = setup_repo();
    let mgr = DaemonManager::new(repo.dft_dir());
    let cronos_dir = repo.dft_dir().join("cronos");
    fs::create_dir_all(&cronos_dir).unwrap();

    // 1. Start and stop normally -> daemon.lock inode MUST persist!
    let info = mgr.start().unwrap();
    assert_eq!(info.pid, std::process::id());
    let lock_path = mgr.lock_file();
    assert!(lock_path.exists());

    #[cfg(unix)]
    let inode_before = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&lock_path).unwrap().ino()
    };

    mgr.stop().unwrap();
    assert!(
        lock_path.exists(),
        "stop() must NEVER unlink daemon.lock (preserves POSIX flock inode)"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let inode_after = fs::metadata(&lock_path).unwrap().ino();
        assert_eq!(
            inode_before, inode_after,
            "daemon.lock inode must remain unchanged across stop()"
        );
    }

    // 2. Poison daemon.pid with dangerous PIDs (0, 1, u32::MAX) while lock is unlocked.
    for bad_pid in ["0\n", "1\n", &format!("{}\n", u32::MAX)] {
        fs::write(cronos_dir.join("daemon.pid"), bad_pid).unwrap();
        assert_eq!(mgr.get_running_pid(), None);
        let stop_res = mgr.stop().unwrap();
        assert_eq!(stop_res.pid, None);
        assert!(lock_path.exists());
    }

    // 3. Simulate PID reuse: spawn an unrelated live child (`sleep 30`), write its PID into
    //    daemon.pid WITHOUT holding daemon.lock -> stop() must treat it as stale and NOT kill it!
    #[cfg(unix)]
    {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let child_pid = child.id();

        fs::write(cronos_dir.join("daemon.pid"), format!("{}\n", child_pid)).unwrap();
        assert_eq!(
            mgr.get_running_pid(),
            None,
            "Unlocked daemon.lock must mark recycled PID in daemon.pid as stale"
        );
        let stop_res = mgr.stop().unwrap();
        assert_eq!(stop_res.pid, None);

        // Verify the unrelated child process is STILL ALIVE!
        assert!(
            child.try_wait().unwrap().is_none(),
            "stop() must NEVER kill an unrelated recycled PID when lock is not held"
        );

        // Even if someone holds daemon.lock and forges sleep's PID into daemon.lock,
        // stop() must verify executable identity and REFUSE to signal /bin/sleep!
        let lock_fd = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        {
            use std::os::unix::io::AsRawFd;
            let ret = unsafe { libc::flock(lock_fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(ret, 0);
            let fake_meta = serde_json::json!({
                "pid": child_pid,
                "acquired_at": Utc::now(),
            });
            let mut f = &lock_fd;
            f.set_len(0).unwrap();
            f.write_all(fake_meta.to_string().as_bytes()).unwrap();
            f.flush().unwrap();
        }
        fs::write(cronos_dir.join("daemon.pid"), format!("{}\n", child_pid)).unwrap();

        let err = mgr.stop();
        assert!(
            err.is_err(),
            "stop() must refuse to signal a non-daft process (/bin/sleep) even if lock is held"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "/bin/sleep must remain alive after rejected stop()"
        );

        drop(lock_fd);
        let _ = child.kill();
        let _ = child.wait();
    }
}

// ============================================================================
// 2. Cronos Idempotency: Merge, Rebase, and Path-Filtered Syncs
// ============================================================================

#[test]
fn test_cronos_run_tick_idempotent_merge_rebase_and_paths() {
    // --- Part A: Merge strategy idempotency ---
    {
        let (_tmp, repo) = setup_repo();
        let dim_mgr = DimensionManager::new(Arc::clone(&repo));
        dim_mgr.create_dimension("src-m", None, None).unwrap();
        dim_mgr.create_dimension("tgt-m", None, None).unwrap();

        let base = commit_files(&repo, "tgt-m", &[("base.txt", "base\n")], vec![], "base");
        let src_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "src-m").unwrap();
        src_repo.set_head(&base.to_hex()).unwrap();

        commit_files(
            &repo,
            "tgt-m",
            &[("tgt.txt", "tgt\n")],
            vec![base],
            "tgt commit",
        );
        commit_files(
            &repo,
            "src-m",
            &[("src.txt", "src\n")],
            vec![base],
            "src commit",
        );

        let daemon = CronosDaemon::new(Arc::clone(&repo));
        let mut cfg = daemon.get_config().unwrap();
        cfg.auto_entangle = false;
        cfg.watched_dimensions = vec![WatchedDimension {
            dimension: "src-m".into(),
            target: "tgt-m".into(),
            strategy: Some(SyncStrategy::Merge),
            interval_secs: None,
            paths: vec![],
            paused: false,
            last_synced_at: None,
            last_synced_commit: None,
        }];
        daemon.set_config(cfg).unwrap();

        let tick1 = daemon.run_tick().unwrap();
        assert_eq!(tick1.synced_dimensions, 1);

        let tgt_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "tgt-m").unwrap();
        let head_after_t1 = tgt_repo.head_commit().unwrap();
        let objects_after_t1 = count_cas_objects(&repo);
        let wal_after_t1 = WalEngine::new(&repo.dft_dir().join("cronos"))
            .read_all()
            .unwrap()
            .len();

        // Second & third ticks MUST be complete no-ops: 0 synced, 0 new commits/objects/WAL!
        let tick2 = daemon.run_tick().unwrap();
        let tick3 = daemon.run_tick().unwrap();
        assert_eq!(tick2.synced_dimensions, 0);
        assert_eq!(tick3.synced_dimensions, 0);
        assert_eq!(tgt_repo.head_commit().unwrap(), head_after_t1);
        assert_eq!(count_cas_objects(&repo), objects_after_t1);
        assert_eq!(
            WalEngine::new(&repo.dft_dir().join("cronos"))
                .read_all()
                .unwrap()
                .len(),
            wal_after_t1
        );
    }

    // --- Part B: Rebase strategy idempotency ---
    {
        let (_tmp, repo) = setup_repo();
        let dim_mgr = DimensionManager::new(Arc::clone(&repo));
        dim_mgr.create_dimension("src-r", None, None).unwrap();
        dim_mgr.create_dimension("tgt-r", None, None).unwrap();

        let base = commit_files(&repo, "tgt-r", &[("base.txt", "base\n")], vec![], "base");
        let src_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "src-r").unwrap();
        src_repo.set_head(&base.to_hex()).unwrap();

        commit_files(
            &repo,
            "tgt-r",
            &[("tgt.txt", "tgt\n")],
            vec![base],
            "tgt commit",
        );
        commit_files(
            &repo,
            "src-r",
            &[("src.txt", "src\n")],
            vec![base],
            "src commit",
        );

        let daemon = CronosDaemon::new(Arc::clone(&repo));
        let mut cfg = daemon.get_config().unwrap();
        cfg.auto_entangle = false;
        cfg.watched_dimensions = vec![WatchedDimension {
            dimension: "src-r".into(),
            target: "tgt-r".into(),
            strategy: Some(SyncStrategy::Rebase),
            interval_secs: None,
            paths: vec![],
            paused: false,
            last_synced_at: None,
            last_synced_commit: None,
        }];
        daemon.set_config(cfg).unwrap();

        let tick1 = daemon.run_tick().unwrap();
        assert_eq!(tick1.synced_dimensions, 1);

        let tgt_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "tgt-r").unwrap();
        let head_after_t1 = tgt_repo.head_commit().unwrap();
        let objects_after_t1 = count_cas_objects(&repo);
        let wal_after_t1 = WalEngine::new(&repo.dft_dir().join("cronos"))
            .read_all()
            .unwrap()
            .len();

        // Repeated ticks on Rebase MUST NOT re-splice or create any new commits/objects/WAL!
        for _ in 0..3 {
            let tick = daemon.run_tick().unwrap();
            assert_eq!(tick.synced_dimensions, 0);
        }
        assert_eq!(tgt_repo.head_commit().unwrap(), head_after_t1);
        assert_eq!(count_cas_objects(&repo), objects_after_t1);
        assert_eq!(
            WalEngine::new(&repo.dft_dir().join("cronos"))
                .read_all()
                .unwrap()
                .len(),
            wal_after_t1
        );
    }

    // --- Part C: watched.paths filter idempotency + ignoring outside conflicts + no duplicate parents ---
    {
        let (_tmp, repo) = setup_repo();
        let dim_mgr = DimensionManager::new(Arc::clone(&repo));
        dim_mgr.create_dimension("src-p", None, None).unwrap();
        dim_mgr.create_dimension("tgt-p", None, None).unwrap();

        // Test target_head.is_none() with watched.paths (must not create duplicate [s_oid, s_oid] parent!)
        let src_initial = commit_files(
            &repo,
            "src-p",
            &[("src/app.rs", "fn main() {}\n"), ("docs/info.md", "doc\n")],
            vec![],
            "initial src",
        );

        let daemon = CronosDaemon::new(Arc::clone(&repo));
        let mut cfg = daemon.get_config().unwrap();
        cfg.auto_entangle = false;
        cfg.watched_dimensions = vec![WatchedDimension {
            dimension: "src-p".into(),
            target: "tgt-p".into(),
            strategy: Some(SyncStrategy::Merge),
            interval_secs: None,
            paths: vec!["src/**".into()],
            paused: false,
            last_synced_at: None,
            last_synced_commit: None,
        }];
        daemon.set_config(cfg).unwrap();

        let tick1 = daemon.run_tick().unwrap();
        assert_eq!(tick1.synced_dimensions, 1);

        let tgt_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "tgt-p").unwrap();
        let head1 = tgt_repo.head_commit().unwrap();
        let raw1 = repo.cas().read_raw(&head1).unwrap();
        let commit1 = Commit::deserialize(&raw1.data).unwrap();
        assert_eq!(
            commit1.parents,
            vec![src_initial],
            "Filtered sync into unborn target must have single parent [s_oid], not duplicate [s_oid, s_oid]"
        );
        assert!(tgt_repo.workdir().join("src/app.rs").exists());
        assert!(
            !tgt_repo.workdir().join("docs/info.md").exists(),
            "Files outside watched.paths must not be copied"
        );

        let objects_after_t1 = count_cas_objects(&repo);
        let tick2 = daemon.run_tick().unwrap();
        assert_eq!(tick2.synced_dimensions, 0);
        assert_eq!(tgt_repo.head_commit().unwrap(), head1);
        assert_eq!(count_cas_objects(&repo), objects_after_t1);

        // Divergent edit on docs/info.md (OUTSIDE watched.paths) must NOT cause conflict!
        commit_files(
            &repo,
            "tgt-p",
            &[("docs/info.md", "tgt docs conflict\n")],
            vec![head1],
            "tgt docs edit",
        );
        commit_files(
            &repo,
            "src-p",
            &[
                ("src/app.rs", "fn main() { println!(\"v2\"); }\n"),
                ("docs/info.md", "src docs conflict\n"),
            ],
            vec![src_initial],
            "src app + docs edit",
        );

        let tick3 = daemon.run_tick().unwrap();
        assert_eq!(
            tick3.conflicts_detected, 0,
            "Conflicts outside watched.paths must NOT abort sync or report conflicts"
        );
        assert_eq!(tick3.synced_dimensions, 1);
        assert_eq!(
            fs::read_to_string(tgt_repo.workdir().join("docs/info.md")).unwrap(),
            "tgt docs conflict\n"
        );
        assert_eq!(
            fs::read_to_string(tgt_repo.workdir().join("src/app.rs")).unwrap(),
            "fn main() { println!(\"v2\"); }\n"
        );

        // Subsequent tick after filtered merge must again be a zero-object no-op!
        let objects_after_t3 = count_cas_objects(&repo);
        let tick4 = daemon.run_tick().unwrap();
        assert_eq!(tick4.synced_dimensions, 0);
        assert_eq!(count_cas_objects(&repo), objects_after_t3);
    }
}

#[test]
fn test_cronos_preserves_executable_mode_and_handles_large_interval() {
    let (_tmp, repo) = setup_repo();
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.create_dimension("src-exec", None, None).unwrap();
    dim_mgr.create_dimension("tgt-exec", None, None).unwrap();

    let base = commit_files_with_modes(
        &repo,
        "tgt-exec",
        &[("run.sh", "#!/bin/sh\necho base\n", FileMode::EXECUTABLE)],
        vec![],
        "base",
    );
    let src_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "src-exec").unwrap();
    src_repo.set_head(&base.to_hex()).unwrap();

    commit_files_with_modes(
        &repo,
        "tgt-exec",
        &[("run.sh", "#!/bin/sh\necho tgt\n", FileMode::EXECUTABLE)],
        vec![base],
        "tgt",
    );
    commit_files_with_modes(
        &repo,
        "src-exec",
        &[("run.sh", "#!/bin/sh\necho src\n", FileMode::EXECUTABLE)],
        vec![base],
        "src",
    );

    let daemon = CronosDaemon::new(Arc::clone(&repo));
    let mut cfg = daemon.get_config().unwrap();
    cfg.auto_entangle = false;
    cfg.interval_secs = u64::MAX; // Must NEVER panic in status()!
    cfg.watched_dimensions = vec![WatchedDimension {
        dimension: "src-exec".into(),
        target: "tgt-exec".into(),
        strategy: Some(SyncStrategy::Theirs),
        interval_secs: None,
        paths: vec![],
        paused: false,
        last_synced_at: None,
        last_synced_commit: None,
    }];
    daemon.set_config(cfg).unwrap();

    // Verify huge interval_secs does not panic when daemon is running
    daemon.start(None, None).unwrap();
    let status = daemon.status().unwrap();
    assert!(status.is_running);
    daemon.stop().unwrap();

    let tick = daemon.run_tick().unwrap();
    assert_eq!(tick.synced_dimensions, 1);

    // Verify FileMode::EXECUTABLE was preserved in merged tree
    let tgt_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "tgt-exec").unwrap();
    let new_head = tgt_repo.head_commit().unwrap();
    let commit = Commit::deserialize(&repo.cas().read_raw(&new_head).unwrap().data).unwrap();
    let mut files = BTreeMap::new();
    daft_core::diff::tree::flatten_tree(repo.cas().as_ref(), &commit.tree, "", &mut files).unwrap();
    assert_eq!(files.get("run.sh").unwrap().0, FileMode::EXECUTABLE);
}

// ============================================================================
// 3. Cronos Preserves Mainline Symbolic HEAD (`ref: refs/heads/main`)
// ============================================================================

#[test]
fn test_cronos_preserves_mainline_symbolic_head() {
    let (_tmp, repo) = setup_repo();
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));

    // Seed mainline with symbolic HEAD -> refs/heads/main
    let base = commit_files(
        &repo,
        "mainline",
        &[("main.txt", "initial\n")],
        vec![],
        "mainline base",
    );
    let head_before = fs::read_to_string(repo.dft_dir().join("HEAD")).unwrap();
    assert_eq!(head_before.trim(), "ref: refs/heads/main");

    dim_mgr.create_dimension("feat-ff", None, None).unwrap();
    let feat_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "feat-ff").unwrap();
    feat_repo.set_head(&base.to_hex()).unwrap();
    let feat_oid = commit_files(
        &repo,
        "feat-ff",
        &[("feat.txt", "from feat\n")],
        vec![base],
        "feat commit",
    );

    let daemon = CronosDaemon::new(Arc::clone(&repo));
    let mut cfg = daemon.get_config().unwrap();
    cfg.auto_entangle = false;
    cfg.watched_dimensions = vec![WatchedDimension {
        dimension: "feat-ff".into(),
        target: "mainline".into(),
        strategy: Some(SyncStrategy::Merge),
        interval_secs: None,
        paths: vec![],
        paused: false,
        last_synced_at: None,
        last_synced_commit: None,
    }];
    daemon.set_config(cfg).unwrap();

    // 1. Fast-forward into mainline must keep `.dft/HEAD` symbolic!
    let tick1 = daemon.run_tick().unwrap();
    assert_eq!(tick1.synced_dimensions, 1);
    let head_after_ff = fs::read_to_string(repo.dft_dir().join("HEAD")).unwrap();
    assert_eq!(
        head_after_ff.trim(),
        "ref: refs/heads/main",
        "Fast-forward sync must NOT detach mainline .dft/HEAD"
    );
    assert_eq!(
        repo.refs().resolve("refs/heads/main").unwrap(),
        feat_oid,
        "refs/heads/main must advance to fast-forwarded commit"
    );

    // 2. Divergent 3-way merge into mainline must ALSO keep `.dft/HEAD` symbolic!
    let main_div = commit_files(
        &repo,
        "mainline",
        &[("main_only.txt", "main edit\n")],
        vec![feat_oid],
        "mainline diverged",
    );
    let feat_div = commit_files(
        &repo,
        "feat-ff",
        &[("feat_only.txt", "feat edit\n")],
        vec![feat_oid],
        "feat diverged",
    );

    let tick2 = daemon.run_tick().unwrap();
    assert_eq!(tick2.synced_dimensions, 1);

    let head_after_merge = fs::read_to_string(repo.dft_dir().join("HEAD")).unwrap();
    assert_eq!(
        head_after_merge.trim(),
        "ref: refs/heads/main",
        "3-way merge sync must NOT detach mainline .dft/HEAD"
    );
    let resolved_main = repo.refs().resolve("refs/heads/main").unwrap();
    assert_ne!(resolved_main, main_div);
    assert_ne!(resolved_main, feat_div);
    let merge_commit =
        Commit::deserialize(&repo.cas().read_raw(&resolved_main).unwrap().data).unwrap();
    assert_eq!(merge_commit.parents, vec![main_div, feat_div]);
}

// ============================================================================
// 4. WAL Real Crash Recovery Rollback, Strict Verify, and Compaction
// ============================================================================

#[test]
fn test_wal_recover_with_repo_rolls_back_head_and_workspace_and_compacts() {
    let (_tmp, repo) = setup_repo();
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.create_dimension("dim-recover", None, None).unwrap();

    // Create commit 1 (good state) and commit 2 (partial/crashed target)
    let c1 = commit_files(
        &repo,
        "dim-recover",
        &[("state.txt", "v1 good state\n")],
        vec![],
        "v1",
    );
    let c2 = commit_files(
        &repo,
        "dim-recover",
        &[
            ("state.txt", "v2 broken crash state\n"),
            ("extra.txt", "bad\n"),
        ],
        vec![c1],
        "v2",
    );

    let dim_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "dim-recover").unwrap();
    assert_eq!(dim_repo.head_commit(), Some(c2));
    assert_eq!(
        fs::read_to_string(dim_repo.workdir().join("state.txt")).unwrap(),
        "v2 broken crash state\n"
    );

    // Record an interrupted WAL transaction: HeadUpdated (c1 -> c2) WITHOUT WorkspaceUpdated!
    let cronos_dir = repo.dft_dir().join("cronos");
    let wal = WalEngine::new(&cronos_dir);
    let tx_id = "tx-interrupted-rollback";
    wal.append(
        tx_id,
        WalStep::TxBegin {
            source_dim: "mainline".into(),
            target_dim: "dim-recover".into(),
            strategy: SyncStrategy::Merge,
            source_head: c2.to_hex(),
            target_head: c1.to_hex(),
        },
    )
    .unwrap();
    wal.append(
        tx_id,
        WalStep::HeadUpdated {
            target_dim: "dim-recover".into(),
            old_oid: c1.to_hex(),
            new_oid: c2.to_hex(),
        },
    )
    .unwrap();

    // Execute real recovery with repo
    let report = wal.recover_with_repo(&repo).unwrap();
    assert_eq!(report.rolled_back, 1);
    assert!(
        report.errors.is_empty(),
        "Unexpected errors: {:?}",
        report.errors
    );

    // Verify HEAD and workspace were ACTUALLY restored to c1!
    assert_eq!(
        dim_repo.head_commit(),
        Some(c1),
        "recover_with_repo must roll back dimension HEAD to old_oid"
    );
    assert_eq!(
        fs::read_to_string(dim_repo.workdir().join("state.txt")).unwrap(),
        "v1 good state\n",
        "recover_with_repo must check out old_oid tree back into workspace"
    );
    assert!(
        !dim_repo.workdir().join("extra.txt").exists(),
        "extra.txt introduced by interrupted transaction must be removed on rollback"
    );

    // Also verify mainline rollback preserves symbolic HEAD and restores refs/heads/main + workspace
    let m1 = commit_files(
        &repo,
        "mainline",
        &[("main_state.txt", "main v1\n")],
        vec![],
        "main v1",
    );
    let m2 = commit_files(
        &repo,
        "mainline",
        &[("main_state.txt", "main v2 crashed\n")],
        vec![m1],
        "main v2",
    );
    wal.append(
        "tx-mainline-crash",
        WalStep::TxBegin {
            source_dim: "dim-recover".into(),
            target_dim: "mainline".into(),
            strategy: SyncStrategy::Merge,
            source_head: m2.to_hex(),
            target_head: m1.to_hex(),
        },
    )
    .unwrap();
    wal.append(
        "tx-mainline-crash",
        WalStep::HeadUpdated {
            target_dim: "mainline".into(),
            old_oid: m1.to_hex(),
            new_oid: m2.to_hex(),
        },
    )
    .unwrap();

    let main_report = wal.recover_with_repo(&repo).unwrap();
    assert_eq!(main_report.rolled_back, 1);
    assert!(main_report.errors.is_empty());
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("HEAD"))
            .unwrap()
            .trim(),
        "ref: refs/heads/main",
        "WAL mainline rollback must preserve symbolic HEAD"
    );
    assert_eq!(repo.refs().resolve("refs/heads/main").unwrap(), m1);
    assert_eq!(
        fs::read_to_string(repo.workdir().unwrap().join("main_state.txt")).unwrap(),
        "main v1\n"
    );

    // Test WAL compaction when >1000 completed records accumulate
    for i in 0..600 {
        let tid = format!("tx-bulk-{}", i);
        wal.append(
            &tid,
            WalStep::TxBegin {
                source_dim: "a".into(),
                target_dim: "b".into(),
                strategy: SyncStrategy::Merge,
                source_head: "h1".into(),
                target_head: "h2".into(),
            },
        )
        .unwrap();
        wal.append(
            &tid,
            WalStep::TxCommit {
                completion_time: Utc::now(),
            },
        )
        .unwrap();
    }

    let before_compact = wal.verify().unwrap();
    assert!(before_compact > 1000);

    // Recovery automatically compacts completed records down to <= 1000
    wal.recover_with_repo(&repo).unwrap();
    let after_compact = wal.verify().unwrap();
    assert!(
        after_compact <= 1000,
        "WAL must be compacted to <= 1000 completed records, got {}",
        after_compact
    );

    // Test strict verify() rejects malformed WAL lines
    let wal_path = cronos_dir.join("wal.log");
    let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
    writeln!(f, "{{corrupted_json_line").unwrap();
    assert!(
        wal.verify().is_err(),
        "verify() must return Err on corrupted WAL line"
    );
}

// ============================================================================
// 5. Bidirectional Entanglement Conflict Stability (No Fibonacci / .conflict.* Bomb)
// ============================================================================

#[test]
fn test_bidirectional_entanglement_conflict_no_exponential_blowup_and_no_sidecar_propagation() {
    let (_tmp, repo) = setup_repo();
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.create_dimension("dim-x", None, None).unwrap();
    dim_mgr.create_dimension("dim-y", None, None).unwrap();

    let engine = EntangleEngine::new(Arc::clone(&repo));
    engine
        .link("dim-x", "dim-y", None, EntangleDirection::Bidirectional)
        .unwrap();

    let x_ws = repo.dft_dir().join("dimensions/dim-x/workspace");
    let y_ws = repo.dft_dir().join("dimensions/dim-y/workspace");

    // Seed divergent edits in both dimensions
    fs::write(x_ws.join("shared.txt"), "line 1\nedit from x\n").unwrap();
    fs::write(y_ws.join("shared.txt"), "line 1\nedit from y\n").unwrap();

    // First sync detects conflict once
    let pass1 = engine.propagate_all().unwrap();
    assert!(pass1
        .iter()
        .any(|r| r.conflicts.contains(&"shared.txt".to_string())));

    let x_size_1 = fs::metadata(x_ws.join("shared.txt")).unwrap().len();
    let y_size_1 = fs::metadata(y_ws.join("shared.txt")).unwrap().len();
    let x_count_1 = count_files_in_dir(&x_ws);
    let y_count_1 = count_files_in_dir(&y_ws);

    assert!(
        y_ws.join("shared.txt.conflict.dim-x").exists(),
        "Conflict sidecar created in dim-y"
    );
    assert!(
        !x_ws.join("shared.txt.conflict.dim-x").exists(),
        "Conflict sidecar must NEVER propagate back into dim-x"
    );

    // Repeat bidirectional sync 10 MORE TIMES!
    for round in 0..10 {
        let res = engine.propagate_all().unwrap();
        for r in &res {
            assert!(
                r.files_propagated.is_empty(),
                "Round {} must not propagate files while conflict is unresolved: {:?}",
                round,
                r.files_propagated
            );
            assert!(
                r.conflicts.is_empty(),
                "Round {} must not re-merge already-unresolved conflict: {:?}",
                round,
                r.conflicts
            );
        }
    }

    // File sizes and counts MUST remain completely stable (zero exponential growth!)
    assert_eq!(
        fs::metadata(x_ws.join("shared.txt")).unwrap().len(),
        x_size_1
    );
    assert_eq!(
        fs::metadata(y_ws.join("shared.txt")).unwrap().len(),
        y_size_1
    );
    assert_eq!(count_files_in_dir(&x_ws), x_count_1);
    assert_eq!(count_files_in_dir(&y_ws), y_count_1);

    // Verify NO nested `.conflict.*.conflict.*` files exist anywhere
    for ws in [&x_ws, &y_ws] {
        for entry in WalkDir::new(ws).into_iter().flatten() {
            let name = entry.file_name().to_string_lossy();
            let conflict_occurrences = name.matches(".conflict.").count();
            assert!(
                conflict_occurrences <= 1,
                "Nested conflict sidecar detected: {}",
                name
            );
        }
    }
}

#[test]
fn test_entanglement_uses_actual_cas_base_for_3way_merge() {
    let (_tmp, repo) = setup_repo();
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.create_dimension("dim-a", None, None).unwrap();
    dim_mgr.create_dimension("dim-b", None, None).unwrap();

    let engine = EntangleEngine::new(Arc::clone(&repo));
    engine
        .link("dim-a", "dim-b", None, EntangleDirection::Bidirectional)
        .unwrap();

    let a_ws = repo.dft_dir().join("dimensions/dim-a/workspace");
    let b_ws = repo.dft_dir().join("dimensions/dim-b/workspace");

    // 1. Sync a common multi-line base file so CAS stores the true base blob
    let base_text = "line1\nline2\nline3\nline4\nline5\n";
    fs::write(a_ws.join("doc.txt"), base_text).unwrap();
    engine.propagate_all().unwrap();
    assert_eq!(fs::read_to_string(b_ws.join("doc.txt")).unwrap(), base_text);

    // 2. Make non-overlapping edits on opposite ends of doc.txt in dim-a and dim-b
    fs::write(
        a_ws.join("doc.txt"),
        "LINE1-A\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    fs::write(
        b_ws.join("doc.txt"),
        "line1\nline2\nline3\nline4\nLINE5-B\n",
    )
    .unwrap();

    engine.propagate_all().unwrap();

    // With real base text (instead of ""), 3-way merge merges non-overlapping edits cleanly
    // without conflict markers!
    let merged_b = fs::read_to_string(b_ws.join("doc.txt")).unwrap();
    assert!(
        !merged_b.contains("<<<<<<<"),
        "Non-overlapping edits with real CAS base should not produce conflict markers, got:\n{}",
        merged_b
    );
    assert!(merged_b.contains("LINE1-A"));
    assert!(merged_b.contains("LINE5-B"));
}

// ============================================================================
// 6. Entangle Security: Path Traversal & Symlink Escape Protection
// ============================================================================

#[test]
fn test_entangle_rejects_path_traversal_dimension_names_and_symlink_targets() {
    let (tmp, repo) = setup_repo();
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.create_dimension("safe-src", None, None).unwrap();
    dim_mgr.create_dimension("safe-tgt", None, None).unwrap();

    let engine = EntangleEngine::new(Arc::clone(&repo));

    // 1. Reject traversal and absolute path dimension names in link() and sever()
    for evil in ["../outside", "..", "/etc/passwd", "a/b", ".hidden", ""] {
        assert!(
            engine
                .link(evil, "safe-tgt", None, EntangleDirection::Bidirectional)
                .is_err(),
            "link() must reject invalid dimension name {:?}",
            evil
        );
        assert!(
            engine
                .link("safe-src", evil, None, EntangleDirection::Bidirectional)
                .is_err(),
            "link() must reject invalid target dimension name {:?}",
            evil
        );
        assert!(
            engine.sever(evil, "safe-tgt").is_err(),
            "sever() must reject invalid dimension name {:?}",
            evil
        );
    }

    // Also reject traversal directly in Propagator::propagate_between
    let propagator = Propagator::new(Arc::clone(&repo));
    let forged_rule = EntangleRule {
        id: "forged".into(),
        dim1: "../evil".into(),
        dim2: "safe-tgt".into(),
        direction: EntangleDirection::Unidirectional,
        paths: None,
        created_at: Utc::now(),
        active: true,
    };
    assert!(
        propagator
            .propagate_between(&forged_rule, "../evil", "safe-tgt", "sess-1")
            .is_err(),
        "propagate_between() must reject path-traversal dimension names"
    );

    // 2. Reject symlink targets inside workspaces (never read or overwrite host files!)
    #[cfg(unix)]
    {
        let secret_host_file = tmp.path().join("host_secret.txt");
        fs::write(&secret_host_file, "TOP SECRET HOST DATA").unwrap();

        let outside_dir = tmp.path().join("outside_dir");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_nested_file = outside_dir.join("escape.txt");
        fs::write(&outside_nested_file, "UNTOUCHED OUTSIDE").unwrap();

        engine
            .link(
                "safe-src",
                "safe-tgt",
                None,
                EntangleDirection::Unidirectional,
            )
            .unwrap();

        let src_ws = repo.dft_dir().join("dimensions/safe-src/workspace");
        let tgt_ws = repo.dft_dir().join("dimensions/safe-tgt/workspace");

        // Attack A: leaf symlink in target pointing to host file
        fs::write(src_ws.join("payload.txt"), "OVERWRITE ATTEMPT").unwrap();
        std::os::unix::fs::symlink(&secret_host_file, tgt_ws.join("payload.txt")).unwrap();

        // Attack B: directory symlink ancestor in target pointing outside worktree
        fs::create_dir_all(src_ws.join("sub")).unwrap();
        fs::write(src_ws.join("sub/escape.txt"), "ANCESTOR OVERWRITE ATTEMPT").unwrap();
        std::os::unix::fs::symlink(&outside_dir, tgt_ws.join("sub")).unwrap();

        let results = engine.propagate_all().unwrap();
        assert!(
            !results[0].errors.is_empty(),
            "Symlink target attacks must be rejected with recorded errors"
        );
        assert!(
            results[0].errors.len() >= 2,
            "Both leaf symlink and directory symlink attacks must be rejected: {:?}",
            results[0].errors
        );

        // Host files MUST be completely untouched!
        assert_eq!(
            fs::read_to_string(&secret_host_file).unwrap(),
            "TOP SECRET HOST DATA"
        );
        assert_eq!(
            fs::read_to_string(&outside_nested_file).unwrap(),
            "UNTOUCHED OUTSIDE"
        );
    }
}

#[test]
fn test_echo_is_echo_returns_false_when_target_deleted() {
    let (_tmp, repo) = setup_repo();
    let entangle_dir = repo.dft_dir().join("entangle");
    let echo = EchoCancellation::new(&entangle_dir);

    echo.record_sync("file.txt", "hash123", "dim-a", "dim-b", "sess-1")
        .unwrap();

    // When target still exists with same hash -> true (echo)
    assert!(echo.is_echo("file.txt", "hash123", Some("hash123"), "dim-a", "dim-b"));

    // When target was deleted (target_hash is None) -> MUST return false so deletion logic runs!
    assert!(
        !echo.is_echo("file.txt", "hash123", None, "dim-a", "dim-b"),
        "is_echo must return false when target_hash is None"
    );
}

// ============================================================================
// 7. Bounded Ring-Buffer Log Reading (`ConflictLogger` & `AuditLogger`) & Strict JSON
// ============================================================================

#[test]
fn test_conflict_logger_and_audit_logger_limit_accuracy() {
    let (_tmp, repo) = setup_repo();
    let cronos_dir = repo.dft_dir().join("cronos");
    let entangle_dir = repo.dft_dir().join("entangle");

    for i in 0..25usize {
        ConflictLogger::append(
            &cronos_dir,
            &SyncLogEntry {
                timestamp: Utc::now(),
                level: "INFO".into(),
                tx_id: format!("tx-{}", i),
                source_dim: "a".into(),
                target_dim: "b".into(),
                strategy: "merge".into(),
                action: "merge".into(),
                conflicts: vec![],
                message: format!("msg-{}", i),
            },
        )
        .unwrap();

        AuditLogger::append(
            &entangle_dir,
            &EntangleEvent {
                event_id: format!("evt-{}", i),
                timestamp: Utc::now(),
                rule_id: "r1".into(),
                source_dim: "a".into(),
                target_dim: "b".into(),
                path: format!("f{}.txt", i),
                source_hash: "h".into(),
                target_previous_hash: String::new(),
                action: "propagated".into(),
                session_id: "s1".into(),
                status: "success".into(),
            },
        )
        .unwrap();
    }

    assert!(ConflictLogger::read_entries(&cronos_dir, Some(0))
        .unwrap()
        .is_empty());
    assert!(AuditLogger::read_events(&entangle_dir, Some(0))
        .unwrap()
        .is_empty());

    let last5_sync = ConflictLogger::read_entries(&cronos_dir, Some(5)).unwrap();
    assert_eq!(last5_sync.len(), 5);
    let tx_ids: Vec<&str> = last5_sync.iter().map(|e| e.tx_id.as_str()).collect();
    assert_eq!(tx_ids, vec!["tx-20", "tx-21", "tx-22", "tx-23", "tx-24"]);

    let last5_audit = AuditLogger::read_events(&entangle_dir, Some(5)).unwrap();
    assert_eq!(last5_audit.len(), 5);
    let ev_ids: Vec<&str> = last5_audit.iter().map(|e| e.event_id.as_str()).collect();
    assert_eq!(
        ev_ids,
        vec!["evt-20", "evt-21", "evt-22", "evt-23", "evt-24"]
    );

    assert_eq!(
        ConflictLogger::read_entries(&cronos_dir, None)
            .unwrap()
            .len(),
        25
    );
    assert_eq!(
        AuditLogger::read_events(&entangle_dir, None).unwrap().len(),
        25
    );
}

#[test]
fn test_corrupt_json_errors_are_propagated_not_silently_wiped() {
    let (_tmp, repo) = setup_repo();

    let cronos_dir = repo.dft_dir().join("cronos");
    fs::create_dir_all(&cronos_dir).unwrap();
    fs::write(cronos_dir.join("config.json"), "{not valid json").unwrap();
    let daemon = CronosDaemon::new(Arc::clone(&repo));
    assert!(
        daemon.get_config().is_err(),
        "Corrupt config.json must return error instead of silently resetting to default"
    );

    let entangle_dir = repo.dft_dir().join("entangle");
    fs::create_dir_all(&entangle_dir).unwrap();
    fs::write(entangle_dir.join("rules.json"), "{not valid json").unwrap();
    assert!(
        RuleStorage::load_rules(&entangle_dir).is_err(),
        "Corrupt rules.json must return error instead of silently returning empty Vec"
    );

    fs::write(entangle_dir.join("provenance.json"), "{not valid json").unwrap();
    let echo = EchoCancellation::new(&entangle_dir);
    assert!(
        echo.load_store_checked().is_err(),
        "Corrupt provenance.json must return error instead of silently wiping provenance"
    );
}
