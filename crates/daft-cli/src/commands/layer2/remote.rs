use crate::cli::{
    BundleArgs, CompatArgs, ExportArgs, FetchArgs, ImportArgs, PullArgs, PushArgs, RemoteArgs,
};
use crate::commands::http_wire::{
    http_post_json, is_http_url, normalize_repo_http_url, FetchPackRequest, FetchPackResponse,
    HasObjectsRequest, HasObjectsResponse, PushPackRequest, PushPackResponse, WireObject,
};
use crate::error::CliError;
use daft_core::cas::{ObjectId, ObjectStore, ObjectType, RawObject};
use daft_core::graph::{is_ancestor, StoreCommitGraph};
use daft_core::object::{Commit, Tag, Tree};
use daft_core::Repository;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const MAX_IMPORT_FILE_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB

/// Strips `userinfo@` from URLs (e.g. `http://user:pass@host/repo` -> `http://host/repo`)
/// before persisting to disk or printing to terminal output.
pub(crate) fn strip_url_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let auth_start = scheme_end + 3;
    let rest = &url[auth_start..];
    let auth_end_rel = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end_rel];
    let Some(at_pos) = authority.rfind('@') else {
        return url.to_string();
    };
    format!(
        "{}{}{}",
        &url[..auth_start],
        &authority[at_pos + 1..],
        &rest[auth_end_rel..]
    )
}

/// Strictly validates a remote reference name to prevent path traversal and invalid ref writes.
/// Enforces `refs/heads/`, `refs/tags/`, or `refs/dimensions/` prefixes, rejects `..`,
/// backslashes, NUL/control/whitespace characters, leading `/` after prefix, and `.lock` components.
pub(crate) fn validate_remote_ref_name(ref_name: &str) -> Result<(), CliError> {
    if ref_name.is_empty() || ref_name.len() > 256 {
        return Err(CliError::General(format!(
            "Invalid ref name length: '{}'",
            ref_name
        )));
    }
    let (prefix, rest) = if let Some(r) = ref_name.strip_prefix("refs/heads/") {
        ("refs/heads/", r)
    } else if let Some(r) = ref_name.strip_prefix("refs/tags/") {
        ("refs/tags/", r)
    } else if let Some(r) = ref_name.strip_prefix("refs/dimensions/") {
        ("refs/dimensions/", r)
    } else {
        return Err(CliError::General(format!(
            "Ref '{}' must start with 'refs/heads/', 'refs/tags/', or 'refs/dimensions/'",
            ref_name
        )));
    };

    if rest.is_empty()
        || rest.starts_with('/')
        || rest.ends_with('/')
        || rest.contains("//")
        || rest.contains("..")
        || rest.contains("@{")
    {
        return Err(CliError::General(format!(
            "Invalid ref name '{}'",
            ref_name
        )));
    }

    for ch in rest.chars() {
        if ch == '\\'
            || ch == '\0'
            || ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[')
        {
            return Err(CliError::General(format!(
                "Invalid character {:?} in ref name '{}'",
                ch, ref_name
            )));
        }
    }

    for seg in rest.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || seg.ends_with('.')
            || seg.ends_with(".lock")
        {
            return Err(CliError::General(format!(
                "Invalid path component '{}' in ref name '{}'",
                seg, ref_name
            )));
        }
    }

    if prefix == "refs/dimensions/" {
        daft_dimension::validate_dimension_name(rest).map_err(|e| {
            CliError::General(format!("Invalid dimension ref '{}': {}", ref_name, e))
        })?;
    }

    Ok(())
}

/// Validates that a commit OID string is a 64-character ASCII hexadecimal SHA-256 hash.
pub(crate) fn validate_commit_hex(commit_hex: &str) -> Result<String, CliError> {
    let trimmed = commit_hex.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CliError::General(format!(
            "Invalid commit OID '{}': expected 64 ASCII hex characters",
            trimmed
        )));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn atomic_write_file(path: &Path, data: &[u8]) -> Result<(), CliError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.flush()?;
    tmp.persist(path).map_err(|e| CliError::Io(e.error))?;
    Ok(())
}

fn copy_cas_object_atomic(
    src: &Path,
    dst_fanout: &Path,
    obj_name: &std::ffi::OsStr,
) -> Result<bool, CliError> {
    let target = dst_fanout.join(obj_name);
    if target.exists() {
        return Ok(false);
    }
    fs::create_dir_all(dst_fanout)?;
    let data = fs::read(src)?;
    let mut tmp = NamedTempFile::new_in(dst_fanout)?;
    tmp.write_all(&data)?;
    tmp.flush()?;
    match tmp.persist_noclobber(&target) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(CliError::Io(e.error)),
    }
}

/// Walks the object graph starting from `roots` (commits, tags, trees, blobs) and returns
/// ONLY reachable objects, avoiding leaking unrelated dimensions, stashes, or dangling objects.
pub(crate) fn collect_reachable_objects(
    repo: &Repository,
    roots: &[ObjectId],
) -> Result<Vec<ObjectId>, CliError> {
    let cas = repo.cas();
    let mut visited: HashSet<ObjectId> = HashSet::new();
    let mut ordered: Vec<ObjectId> = Vec::new();
    let mut queue: VecDeque<ObjectId> = VecDeque::new();

    for &oid in roots {
        if visited.insert(oid) {
            queue.push_back(oid);
        }
    }

    while let Some(oid) = queue.pop_front() {
        let raw = cas.read_raw(&oid)?;
        ordered.push(oid);

        match raw.object_type {
            ObjectType::Commit => {
                let commit = Commit::deserialize(&raw.data)?;
                if visited.insert(commit.tree) {
                    queue.push_back(commit.tree);
                }
                for parent in commit.parents {
                    if visited.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
            ObjectType::Tree => {
                let tree = Tree::deserialize(&raw.data)?;
                for entry in tree.entries() {
                    if entry.mode.is_gitlink() {
                        continue;
                    }
                    if visited.insert(entry.oid) {
                        queue.push_back(entry.oid);
                    }
                }
            }
            ObjectType::Tag => {
                let tag = Tag::deserialize(&raw.data)?;
                if visited.insert(tag.target) {
                    queue.push_back(tag.target);
                }
            }
            ObjectType::Blob => {}
        }
    }

    Ok(ordered)
}

pub fn execute_remote(args: RemoteArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let dft_dir = repo.dft_dir();
    let remotes_file = dft_dir.join("remotes.json");

    let mut remotes: HashMap<String, String> = if remotes_file.exists() {
        fs::read_to_string(&remotes_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    let cmd = args.args.first().map(|s| s.as_str());

    match cmd {
        Some("add") => {
            if args.args.len() < 3 {
                return Err(CliError::General(
                    "Usage: dft remote add <name> <url>".into(),
                ));
            }
            let name = &args.args[1];
            daft_core::validate_safe_identifier(name)?;
            let raw_url = &args.args[2];
            let safe_url = strip_url_userinfo(raw_url);
            remotes.insert(name.clone(), safe_url.clone());
            let json = serde_json::to_string_pretty(&remotes)
                .map_err(|e| CliError::General(format!("Failed to serialize remotes: {}", e)))?;
            atomic_write_file(&remotes_file, json.as_bytes())?;
            println!("Added remote '{}' -> '{}'", name, safe_url);
        }
        Some("set-url") => {
            if args.args.len() < 3 {
                return Err(CliError::General(
                    "Usage: dft remote set-url <name> <url>".into(),
                ));
            }
            let name = &args.args[1];
            daft_core::validate_safe_identifier(name)?;
            let raw_url = &args.args[2];
            let safe_url = strip_url_userinfo(raw_url);
            remotes.insert(name.clone(), safe_url.clone());
            let json = serde_json::to_string_pretty(&remotes)
                .map_err(|e| CliError::General(format!("Failed to serialize remotes: {}", e)))?;
            atomic_write_file(&remotes_file, json.as_bytes())?;
            println!("Updated remote '{}' -> '{}'", name, safe_url);
        }
        Some("remove") | Some("rm") => {
            if args.args.len() < 2 {
                return Err(CliError::General("Usage: dft remote remove <name>".into()));
            }
            let name = &args.args[1];
            daft_core::validate_safe_identifier(name)?;
            remotes.remove(name);
            let json = serde_json::to_string_pretty(&remotes)
                .map_err(|e| CliError::General(format!("Failed to serialize remotes: {}", e)))?;
            atomic_write_file(&remotes_file, json.as_bytes())?;
            println!("Removed remote '{}'", name);
        }
        _ => {
            for (name, url) in &remotes {
                let display_url = strip_url_userinfo(url);
                if args.verbose {
                    println!("{}\t{} (fetch)", name, display_url);
                    println!("{}\t{} (push)", name, display_url);
                } else {
                    println!("{}", name);
                }
            }
        }
    }

    Ok(())
}

fn resolve_remote_url(dft_dir: &Path, remote_arg: &str) -> Result<(String, String), CliError> {
    if is_http_url(remote_arg) {
        return Ok(("origin".to_string(), remote_arg.to_string()));
    }
    daft_core::validate_safe_identifier(remote_arg)?;
    let remotes_file = dft_dir.join("remotes.json");
    let remotes: HashMap<String, String> = if remotes_file.exists() {
        fs::read_to_string(&remotes_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    } else {
        HashMap::new()
    };
    match remotes.get(remote_arg) {
        Some(url) => Ok((remote_arg.to_string(), url.clone())),
        None => Err(CliError::General(format!(
            "Fatal: remote '{}' does not exist. Use 'dft remote add {} <url>'",
            remote_arg, remote_arg
        ))),
    }
}

pub fn execute_fetch(args: FetchArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let dft_dir = repo.dft_dir();

    let remote_arg = args.args.first().map(|s| s.as_str()).unwrap_or("origin");
    let (remote_name, remote_url) = resolve_remote_url(dft_dir, remote_arg)?;

    if is_http_url(&remote_url) {
        return execute_http_fetch(&repo, &remote_name, &remote_url);
    }

    let remote_path = PathBuf::from(remote_url.trim_start_matches("file://"));
    let remote_dft_dir = if remote_path.join(".dft").is_dir() {
        remote_path.join(".dft")
    } else {
        remote_path.clone()
    };

    if !remote_dft_dir.join("objects").exists() {
        return Err(CliError::General(format!(
            "Fatal: remote repository at '{}' is invalid or not initialized",
            remote_path.display()
        )));
    }

    let remote_obj_dir = remote_dft_dir.join("objects");
    let local_obj_dir = dft_dir.join("objects");
    let mut fetched_count = 0;

    if remote_obj_dir.is_dir() {
        for entry in fs::read_dir(&remote_obj_dir)? {
            let entry = entry?;
            let file_name = entry.file_name();
            let name_str = file_name.to_string_lossy();
            if name_str.len() == 2
                && name_str.bytes().all(|b| b.is_ascii_hexdigit())
                && entry.path().is_dir()
            {
                let local_fanout = local_obj_dir.join(&*name_str);
                for obj_entry in fs::read_dir(entry.path())? {
                    let obj_entry = obj_entry?;
                    if !obj_entry.file_type()?.is_file() {
                        continue;
                    }
                    let obj_name = obj_entry.file_name();
                    let obj_str = obj_name.to_string_lossy();
                    if obj_str.len() != 62 || !obj_str.bytes().all(|b| b.is_ascii_hexdigit()) {
                        continue;
                    }
                    if copy_cas_object_atomic(&obj_entry.path(), &local_fanout, &obj_name)? {
                        fetched_count += 1;
                    }
                }
            }
        }
    }

    // Sync remote refs (including nested branch names) to local refs/remotes/<remote_name>/
    let remote_heads = remote_dft_dir.join("refs").join("heads");
    let local_remotes_dir = dft_dir.join("refs").join("remotes").join(&remote_name);
    fs::create_dir_all(&local_remotes_dir)?;

    let display_url = strip_url_userinfo(&remote_url);
    if remote_heads.is_dir() {
        let mut printed_from = false;
        for ref_entry in walkdir::WalkDir::new(&remote_heads)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if ref_entry.file_type().is_file() {
                let Ok(rel) = ref_entry.path().strip_prefix(&remote_heads) else {
                    continue;
                };
                let branch_name = rel.to_string_lossy().replace('\\', "/");
                let full_ref = format!("refs/heads/{}", branch_name);
                validate_remote_ref_name(&full_ref)?;
                let raw_commit = fs::read_to_string(ref_entry.path())?;
                let commit_id = validate_commit_hex(&raw_commit)?;

                let dest = local_remotes_dir.join(&branch_name);
                atomic_write_file(&dest, format!("{}\n", commit_id).as_bytes())?;
                if !printed_from {
                    println!("From {}", display_url);
                    printed_from = true;
                }
                println!(
                    " * [new branch]      {} -> {}/{}",
                    branch_name, remote_name, branch_name
                );
            }
        }
    }

    println!(
        "Fetched {} new objects from '{}'",
        fetched_count, remote_name
    );
    Ok(())
}

fn execute_http_fetch(
    repo: &Repository,
    remote_name: &str,
    remote_url: &str,
) -> Result<(), CliError> {
    daft_core::validate_safe_identifier(remote_name)?;
    let dft_dir = repo.dft_dir();
    let base_url = normalize_repo_http_url(remote_url);
    let fetch_url = format!("{}/dft/fetch-pack", base_url);
    let display_url = strip_url_userinfo(remote_url);

    let have: Vec<String> = repo
        .cas()
        .list_objects()
        .unwrap_or_default()
        .into_iter()
        .map(|o| o.to_hex())
        .collect();

    let pack: FetchPackResponse = http_post_json(
        &fetch_url,
        &FetchPackRequest {
            have,
            wants: Vec::new(),
        },
        Some(dft_dir),
    )?;

    // Validate ALL remote refs & OIDs up front before mutating local refs
    let mut validated_refs: Vec<(&str, String)> = Vec::with_capacity(pack.refs.len());
    for (ref_name, commit_hex) in &pack.refs {
        validate_remote_ref_name(ref_name)?;
        let clean_hex = validate_commit_hex(commit_hex)?;
        validated_refs.push((ref_name.as_str(), clean_hex));
    }

    let mut fetched_count = 0usize;
    for obj in &pack.objects {
        let bytes = hex::decode(&obj.data_hex)
            .map_err(|e| CliError::General(format!("Invalid object hex: {}", e)))?;
        let obj_type =
            ObjectType::parse(&obj.object_type).map_err(|e| CliError::General(e.to_string()))?;
        let raw = RawObject::new(obj_type, bytes);
        if raw.compute_id().to_hex() != obj.oid {
            return Err(CliError::General(format!(
                "CAS integrity mismatch for fetched object {}",
                obj.oid
            )));
        }
        repo.cas().write_raw(&raw)?;
        fetched_count += 1;
    }

    let local_remotes_dir = dft_dir.join("refs/remotes").join(remote_name);
    fs::create_dir_all(&local_remotes_dir)?;

    if !validated_refs.is_empty() {
        println!("From {}", display_url);
    }

    for (ref_name, clean_hex) in validated_refs {
        if let Some(branch) = ref_name.strip_prefix("refs/heads/") {
            let remote_ref_path = local_remotes_dir.join(branch);
            let prev = fs::read_to_string(&remote_ref_path)
                .unwrap_or_default()
                .trim()
                .to_string();
            atomic_write_file(&remote_ref_path, format!("{}\n", clean_hex).as_bytes())?;
            if prev.is_empty() {
                println!(
                    " * [new branch]      {} -> {}/{}",
                    branch, remote_name, branch
                );
            } else if prev != clean_hex {
                let prev_short: String = prev.chars().take(7).collect();
                let new_short: String = clean_hex.chars().take(7).collect();
                println!(
                    "   {}..{}  {} -> {}/{}",
                    prev_short, new_short, branch, remote_name, branch
                );
            }
        } else if let Some(dim) = ref_name.strip_prefix("refs/dimensions/") {
            let local_ref = dft_dir.join(ref_name);
            let prev = fs::read_to_string(&local_ref)
                .unwrap_or_default()
                .trim()
                .to_string();
            atomic_write_file(&local_ref, format!("{}\n", clean_hex).as_bytes())?;
            if prev != clean_hex {
                println!(
                    " * [dimension]       {} -> {}/dimension/{}",
                    dim, remote_name, dim
                );
            }
        } else if ref_name.starts_with("refs/tags/") {
            let local_ref = dft_dir.join(ref_name);
            atomic_write_file(&local_ref, format!("{}\n", clean_hex).as_bytes())?;
        }
    }

    println!(
        "Fetched {} new objects from '{}'",
        fetched_count, remote_name
    );
    Ok(())
}

pub fn execute_pull(args: PullArgs) -> Result<(), CliError> {
    let fetch_args = FetchArgs {
        args: args.args.clone(),
    };
    execute_fetch(fetch_args)?;

    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let dft_dir = repo.dft_dir();
    let remote_arg = args.args.first().map(|s| s.as_str()).unwrap_or("origin");
    let remote_name = if is_http_url(remote_arg) {
        "origin"
    } else {
        daft_core::validate_safe_identifier(remote_arg)?;
        remote_arg
    };

    let default_branch_from_head = repo.head().ok().and_then(|h| match h.target {
        daft_core::ReferenceTarget::Symbolic(sym) => {
            Some(sym.trim_start_matches("refs/heads/").to_string())
        }
        _ => None,
    });
    let branch = args
        .args
        .get(1)
        .map(|s| s.as_str())
        .or(default_branch_from_head.as_deref())
        .unwrap_or("main");
    validate_remote_ref_name(&format!("refs/heads/{}", branch))?;

    let remote_ref_file = dft_dir
        .join("refs")
        .join("remotes")
        .join(remote_name)
        .join(branch);

    if !remote_ref_file.exists() {
        println!("Already up to date.");
        return Ok(());
    }

    let remote_commit_str = validate_commit_hex(&fs::read_to_string(&remote_ref_file)?)?;
    let remote_oid = ObjectId::from_hex(&remote_commit_str)
        .map_err(|e| CliError::General(format!("Invalid remote commit OID: {}", e)))?;

    let local_branch_file = dft_dir.join("refs").join("heads").join(branch);

    let local_commit_str = if local_branch_file.exists() {
        fs::read_to_string(&local_branch_file)?.trim().to_string()
    } else {
        String::new()
    };

    if local_commit_str == remote_commit_str {
        println!("Already up to date.");
        return Ok(());
    }

    let head_points_to_branch = repo
        .head()
        .ok()
        .map(|h| match h.target {
            daft_core::ReferenceTarget::Symbolic(sym) => sym == format!("refs/heads/{}", branch),
            _ => false,
        })
        .unwrap_or(false);

    if !local_commit_str.is_empty() && head_points_to_branch && repo.workdir().is_some() {
        match daft_core::merge::merge_commits(
            &repo,
            &format!("{}/{}", remote_name, branch),
            &remote_oid,
            None,
        ) {
            Ok(daft_core::merge::MergeOutcome::AlreadyUpToDate) => {
                println!("Already up to date.");
                return Ok(());
            }
            Ok(daft_core::merge::MergeOutcome::FastForward { new_head }) => {
                println!("Fast-forward: updated branch '{}' to {}", branch, new_head);
                return Ok(());
            }
            Ok(daft_core::merge::MergeOutcome::Clean { commit_oid }) => {
                println!(
                    "Merge made by the 'recursive' 3-way strategy -> {}",
                    commit_oid
                );
                return Ok(());
            }
            Ok(daft_core::merge::MergeOutcome::Conflict { conflicting_files }) => {
                return Err(CliError::General(format!(
                    "Automatic merge conflict in: {}. Fix conflicts and commit the result.",
                    conflicting_files.join(", ")
                )));
            }
            Err(e) => {
                return Err(CliError::from(e));
            }
        }
    }

    // If local branch already has commits (non-checked-out or bare repo), require fast-forward
    if !local_commit_str.is_empty() {
        let local_oid = ObjectId::from_hex(&local_commit_str)
            .map_err(|e| CliError::General(format!("Invalid local branch OID: {}", e)))?;
        let graph = StoreCommitGraph::new(repo.cas().as_ref());
        if is_ancestor(&graph, &remote_oid, &local_oid)
            .map_err(|e| CliError::General(e.to_string()))?
        {
            println!("Already up to date.");
            return Ok(());
        }
        if !is_ancestor(&graph, &local_oid, &remote_oid)
            .map_err(|e| CliError::General(e.to_string()))?
        {
            return Err(CliError::General(format!(
                "Cannot fast-forward branch '{}' from '{}' to '{}'; branches have diverged",
                branch, local_commit_str, remote_commit_str
            )));
        }
    }

    if head_points_to_branch {
        if let Some(workdir) = repo.workdir() {
            let raw = repo.cas().read_raw(&remote_oid)?;
            let commit = Commit::deserialize(&raw.data)?;
            let mut index = repo.index()?;
            daft_core::merge::checkout_tree(
                repo.cas().as_ref(),
                &commit.tree,
                workdir,
                &mut index,
            )?;
            index.write_to(&repo.index_path())?;
        }
    }

    atomic_write_file(
        &local_branch_file,
        format!("{}\n", remote_commit_str).as_bytes(),
    )?;

    println!(
        "Fast-forward: updated branch '{}' to {}",
        branch, remote_commit_str
    );

    Ok(())
}

pub fn execute_push(args: PushArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let dft_dir = repo.dft_dir();

    let push_all = args.args.iter().any(|a| a == "--all");
    let force = args.args.iter().any(|a| a == "--force" || a == "-f");
    let positional: Vec<&str> = args
        .args
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !s.starts_with('-'))
        .collect();

    let remote_arg = positional.first().copied().unwrap_or("origin");
    let specified_branch = positional.get(1).copied();

    let (remote_name, remote_url) = resolve_remote_url(dft_dir, remote_arg)?;

    // Determine target branch/dimension and commit to push
    let head = repo
        .head()
        .map_err(|e| CliError::General(format!("Failed to read HEAD: {}", e)))?;

    let (branch_name, commit_id) = if let Some(spec) = specified_branch {
        validate_remote_ref_name(&format!("refs/heads/{}", spec))?;
        let head_branch = dft_dir.join("refs/heads").join(spec);
        let dim_ref = dft_dir.join("refs/dimensions").join(spec);
        let dim_head = if daft_dimension::validate_dimension_name(spec).is_ok() {
            Some(dft_dir.join("dimensions").join(spec).join("HEAD"))
        } else {
            None
        };
        if head_branch.is_file() {
            (
                spec.to_string(),
                validate_commit_hex(&fs::read_to_string(head_branch)?)?,
            )
        } else if dim_ref.is_file() {
            (
                spec.to_string(),
                validate_commit_hex(&fs::read_to_string(dim_ref)?)?,
            )
        } else if let Some(dh) = dim_head.filter(|p| p.is_file()) {
            let content = fs::read_to_string(dh)?.trim().to_string();
            let resolved = if let Some(sym) = content.strip_prefix("ref: ") {
                let sym_clean = sym.trim();
                validate_remote_ref_name(sym_clean)?;
                validate_commit_hex(&fs::read_to_string(dft_dir.join(sym_clean))?)?
            } else {
                validate_commit_hex(&content)?
            };
            (spec.to_string(), resolved)
        } else {
            match &head.target {
                daft_core::ReferenceTarget::Symbolic(target_ref) => {
                    validate_remote_ref_name(target_ref)?;
                    let branch_file = dft_dir.join(target_ref);
                    if !branch_file.exists() {
                        return Err(CliError::General(format!(
                            "Cannot push empty branch '{}' without commits",
                            spec
                        )));
                    }
                    let id = validate_commit_hex(&fs::read_to_string(&branch_file)?)?;
                    (spec.to_string(), id)
                }
                daft_core::ReferenceTarget::Direct(oid) => (spec.to_string(), oid.to_hex()),
            }
        }
    } else {
        let active_dim = fs::read_to_string(dft_dir.join("current_dimension"))
            .unwrap_or_else(|_| "mainline".to_string())
            .trim()
            .to_string();
        let active_dim_head = if active_dim != "mainline"
            && daft_dimension::validate_dimension_name(&active_dim).is_ok()
        {
            Some(dft_dir.join("dimensions").join(&active_dim).join("HEAD"))
        } else {
            None
        };
        if let Some(dh) = active_dim_head.filter(|p| p.is_file()) {
            let content = fs::read_to_string(dh)?.trim().to_string();
            let resolved = if let Some(sym) = content.strip_prefix("ref: ") {
                let sym_clean = sym.trim();
                validate_remote_ref_name(sym_clean)?;
                validate_commit_hex(&fs::read_to_string(dft_dir.join(sym_clean))?)?
            } else {
                validate_commit_hex(&content)?
            };
            (active_dim, resolved)
        } else {
            match &head.target {
                daft_core::ReferenceTarget::Symbolic(target_ref) => {
                    validate_remote_ref_name(target_ref)?;
                    let b = target_ref.trim_start_matches("refs/heads/");
                    let branch_file = dft_dir.join(target_ref);
                    if !branch_file.exists() {
                        return Err(CliError::General(format!(
                            "Cannot push empty branch '{}' without commits",
                            b
                        )));
                    }
                    let id = validate_commit_hex(&fs::read_to_string(&branch_file)?)?;
                    (b.to_string(), id)
                }
                daft_core::ReferenceTarget::Direct(oid) => ("main".to_string(), oid.to_hex()),
            }
        }
    };

    if is_http_url(&remote_url) {
        return execute_http_push(
            &repo,
            &remote_name,
            &remote_url,
            &branch_name,
            &commit_id,
            push_all,
        );
    }

    let remote_path = PathBuf::from(remote_url.trim_start_matches("file://"));
    let remote_dft_dir = if remote_path.join(".dft").is_dir() {
        remote_path.join(".dft")
    } else if remote_path.join("objects").is_dir() {
        remote_path.clone()
    } else {
        // Initialize remote as bare Draft repository (DraftMultiverse)
        fs::create_dir_all(remote_path.join("objects").join("tmp"))?;
        fs::create_dir_all(remote_path.join("refs").join("heads"))?;
        atomic_write_file(&remote_path.join("HEAD"), b"ref: refs/heads/main\n")?;
        remote_path.clone()
    };

    let display_url = strip_url_userinfo(&remote_url);
    println!("Deploying to DraftMultiverse at '{}'...", display_url);

    // Collect refs to push (single target branch, or all local branches if --all)
    let mut push_refs: BTreeMap<String, ObjectId> = BTreeMap::new();
    let primary_oid = ObjectId::from_hex(&commit_id)
        .map_err(|e| CliError::General(format!("Invalid commit OID: {}", e)))?;
    push_refs.insert(branch_name.clone(), primary_oid);

    if push_all {
        let heads_dir = dft_dir.join("refs/heads");
        if heads_dir.is_dir() {
            for entry in walkdir::WalkDir::new(&heads_dir)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if entry.file_type().is_file() {
                    if let Ok(rel) = entry.path().strip_prefix(&heads_dir) {
                        let bname = rel.to_string_lossy().replace('\\', "/");
                        if validate_remote_ref_name(&format!("refs/heads/{}", bname)).is_ok() {
                            if let Ok(raw_hex) = fs::read_to_string(entry.path()) {
                                if let Ok(oid) = ObjectId::from_hex(raw_hex.trim()) {
                                    push_refs.insert(bname, oid);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Fast-forward check on every remote ref unless --force
    if !force {
        let local_graph = StoreCommitGraph::new(repo.cas().as_ref());
        for (bname, local_oid) in &push_refs {
            let remote_branch_ref = remote_dft_dir.join("refs").join("heads").join(bname);
            if remote_branch_ref.is_file() {
                if let Ok(existing_raw) = fs::read_to_string(&remote_branch_ref) {
                    if let Ok(remote_oid) = ObjectId::from_hex(existing_raw.trim()) {
                        if remote_oid != *local_oid {
                            let is_ff = repo.cas().has_object(&remote_oid)
                                && is_ancestor(&local_graph, &remote_oid, local_oid)
                                    .unwrap_or(false);
                            if !is_ff {
                                return Err(CliError::General(format!(
                                    "Rejected non-fast-forward push to '{}' on remote '{}' (remote is at {}, local is at {}). Fetch/pull first or pass --force.",
                                    bname,
                                    remote_name,
                                    &remote_oid.to_hex()[..7],
                                    &local_oid.to_hex()[..7]
                                )));
                            }
                        }
                    }
                }
            }
        }
    }

    // Walk ONLY reachable objects from pushed refs and write them atomically to remote CAS
    let root_oids: Vec<ObjectId> = push_refs.values().copied().collect();
    let reachable_oids = collect_reachable_objects(&repo, &root_oids)?;
    let remote_obj_dir = remote_dft_dir.join("objects");
    let remote_cas = ObjectStore::init(&remote_obj_dir)?;

    let total_objects = reachable_oids.len();
    let mut copied_objects = 0usize;

    for oid in &reachable_oids {
        if !remote_cas.has_object(oid) {
            let raw = repo.cas().read_raw(oid)?;
            remote_cas.write_raw(&raw)?;
            copied_objects += 1;
        }
    }

    println!("Enumerating objects: {}, done.", total_objects);
    println!(
        "Writing objects: 100% ({}/{}), {} new transferred, done.",
        total_objects, total_objects, copied_objects
    );

    println!("To {}", display_url);
    for (bname, oid) in &push_refs {
        let oid_hex = oid.to_hex();
        let remote_branch_ref = remote_dft_dir.join("refs").join("heads").join(bname);
        atomic_write_file(&remote_branch_ref, format!("{}\n", oid_hex).as_bytes())?;

        let local_remote_ref = dft_dir
            .join("refs")
            .join("remotes")
            .join(&remote_name)
            .join(bname);
        atomic_write_file(&local_remote_ref, format!("{}\n", oid_hex).as_bytes())?;

        println!(" * [new branch]      {} -> {}", bname, bname);
    }
    println!(
        "Branch '{}' set up to track remote branch '{}' from '{}'.",
        branch_name, branch_name, remote_name
    );

    Ok(())
}

fn execute_http_push(
    repo: &Repository,
    remote_name: &str,
    remote_url: &str,
    branch_name: &str,
    commit_id: &str,
    push_all: bool,
) -> Result<(), CliError> {
    let dft_dir = repo.dft_dir();
    let base_url = normalize_repo_http_url(remote_url);
    let has_url = format!("{}/dft/has-objects", base_url);
    let push_url = format!("{}/dft/push-pack", base_url);
    let display_url = strip_url_userinfo(remote_url);

    println!("Deploying to Draft Server at '{}'...", display_url);

    // 1. Determine refs to push FIRST so we only walk reachable objects for these refs
    let mut refs = BTreeMap::new();
    let cur_dim = fs::read_to_string(dft_dir.join("current_dimension"))
        .unwrap_or_else(|_| "mainline".to_string())
        .trim()
        .to_string();
    let is_dimension_target = (cur_dim != "mainline" && cur_dim == branch_name)
        || (daft_dimension::validate_dimension_name(branch_name).is_ok()
            && dft_dir.join("dimensions").join(branch_name).is_dir())
        || dft_dir.join("refs/dimensions").join(branch_name).is_file();

    if is_dimension_target {
        let rname = format!("refs/dimensions/{}", branch_name);
        validate_remote_ref_name(&rname)?;
        refs.insert(rname, commit_id.to_string());
    } else {
        let rname = format!("refs/heads/{}", branch_name);
        validate_remote_ref_name(&rname)?;
        refs.insert(rname, commit_id.to_string());
    }

    if push_all {
        for prefix in ["refs/heads", "refs/tags", "refs/dimensions"] {
            if let Ok(list) = repo.refs().list_refs(prefix) {
                for r in list {
                    if validate_remote_ref_name(&r.name).is_ok() {
                        if let Ok(oid) = repo.refs().resolve(&r.name) {
                            refs.insert(r.name, oid.to_hex());
                        }
                    }
                }
            }
        }
        // Also collect isolated CoW dimensions under .dft/dimensions/<name>
        let dims_dir = dft_dir.join("dimensions");
        if dims_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(dims_dir) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        let dname = entry.file_name().to_string_lossy().to_string();
                        if dname == "mainline"
                            || daft_dimension::validate_dimension_name(&dname).is_err()
                        {
                            continue;
                        }
                        let mut resolved_hex: Option<String> = None;
                        if let Ok(h_raw) = fs::read_to_string(entry.path().join("HEAD")) {
                            let trimmed = h_raw.trim();
                            if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit())
                            {
                                resolved_hex = Some(trimmed.to_string());
                            } else if let Some(sym) = trimmed.strip_prefix("ref: ") {
                                if let Ok(oid) = repo.refs().resolve(sym.trim()) {
                                    resolved_hex = Some(oid.to_hex());
                                }
                            }
                        }
                        if resolved_hex.is_none() {
                            if let Ok(meta_str) = fs::read_to_string(entry.path().join("meta.json"))
                            {
                                if let Ok(val) =
                                    serde_json::from_str::<serde_json::Value>(&meta_str)
                                {
                                    if let Some(h) = val.get("head_commit").and_then(|v| v.as_str())
                                    {
                                        if validate_commit_hex(h).is_ok() {
                                            resolved_hex = Some(h.trim().to_string());
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(hex_val) = resolved_hex {
                            refs.insert(format!("refs/dimensions/{}", dname), hex_val);
                        }
                    }
                }
            }
        }
    }

    // 2. Walk ONLY objects reachable from the pushed ref(s) (never dump private/dangling CAS objects!)
    let mut root_oids = Vec::new();
    let mut root_seen = HashSet::new();
    for oid_hex in refs.values() {
        let oid = ObjectId::from_hex(oid_hex)
            .map_err(|e| CliError::General(format!("Invalid OID '{}': {}", oid_hex, e)))?;
        if root_seen.insert(oid) {
            root_oids.push(oid);
        }
    }
    let reachable_oids = collect_reachable_objects(repo, &root_oids)?;
    let total_objects = reachable_oids.len();
    let oid_hexes: Vec<String> = reachable_oids.iter().map(|o| o.to_hex()).collect();

    // 3. Fail fast on auth (401/403) or transport error from /dft/has-objects
    let has_resp: HasObjectsResponse = http_post_json(
        &has_url,
        &HasObjectsRequest { oids: oid_hexes },
        Some(dft_dir),
    )?;
    let missing_set: HashSet<String> = has_resp.missing.into_iter().collect();

    let mut objects = Vec::with_capacity(missing_set.len());
    for oid in &reachable_oids {
        let hex_id = oid.to_hex();
        if missing_set.contains(&hex_id) {
            let raw = repo.cas().read_raw(oid)?;
            objects.push(WireObject {
                oid: hex_id,
                object_type: raw.object_type.as_str().to_string(),
                data_hex: hex::encode(&raw.data),
            });
        }
    }

    // Collect territory & swarm agents metadata
    let claims: serde_json::Value =
        fs::read_to_string(dft_dir.join("territory").join("claims.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!({}));
    let fences: serde_json::Value =
        fs::read_to_string(dft_dir.join("territory").join("fences.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!([]));
    let territory = Some(serde_json::json!({
        "claims": claims,
        "fences": fences,
    }));

    let mut agents = Vec::new();
    let agents_dir = dft_dir.join("agents");
    if agents_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&agents_dir) {
            for e in entries.flatten() {
                if e.path().extension().is_some_and(|x| x == "json") {
                    if let Ok(s) = fs::read_to_string(e.path()) {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                            agents.push(v);
                        }
                    }
                }
            }
        }
    }

    let entanglements: Vec<serde_json::Value> =
        fs::read_to_string(dft_dir.join("entangle").join("rules.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

    let sig = daft_core::merge::get_signature();
    let transferred = objects.len();

    let resp: PushPackResponse = http_post_json(
        &push_url,
        &PushPackRequest {
            branch: branch_name.to_string(),
            commit_id: commit_id.to_string(),
            refs,
            objects,
            territory,
            agents,
            entanglements,
            pusher: Some(sig.name),
        },
        Some(dft_dir),
    )?;

    if !resp.ok {
        return Err(CliError::General(format!(
            "Remote rejected push: {}",
            resp.message
        )));
    }

    println!("Enumerating objects: {}, done.", total_objects);
    println!(
        "Writing objects: 100% ({}/{}), {} new transferred, done.",
        total_objects, total_objects, transferred
    );

    let local_remote_ref = dft_dir
        .join("refs/remotes")
        .join(remote_name)
        .join(branch_name);
    atomic_write_file(&local_remote_ref, format!("{}\n", commit_id).as_bytes())?;

    if let Some(ref cmp_url) = resp.compare_url {
        println!("remote:");
        println!(
            "remote: Create a Convergence / Pull Request for '{}' on DraftHub:",
            branch_name
        );
        println!("remote:   {}", cmp_url);
        println!("remote:");
    } else if let Some(ref web_url) = resp.web_url {
        println!("remote: View repository at {}", web_url);
    }

    println!("To {}", display_url);
    println!(" * [pushed]          {} -> {}", branch_name, branch_name);
    println!(
        "Branch '{}' set up to track remote branch '{}' from '{}'.",
        branch_name, branch_name, remote_name
    );

    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Default)]
struct BundleObject {
    oid: String,
    object_type: String,
    data_hex: String,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Default)]
struct BundleArchive {
    version: u32,
    head: String,
    refs: BTreeMap<String, String>,
    objects: Vec<BundleObject>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Default)]
pub struct GitMap {
    pub dft_to_git: BTreeMap<String, String>,
    pub git_to_dft: BTreeMap<String, String>,
    pub dimensions: BTreeMap<String, String>,
}

fn load_git_map(dft_dir: &Path) -> GitMap {
    let path = dft_dir.join("git_map");
    if path.exists() {
        fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    } else {
        GitMap::default()
    }
}

fn save_git_map(dft_dir: &Path, map: &GitMap) -> Result<(), CliError> {
    let path = dft_dir.join("git_map");
    let json = serde_json::to_string_pretty(map)
        .map_err(|e| CliError::General(format!("Failed to serialize git_map: {}", e)))?;
    atomic_write_file(&path, json.as_bytes())?;
    Ok(())
}

pub fn execute_bundle(args: BundleArgs) -> Result<(), CliError> {
    let action = args.args.first().map(|s| s.as_str()).unwrap_or("create");
    let target = args
        .args
        .get(1)
        .map(|s| s.as_str())
        .unwrap_or("repository.bundle");

    match action {
        "create" => {
            let cwd = env::current_dir()?;
            let repo = Repository::discover(&cwd)?;
            let dft_dir = repo.dft_dir();

            let mut archive = BundleArchive {
                version: 1,
                head: fs::read_to_string(dft_dir.join("HEAD"))
                    .map(|h| h.trim().to_string())
                    .unwrap_or_else(|_| "ref: refs/heads/main".to_string()),
                refs: BTreeMap::new(),
                objects: Vec::new(),
            };

            let mut root_oids = Vec::new();
            let mut root_seen = HashSet::new();

            for prefix in ["refs/heads", "refs/tags", "refs/dimensions"] {
                if let Ok(ref_list) = repo.refs().list_refs(prefix) {
                    for r in ref_list {
                        if validate_remote_ref_name(&r.name).is_ok() {
                            if let Ok(oid) = repo.refs().resolve(&r.name) {
                                archive.refs.insert(r.name, oid.to_hex());
                                if root_seen.insert(oid) {
                                    root_oids.push(oid);
                                }
                            }
                        }
                    }
                }
            }

            if let Ok(head_oid) = daft_core::refs::peel_reference(dft_dir, "HEAD") {
                if root_seen.insert(head_oid) {
                    root_oids.push(head_oid);
                }
            }

            let reachable_oids = collect_reachable_objects(&repo, &root_oids)?;
            for oid in reachable_oids {
                let raw = repo.cas().read_raw(&oid)?;
                archive.objects.push(BundleObject {
                    oid: oid.to_hex(),
                    object_type: raw.object_type.as_str().to_string(),
                    data_hex: hex::encode(&raw.data),
                });
            }

            let serialized = serde_json::to_string_pretty(&archive)
                .map_err(|e| CliError::General(format!("Failed to serialize bundle: {}", e)))?;
            let payload = format!("DAFT-BUNDLE-V1\n{}", serialized);
            atomic_write_file(Path::new(target), payload.as_bytes())?;
            println!(
                "Created bundle '{}' ({} objects, {} refs)",
                target,
                archive.objects.len(),
                archive.refs.len()
            );
        }
        "verify" => {
            let path = Path::new(target);
            if !path.exists() || !path.is_file() {
                return Err(CliError::General(format!(
                    "Bundle '{}' does not exist",
                    target
                )));
            }
            let content = fs::read_to_string(path)?;
            if !content.starts_with("DAFT-BUNDLE-V1\n") {
                return Err(CliError::General(format!(
                    "Bundle '{}' has invalid header",
                    target
                )));
            }
            let body = &content["DAFT-BUNDLE-V1\n".len()..];
            if body.trim().is_empty() {
                return Err(CliError::General(format!(
                    "Bundle '{}' has empty payload",
                    target
                )));
            }
            let archive: BundleArchive = serde_json::from_str(body)
                .map_err(|e| CliError::General(format!("Corrupt bundle payload: {}", e)))?;
            for (ref_name, commit_hex) in &archive.refs {
                validate_remote_ref_name(ref_name)?;
                validate_commit_hex(commit_hex)?;
            }
            for obj in &archive.objects {
                let bytes = hex::decode(&obj.data_hex).map_err(|e| {
                    CliError::General(format!("Invalid object hex in bundle: {}", e))
                })?;
                let obj_type = ObjectType::parse(&obj.object_type)
                    .map_err(|e| CliError::General(e.to_string()))?;
                let raw = RawObject::new(obj_type, bytes);
                if raw.compute_id().to_hex() != obj.oid {
                    return Err(CliError::General(format!(
                        "Object hash mismatch in bundle for {}",
                        obj.oid
                    )));
                }
            }
            println!("Bundle '{}' is valid", target);
        }
        "unbundle" | "extract" => {
            let cwd = env::current_dir()?;
            let repo = Repository::discover(&cwd)?;
            let content = fs::read_to_string(target)?;
            let body = content
                .strip_prefix("DAFT-BUNDLE-V1\n")
                .ok_or_else(|| CliError::General("Invalid bundle header".into()))?;
            let archive: BundleArchive = serde_json::from_str(body)
                .map_err(|e| CliError::General(format!("Corrupt bundle payload: {}", e)))?;

            // Validate ALL refs and object hashes BEFORE mutating repository
            let mut validated_refs = Vec::with_capacity(archive.refs.len());
            for (ref_name, commit_hex) in &archive.refs {
                validate_remote_ref_name(ref_name)?;
                let clean_hex = validate_commit_hex(commit_hex)?;
                validated_refs.push((ref_name.as_str(), clean_hex));
            }

            let mut decoded_objects = Vec::with_capacity(archive.objects.len());
            for obj in &archive.objects {
                let bytes = hex::decode(&obj.data_hex)
                    .map_err(|e| CliError::General(format!("Invalid hex: {}", e)))?;
                let obj_type = ObjectType::parse(&obj.object_type)
                    .map_err(|e| CliError::General(e.to_string()))?;
                let raw = RawObject::new(obj_type, bytes);
                if raw.compute_id().to_hex() != obj.oid {
                    return Err(CliError::General(format!(
                        "Object hash mismatch in bundle for {}",
                        obj.oid
                    )));
                }
                decoded_objects.push(raw);
            }

            let mut restored_objects = 0;
            for raw in &decoded_objects {
                repo.cas().write_raw(raw)?;
                restored_objects += 1;
            }

            let dft_dir = repo.dft_dir();
            for (ref_name, clean_hex) in &validated_refs {
                let ref_path = dft_dir.join(ref_name);
                atomic_write_file(&ref_path, format!("{}\n", clean_hex).as_bytes())?;
            }

            println!(
                "Unbundled {} objects and {} refs from '{}'",
                restored_objects,
                validated_refs.len(),
                target
            );
        }
        "list-heads" => {
            let content = fs::read_to_string(target)?;
            if let Some(body) = content.strip_prefix("DAFT-BUNDLE-V1\n") {
                if let Ok(archive) = serde_json::from_str::<BundleArchive>(body) {
                    for (ref_name, oid) in &archive.refs {
                        println!("{} {}", oid, ref_name);
                    }
                }
            }
        }
        other => {
            return Err(CliError::General(format!(
                "Unknown bundle action '{}'. Supported: create, verify, unbundle, list-heads",
                other
            )));
        }
    }
    Ok(())
}

pub fn execute_export(args: ExportArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = std::sync::Arc::new(Repository::discover(&cwd)?);
    let dim = args.dimension.as_deref().unwrap_or("mainline");

    let dim_repo =
        daft_dimension::DimensionRepository::for_dimension(std::sync::Arc::clone(&repo), dim)
            .map_err(|e| CliError::General(e.to_string()))?;

    let mut git_map = load_git_map(repo.dft_dir());

    if let Ok(oids) = repo.cas().list_objects() {
        for oid in oids {
            let dft_hex = oid.to_hex();
            let git_hex = dft_hex[..40].to_string();
            git_map.dft_to_git.insert(dft_hex.clone(), git_hex.clone());
            git_map.git_to_dft.insert(git_hex, dft_hex);
        }
    }

    if let Some(head_oid) = dim_repo.head_commit() {
        let dft_hex = head_oid.to_hex();
        let git_hex = git_map
            .dft_to_git
            .get(&dft_hex)
            .cloned()
            .unwrap_or_else(|| dft_hex[..40].to_string());
        git_map.dimensions.insert(dim.to_string(), git_hex);

        if let Some(ref target_dir_str) = args.target {
            let target_dir = PathBuf::from(target_dir_str);
            fs::create_dir_all(&target_dir)?;
            if let Ok(raw) = repo.cas().read_raw(&head_oid) {
                if let Ok(commit) = Commit::deserialize(&raw.data) {
                    let mut tmp_idx = daft_core::Index::new();
                    let _ = daft_core::merge::checkout_tree(
                        repo.cas().as_ref(),
                        &commit.tree,
                        &target_dir,
                        &mut tmp_idx,
                    );
                }
            }
        }
    }

    save_git_map(repo.dft_dir(), &git_map)?;
    println!("Exported dimension '{}' to {} format.", dim, args.format);
    Ok(())
}

pub fn execute_import(args: ImportArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let mut git_map = load_git_map(repo.dft_dir());

    let source_dir = args
        .path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.clone());

    if source_dir.exists() && source_dir.is_dir() {
        let mut files = BTreeMap::new();
        let ignore = daft_core::worktree::DaftIgnore::load_from_workdir(&source_dir);
        for entry in walkdir::WalkDir::new(&source_dir)
            .into_iter()
            .filter_entry(|e| !ignore.should_prune_entry(e, &source_dir))
            .flatten()
        {
            if entry.file_type().is_file() {
                if let Ok(rel) = entry.path().strip_prefix(&source_dir) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    if !rel_str.is_empty() && !ignore.is_ignored(&rel_str, false) {
                        let meta = entry
                            .metadata()
                            .map_err(|e| CliError::General(e.to_string()))?;
                        if meta.len() > MAX_IMPORT_FILE_BYTES {
                            return Err(CliError::General(format!(
                                "File '{}' ({} bytes) exceeds maximum import file size of {} bytes",
                                rel_str,
                                meta.len(),
                                MAX_IMPORT_FILE_BYTES
                            )));
                        }
                        if let Ok(bytes) = fs::read(entry.path()) {
                            if let Ok(blob_oid) = repo.cas().write_blob(&bytes) {
                                let dft_hex = blob_oid.to_hex();
                                let git_hex = dft_hex[..40].to_string();
                                git_map.dft_to_git.insert(dft_hex.clone(), git_hex.clone());
                                git_map.git_to_dft.insert(git_hex, dft_hex);
                                files.insert(
                                    rel_str,
                                    (daft_core::object::FileMode::REGULAR, blob_oid),
                                );
                            }
                        }
                    }
                }
            }
        }

        if !files.is_empty() && source_dir != cwd {
            if let Ok(tree_oid) =
                daft_core::merge::build_hierarchical_tree(repo.cas().as_ref(), &files)
            {
                let sig = daft_core::merge::get_signature();
                let parents = repo
                    .head()
                    .ok()
                    .and_then(|h| match h.target {
                        daft_core::ReferenceTarget::Direct(oid) => Some(vec![oid]),
                        daft_core::ReferenceTarget::Symbolic(sym) => {
                            repo.refs().resolve(&sym).ok().map(|oid| vec![oid])
                        }
                    })
                    .unwrap_or_default();
                let commit = Commit::new(
                    tree_oid,
                    parents,
                    sig.clone(),
                    sig,
                    format!("Imported from {} repository", args.format),
                );
                let raw = RawObject::new(ObjectType::Commit, commit.serialize());
                if let Ok(commit_oid) = repo.cas().write_raw(&raw) {
                    let dft_hex = commit_oid.to_hex();
                    let git_hex = dft_hex[..40].to_string();
                    git_map.dft_to_git.insert(dft_hex.clone(), git_hex.clone());
                    git_map.git_to_dft.insert(git_hex, dft_hex.clone());
                    let main_ref = repo.dft_dir().join("refs/heads/main");
                    let _ = atomic_write_file(&main_ref, format!("{}\n", dft_hex).as_bytes());
                }
            }
        }
    }

    save_git_map(repo.dft_dir(), &git_map)?;
    println!("Imported repository from {} format.", args.format);
    Ok(())
}

pub fn execute_compat(args: CompatArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let mut git_map = load_git_map(repo.dft_dir());

    if let Ok(oids) = repo.cas().list_objects() {
        for oid in oids {
            let dft_hex = oid.to_hex();
            if !git_map.dft_to_git.contains_key(&dft_hex) {
                let git_hex = dft_hex[..40].to_string();
                git_map.dft_to_git.insert(dft_hex.clone(), git_hex.clone());
                git_map.git_to_dft.insert(git_hex, dft_hex);
            }
        }
    }
    save_git_map(repo.dft_dir(), &git_map)?;

    if let Some(sub) = args.args.first().map(|s| s.as_str()) {
        if sub == "lookup" {
            if let Some(hash) = args.args.get(1) {
                if let Some(mapped) = git_map
                    .dft_to_git
                    .get(hash)
                    .or_else(|| git_map.git_to_dft.get(hash))
                {
                    println!("{} -> {}", hash, mapped);
                    return Ok(());
                }
            }
        }
    }

    println!("Compatibility bridge '{}' operational.", args.bridge);
    Ok(())
}
