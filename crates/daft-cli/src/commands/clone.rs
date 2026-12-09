use crate::cli::CloneArgs;
use crate::commands::http_wire::{
    extract_repo_name, http_post_json, is_http_url, normalize_repo_http_url, FetchPackRequest,
    FetchPackResponse,
};
use crate::commands::layer2::remote::{
    atomic_write_file, strip_url_userinfo, validate_commit_hex, validate_remote_ref_name,
};
use crate::error::CliError;
use daft_core::cas::{ObjectId, ObjectType, RawObject};
use daft_core::checkout::CheckoutEngine;
use daft_core::init::{init, InitOptions};
use daft_core::object::Commit;
use daft_core::Repository;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn ensure_clone_target_available(target: &Path) -> Result<bool, CliError> {
    if target.exists() {
        if !target.is_dir() {
            return Err(CliError::General(format!(
                "Destination path '{}' already exists and is not a directory.",
                target.display()
            )));
        }
        if fs::read_dir(target)?.next().is_some() {
            return Err(CliError::General(format!(
                "Destination path '{}' already exists and is not an empty directory.",
                target.display()
            )));
        }
        return Ok(false);
    }
    Ok(true)
}

fn validate_derived_target_name(name: &str) -> Result<(), CliError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains(':')
    {
        return Err(CliError::General(format!(
            "Unsafe target directory name '{}' derived from repository URL/path; specify an explicit destination directory.",
            name
        )));
    }
    daft_core::validate_safe_identifier(name)
        .map_err(|e| CliError::General(format!("Unsafe target directory name '{}': {}", name, e)))
}

pub fn execute(args: CloneArgs) -> Result<(), CliError> {
    if is_http_url(&args.repository) {
        return execute_http_clone(args);
    }

    let source = PathBuf::from(&args.repository);
    let target = match args.directory {
        Some(dir) => dir,
        None => {
            let name = source
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "cloned_repo".to_string());
            validate_derived_target_name(&name)?;
            env::current_dir()?.join(name)
        }
    };

    let created_target = ensure_clone_target_available(&target)?;
    let source_repo = Repository::discover(&source)?;
    fs::create_dir_all(&target)?;

    let res: Result<(), CliError> = (|| {
        let target_dft = target.join(".dft");
        copy_dir_recursive(source_repo.dft_dir(), &target_dft)?;

        let cloned_repo = Repository::open(&target_dft)?;
        let engine = CheckoutEngine::new(&cloned_repo);
        let _ = engine.checkout_commit("HEAD");
        Ok(())
    })();

    if let Err(e) = res {
        if created_target {
            let _ = fs::remove_dir_all(&target);
        }
        return Err(e);
    }

    println!("Cloned into '{}'...", target.display());
    Ok(())
}

fn execute_http_clone(args: CloneArgs) -> Result<(), CliError> {
    let target = match args.directory {
        Some(dir) => dir,
        None => {
            let repo_name = extract_repo_name(&args.repository);
            validate_derived_target_name(&repo_name)?;
            env::current_dir()?.join(&repo_name)
        }
    };

    let created_target = ensure_clone_target_available(&target)?;

    println!("Cloning into '{}'...", target.display());
    let base_url = normalize_repo_http_url(&args.repository);
    let fetch_url = format!("{}/dft/fetch-pack", base_url);

    let pack: FetchPackResponse = http_post_json(
        &fetch_url,
        &FetchPackRequest {
            have: Vec::new(),
            wants: Vec::new(),
        },
        None,
    )?;

    // Validate remote metadata BEFORE creating target directory or writing any files
    let default_branch = if pack.default_branch.trim().is_empty() {
        "main".to_string()
    } else {
        pack.default_branch.trim().to_string()
    };
    validate_remote_ref_name(&format!("refs/heads/{}", default_branch))?;

    let mut validated_refs: Vec<(String, String)> = Vec::with_capacity(pack.refs.len());
    for (ref_name, commit_hex) in &pack.refs {
        validate_remote_ref_name(ref_name)?;
        let clean_hex = validate_commit_hex(commit_hex)?;
        validated_refs.push((ref_name.clone(), clean_hex));
    }

    for agent in &pack.agents {
        if let Some(id) = agent
            .get("id")
            .or_else(|| agent.get("name"))
            .and_then(|v| v.as_str())
        {
            daft_core::validate_safe_identifier(id).map_err(|e| {
                CliError::General(format!("Invalid agent id '{}' in remote pack: {}", id, e))
            })?;
        }
    }

    fs::create_dir_all(&target)?;

    let res = populate_http_clone(
        &target,
        &args.repository,
        &default_branch,
        &validated_refs,
        pack,
    );
    if let Err(e) = res {
        if created_target {
            let _ = fs::remove_dir_all(&target);
        }
        return Err(e);
    }

    Ok(())
}

fn populate_http_clone(
    target: &Path,
    raw_repo_url: &str,
    default_branch: &str,
    validated_refs: &[(String, String)],
    pack: FetchPackResponse,
) -> Result<(), CliError> {
    let cloned_repo = init(
        target,
        &InitOptions {
            bare: false,
            initial_branch: default_branch.to_string(),
            reinit: false,
        },
    )?;
    let dft_dir = cloned_repo.dft_dir();

    // Save remote 'origin' WITHOUT embedded userinfo credentials
    let safe_remote_url = strip_url_userinfo(raw_repo_url);
    let mut remotes = HashMap::new();
    remotes.insert("origin".to_string(), safe_remote_url);
    let remotes_json = serde_json::to_string_pretty(&remotes)
        .map_err(|e| CliError::General(format!("Failed to serialize remotes: {}", e)))?;
    atomic_write_file(&dft_dir.join("remotes.json"), remotes_json.as_bytes())?;

    // Write verified CAS objects
    let total_objs = pack.objects.len();
    for obj in &pack.objects {
        let bytes = hex::decode(&obj.data_hex)
            .map_err(|e| CliError::General(format!("Invalid object payload hex: {}", e)))?;
        let obj_type =
            ObjectType::parse(&obj.object_type).map_err(|e| CliError::General(e.to_string()))?;
        let raw = RawObject::new(obj_type, bytes);
        if raw.compute_id().to_hex() != obj.oid {
            return Err(CliError::General(format!(
                "CAS integrity mismatch for object {}",
                obj.oid
            )));
        }
        cloned_repo.cas().write_raw(&raw)?;
    }

    // Write remote & local refs (already strictly validated above)
    let remotes_origin_dir = dft_dir.join("refs/remotes/origin");
    fs::create_dir_all(&remotes_origin_dir)?;

    let mut chosen_branch = default_branch.to_string();
    let mut chosen_commit: Option<String> = None;

    for (ref_name, clean_hex) in validated_refs {
        if let Some(branch) = ref_name.strip_prefix("refs/heads/") {
            let remote_ref_path = remotes_origin_dir.join(branch);
            atomic_write_file(&remote_ref_path, format!("{}\n", clean_hex).as_bytes())?;
            if branch == default_branch || chosen_commit.is_none() {
                chosen_branch = branch.to_string();
                chosen_commit = Some(clean_hex.clone());
            }
        } else if ref_name.starts_with("refs/tags/") || ref_name.starts_with("refs/dimensions/") {
            let local_ref_path = dft_dir.join(ref_name);
            atomic_write_file(&local_ref_path, format!("{}\n", clean_hex).as_bytes())?;
        }
    }

    if let Some(ref commit_hex) = chosen_commit {
        validate_remote_ref_name(&format!("refs/heads/{}", chosen_branch))?;
        let head_branch_path = dft_dir.join("refs/heads").join(&chosen_branch);
        atomic_write_file(&head_branch_path, format!("{}\n", commit_hex).as_bytes())?;
        atomic_write_file(
            &dft_dir.join("HEAD"),
            format!("ref: refs/heads/{}\n", chosen_branch).as_bytes(),
        )?;

        if let Ok(commit_oid) = ObjectId::from_hex(commit_hex) {
            if let Ok(raw) = cloned_repo.cas().read_raw(&commit_oid) {
                if let Ok(commit) = Commit::deserialize(&raw.data) {
                    let mut index = cloned_repo.index()?;
                    daft_core::merge::checkout_tree(
                        cloned_repo.cas().as_ref(),
                        &commit.tree,
                        target,
                        &mut index,
                    )?;
                    index.write_to(&cloned_repo.index_path())?;
                }
            }
        }
        println!(
            "remote: Enumerating objects: {}, done.\nReceiving objects: 100% ({}/{}), done.\nBranch '{}' set up to track 'origin/{}'.",
            total_objs, total_objs, total_objs, chosen_branch, chosen_branch
        );
    } else {
        println!("warning: You appear to have cloned an empty Draft repository.");
    }

    if let Some(territory) = pack.territory {
        let terr_dir = dft_dir.join("territory");
        let _ = fs::create_dir_all(&terr_dir);
        if let Some(claims) = territory.get("claims") {
            if let Ok(s) = serde_json::to_string_pretty(claims) {
                let _ = atomic_write_file(&terr_dir.join("claims.json"), s.as_bytes());
            }
        }
        if let Some(fences) = territory.get("fences") {
            if let Ok(s) = serde_json::to_string_pretty(fences) {
                let _ = atomic_write_file(&terr_dir.join("fences.json"), s.as_bytes());
            }
        }
    }

    if !pack.agents.is_empty() {
        let agents_dir = dft_dir.join("agents");
        fs::create_dir_all(&agents_dir)?;
        for agent in &pack.agents {
            if let Some(id) = agent
                .get("id")
                .or_else(|| agent.get("name"))
                .and_then(|v| v.as_str())
            {
                daft_core::validate_safe_identifier(id)?;
                if let Ok(s) = serde_json::to_string_pretty(agent) {
                    atomic_write_file(&agents_dir.join(format!("{}.json", id)), s.as_bytes())?;
                }
            }
        }
    }

    if !pack.entanglements.is_empty() {
        let ent_dir = dft_dir.join("entangle");
        let _ = fs::create_dir_all(&ent_dir);
        if let Ok(s) = serde_json::to_string_pretty(&pack.entanglements) {
            let _ = atomic_write_file(&ent_dir.join("rules.json"), s.as_bytes());
        }
    }

    // Materialize remote Parallel Dimensions as isolated CoW workspaces with exact commit trees
    let repo_arc = std::sync::Arc::new(cloned_repo);
    let dim_mgr = daft_dimension::DimensionManager::new(std::sync::Arc::clone(&repo_arc));
    let _ = dim_mgr.init();
    let mut synced_dims = 0usize;
    for (ref_name, clean_hex) in validated_refs {
        if let Some(dim_name) = ref_name.strip_prefix("refs/dimensions/") {
            if dim_name != "mainline"
                && dim_name != chosen_branch
                && daft_dimension::validate_dimension_name(dim_name).is_ok()
                && dim_mgr
                    .create_dimension(dim_name, Some(clean_hex), Some("remote-sync"))
                    .is_ok()
            {
                if let Ok(d_oid) = ObjectId::from_hex(clean_hex) {
                    if let Ok(raw) = repo_arc.cas().read_raw(&d_oid) {
                        if let Ok(d_commit) = Commit::deserialize(&raw.data) {
                            let dim_dir = dim_mgr.dimensions_dir().join(dim_name);
                            let ws_dir = dim_dir.join("workspace");
                            let _ = fs::remove_dir_all(&ws_dir);
                            let _ = fs::create_dir_all(&ws_dir);
                            let mut dim_idx = daft_core::Index::new();
                            let _ = daft_core::merge::checkout_tree(
                                repo_arc.cas().as_ref(),
                                &d_commit.tree,
                                &ws_dir,
                                &mut dim_idx,
                            );
                            let _ = dim_idx.write_to(&dim_dir.join("index"));
                        }
                    }
                }
                synced_dims += 1;
            }
        }
    }
    if synced_dims > 0 {
        println!(
            "Materialized {} parallel dimension workspace(s) via CoW.",
            synced_dims
        );
    }

    Ok(())
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    let cow_strategy = daft_dimension::cow::detect_best_strategy(dst);
    daft_dimension::cow::CowEngine::clone_dir(src, dst, cow_strategy)
}
