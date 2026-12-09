use crate::cli::BlameArgs;
use crate::error::CliError;
use chrono::DateTime;
use daft_core::history::blame_file;
use daft_core::Repository;
use std::env;

fn parse_line_range(spec: &str) -> Result<(usize, usize), CliError> {
    let (start_str, end_str) = spec.split_once(',').ok_or_else(|| {
        CliError::General(format!(
            "Invalid -L line range '{}': expected <start>,<end> or <start>,+<count>",
            spec
        ))
    })?;
    let start: usize = start_str.trim().parse().map_err(|_| {
        CliError::General(format!("Invalid start line '{}' in -L range", start_str))
    })?;
    if start == 0 {
        return Err(CliError::General(
            "Line numbers in -L range are 1-based and must be >= 1".into(),
        ));
    }

    let end_trimmed = end_str.trim();
    let end: usize = if let Some(delta_str) = end_trimmed.strip_prefix('+') {
        let count: usize = delta_str.parse().map_err(|_| {
            CliError::General(format!("Invalid line count '{}' in -L range", end_trimmed))
        })?;
        if count == 0 {
            return Err(CliError::General(
                "Line count in -L range must be >= 1".into(),
            ));
        }
        start.saturating_add(count - 1)
    } else {
        end_trimmed.parse().map_err(|_| {
            CliError::General(format!("Invalid end line '{}' in -L range", end_trimmed))
        })?
    };

    if end < start {
        return Err(CliError::General(format!(
            "Invalid -L line range '{}': end ({}) < start ({})",
            spec, end, start
        )));
    }
    Ok((start, end))
}

pub fn execute(args: BlameArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;

    let range = match &args.line_range {
        Some(spec) => Some(parse_line_range(spec)?),
        None => None,
    };

    let blame_lines = blame_file(&repo, &args.file, None)?;

    for line in blame_lines {
        if let Some((start, end)) = range {
            if line.line_number < start || line.line_number > end {
                continue;
            }
        }
        let short_hash = &line.commit_id.to_hex()[..8];
        let date_str = DateTime::from_timestamp(line.author.time, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default();
        let content_trimmed = line.content.trim_end_matches('\n');
        println!(
            "{} ({} {}) {}",
            short_hash, line.author.name, date_str, content_trimmed
        );
    }

    Ok(())
}
