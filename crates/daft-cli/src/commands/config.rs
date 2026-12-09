use crate::cli::ConfigArgs;
use crate::error::CliError;
use daft_core::Repository;
use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;
use tempfile::NamedTempFile;

fn split_config_key(key: &str) -> Result<Vec<&str>, CliError> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.is_empty() || parts.iter().any(|p| p.trim().is_empty()) {
        return Err(CliError::General(format!("Invalid config key '{}'", key)));
    }
    Ok(parts)
}

fn write_config_atomic(config_path: &Path, doc: &toml::Table) -> Result<(), CliError> {
    let serialized = toml::to_string_pretty(doc)
        .map_err(|e| CliError::General(format!("Failed to serialize dft.toml: {}", e)))?;
    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(serialized.as_bytes())?;
    tmp.flush()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }

    tmp.as_file().sync_all()?;
    tmp.persist(config_path)
        .map_err(|e| CliError::Io(e.error))?;
    Ok(())
}

pub fn execute(args: ConfigArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = Repository::discover(&cwd)?;
    let config_path = repo.dft_dir().join("dft.toml");

    let content = if config_path.exists() {
        fs::read_to_string(&config_path)?
    } else {
        String::new()
    };

    let mut doc: toml::Table = if content.trim().is_empty() {
        toml::Table::new()
    } else {
        content.parse().map_err(|e| {
            CliError::General(format!(
                "Failed to parse config file '{}': {}",
                config_path.display(),
                e
            ))
        })?
    };

    if let Some(pair) = &args.set {
        if pair.len() >= 2 {
            let key = &pair[0];
            let val = &pair[1];
            let parts = split_config_key(key)?;
            let mut current = &mut doc;
            for seg in &parts[..parts.len() - 1] {
                let entry = current
                    .entry((*seg).to_string())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                current = entry.as_table_mut().ok_or_else(|| {
                    CliError::General(format!(
                        "Config key segment '{}' in '{}' is not a table",
                        seg, key
                    ))
                })?;
            }
            let leaf = parts[parts.len() - 1];
            current.insert(leaf.to_string(), toml::Value::String(val.clone()));
            write_config_atomic(&config_path, &doc)?;
            return Ok(());
        }
    }

    if let Some(key) = &args.get {
        let parts = split_config_key(key)?;
        let mut current = &doc;
        for seg in &parts[..parts.len() - 1] {
            match current.get(*seg).and_then(|v| v.as_table()) {
                Some(t) => current = t,
                None => return Err(CliError::General(format!("Key '{}' not found", key))),
            }
        }
        let leaf = parts[parts.len() - 1];
        if let Some(v) = current.get(leaf) {
            match v.as_str() {
                Some(s) => println!("{}", s),
                None => println!("{}", v),
            }
            return Ok(());
        }
        return Err(CliError::General(format!("Key '{}' not found", key)));
    }

    if let Some(key) = &args.unset {
        let parts = split_config_key(key)?;
        let mut current = &mut doc;
        for seg in &parts[..parts.len() - 1] {
            match current.get_mut(*seg).and_then(|v| v.as_table_mut()) {
                Some(t) => current = t,
                None => return Ok(()),
            }
        }
        let leaf = parts[parts.len() - 1];
        current.remove(leaf);
        write_config_atomic(&config_path, &doc)?;
        return Ok(());
    }

    if args.list {
        print!("{}", content);
    }

    Ok(())
}
