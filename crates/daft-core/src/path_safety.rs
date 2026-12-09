//! Shared path traversal, symlink-escape, and identifier validation primitives.

use crate::cas::ObjectId;
use crate::error::DaftError;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use tempfile::NamedTempFile;

/// Validate a safe single-segment identifier (e.g. dimension name, remote name, snapshot id).
///
/// Rejects empty strings, `.`, `..`, leading `.`, `/`, `\`, `\0`, any whitespace or control
/// characters, `:` (drive prefixes / scheme separators), and lengths exceeding 128 bytes.
pub fn validate_safe_identifier(name: &str) -> Result<(), DaftError> {
    if name.is_empty() {
        return Err(DaftError::Config("Identifier cannot be empty".into()));
    }
    if name.len() > 128 {
        return Err(DaftError::Config(format!(
            "Identifier '{}' exceeds maximum length of 128 bytes",
            name
        )));
    }
    if name == "." || name == ".." || name.starts_with('.') {
        return Err(DaftError::Config(format!(
            "Identifier '{}' cannot be '.'/'..' or start with '.'",
            name
        )));
    }
    for ch in name.chars() {
        if ch == '/'
            || ch == '\\'
            || ch == '\0'
            || ch == ':'
            || ch.is_whitespace()
            || ch.is_control()
        {
            return Err(DaftError::Config(format!(
                "Identifier '{}' contains forbidden character {:?}",
                name, ch
            )));
        }
    }
    Ok(())
}

/// Returns true if a single path segment matches a reserved VCS metadata directory
/// (`.dft`, `.draft`, `.git`) using ASCII case-insensitive comparison.
#[inline]
pub fn is_reserved_vcs_component(component: &str) -> bool {
    component.eq_ignore_ascii_case(".dft")
        || component.eq_ignore_ascii_case(".draft")
        || component.eq_ignore_ascii_case(".git")
}

/// Safely resolve a relative or absolute path strictly within `workdir`.
///
/// Returns `(normalized_rel_unix_path, full_resolved_path)` after verifying:
/// - No NUL bytes, Windows prefixes, `..` (`Component::ParentDir`), or backslashes in segments.
/// - Path does not escape `workdir`.
/// - No component matches `.dft`, `.draft`, or `.git` (ASCII case-insensitive).
/// - No existing ancestor component under `workdir` is a symbolic link (`fs::symlink_metadata`).
pub fn safe_resolve_worktree_path(
    workdir: &Path,
    rel_or_abs: &Path,
) -> Result<(String, PathBuf), DaftError> {
    if rel_or_abs.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(DaftError::Config("Path contains forbidden NUL byte".into()));
    }

    // Reject parent-dir traversals and platform prefixes before any stripping
    for comp in rel_or_abs.components() {
        match comp {
            Component::ParentDir => {
                return Err(DaftError::Config(format!(
                    "Path '{}' contains forbidden parent traversal ('..')",
                    rel_or_abs.display()
                )));
            }
            Component::Prefix(_) => {
                return Err(DaftError::Config(format!(
                    "Path '{}' contains forbidden path prefix",
                    rel_or_abs.display()
                )));
            }
            _ => {}
        }
    }

    let rel_path: PathBuf = if rel_or_abs.is_absolute() {
        if let Ok(stripped) = rel_or_abs.strip_prefix(workdir) {
            stripped.to_path_buf()
        } else if let Ok(canon_wd) = workdir.canonicalize() {
            if let Ok(stripped) = rel_or_abs.strip_prefix(&canon_wd) {
                stripped.to_path_buf()
            } else {
                // Handle OS-level parent symlinks (e.g. macOS /var -> /private/var) by matching
                // the shortest ancestor prefix whose canonical path equals `canon_wd` (top-down,
                // so symlinks *inside* `workdir` are never bypassed).
                let mut matched_rel: Option<PathBuf> = None;
                let mut prefix = PathBuf::new();
                let comps: Vec<_> = rel_or_abs.components().collect();
                for (i, comp) in comps.iter().enumerate() {
                    prefix.push(comp.as_os_str());
                    if let Ok(canon_prefix) = prefix.canonicalize() {
                        if canon_prefix == canon_wd {
                            let mut rem = PathBuf::new();
                            for c in &comps[i + 1..] {
                                rem.push(c.as_os_str());
                            }
                            matched_rel = Some(rem);
                            break;
                        }
                    }
                }
                matched_rel.ok_or_else(|| {
                    DaftError::Config(format!(
                        "Path '{}' is outside repository working tree",
                        rel_or_abs.display()
                    ))
                })?
            }
        } else {
            return Err(DaftError::Config(format!(
                "Path '{}' is outside repository working tree",
                rel_or_abs.display()
            )));
        }
    } else {
        rel_or_abs.to_path_buf()
    };

    let mut clean_segments: Vec<String> = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(os_seg) => {
                let seg = os_seg.to_str().ok_or_else(|| {
                    DaftError::Config(format!(
                        "Path '{}' contains non-UTF-8 segment",
                        rel_or_abs.display()
                    ))
                })?;
                if seg.is_empty()
                    || seg == "."
                    || seg == ".."
                    || seg.contains('\\')
                    || seg.contains('/')
                    || seg.contains('\0')
                {
                    return Err(DaftError::Config(format!(
                        "Path '{}' contains invalid segment '{}'",
                        rel_or_abs.display(),
                        seg
                    )));
                }
                if is_reserved_vcs_component(seg) {
                    return Err(DaftError::Config(format!(
                        "Path '{}' targets reserved VCS directory '{}'",
                        rel_or_abs.display(),
                        seg
                    )));
                }
                clean_segments.push(seg.to_string());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(DaftError::Config(format!(
                    "Path '{}' is not a safe relative worktree path",
                    rel_or_abs.display()
                )));
            }
        }
    }

    if clean_segments.is_empty() {
        return Err(DaftError::Config(format!(
            "Path '{}' resolves to repository root",
            rel_or_abs.display()
        )));
    }

    // Walk every existing ancestor component under `workdir` with `symlink_metadata` to ensure
    // no symlink component is traversed.
    let mut probe = workdir.to_path_buf();
    for seg in &clean_segments[..clean_segments.len() - 1] {
        probe.push(seg);
        match fs::symlink_metadata(&probe) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(DaftError::Config(format!(
                        "Refusing to traverse symbolic link ancestor '{}'",
                        probe.display()
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Remaining ancestors do not exist yet; nothing further can be a symlink.
                break;
            }
            Err(e) => return Err(DaftError::Io(e)),
        }
    }

    let mut full_path = workdir.to_path_buf();
    for seg in &clean_segments {
        full_path.push(seg);
    }

    Ok((clean_segments.join("/"), full_path))
}

/// Atomically write `data` to `path` without ever following an existing symbolic link at `path`.
///
/// If `path` currently exists as a symlink, it is unlinked first, and the file is written to a
/// unique temporary file in the same parent directory and atomically renamed into place.
pub fn write_file_nofollow(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            fs::remove_file(path)?;
        }
    }

    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.flush()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }

    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Stream-hash a regular file on disk as a Daft blob (`blob <len>\0<bytes>`) without loading
/// the entire file into memory or decompressing any CAS object.
pub(crate) fn hash_file_as_blob(path: &Path) -> io::Result<(ObjectId, u64)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let header = format!("blob {}\0", len);

    let mut hasher = Sha256::new();
    hasher.update(header.as_bytes());

    let mut buf = [0u8; 8192];
    let mut total_read: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_read += n as u64;
    }

    // If the file changed size mid-read, fall back to hashing exact bytes read so OID stays consistent
    if total_read != len {
        let data = fs::read(path)?;
        let actual_len = data.len() as u64;
        let mut h = Sha256::new();
        h.update(format!("blob {}\0", actual_len).as_bytes());
        h.update(&data);
        return Ok((ObjectId::from_bytes(h.finalize().into()), actual_len));
    }

    Ok((ObjectId::from_bytes(hasher.finalize().into()), len))
}

/// Remove empty parent directories of `file_path` strictly below `stop_at` (never removing `stop_at`).
pub(crate) fn remove_empty_parent_dirs(file_path: &Path, stop_at: &Path) {
    let mut curr = file_path.parent();
    while let Some(dir) = curr {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        curr = dir.parent();
    }
}
