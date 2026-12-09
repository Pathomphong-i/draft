//! Repository Maintenance and Integrity Verification for Daft VCS.

use crate::cas::{ObjectId, ObjectType};
use crate::error::{DaftError, RefError};
use crate::object::{Commit, Tag, Tree};
use crate::reflog::ReflogEntry;
use crate::refs::{peel_reference, ReferenceTarget};
use crate::repo::Repository;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

const SPECIAL_REFS: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REBASE_HEAD",
    "ORIG_HEAD",
    "BISECT_BAD",
    "BISECT_GOOD",
    "BISECT_START",
];

#[derive(Debug, Default)]
pub struct FsckReport {
    pub objects_checked: usize,
    pub corrupt_objects: Vec<(ObjectId, String)>,
    pub dangling_objects: Vec<(ObjectId, ObjectType)>,
}

#[derive(Debug, Default)]
pub struct GcReport {
    pub objects_pruned: usize,
    pub bytes_reclaimed: u64,
}

#[derive(Debug, Default)]
pub struct CountReport {
    pub count: usize,
    pub size_bytes: u64,
}

/// Verifies cryptographic SHA-256 hash validity, structural integrity, and object
/// connectivity across all loose objects, and reports unreachable (dangling) objects.
pub fn fsck(repo: &Repository, _full: bool) -> Result<FsckReport, DaftError> {
    let mut report = FsckReport::default();
    let cas = repo.cas();

    let loose_objects = cas.list_objects()?;
    report.objects_checked = loose_objects.len();

    let mut valid_objects: Vec<(ObjectId, ObjectType)> = Vec::with_capacity(loose_objects.len());

    for oid in &loose_objects {
        match cas.read_raw_verified(oid) {
            Ok(raw) => {
                let mut is_valid = true;
                match raw.object_type {
                    ObjectType::Tree => match Tree::deserialize(&raw.data) {
                        Ok(tree) => {
                            for entry in tree.entries() {
                                if !entry.mode.is_gitlink() && !cas.has_object(&entry.oid) {
                                    is_valid = false;
                                    report.corrupt_objects.push((
                                        *oid,
                                        format!(
                                            "tree entry '{}' references missing object {}",
                                            entry.name, entry.oid
                                        ),
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            is_valid = false;
                            report.corrupt_objects.push((*oid, e.to_string()));
                        }
                    },
                    ObjectType::Commit => match Commit::deserialize(&raw.data) {
                        Ok(commit) => {
                            if !cas.has_object(&commit.tree) {
                                is_valid = false;
                                report.corrupt_objects.push((
                                    *oid,
                                    format!("commit references missing tree {}", commit.tree),
                                ));
                            }
                            for parent in &commit.parents {
                                if !cas.has_object(parent) {
                                    is_valid = false;
                                    report.corrupt_objects.push((
                                        *oid,
                                        format!("commit references missing parent {}", parent),
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            is_valid = false;
                            report.corrupt_objects.push((*oid, e.to_string()));
                        }
                    },
                    ObjectType::Tag => match Tag::deserialize(&raw.data) {
                        Ok(tag) => {
                            if !cas.has_object(&tag.target) {
                                is_valid = false;
                                report.corrupt_objects.push((
                                    *oid,
                                    format!(
                                        "tag '{}' references missing target {}",
                                        tag.name, tag.target
                                    ),
                                ));
                            }
                        }
                        Err(e) => {
                            is_valid = false;
                            report.corrupt_objects.push((*oid, e.to_string()));
                        }
                    },
                    ObjectType::Blob => {}
                }
                if is_valid {
                    valid_objects.push((*oid, raw.object_type));
                }
            }
            Err(e) => {
                report.corrupt_objects.push((*oid, e.to_string()));
            }
        }
    }

    // Populate dangling objects if reachability graph can be computed cleanly
    if let Ok(reachable) = find_reachable_objects(repo) {
        for (oid, obj_type) in valid_objects {
            if !reachable.contains(&oid) {
                report.dangling_objects.push((oid, obj_type));
            }
        }
    }

    Ok(report)
}

fn collect_oids_from_json(
    value: &serde_json::Value,
    keys: &[&str],
    out: &mut Vec<ObjectId>,
) -> Result<(), DaftError> {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if keys.contains(&k.as_str()) {
                    match v {
                        serde_json::Value::String(s) if !s.is_empty() => {
                            let oid = ObjectId::from_hex(s)?;
                            out.push(oid);
                        }
                        serde_json::Value::Null => {}
                        serde_json::Value::String(_) => {}
                        other => {
                            return Err(DaftError::Config(format!(
                                "Unexpected non-string OID value for JSON key '{}': {}",
                                k, other
                            )));
                        }
                    }
                } else {
                    collect_oids_from_json(v, keys, out)?;
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for elem in arr {
                collect_oids_from_json(elem, keys, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Identifies reachable objects starting from HEAD, all refs, special refs, all reflogs,
/// index, dimensions (metadata, HEADs, indexes), and snapshots.
///
/// Fails closed: I/O and parse errors on existing metadata or referenced commits/trees/tags
/// are propagated rather than silently ignored, preventing GC from pruning live objects.
/// Only `NotFound` for optional paths or `UnbornBranch` for an unborn HEAD are tolerated.
pub fn find_reachable_objects(repo: &Repository) -> Result<HashSet<ObjectId>, DaftError> {
    let mut reachable = HashSet::new();
    let cas = repo.cas();
    let dft_dir = repo.dft_dir();

    let mut queue = Vec::new();

    // 1. Add HEAD (tolerate unborn branch / missing HEAD target)
    match peel_reference(dft_dir, "HEAD") {
        Ok(head_oid) => queue.push(head_oid),
        Err(RefError::UnbornBranch(_)) | Err(RefError::RefNotFound(_)) => {}
        Err(e) => return Err(DaftError::Ref(e)),
    }

    // 2. Add all refs recursively under `.dft/refs/` (fail closed on corrupt refs)
    let refs_dir = dft_dir.join("refs");
    match fs::metadata(&refs_dir) {
        Ok(meta) if meta.is_dir() => {
            for entry in WalkDir::new(&refs_dir) {
                let entry = entry.map_err(|e| {
                    DaftError::Io(
                        e.into_io_error()
                            .unwrap_or_else(|| std::io::Error::other("walkdir error in refs")),
                    )
                })?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let file_name = entry.file_name().to_string_lossy();
                if file_name.ends_with(".lock") {
                    continue;
                }
                let content = fs::read_to_string(entry.path())?;
                match ReferenceTarget::parse(&content)? {
                    ReferenceTarget::Direct(oid) => queue.push(oid),
                    ReferenceTarget::Symbolic(sym) => match peel_reference(dft_dir, &sym) {
                        Ok(oid) => queue.push(oid),
                        Err(RefError::UnbornBranch(_)) => {}
                        Err(e) => return Err(DaftError::Ref(e)),
                    },
                }
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(DaftError::Io(e)),
    }

    // 3. Add special refs (MERGE_HEAD, CHERRY_PICK_HEAD, REBASE_HEAD, ORIG_HEAD, BISECT_*)
    for special in SPECIAL_REFS {
        let path = dft_dir.join(special);
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(DaftError::Io(e)),
        };
        for raw_line in content.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("ref:") {
                match peel_reference(dft_dir, rest.trim()) {
                    Ok(oid) => queue.push(oid),
                    Err(RefError::UnbornBranch(_)) | Err(RefError::RefNotFound(_)) => {}
                    Err(e) => return Err(DaftError::Ref(e)),
                }
            } else if trimmed.starts_with("refs/") || trimmed == "HEAD" {
                match peel_reference(dft_dir, trimmed) {
                    Ok(oid) => queue.push(oid),
                    Err(RefError::UnbornBranch(_)) | Err(RefError::RefNotFound(_)) => {}
                    Err(e) => return Err(DaftError::Ref(e)),
                }
            } else {
                let oid = ObjectId::from_hex(trimmed)?;
                queue.push(oid);
            }
        }
    }

    // 4. Add main index entries directly (blobs don't need payload decompression)
    let index = repo.index()?;
    for entry in index.entries() {
        reachable.insert(entry.oid);
    }

    // 5. Scan ALL reflogs recursively under `.dft/logs/` (both old_oid and new_oid)
    let logs_dir = dft_dir.join("logs");
    match fs::metadata(&logs_dir) {
        Ok(meta) if meta.is_dir() => {
            for entry in WalkDir::new(&logs_dir) {
                let entry = entry.map_err(|e| {
                    DaftError::Io(
                        e.into_io_error()
                            .unwrap_or_else(|| std::io::Error::other("walkdir error in logs")),
                    )
                })?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let file_name = entry.file_name().to_string_lossy();
                if file_name.ends_with(".lock") {
                    continue;
                }
                let content = fs::read_to_string(entry.path())?;
                for line in content.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let log_entry = ReflogEntry::parse_line(line)?;
                    if !log_entry.old_oid.is_zero() {
                        queue.push(log_entry.old_oid);
                    }
                    if !log_entry.new_oid.is_zero() {
                        queue.push(log_entry.new_oid);
                    }
                }
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(DaftError::Io(e)),
    }

    // 6. Scan `.dft/dimensions/` recursively (skipping user `workspace/` trees)
    let dims_dir = dft_dir.join("dimensions");
    match fs::metadata(&dims_dir) {
        Ok(meta) if meta.is_dir() => {
            for entry in WalkDir::new(&dims_dir)
                .into_iter()
                .filter_entry(|e| !(e.file_type().is_dir() && e.file_name() == "workspace"))
            {
                let entry =
                    entry.map_err(|e| {
                        DaftError::Io(e.into_io_error().unwrap_or_else(|| {
                            std::io::Error::other("walkdir error in dimensions")
                        }))
                    })?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy();
                match name.as_ref() {
                    "HEAD" => {
                        let content = fs::read_to_string(entry.path())?;
                        match ReferenceTarget::parse(&content)? {
                            ReferenceTarget::Direct(oid) => queue.push(oid),
                            ReferenceTarget::Symbolic(sym) => match peel_reference(dft_dir, &sym) {
                                Ok(oid) => queue.push(oid),
                                Err(RefError::UnbornBranch(_)) | Err(RefError::RefNotFound(_)) => {}
                                Err(e) => return Err(DaftError::Ref(e)),
                            },
                        }
                    }
                    "index" => {
                        let dim_idx = crate::index::Index::read_from(entry.path())?;
                        for ie in dim_idx.entries() {
                            reachable.insert(ie.oid);
                        }
                    }
                    "dimension.json" | "meta.json" => {
                        let content = fs::read_to_string(entry.path())?;
                        let val: serde_json::Value =
                            serde_json::from_str(&content).map_err(|e| {
                                DaftError::Config(format!(
                                    "Corrupt dimension metadata '{}': {}",
                                    entry.path().display(),
                                    e
                                ))
                            })?;
                        collect_oids_from_json(
                            &val,
                            &["head_commit", "base_commit", "tree_oid", "commit_oid"],
                            &mut queue,
                        )?;
                    }
                    _ => {}
                }
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(DaftError::Io(e)),
    }

    // 7. Scan `.dft/snapshots/` recursively with strict `serde_json` parsing
    let snaps_dir = dft_dir.join("snapshots");
    match fs::metadata(&snaps_dir) {
        Ok(meta) if meta.is_dir() => {
            for entry in WalkDir::new(&snaps_dir) {
                let entry = entry.map_err(|e| {
                    DaftError::Io(
                        e.into_io_error()
                            .unwrap_or_else(|| std::io::Error::other("walkdir error in snapshots")),
                    )
                })?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let file_name = entry.file_name().to_string_lossy();
                if file_name.ends_with(".lock") {
                    continue;
                }
                let content = fs::read_to_string(entry.path())?;
                let val: serde_json::Value = serde_json::from_str(&content).map_err(|e| {
                    DaftError::Config(format!(
                        "Corrupt snapshot file '{}': {}",
                        entry.path().display(),
                        e
                    ))
                })?;
                collect_oids_from_json(
                    &val,
                    &["tree_oid", "commit_oid", "head_commit", "base_commit"],
                    &mut queue,
                )?;
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(DaftError::Io(e)),
    }

    // 8. Mark traversal — fail closed on missing/corrupt commits, trees, or tags,
    //    and NEVER decompress blob payloads during reachability walks.
    while let Some(oid) = queue.pop() {
        if !reachable.insert(oid) {
            continue;
        }

        let (obj_type, _size) = cas.read_header(&oid)?;
        match obj_type {
            ObjectType::Blob => {
                // Already marked reachable; no children to traverse.
            }
            ObjectType::Commit => {
                let raw = cas.read_raw(&oid)?;
                let commit = Commit::deserialize(&raw.data)?;
                queue.push(commit.tree);
                for parent in commit.parents {
                    queue.push(parent);
                }
            }
            ObjectType::Tree => {
                let raw = cas.read_raw(&oid)?;
                let tree = Tree::deserialize(&raw.data)?;
                for entry in tree.entries() {
                    if entry.mode.is_tree() {
                        queue.push(entry.oid);
                    } else {
                        // Blobs, symlinks, and gitlinks are leaves — mark reachable without reading CAS
                        reachable.insert(entry.oid);
                    }
                }
            }
            ObjectType::Tag => {
                let raw = cas.read_raw(&oid)?;
                let tag = Tag::deserialize(&raw.data)?;
                queue.push(tag.target);
            }
        }
    }

    Ok(reachable)
}

/// Housekeeping with an explicit minimum-age grace period for unreachable loose objects.
///
/// Only objects unreachable from all roots and older than `min_age` are pruned.
/// Counts `objects_pruned` and `bytes_reclaimed` strictly when `remove_file` succeeds,
/// cleans stale temporary staging files, and removes empty fanout directories.
pub fn gc_with_grace(
    repo: &Repository,
    prune: bool,
    min_age: Duration,
) -> Result<GcReport, DaftError> {
    let mut report = GcReport::default();
    let cas = repo.cas();

    // Always clean stale orphaned temp staging files
    let _ = cas.clean_stale_tmp(min_age.max(Duration::from_secs(3600)));

    if !prune {
        return Ok(report);
    }

    let reachable = find_reachable_objects(repo)?;
    let all_objects = cas.list_objects()?;
    let now = SystemTime::now();
    let mut touched_fanout_dirs: HashSet<PathBuf> = HashSet::new();

    for oid in all_objects {
        if reachable.contains(&oid) {
            continue;
        }
        let path = cas.object_path(&oid);
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };

        if min_age > Duration::ZERO {
            if let Ok(modified) = meta.modified() {
                let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
                if age < min_age {
                    continue;
                }
            }
        }

        if fs::remove_file(&path).is_ok() {
            report.objects_pruned += 1;
            report.bytes_reclaimed += meta.len();
            if let Some(parent) = path.parent() {
                touched_fanout_dirs.insert(parent.to_path_buf());
            }
        }
    }

    // Best-effort removal of now-empty 2-hex fanout directories
    for dir in touched_fanout_dirs {
        let _ = fs::remove_dir(&dir);
    }

    Ok(report)
}

/// Housekeeping: identifies unreachable loose objects and prunes them immediately.
pub fn gc(repo: &Repository, prune: bool) -> Result<GcReport, DaftError> {
    gc_with_grace(repo, prune, Duration::ZERO)
}

/// Prunes unreachable objects.
pub fn prune(repo: &Repository) -> Result<usize, DaftError> {
    let rep = gc(repo, true)?;
    Ok(rep.objects_pruned)
}

/// Counts loose objects and calculates disk space consumed.
pub fn count_objects(repo: &Repository) -> Result<CountReport, DaftError> {
    let cas = repo.cas();
    let all_objects = cas.list_objects()?;
    let mut size_bytes = 0;

    for oid in &all_objects {
        let path = cas.object_path(oid);
        if let Ok(meta) = fs::metadata(path) {
            size_bytes += meta.len();
        }
    }

    Ok(CountReport {
        count: all_objects.len(),
        size_bytes,
    })
}

/// Repository maintenance pass: cleans stale temporary CAS files and verifies loose object
/// integrity via `fsck`. Note: packfile compaction is not yet implemented; loose objects
/// remain in their verified content-addressed fanout layout.
pub fn repack(repo: &Repository) -> Result<(), DaftError> {
    let _ = repo.cas().clean_stale_tmp(Duration::from_secs(3600));
    let report = fsck(repo, false)?;
    if !report.corrupt_objects.is_empty() {
        return Err(DaftError::Config(format!(
            "repack aborted: {} corrupt object(s) detected during integrity verification",
            report.corrupt_objects.len()
        )));
    }
    Ok(())
}
