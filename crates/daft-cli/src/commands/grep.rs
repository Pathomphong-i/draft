use crate::cli::GrepArgs;
use crate::error::CliError;
use daft_core::history::grep;
use daft_core::Repository;
use std::env;

fn matches_pathspecs(path: &str, specs: &[String]) -> bool {
    if specs.is_empty() {
        return true;
    }
    let norm_path = path.trim_start_matches("./").replace('\\', "/");
    for spec in specs {
        if spec.is_empty() || spec == "." {
            return true;
        }
        if norm_path == *spec || norm_path.starts_with(&format!("{}/", spec)) {
            return true;
        }
    }
    false
}

pub fn execute(args: GrepArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;

    let norm_specs: Vec<String> = args
        .pathspecs
        .iter()
        .map(|p| {
            p.to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches("./")
                .trim_end_matches('/')
                .to_string()
        })
        .collect();

    let matches = grep(&repo, &args.pattern, None, args.ignore_case, false)?;

    for m in matches {
        if !matches_pathspecs(&m.path, &norm_specs) {
            continue;
        }
        if args.line_number {
            println!("{}:{}:{}", m.path, m.line_number, m.line);
        } else {
            println!("{}:{}", m.path, m.line);
        }
    }

    Ok(())
}
