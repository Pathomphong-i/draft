//! Comprehensive regression test suite covering security, OS-safety, memory,
//! disk-usage, and correctness fixes across `daft-core`.

use daft_core::branch::BranchManager;
use daft_core::cas::{CasError, ObjectId, ObjectStore, ObjectType, RawObject};
use daft_core::diff::myers::{myers_diff, EditOpKind};
use daft_core::diff::tree::{diff_trees, flatten_tree};
use daft_core::diff::unified::generate_file_patch;
use daft_core::error::{IndexError, RefError};
use daft_core::graph::{walk_commits, GraphError, MemoryCommitGraph};
use daft_core::history::bisect::{bisect_bad, bisect_good, bisect_start};
use daft_core::history::blame::blame_file;
use daft_core::history::rebase::rebase;
use daft_core::index::{Index, IndexEntry, IndexLock};
use daft_core::init::{init, InitOptions};
use daft_core::maintenance::{fsck, gc, gc_with_grace};
use daft_core::merge::{
    build_hierarchical_tree, checkout_tree, merge_commits, merge_text_3way, merge_trees_3way,
    MergeOutcome,
};
use daft_core::object::{Commit, FileMode, Signature, Tag, Tree, TreeEntry};
use daft_core::path_safety::{
    safe_resolve_worktree_path, validate_safe_identifier, write_file_nofollow,
};
use daft_core::reflog::{ReflogEntry, ReflogManager};
use daft_core::refs::{
    peel_reference, validate_full_ref_path, RefLock, RefManager, ReferenceTarget,
};
use daft_core::repo::Repository;
use daft_core::worktree::add::add_paths;
use daft_core::worktree::ignore::DaftIgnore;
use daft_core::worktree::mv::move_path;
use daft_core::worktree::restore::restore;
use daft_core::worktree::rm::remove_paths;
use daft_core::worktree::stash::{stash_apply, stash_list, stash_pop, stash_push};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::tempdir;

fn make_commit(
    repo: &Repository,
    files: &[(&str, &[u8])],
    parents: Vec<ObjectId>,
    author_name: &str,
    message: &str,
) -> ObjectId {
    let mut tree_files = BTreeMap::new();
    for &(path, bytes) in files {
        let oid = repo.cas().write_blob(bytes).unwrap();
        tree_files.insert(path.to_string(), (FileMode::REGULAR, oid));
    }
    let tree_oid = build_hierarchical_tree(repo.cas().as_ref(), &tree_files).unwrap();
    let sig = Signature::new(author_name, "test@example.com", 1_700_000_000, 0);
    let commit = Commit::new(tree_oid, parents, sig.clone(), sig, message);
    let oid = repo
        .cas()
        .write_raw(&RawObject::commit(commit.serialize()))
        .unwrap();
    oid
}

fn commit_worktree_head(repo: &Repository, author_name: &str, message: &str) -> ObjectId {
    let index = repo.index().unwrap();
    let mut tree_files = BTreeMap::new();
    for entry in index.entries() {
        tree_files.insert(entry.path.clone(), (FileMode(entry.mode), entry.oid));
    }
    let tree_oid = build_hierarchical_tree(repo.cas().as_ref(), &tree_files).unwrap();
    let parents = match peel_reference(repo.dft_dir(), "HEAD") {
        Ok(oid) => vec![oid],
        Err(_) => vec![],
    };
    let sig = Signature::new(author_name, "test@example.com", 1_700_000_000, 0);
    let commit = Commit::new(tree_oid, parents, sig.clone(), sig, message);
    let oid = repo
        .cas()
        .write_raw(&RawObject::commit(commit.serialize()))
        .unwrap();
    let head = repo.head().unwrap();
    match head.target {
        ReferenceTarget::Symbolic(sym) => {
            repo.refs()
                .write_ref(&sym, &ReferenceTarget::Direct(oid), None, None)
                .unwrap();
        }
        ReferenceTarget::Direct(_) => {
            repo.set_head(&ReferenceTarget::Direct(oid)).unwrap();
        }
    }
    oid
}

// =========================================================================
// 1. PATH TRAVERSAL, IDENTIFIERS, TREE/INDEX/REF VALIDATION
// =========================================================================

#[test]
fn test_validate_safe_identifier_matrix() {
    assert!(validate_safe_identifier("agent-alpha_01").is_ok());
    assert!(validate_safe_identifier(&"a".repeat(128)).is_ok());

    for bad in [
        "",
        ".",
        "..",
        ".hidden",
        "a/b",
        "a\\b",
        "a\0b",
        "has space",
        "has\ttab",
        "has\nnewline",
        "C:drive",
        "\x07bell",
    ] {
        assert!(
            validate_safe_identifier(bad).is_err(),
            "identifier {:?} must be rejected",
            bad
        );
    }
    assert!(validate_safe_identifier(&"a".repeat(129)).is_err());
}

#[test]
fn test_tree_and_index_path_hardening() {
    for bad in [
        "", ".", "..", "a/b", "a\\b", "a\0b", ".dft", ".DFT", ".draft", ".Draft", ".git", ".GIT",
    ] {
        assert!(
            TreeEntry::validate_name(bad).is_err(),
            "TreeEntry must reject {:?}",
            bad
        );
    }
    assert!(TreeEntry::validate_name(".gitignore").is_ok());
    assert!(TreeEntry::validate_name(".dftignore").is_ok());

    for bad_path in [
        "",
        "/leading",
        "trailing/",
        "a//b",
        "a\\b",
        "a\0b",
        "../escape.txt",
        "a/../b.txt",
        ".dft/HEAD",
        "sub/.GIT/config",
        ".DRAFT/index",
    ] {
        assert!(
            IndexEntry::validate_path(bad_path).is_err(),
            "IndexEntry must reject {:?}",
            bad_path
        );
    }
    assert!(IndexEntry::validate_path("src/main.rs").is_ok());
    assert!(IndexEntry::validate_path(".gitignore").is_ok());
}

#[test]
fn test_worktree_path_traversal_and_restore_safety() {
    let dir = tempdir().unwrap();
    let repo = init(dir.path(), &InitOptions::default()).unwrap();
    let wd = repo.workdir().unwrap();

    fs::write(wd.join("tracked.txt"), b"hello\n").unwrap();
    add_paths(&repo, &[PathBuf::from("tracked.txt")], false, false).unwrap();
    commit_worktree_head(&repo, "Alice", "initial");

    // Untracked file must NOT be deleted by `restore --source HEAD`
    fs::write(wd.join("untracked.txt"), b"keep me").unwrap();
    restore(
        &repo,
        &[PathBuf::from("untracked.txt")],
        false,
        true,
        Some("HEAD"),
    )
    .unwrap();
    assert!(
        wd.join("untracked.txt").exists(),
        "restore must not delete untracked files absent from index and source tree"
    );

    // Traversal rejections in restore, mv, rm
    assert!(restore(&repo, &[PathBuf::from("../outside.txt")], false, true, None).is_err());
    assert!(restore(&repo, &[PathBuf::from(".dft/HEAD")], false, true, None).is_err());
    assert!(restore(&repo, &[PathBuf::from(".GIT/config")], false, true, None).is_err());

    assert!(move_path(
        &repo,
        Path::new("tracked.txt"),
        Path::new("../evil.txt"),
        true
    )
    .is_err());
    assert!(move_path(
        &repo,
        Path::new("tracked.txt"),
        Path::new(".dft/HEAD"),
        true
    )
    .is_err());
    assert!(move_path(&repo, Path::new("../outside"), Path::new("x.txt"), true).is_err());

    assert!(remove_paths(&repo, &[PathBuf::from("../outside")], false, true).is_err());
    assert!(remove_paths(&repo, &[PathBuf::from(".dft/HEAD")], false, true).is_err());

    // rm refuses locally modified file without force
    fs::write(wd.join("tracked.txt"), b"modified locally\n").unwrap();
    assert!(remove_paths(&repo, &[PathBuf::from("tracked.txt")], false, false).is_err());
    assert!(wd.join("tracked.txt").exists());
    // rm succeeds with force
    remove_paths(&repo, &[PathBuf::from("tracked.txt")], false, true).unwrap();
    assert!(!wd.join("tracked.txt").exists());
}

#[test]
fn test_refs_path_traversal_and_lock_guards() {
    let dir = tempdir().unwrap();
    let dft_dir = dir.path().join(".dft");
    fs::create_dir_all(&dft_dir).unwrap();
    let mgr = RefManager::new(&dft_dir);
    let oid = ObjectId::hash(b"commit");

    for bad in [
        "../outside",
        "dft.toml",
        "objects/abc",
        "refs/heads/../evil",
        "refs/heads/a.lock/b",
        "refs/heads/main.lock",
        "/etc/passwd",
        "refs/heads/a\\b",
    ] {
        assert!(
            validate_full_ref_path(bad).is_err(),
            "validate_full_ref_path must reject {:?}",
            bad
        );
        assert!(mgr.read_ref(bad).is_err());
        assert!(mgr
            .write_ref(bad, &ReferenceTarget::Direct(oid), None, None)
            .is_err());
        assert!(mgr.delete_ref(bad, None).is_err());
    }
    assert!(mgr.list_refs("../outside").is_err());
    assert!(mgr.list_refs("objects").is_err());

    // Symbolic ref pointing outside refs/ must be rejected on write AND peel
    assert!(mgr
        .write_ref(
            "HEAD",
            &ReferenceTarget::Symbolic("../../etc/passwd".into()),
            None,
            None
        )
        .is_err());
    // Even if tampered directly on disk, peel_reference must reject every hop
    fs::write(dft_dir.join("HEAD"), "ref: ../outside\n").unwrap();
    assert!(matches!(
        peel_reference(&dft_dir, "HEAD"),
        Err(RefError::InvalidRefName(_))
    ));

    // RefLock commit without write_target must fail and clean up lockfile
    let ref_path = dft_dir.join("refs/heads/unwritten");
    let lock = RefLock::acquire(&ref_path, None).unwrap();
    assert!(lock.commit().is_err());
    assert!(!dft_dir.join("refs/heads/unwritten.lock").exists());
    assert!(!ref_path.exists());
}

// =========================================================================
// 2. SYMLINK NON-FOLLOWING IN checkout_tree & write_file_nofollow
// =========================================================================

#[cfg(unix)]
#[test]
fn test_checkout_tree_never_follows_symlinks() {
    use std::os::unix::fs::symlink;

    let outer = tempdir().unwrap();
    let secret_file = outer.path().join("outside_secret.txt");
    fs::write(&secret_file, b"ORIGINAL SECRET").unwrap();

    let outside_dir = outer.path().join("outside_dir");
    fs::create_dir_all(&outside_dir).unwrap();

    let repo_dir = tempdir().unwrap();
    let repo = init(repo_dir.path(), &InitOptions::default()).unwrap();
    let wd = repo.workdir().unwrap();

    // 1. Direct leaf symlink victim.txt -> outside_secret.txt
    symlink(&secret_file, wd.join("victim.txt")).unwrap();
    let new_blob = repo.cas().write_blob(b"REPLACED CONTENT").unwrap();
    let mut files = BTreeMap::new();
    files.insert("victim.txt".to_string(), (FileMode::REGULAR, new_blob));
    let tree_oid = build_hierarchical_tree(repo.cas().as_ref(), &files).unwrap();

    let mut idx = Index::new();
    checkout_tree(repo.cas().as_ref(), &tree_oid, wd, &mut idx).unwrap();

    assert_eq!(
        fs::read(&secret_file).unwrap(),
        b"ORIGINAL SECRET",
        "External symlink target must NEVER be overwritten!"
    );
    assert!(
        !fs::symlink_metadata(wd.join("victim.txt"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "victim.txt must be replaced with a regular file"
    );
    assert_eq!(
        fs::read(wd.join("victim.txt")).unwrap(),
        b"REPLACED CONTENT"
    );

    // 2. Ancestor directory symlink escape: workdir/dir_link -> outside_dir
    symlink(&outside_dir, wd.join("dir_link")).unwrap();
    assert!(safe_resolve_worktree_path(wd, Path::new("dir_link/pwned.txt")).is_err());

    let mut escape_files = BTreeMap::new();
    escape_files.insert(
        "dir_link/pwned.txt".to_string(),
        (FileMode::REGULAR, new_blob),
    );
    let escape_tree = build_hierarchical_tree(repo.cas().as_ref(), &escape_files).unwrap();
    let mut idx2 = Index::new();
    assert!(checkout_tree(repo.cas().as_ref(), &escape_tree, wd, &mut idx2).is_err());
    assert!(!outside_dir.join("pwned.txt").exists());

    // 3. write_file_nofollow standalone check
    symlink(&secret_file, wd.join("leaf_sym.txt")).unwrap();
    write_file_nofollow(&wd.join("leaf_sym.txt"), b"SAFE WRITE").unwrap();
    assert_eq!(fs::read(&secret_file).unwrap(), b"ORIGINAL SECRET");
    assert_eq!(fs::read(wd.join("leaf_sym.txt")).unwrap(), b"SAFE WRITE");
}

// =========================================================================
// 3. CAS ZIP-BOMB, FRAMING, HASH VERIFICATION & OVERSIZED INDEX REJECTION
// =========================================================================

#[test]
fn test_cas_framing_zip_bomb_and_integrity() {
    // Strict framing parser checks
    assert!(RawObject::parse_framed(b"blob 0\0").is_ok());
    assert!(RawObject::parse_framed(b"blob +5\0hello").is_err());
    assert!(RawObject::parse_framed(b"blob 05\0hello").is_err());
    assert!(RawObject::parse_framed(b"blob 00\0").is_err());

    let dir = tempdir().unwrap();
    let store = ObjectStore::init(dir.path().join("objects")).unwrap();

    // Synthesize a zip-bomb object claiming 300 MiB (> MAX_OBJECT_SIZE)
    let fake_oid = ObjectId::hash(b"zipbomb-id");
    let obj_path = store.object_path(&fake_oid);
    fs::create_dir_all(obj_path.parent().unwrap()).unwrap();
    {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"blob 300000000\0small").unwrap();
        let compressed = enc.finish().unwrap();
        fs::write(&obj_path, compressed).unwrap();
    }
    let res = store.read_raw(&fake_oid);
    assert!(
        matches!(res, Err(CasError::CorruptObject(_, _))),
        "Oversized object must be rejected before allocation, got {:?}",
        res
    );

    // read_header works without reading full payload
    let blob_data = vec![b'X'; 4096];
    let oid = store.write_blob(&blob_data).unwrap();
    let (ty, sz) = store.read_header(&oid).unwrap();
    assert_eq!(ty, ObjectType::Blob);
    assert_eq!(sz, 4096);

    // Tampered valid-zlib payload at wrong OID is caught by read_raw by default
    let wrong_oid = ObjectId::hash(b"wrong-target-oid");
    let wrong_path = store.object_path(&wrong_oid);
    fs::create_dir_all(wrong_path.parent().unwrap()).unwrap();
    fs::copy(store.object_path(&oid), &wrong_path).unwrap();
    assert!(matches!(
        store.read_raw(&wrong_oid),
        Err(CasError::HashMismatch { .. })
    ));

    // open_readonly does not create directories
    let ro_dir = dir.path().join("nonexistent_ro_objects");
    let _ro_store = ObjectStore::open_readonly(&ro_dir);
    assert!(!ro_dir.exists());
}

#[test]
fn test_oversized_and_trailing_index_rejection() {
    let dir = tempdir().unwrap();

    // 1. Forged entry_count = u32::MAX on minimal 44-byte file with valid SHA-256 checksum
    let forged_path = dir.path().join("index_forged");
    let mut payload = Vec::new();
    payload.extend_from_slice(b"DIRC");
    payload.extend_from_slice(&2u32.to_be_bytes());
    payload.extend_from_slice(&u32::MAX.to_be_bytes());
    let cksum: [u8; 32] = Sha256::digest(&payload).into();
    payload.extend_from_slice(&cksum);
    fs::write(&forged_path, &payload).unwrap();

    assert!(matches!(
        Index::read_from(&forged_path),
        Err(IndexError::Corrupt(_))
    ));

    // 2. Trailing garbage after 0 declared entries with valid SHA-256 checksum
    let trailing_path = dir.path().join("index_trailing");
    let mut payload2 = Vec::new();
    payload2.extend_from_slice(b"DIRC");
    payload2.extend_from_slice(&2u32.to_be_bytes());
    payload2.extend_from_slice(&0u32.to_be_bytes());
    payload2.extend_from_slice(b"TRAILING");
    let cksum2: [u8; 32] = Sha256::digest(&payload2).into();
    payload2.extend_from_slice(&cksum2);
    fs::write(&trailing_path, &payload2).unwrap();

    assert!(matches!(
        Index::read_from(&trailing_path),
        Err(IndexError::Corrupt(_))
    ));

    // 3. IndexLock::commit without write_index fails and cleans up lockfile
    let idx_path = dir.path().join("index_unwritten");
    let lock = IndexLock::acquire(&idx_path).unwrap();
    assert!(lock.commit().is_err());
    assert!(!dir.path().join("index_unwritten.lock").exists());
    assert!(!idx_path.exists());
}

// =========================================================================
// 4. LINEAR-MEMORY MYERS DIFF ON LARGE DIVERGENT FILES
// =========================================================================

#[test]
fn test_myers_diff_linear_memory_50k_divergent_lines() {
    let mut old_text = String::with_capacity(50_000 * 16);
    let mut new_text = String::with_capacity(50_000 * 16);
    for i in 0..50_000 {
        old_text.push_str(&format!("old_line_{:06}\n", i));
        new_text.push_str(&format!("new_line_{:06}\n", i));
    }

    let ops = myers_diff(&old_text, &new_text);

    // Reconstruct new_text from ops to verify exact correctness
    let mut reconstructed = String::with_capacity(new_text.len());
    for op in &ops {
        if op.kind != EditOpKind::Delete {
            reconstructed.push_str(op.text);
        }
    }
    assert_eq!(reconstructed, new_text);
}

// =========================================================================
// 5. NON-UTF-8 DIFF/MERGE PRESERVATION, CRLF, MODES & D/F COLLISIONS
// =========================================================================

#[test]
fn test_non_utf8_diff_and_merge_not_wiped_to_zero_bytes() {
    let old_non_utf8 = &[0xFF, 0xFE, 0xFD, b'\n'];
    let new_non_utf8 = &[0xFF, 0xFE, 0xFC, b'\n'];

    // Unified diff must report binary diff, NOT empty patch
    let patch = generate_file_patch(
        Some("latin.bin"),
        Some("latin.bin"),
        Some(old_non_utf8),
        Some(new_non_utf8),
        3,
    );
    assert!(
        patch.is_binary && !patch.is_empty(),
        "Differing non-UTF-8 files must be detected as binary diff"
    );

    // 3-way tree merge on non-UTF-8 files must conflict & preserve OIDs, never wipe to 0 bytes
    let dir = tempdir().unwrap();
    let cas = ObjectStore::init(dir.path().join("objects")).unwrap();
    let b_base = cas.write_blob(&[0x80, 0x81, 0x82]).unwrap();
    let b_ours = cas.write_blob(&[0x80, 0xAA, 0xBB]).unwrap();
    let b_theirs = cas.write_blob(&[0x80, 0xCC, 0xDD]).unwrap();

    let t_base = build_hierarchical_tree(
        &cas,
        &BTreeMap::from([("f.dat".into(), (FileMode::REGULAR, b_base))]),
    )
    .unwrap();
    let t_ours = build_hierarchical_tree(
        &cas,
        &BTreeMap::from([("f.dat".into(), (FileMode::REGULAR, b_ours))]),
    )
    .unwrap();
    let t_theirs = build_hierarchical_tree(
        &cas,
        &BTreeMap::from([("f.dat".into(), (FileMode::REGULAR, b_theirs))]),
    )
    .unwrap();

    let res = merge_trees_3way(&cas, Some(&t_base), &t_ours, &t_theirs, "HEAD", "theirs").unwrap();
    assert!(
        res.has_conflicts(),
        "Non-UTF-8 divergent files must conflict"
    );
    assert!(!res.clean_files.contains_key("f.dat"));
    let conf = &res.conflicted_files["f.dat"];
    assert_eq!(conf.base, Some(b_base));
    assert_eq!(conf.ours, Some(b_ours));
    assert_eq!(conf.theirs, Some(b_theirs));
    assert!(conf.marker_content.contains("[Binary file]"));
}

#[test]
fn test_merge_text_preserves_crlf_and_missing_trailing_newline() {
    // CRLF preservation across disjoint 3-way merge
    let base = "line1\r\nline2\r\nline3\r\n";
    let ours = "line1_ours\r\nline2\r\nline3\r\n";
    let theirs = "line1\r\nline2\r\nline3_theirs\r\n";
    let merged = merge_text_3way(base, ours, theirs, "HEAD", "theirs");
    assert!(!merged.has_conflicts);
    assert_eq!(merged.content, "line1_ours\r\nline2\r\nline3_theirs\r\n");

    // Missing trailing newline preserved on disjoint edit
    let base2 = "first\nmiddle\nlast";
    let ours2 = "first_mod\nmiddle\nlast";
    let theirs2 = "first\nmiddle\nlast_mod";
    let merged2 = merge_text_3way(base2, ours2, theirs2, "HEAD", "theirs");
    assert!(!merged2.has_conflicts);
    assert_eq!(merged2.content, "first_mod\nmiddle\nlast_mod");
}

#[test]
fn test_tree_merge_modes_df_collision_and_conflicted_delete() {
    let dir = tempdir().unwrap();
    let repo = init(dir.path(), &InitOptions::default()).unwrap();
    let cas = repo.cas();

    // 1. FileMode merge: theirs makes script executable while content is unchanged
    let script_oid = cas.write_blob(b"#!/bin/sh\necho hi\n").unwrap();
    let t_base = build_hierarchical_tree(
        cas.as_ref(),
        &BTreeMap::from([("run.sh".into(), (FileMode::REGULAR, script_oid))]),
    )
    .unwrap();
    let t_ours = t_base;
    let t_theirs = build_hierarchical_tree(
        cas.as_ref(),
        &BTreeMap::from([("run.sh".into(), (FileMode::EXECUTABLE, script_oid))]),
    )
    .unwrap();
    let mode_res = merge_trees_3way(
        cas.as_ref(),
        Some(&t_base),
        &t_ours,
        &t_theirs,
        "HEAD",
        "feat",
    )
    .unwrap();
    assert!(!mode_res.has_conflicts());
    assert_eq!(mode_res.clean_files["run.sh"].0, FileMode::EXECUTABLE);

    // 2. Directory/File collision: ours adds file "foo", theirs adds "foo/bar.txt"
    let b1 = cas.write_blob(b"file foo").unwrap();
    let b2 = cas.write_blob(b"file bar").unwrap();
    let empty_tree = build_hierarchical_tree(cas.as_ref(), &BTreeMap::new()).unwrap();
    let df_ours = build_hierarchical_tree(
        cas.as_ref(),
        &BTreeMap::from([("foo".into(), (FileMode::REGULAR, b1))]),
    )
    .unwrap();
    let df_theirs = build_hierarchical_tree(
        cas.as_ref(),
        &BTreeMap::from([("foo/bar.txt".into(), (FileMode::REGULAR, b2))]),
    )
    .unwrap();
    let df_res = merge_trees_3way(
        cas.as_ref(),
        Some(&empty_tree),
        &df_ours,
        &df_theirs,
        "HEAD",
        "feat",
    )
    .unwrap();
    assert!(
        df_res.has_conflicts(),
        "D/F collision must produce conflict"
    );
    assert!(df_res.conflicted_files.contains_key("foo"));
    assert!(df_res.conflicted_files.contains_key("foo/bar.txt"));

    // 3. Conflicted merge removes files cleanly deleted by theirs
    let wd = repo.workdir().unwrap();
    fs::write(wd.join("shared.txt"), b"base\n").unwrap();
    fs::write(wd.join("obsolete.txt"), b"remove me\n").unwrap();
    add_paths(&repo, &[PathBuf::from(".")], true, false).unwrap();
    let c_base = commit_worktree_head(&repo, "Alice", "base");

    // Theirs commit: modifies shared.txt AND deletes obsolete.txt
    let c_theirs = make_commit(
        &repo,
        &[("shared.txt", b"theirs\n")],
        vec![c_base],
        "Bob",
        "theirs",
    );

    // Ours commit: modifies shared.txt differently, leaves obsolete.txt unchanged
    fs::write(wd.join("shared.txt"), b"ours\n").unwrap();
    add_paths(&repo, &[PathBuf::from("shared.txt")], false, false).unwrap();
    commit_worktree_head(&repo, "Alice", "ours");

    let outcome = merge_commits(&repo, "theirs", &c_theirs, None).unwrap();
    assert!(matches!(outcome, MergeOutcome::Conflict { .. }));
    assert!(
        !wd.join("obsolete.txt").exists(),
        "File cleanly deleted by theirs must be removed even during conflicted merge"
    );
}

// =========================================================================
// 6. STASH 3-WAY MERGE & CONFLICT PRESERVATION
// =========================================================================

#[test]
fn test_stash_apply_three_way_merge_preserves_other_edits() {
    let dir = tempdir().unwrap();
    let repo = init(dir.path(), &InitOptions::default()).unwrap();
    let wd = repo.workdir().unwrap();

    fs::write(wd.join("a.txt"), b"a1\n").unwrap();
    fs::write(wd.join("b.txt"), b"b1\n").unwrap();
    add_paths(&repo, &[PathBuf::from(".")], true, false).unwrap();
    commit_worktree_head(&repo, "Alice", "base");

    // Modify a.txt and stash with a newline in message (must be sanitized!)
    fs::write(wd.join("a.txt"), b"a_stashed\n").unwrap();
    let stash_oid = stash_push(&repo, Some("wip\ninjected\tmsg")).unwrap();
    assert!(stash_oid.is_some());
    assert_eq!(fs::read_to_string(wd.join("a.txt")).unwrap(), "a1\n");
    assert_eq!(stash_list(&repo).unwrap().len(), 1);

    // Edit b.txt after stashing
    fs::write(wd.join("b.txt"), b"b_local_work\n").unwrap();

    // Apply stash: must merge a.txt WITHOUT clobbering b.txt!
    stash_apply(&repo, 0).unwrap();
    assert_eq!(fs::read_to_string(wd.join("a.txt")).unwrap(), "a_stashed\n");
    assert_eq!(
        fs::read_to_string(wd.join("b.txt")).unwrap(),
        "b_local_work\n",
        "stash_apply must perform 3-way merge and preserve unrelated changes"
    );

    // Now create a conflict on a.txt and call stash_pop -> must fail and NOT drop stash!
    fs::write(wd.join("a.txt"), b"a_conflicting_work\n").unwrap();
    assert!(stash_pop(&repo, 0).is_err());
    assert_eq!(
        stash_list(&repo).unwrap().len(),
        1,
        "stash_pop must keep stash when apply has conflicts"
    );
    let conflicted = fs::read_to_string(wd.join("a.txt")).unwrap();
    assert!(conflicted.contains("<<<<<<<"));
}

// =========================================================================
// 7. GC FAIL-CLOSED, REFLOGS, SERDE_JSON SNAPSHOTS, GRACE PERIOD, FSCK
// =========================================================================

#[test]
fn test_gc_protects_reflogs_snapshots_and_fails_closed() {
    let dir = tempdir().unwrap();
    let repo = init(dir.path(), &InitOptions::default()).unwrap();
    let wd = repo.workdir().unwrap();

    // Commit 1 (main)
    fs::write(wd.join("keep.txt"), b"keep\n").unwrap();
    add_paths(&repo, &[PathBuf::from("keep.txt")], false, false).unwrap();
    let c1 = commit_worktree_head(&repo, "Alice", "c1");

    // Unreferenced commit protected ONLY via reflog
    let reflog_commit = make_commit(
        &repo,
        &[("from_reflog.txt", b"reflog data")],
        vec![c1],
        "Alice",
        "reflog-only",
    );
    let reflog_entry = ReflogEntry::new(
        c1,
        reflog_commit,
        "Alice",
        "alice@example.com",
        1_700_000_000,
        "+0000",
        "commit: reflog protected",
    );
    repo.reflog()
        .append("refs/heads/main", &reflog_entry)
        .unwrap();

    // Unreferenced tree+blob protected ONLY via snapshot JSON (with unicode keys/metadata)
    let snap_blob = repo.cas().write_blob(b"snapshot blob payload").unwrap();
    let snap_tree = build_hierarchical_tree(
        repo.cas().as_ref(),
        &BTreeMap::from([("snap.txt".into(), (FileMode::REGULAR, snap_blob))]),
    )
    .unwrap();
    let snap_dir = repo.dft_dir().join("snapshots/mainline");
    fs::create_dir_all(&snap_dir).unwrap();
    let snap_json = serde_json::json!({
        "id": "snap-001",
        "note": "🦀 unicode snapshot note",
        "tree_oid": snap_tree.to_hex(),
        "commit_oid": serde_json::Value::Null
    });
    fs::write(snap_dir.join("snap-001.json"), snap_json.to_string()).unwrap();

    // Truly unreachable loose blob
    let garbage_oid = repo
        .cas()
        .write_blob(b"totally unreachable garbage")
        .unwrap();

    // Grace period protects brand-new unreachable object
    let grace_report = gc_with_grace(&repo, true, Duration::from_secs(3600)).unwrap();
    assert_eq!(grace_report.objects_pruned, 0);
    assert!(repo.cas().has_object(&garbage_oid));

    // fsck reports dangling object
    let fsck_report = fsck(&repo, true).unwrap();
    assert!(fsck_report.corrupt_objects.is_empty());
    assert!(fsck_report
        .dangling_objects
        .iter()
        .any(|(id, _)| *id == garbage_oid));

    // Corrupt snapshot JSON causes GC to FAIL CLOSED and NOT prune garbage_oid!
    fs::write(snap_dir.join("corrupt.json"), "{ invalid json").unwrap();
    assert!(
        gc(&repo, true).is_err(),
        "GC must fail closed on corrupt snapshot JSON"
    );
    assert!(repo.cas().has_object(&garbage_oid));

    // Remove corrupt JSON -> GC prunes ONLY garbage_oid while preserving reflog & snapshot objects
    fs::remove_file(snap_dir.join("corrupt.json")).unwrap();
    let gc_report = gc(&repo, true).unwrap();
    assert_eq!(gc_report.objects_pruned, 1);
    assert!(gc_report.bytes_reclaimed > 0);
    assert!(!repo.cas().has_object(&garbage_oid));
    assert!(repo.cas().has_object(&reflog_commit));
    assert!(repo.cas().has_object(&snap_tree));
    assert!(repo.cas().has_object(&snap_blob));

    // fsck detects Tag pointing to missing target
    let missing_target = ObjectId::hash(b"does-not-exist");
    let bad_tag = Tag::new(
        missing_target,
        ObjectType::Commit,
        "v-bad",
        None,
        "broken tag",
    );
    let bad_tag_oid = repo
        .cas()
        .write_raw(&RawObject::tag(bad_tag.serialize()))
        .unwrap();
    let fsck_after = fsck(&repo, true).unwrap();
    assert!(fsck_after
        .corrupt_objects
        .iter()
        .any(|(id, _)| *id == bad_tag_oid));
}

// =========================================================================
// 8. BRANCH RENAME, INIT REINIT, AND .draft REPO OPENING
// =========================================================================

#[test]
fn test_branch_rename_same_name_and_case_only_safety() {
    let dir = tempdir().unwrap();
    let repo = init(dir.path(), &InitOptions::default()).unwrap();
    let wd = repo.workdir().unwrap();

    fs::write(wd.join("f.txt"), b"v1").unwrap();
    add_paths(&repo, &[PathBuf::from("f.txt")], false, false).unwrap();
    let c1 = commit_worktree_head(&repo, "Alice", "init");

    let bm = BranchManager::new(&repo);
    // Same-name rename must be a safe no-op (not self-delete)
    bm.rename("main", "main", false).unwrap();
    assert_eq!(repo.refs().resolve("refs/heads/main").unwrap(), c1);

    // Case-only rename must NOT delete branch on case-insensitive filesystems (e.g. macOS APFS)
    bm.rename("main", "Main", false).unwrap();
    assert_eq!(repo.refs().resolve("refs/heads/Main").unwrap(), c1);
    assert_eq!(
        repo.head().unwrap().target,
        ReferenceTarget::Symbolic("refs/heads/Main".into())
    );
}

#[test]
fn test_init_reinit_preserves_files_and_repo_open_dot_draft() {
    let dir = tempdir().unwrap();
    // Invalid initial branch rejected
    assert!(init(
        dir.path(),
        &InitOptions {
            bare: false,
            initial_branch: "../evil".into(),
            reinit: false,
        }
    )
    .is_err());

    let repo = init(dir.path(), &InitOptions::default()).unwrap();
    fs::write(repo.dft_dir().join("description"), "Custom Description\n").unwrap();
    fs::write(repo.dft_dir().join("dft.toml"), "[core]\ncustom = true\n").unwrap();

    // Reinit must NOT clobber existing HEAD, dft.toml, description, current_dimension
    init(
        dir.path(),
        &InitOptions {
            bare: false,
            initial_branch: "other".into(),
            reinit: true,
        },
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("description")).unwrap(),
        "Custom Description\n"
    );
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("dft.toml")).unwrap(),
        "[core]\ncustom = true\n"
    );
    assert_eq!(
        fs::read_to_string(repo.dft_dir().join("HEAD")).unwrap(),
        "ref: refs/heads/main\n"
    );

    // `.draft` directory recognized as non-bare repository
    let draft_root = tempdir().unwrap();
    let dot_draft = draft_root.path().join(".draft");
    fs::create_dir_all(dot_draft.join("objects")).unwrap();
    fs::write(dot_draft.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let opened = Repository::open(&dot_draft).unwrap();
    assert!(!opened.is_bare());
    assert_eq!(
        opened.workdir().unwrap().canonicalize().unwrap(),
        draft_root.path().canonicalize().unwrap()
    );
}

// =========================================================================
// 9. SIGNATURE, COMMIT/TAG PARSING, AND REFLOG MALFORMED INPUT SAFETY
// =========================================================================

#[test]
fn test_signature_tz_utf8_and_i32_min_safety() {
    // Must not panic on i32::MIN
    let tz_min = Signature::format_tz(i32::MIN);
    assert!(tz_min.starts_with('-'));

    // Multibyte 5-byte UTF-8 string must NOT panic on slicing
    assert!(Signature::parse_tz("🦀a").is_err());
    assert!(Signature::parse_tz("€ab").is_err());
    assert!(Signature::parse_tz("++100").is_err());
    assert!(Signature::parse_tz("+2400").is_err());
    assert!(Signature::parse_tz("+0060").is_err());
    assert_eq!(Signature::parse_tz("+0530").unwrap(), 330);
    assert_eq!(Signature::parse_tz("-0700").unwrap(), -420);
}

#[test]
fn test_commit_and_tag_without_blank_line_have_empty_message() {
    let oid = ObjectId::hash(b"t");
    let commit_no_msg = format!(
        "tree {}\nauthor A <a@b> 100 +0000\ncommitter A <a@b> 100 +0000\n",
        oid.to_hex()
    );
    let parsed_c = Commit::deserialize(commit_no_msg.as_bytes()).unwrap();
    assert_eq!(parsed_c.message, "");

    let tag_no_msg = format!("object {}\ntype commit\ntag v1\n", oid.to_hex());
    let parsed_t = Tag::deserialize(tag_no_msg.as_bytes()).unwrap();
    assert_eq!(parsed_t.message, "");
}

#[test]
fn test_reflog_malformed_input_sanitization_and_expire() {
    let z = ObjectId::ZERO.to_hex();
    // Reversed angle brackets (`>` before `<`) must return Err, NOT panic
    let bad_angles = format!("{} {} Alice >a@b< 100 +0000\tmsg", z, z);
    assert!(ReflogEntry::parse_line(&bad_angles).is_err());

    // Multibyte UTF-8 whitespace between hashes must NOT panic on byte indexing
    let bad_ws = format!("{}\u{2003}{} Alice <a@b> 100 +0000\tmsg", z, z);
    let parsed = ReflogEntry::parse_line(&bad_ws).unwrap();
    assert_eq!(parsed.committer_name, "Alice");

    // format_line sanitizes \n, \r, \t
    let entry = ReflogEntry::new(
        ObjectId::ZERO,
        ObjectId::ZERO,
        "A\nB",
        "a\tb@c",
        100,
        "+0000",
        "line1\nline2\r\tline3",
    );
    let formatted = entry.format_line();
    assert_eq!(formatted.lines().count(), 1);
    let roundtrip = ReflogEntry::parse_line(&formatted).unwrap();
    assert_eq!(roundtrip.committer_name, "A B");

    // expire trims reflog cleanly
    let dir = tempdir().unwrap();
    let mgr = ReflogManager::new(dir.path().join(".dft"));
    for i in 0..10 {
        let e = ReflogEntry::new(
            ObjectId::ZERO,
            ObjectId::ZERO,
            "User",
            "u@e",
            1000 + i,
            "+0000",
            format!("step {}", i),
        );
        mgr.append("HEAD", &e).unwrap();
    }
    let expired = mgr.expire("HEAD", 3).unwrap();
    assert_eq!(expired, 7);
    let remaining = mgr.read_all("HEAD").unwrap();
    assert_eq!(remaining.len(), 3);
    assert_eq!(remaining[0].message, "step 7");
    assert_eq!(remaining[2].message, "step 9");
}

// =========================================================================
// 10. BLAME (DELETIONS & CRLF), REBASE FF, BISECT, IGNORE, AND CYCLES
// =========================================================================

#[test]
fn test_blame_with_deletions_and_crlf() {
    let dir = tempdir().unwrap();
    let repo = init(dir.path(), &InitOptions::default()).unwrap();
    let wd = repo.workdir().unwrap();

    // Commit 1 (Alice): 4 CRLF lines
    fs::write(wd.join("notes.txt"), b"L1\r\nL2\r\nL3\r\nL4\r\n").unwrap();
    add_paths(&repo, &[PathBuf::from("notes.txt")], false, false).unwrap();
    let c1 = commit_worktree_head(&repo, "Alice", "c1");

    // Commit 2 (Bob): deletes L2
    fs::write(wd.join("notes.txt"), b"L1\r\nL3\r\nL4\r\n").unwrap();
    add_paths(&repo, &[PathBuf::from("notes.txt")], false, false).unwrap();
    let _c2 = commit_worktree_head(&repo, "Bob", "c2 delete L2");

    // Commit 3 (Carol): modifies L3
    fs::write(wd.join("notes.txt"), b"L1\r\nL3_carol\r\nL4\r\n").unwrap();
    add_paths(&repo, &[PathBuf::from("notes.txt")], false, false).unwrap();
    let c3 = commit_worktree_head(&repo, "Carol", "c3 edit L3");

    let blamed = blame_file(&repo, Path::new("notes.txt"), None).unwrap();
    assert_eq!(blamed.len(), 3);
    assert_eq!(
        blamed[0].commit_id, c1,
        "L1 must still be attributed to c1 (CRLF preserved)"
    );
    assert_eq!(blamed[1].commit_id, c3, "L3_carol must be attributed to c3");
    assert_eq!(
        blamed[2].commit_id, c1,
        "L4 must still be attributed to c1 despite L2 deletion in c2"
    );
}

#[test]
fn test_rebase_fast_forward_and_bisect_inverted_check() {
    let dir = tempdir().unwrap();
    let repo = init(dir.path(), &InitOptions::default()).unwrap();
    let wd = repo.workdir().unwrap();

    fs::write(wd.join("a.txt"), b"v1\n").unwrap();
    add_paths(&repo, &[PathBuf::from("a.txt")], false, false).unwrap();
    let c1 = commit_worktree_head(&repo, "Alice", "c1");

    // Create branch `topic` at c1
    let bm = BranchManager::new(&repo);
    bm.create("topic", None, false).unwrap();

    // Advance `main` to c2
    fs::write(wd.join("a.txt"), b"v2\n").unwrap();
    add_paths(&repo, &[PathBuf::from("a.txt")], false, false).unwrap();
    let c2 = commit_worktree_head(&repo, "Alice", "c2");

    // Switch to `topic` (behind `main`) and rebase onto `main` -> must fast-forward!
    daft_core::checkout::CheckoutEngine::new(&repo)
        .switch_branch("topic", false)
        .unwrap();
    assert_eq!(fs::read_to_string(wd.join("a.txt")).unwrap(), "v1\n");

    rebase(&repo, "main").unwrap();
    assert_eq!(repo.refs().resolve("refs/heads/topic").unwrap(), c2);
    assert_eq!(fs::read_to_string(wd.join("a.txt")).unwrap(), "v2\n");

    // Bisect with bad = ancestor of good (inverted) must return Err, not FoundFirstBad
    bisect_start(&repo).unwrap();
    bisect_bad(&repo, Some(&c1.to_hex())).unwrap();
    let res = bisect_good(&repo, Some(&c2.to_hex()));
    assert!(
        res.is_err(),
        "Inverted bisect (bad ancestor of good) must fail"
    );
}

#[test]
fn test_ignore_double_star_glob_patterns() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join(".gitignore"), "a/**/b\n**/*secret*.txt\n").unwrap();
    let ig = DaftIgnore::load_from_workdir(dir.path());

    assert!(ig.is_ignored("a/b", false));
    assert!(ig.is_ignored("a/x/b", false));
    assert!(ig.is_ignored("a/x/y/b", false));
    assert!(!ig.is_ignored("a/xb", false));
    assert!(ig.is_ignored("my_secret_key.txt", false));
    assert!(ig.is_ignored("nested/dir/my_secret_key.txt", false));
}

#[test]
fn test_cycle_detection_in_walk_commits_and_flatten_tree() {
    // 1. Cycle in commit graph (A <-> B)
    let mut graph = MemoryCommitGraph::new();
    let sig = Signature::new("Test", "t@e", 100, 0);
    let id_a = ObjectId::from_bytes([0x11; 32]);
    let id_b = ObjectId::from_bytes([0x22; 32]);
    graph.insert_with_id(
        id_a,
        Commit::new(ObjectId::ZERO, vec![id_b], sig.clone(), sig.clone(), "A"),
    );
    graph.insert_with_id(
        id_b,
        Commit::new(ObjectId::ZERO, vec![id_a], sig.clone(), sig, "B"),
    );

    let walk_res = walk_commits(&graph, &[id_a]);
    assert!(
        matches!(walk_res, Err(GraphError::CycleDetected(_))),
        "walk_commits must detect commit cycles, got {:?}",
        walk_res
    );

    // 2. Identical sibling subtrees (DAG sharing) allowed in flatten_tree, and diff_trees prunes O(1)
    let dir = tempdir().unwrap();
    let cas = ObjectStore::init(dir.path().join("objects")).unwrap();
    let blob = cas.write_blob(b"shared").unwrap();
    let sub_tree = Tree::from_entries(vec![
        TreeEntry::new(FileMode::REGULAR, "f.txt", blob).unwrap()
    ])
    .unwrap();
    let sub_oid = cas
        .write_raw(&RawObject::tree(sub_tree.serialize()))
        .unwrap();
    let root_tree = Tree::from_entries(vec![
        TreeEntry::new(FileMode::TREE, "dir_a", sub_oid).unwrap(),
        TreeEntry::new(FileMode::TREE, "dir_b", sub_oid).unwrap(),
    ])
    .unwrap();
    let root_oid = cas
        .write_raw(&RawObject::tree(root_tree.serialize()))
        .unwrap();

    let mut flat = BTreeMap::new();
    flatten_tree(&cas, &root_oid, "", &mut flat).unwrap();
    assert_eq!(flat.len(), 2);
    assert!(diff_trees(&cas, Some(&root_oid), Some(&root_oid))
        .unwrap()
        .is_empty());

    // 3. Synthetic self-referential cycle in flatten_tree (forged via CAS write? Can't self-hash SHA-256,
    //    so test excessive depth > MAX_TREE_DEPTH = 4096 -> rejected cleanly without stack overflow!)
    let mut deep_oid = sub_oid;
    for _ in 0..4100 {
        let t = Tree::from_entries(vec![TreeEntry::new(FileMode::TREE, "d", deep_oid).unwrap()])
            .unwrap();
        deep_oid = cas.write_raw(&RawObject::tree(t.serialize())).unwrap();
    }
    let mut deep_flat = BTreeMap::new();
    assert!(
        flatten_tree(&cas, &deep_oid, "", &mut deep_flat).is_err(),
        "Tree deeper than MAX_TREE_DEPTH must be rejected iteratively without stack overflow"
    );
}
