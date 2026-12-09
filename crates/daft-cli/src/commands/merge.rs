use crate::cli::MergeArgs;
use crate::error::CliError;
use daft_core::cas::{ObjectType, RawObject};
use daft_core::graph::{is_ancestor, StoreCommitGraph};
use daft_core::merge::{checkout_tree, get_signature, merge_abort, merge_commits, MergeOutcome};
use daft_core::object::Commit;
use daft_core::refs::ReferenceTarget;
use daft_core::worktree::resolve_commit;
use daft_core::Repository;
use std::env;

pub fn execute(args: MergeArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;

    if args.abort {
        merge_abort(&repo)?;
        return Ok(());
    }

    let target_name = match &args.target {
        Some(t) => t.as_str(),
        None => {
            return Err(CliError::General(
                "No commit or branch specified to merge".into(),
            ))
        }
    };

    let strategy = args.strategy.to_ascii_lowercase();
    if !matches!(strategy.as_str(), "recursive" | "ours" | "theirs") {
        return Err(CliError::General(format!(
            "Unknown merge strategy '{}'. Supported strategies: recursive, ours, theirs",
            args.strategy
        )));
    }

    let target_oid = resolve_commit(&repo, target_name)?;

    if strategy == "ours" || strategy == "theirs" {
        let head_ref = repo.head()?;
        let ours_oid = match &head_ref.target {
            ReferenceTarget::Direct(oid) => *oid,
            ReferenceTarget::Symbolic(sym) => repo.refs().resolve(sym)?,
        };

        let graph = StoreCommitGraph::new(repo.cas().as_ref());
        if ours_oid == target_oid
            || is_ancestor(&graph, &target_oid, &ours_oid)
                .map_err(|e| CliError::General(e.to_string()))?
        {
            println!("Already up to date.");
            return Ok(());
        }

        if strategy == "theirs"
            && is_ancestor(&graph, &ours_oid, &target_oid)
                .map_err(|e| CliError::General(e.to_string()))?
        {
            // Fast-forward cleanly to theirs
            let outcome = merge_commits(&repo, target_name, &target_oid, args.message.as_deref())?;
            if let MergeOutcome::FastForward { new_head } = outcome {
                println!("Updating {}... Fast-forward", &new_head.to_hex()[..7]);
            }
            return Ok(());
        }

        let ours_commit = Commit::deserialize(&repo.cas().read_raw(&ours_oid)?.data)?;
        let theirs_commit = Commit::deserialize(&repo.cas().read_raw(&target_oid)?.data)?;
        let chosen_tree = if strategy == "ours" {
            ours_commit.tree
        } else {
            theirs_commit.tree
        };

        if strategy == "theirs" {
            if let Some(workdir) = repo.workdir() {
                let mut index = repo.index()?;
                checkout_tree(repo.cas().as_ref(), &chosen_tree, workdir, &mut index)?;
                index.write_to(&repo.index_path())?;
            }
        }

        let sig = get_signature();
        let msg = args
            .message
            .clone()
            .unwrap_or_else(|| format!("Merge '{}' using '{}' strategy", target_name, strategy));
        let merge_commit = Commit::new(
            chosen_tree,
            vec![ours_oid, target_oid],
            sig.clone(),
            sig,
            &msg,
        );
        let raw = RawObject::new(ObjectType::Commit, merge_commit.serialize());
        let commit_oid = repo.cas().write_raw(&raw)?;

        match &head_ref.target {
            ReferenceTarget::Symbolic(sym) => {
                repo.refs()
                    .write_ref(sym, &ReferenceTarget::Direct(commit_oid), None, None)?;
            }
            ReferenceTarget::Direct(_) => {
                repo.set_head(&ReferenceTarget::Direct(commit_oid))?;
            }
        }

        println!("Merge made by the '{}' strategy.", strategy);
        println!("Created commit {}", &commit_oid.to_hex()[..7]);
        return Ok(());
    }

    let outcome = merge_commits(&repo, target_name, &target_oid, args.message.as_deref())?;

    match outcome {
        MergeOutcome::AlreadyUpToDate => {
            println!("Already up to date.");
        }
        MergeOutcome::FastForward { new_head } => {
            println!("Updating {}... Fast-forward", &new_head.to_hex()[..7]);
        }
        MergeOutcome::Clean { commit_oid } => {
            println!("Merge made by the 'recursive' strategy.");
            println!("Created commit {}", &commit_oid.to_hex()[..7]);
        }
        MergeOutcome::Conflict { conflicting_files } => {
            for cf in &conflicting_files {
                println!("CONFLICT (content): Merge conflict in {}", cf);
            }
            return Err(CliError::MergeConflict);
        }
    }

    Ok(())
}
