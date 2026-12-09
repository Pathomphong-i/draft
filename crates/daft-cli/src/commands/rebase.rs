use crate::cli::RebaseArgs;
use crate::error::CliError;
use daft_core::checkout::CheckoutEngine;
use daft_core::history::rebase;
use daft_core::Repository;
use std::env;

pub fn execute(args: RebaseArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;

    if let Some(ref branch) = args.branch {
        let engine = CheckoutEngine::new(&repo);
        engine.switch_branch(branch, false)?;
    }

    rebase(&repo, &args.upstream)?;
    println!("Successfully rebased and updated branch.");
    Ok(())
}
