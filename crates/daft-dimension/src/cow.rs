//! Copy-on-Write (CoW) Storage Engine for Daft VCS.
//! Supports macOS APFS `clonefile`, Linux `ioctl(FICLONE)`, POSIX hardlinks with Break-on-Write (BoW),
//! and Rayon parallel copy fallback.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};
use walkdir::WalkDir;

/// Supported CoW cloning strategies ranked by efficiency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CowStrategy {
    /// macOS APFS native clonefile (metadata-level copy-on-write extent sharing).
    Clonefile,
    /// Linux Btrfs / XFS / ZFS native ioctl(FICLONE) reflink.
    Ficlone,
    /// POSIX hardlink with Break-on-Write (BoW) semantics.
    Hardlink,
    /// Multi-threaded byte copy fallback using Rayon.
    Copy,
}

impl std::fmt::Display for CowStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CowStrategy::Clonefile => write!(f, "clonefile"),
            CowStrategy::Ficlone => write!(f, "ficlone"),
            CowStrategy::Hardlink => write!(f, "hardlink"),
            CowStrategy::Copy => write!(f, "copy"),
        }
    }
}

/// Safely removes an existing file or symlink at `dst` without following symlinks.
/// Returns an error if `dst` is an existing directory or removal fails.
fn remove_existing_non_dir(dst: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dst) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                fs::remove_file(dst)?;
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "Destination path '{}' is a directory, cannot overwrite with file",
                        dst.display()
                    ),
                ))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Recreates a symbolic link from `src` at `dst`, creating parent directories as needed.
pub(crate) fn clone_symlink(src: &Path, dst: &Path) -> io::Result<()> {
    let link_target = fs::read_link(src)?;
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    remove_existing_non_dir(dst)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&link_target, dst)?;
    }
    #[cfg(not(unix))]
    {
        let _ = link_target;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub mod darwin {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    extern "C" {
        pub fn clonefile(
            src: *const libc::c_char,
            dst: *const libc::c_char,
            flags: u32,
        ) -> libc::c_int;
    }

    pub const CLONE_NOFOLLOW: u32 = 0x0001;
    pub const CLONE_NOOWNERCOPY: u32 = 0x0002;

    pub fn clone_path(src: &Path, dst: &Path, no_follow: bool) -> io::Result<()> {
        // Validate source exists BEFORE mutating or removing destination.
        std::fs::symlink_metadata(src)?;

        // Inspect destination via symlink_metadata so symlinks-to-dirs are never followed.
        match std::fs::symlink_metadata(dst) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    std::fs::remove_file(dst)?;
                } else if meta.file_type().is_dir() {
                    std::fs::remove_dir_all(dst)?;
                } else {
                    std::fs::remove_file(dst)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        let src_c = CString::new(src.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let dst_c = CString::new(dst.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        let flags: u32 = if no_follow {
            CLONE_NOFOLLOW | CLONE_NOOWNERCOPY
        } else {
            CLONE_NOOWNERCOPY
        };
        let ret = unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), flags) };

        if ret != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    pub const FICLONE: libc::Ioctl = 0x4004_9409 as libc::Ioctl;

    pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
        let src_meta = fs::symlink_metadata(src)?;
        if src_meta.file_type().is_symlink() {
            return super::clone_symlink(src, dst);
        }

        super::remove_existing_non_dir(dst)?;

        let src_file = File::open(src)?;
        let src_perms = src_file.metadata()?.permissions();
        let dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;

        let ret = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };

        if ret < 0 {
            let err = io::Error::last_os_error();
            drop(dst_file);
            let _ = fs::remove_file(dst);
            return Err(err);
        }

        if let Err(e) = dst_file.set_permissions(src_perms) {
            drop(dst_file);
            let _ = fs::remove_file(dst);
            return Err(e);
        }

        Ok(())
    }
}

#[cfg(unix)]
static DETECTED_STRATEGIES: OnceLock<Mutex<HashMap<u64, CowStrategy>>> = OnceLock::new();

/// Walks up `path` to find the nearest existing ancestor directory without creating anything.
fn nearest_existing_dir(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() {
            let dot = Path::new(".");
            return if fs::metadata(dot).map(|m| m.is_dir()).unwrap_or(false) {
                Some(dot.to_path_buf())
            } else {
                None
            };
        }
        if fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false) {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

/// Detects the optimal CoW strategy supported by the filesystem housing `probe_dir`.
///
/// Results are cached per filesystem device ID (`st_dev`) on Unix so mixed-filesystem
/// operations (e.g. APFS vs NFS/tmpfs) always choose the right strategy without
/// creating `probe_dir` prematurely.
pub fn detect_best_strategy(probe_dir: &Path) -> CowStrategy {
    let Some(existing_dir) = nearest_existing_dir(probe_dir) else {
        return CowStrategy::Copy;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = fs::metadata(&existing_dir) {
            let dev = meta.dev();
            let cache = DETECTED_STRATEGIES.get_or_init(|| Mutex::new(HashMap::new()));
            {
                let map = cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(&strategy) = map.get(&dev) {
                    return strategy;
                }
            }
            let strategy = probe_filesystem_capabilities(&existing_dir);
            let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(dev, strategy);
            return strategy;
        }
    }

    probe_filesystem_capabilities(&existing_dir)
}

fn probe_filesystem_capabilities(existing_dir: &Path) -> CowStrategy {
    let mut src_tmp = match tempfile::Builder::new()
        .prefix(".dft_probe_src_")
        .tempfile_in(existing_dir)
    {
        Ok(f) => f,
        Err(_) => return CowStrategy::Copy,
    };

    if src_tmp.write_all(b"daft_cow_probe").is_err() || src_tmp.flush().is_err() {
        return CowStrategy::Copy;
    }

    let dst_tmp = match tempfile::Builder::new()
        .prefix(".dft_probe_dst_")
        .tempfile_in(existing_dir)
    {
        Ok(f) => f.into_temp_path(),
        Err(_) => return CowStrategy::Copy,
    };
    // Remove placeholder so reflink calls get a non-existent destination while
    // retaining the `TempPath` RAII guard to unlink the probed destination on drop.
    let _ = fs::remove_file(&dst_tmp);

    // 1. Check macOS APFS clonefile
    #[cfg(target_os = "macos")]
    {
        if darwin::clone_path(src_tmp.path(), &dst_tmp, true).is_ok() {
            return CowStrategy::Clonefile;
        }
    }

    // 2. Check Linux FICLONE ioctl
    #[cfg(target_os = "linux")]
    {
        if linux::clone_file(src_tmp.path(), &dst_tmp).is_ok() {
            return CowStrategy::Ficlone;
        }
    }

    // Never auto-select POSIX hardlinks: editors, compilers, AI agents, and checkout
    // mutate files without calling Break-on-Write unlink, which would silently corrupt
    // mainline and sibling dimensions.
    CowStrategy::Copy
}

/// Break-on-Write (BoW) enforcement: if a file has multiple links (`nlink > 1`),
/// unlink it before writing so that the other link remains unaltered.
pub fn break_on_write_check_and_unlink(path: &Path) -> io::Result<bool> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                fs::remove_file(path)?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(target_os = "macos")]
fn is_path_under(candidate: &Path, root: &Path, canon_root: &Path) -> bool {
    if candidate == root || candidate.starts_with(root) {
        return true;
    }
    let canon_cand = canonicalize_best_effort(candidate);
    canon_cand == canon_root || canon_cand.starts_with(canon_root)
}

/// Copy-on-Write engine providing file and directory cloning primitives with transparent fallbacks.
pub struct CowEngine;

impl CowEngine {
    /// Clones a single file (or symbolic link) from `src` to `dst` using the requested strategy,
    /// falling back directly to byte copy (never silent hardlink) if native CoW is unavailable.
    pub fn clone_file(src: &Path, dst: &Path, strategy: CowStrategy) -> io::Result<()> {
        let src_meta = fs::symlink_metadata(src)?;
        if src_meta.file_type().is_symlink() {
            return clone_symlink(src, dst);
        }

        if let Some(parent) = dst.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        remove_existing_non_dir(dst)?;

        match strategy {
            CowStrategy::Clonefile => {
                #[cfg(target_os = "macos")]
                {
                    match darwin::clone_path(src, dst, true) {
                        Ok(()) => Ok(()),
                        Err(_) => fs::copy(src, dst).map(|_| ()),
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    fs::copy(src, dst).map(|_| ())
                }
            }
            CowStrategy::Ficlone => {
                #[cfg(target_os = "linux")]
                {
                    match linux::clone_file(src, dst) {
                        Ok(()) => Ok(()),
                        Err(_) => fs::copy(src, dst).map(|_| ()),
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    fs::copy(src, dst).map(|_| ())
                }
            }
            CowStrategy::Hardlink => match fs::hard_link(src, dst) {
                Ok(()) => Ok(()),
                Err(_) => fs::copy(src, dst).map(|_| ()),
            },
            CowStrategy::Copy => fs::copy(src, dst).map(|_| ()),
        }
    }

    /// Recursively clones a directory from `src_dir` to `dst_dir` without VCS ignore pruning
    /// (suitable for cloning full directories including bare repositories).
    /// On macOS APFS, tries native recursive directory cloning first.
    /// Falls back to parallel Rayon file-by-file cloning.
    pub fn clone_dir(src_dir: &Path, dst_dir: &Path, strategy: CowStrategy) -> io::Result<()> {
        if !src_dir.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Source directory does not exist: {}", src_dir.display()),
            ));
        }

        #[cfg(target_os = "macos")]
        if strategy == CowStrategy::Clonefile && !dst_dir.exists() {
            let canon_src = canonicalize_best_effort(src_dir);
            let nested = dst_dir.starts_with(src_dir)
                || nearest_existing_dir(dst_dir)
                    .map(|p| is_path_under(&p, src_dir, &canon_src))
                    .unwrap_or(false);
            if !nested {
                if let Some(parent) = dst_dir.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)?;
                    }
                }
                if darwin::clone_path(src_dir, dst_dir, false).is_ok() {
                    return Ok(());
                }
            }
        }

        fs::create_dir_all(dst_dir)?;
        Self::clone_dir_parallel(src_dir, dst_dir, strategy, None, false)
    }

    /// Clones a workspace directory respecting `DaftIgnore`, optionally ignoring a specified
    /// path prefix (e.g. `.dft`).
    pub fn clone_workspace(
        src_dir: &Path,
        dst_dir: &Path,
        strategy: CowStrategy,
        ignore_prefix: Option<&Path>,
    ) -> io::Result<()> {
        if !src_dir.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Source workspace does not exist: {}", src_dir.display()),
            ));
        }
        fs::create_dir_all(dst_dir)?;
        Self::clone_dir_parallel(src_dir, dst_dir, strategy, ignore_prefix, true)
    }

    /// Fast path for cloning a known regular file into a freshly created non-existent destination.
    fn clone_regular_file_fast(src: &Path, dst: &Path, strategy: CowStrategy) -> io::Result<()> {
        match strategy {
            CowStrategy::Clonefile => {
                #[cfg(target_os = "macos")]
                {
                    use std::ffi::CString;
                    use std::os::unix::ffi::OsStrExt;
                    let src_c = CString::new(src.as_os_str().as_bytes())
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                    let dst_c = CString::new(dst.as_os_str().as_bytes())
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                    let flags = darwin::CLONE_NOFOLLOW | darwin::CLONE_NOOWNERCOPY;
                    let ret = unsafe { darwin::clonefile(src_c.as_ptr(), dst_c.as_ptr(), flags) };
                    if ret == 0 {
                        return Ok(());
                    }
                    Self::clone_file(src, dst, strategy)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    Self::clone_file(src, dst, strategy)
                }
            }
            _ => Self::clone_file(src, dst, strategy),
        }
    }

    fn clone_dir_parallel(
        src_dir: &Path,
        dst_dir: &Path,
        strategy: CowStrategy,
        ignore_prefix: Option<&Path>,
        apply_ignore: bool,
    ) -> io::Result<()> {
        let canon_src = canonicalize_best_effort(src_dir);
        let canon_dst = canonicalize_best_effort(dst_dir);
        if canon_src == canon_dst {
            return Ok(());
        }
        let dst_nested_in_src = canon_dst.starts_with(&canon_src);
        let canon_ignore = ignore_prefix.map(canonicalize_best_effort);
        let ignore = if apply_ignore {
            Some(daft_core::worktree::DaftIgnore::load_from_workdir(
                &canon_src,
            ))
        } else {
            None
        };

        let mut dirs = Vec::new();
        let mut symlinks = Vec::new();
        let mut files = Vec::new();

        // Walk `canon_src` directly so every `entry.path()` is already canonicalized (zero `realpath`
        // syscalls per file inside `filter_entry`).
        let walker = WalkDir::new(&canon_src).into_iter().filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let path = entry.path();

            if dst_nested_in_src && (path == canon_dst || path.starts_with(&canon_dst)) {
                return false;
            }

            if let Some(ref canon_ig) = canon_ignore {
                if path == canon_ig || path.starts_with(canon_ig) {
                    return false;
                }
            }

            if apply_ignore {
                let name = entry.file_name().to_string_lossy();
                if daft_core::path_safety::is_reserved_vcs_component(&name) {
                    return false;
                }
                if let Some(ref ig) = ignore {
                    if ig.should_prune_entry(entry, &canon_src) {
                        return false;
                    }
                }
            }

            true
        });

        for entry_res in walker {
            let entry = entry_res.map_err(io::Error::from)?;
            let path = entry.path();

            let rel = match path.strip_prefix(&canon_src) {
                Ok(r) if !r.as_os_str().is_empty() => r,
                _ => continue,
            };

            let target = dst_dir.join(rel);
            let ft = entry.file_type();
            if ft.is_dir() {
                dirs.push(target);
            } else if ft.is_symlink() {
                symlinks.push((path.to_path_buf(), target));
            } else if ft.is_file() {
                files.push((path.to_path_buf(), target));
            }
        }

        // 1. Pre-create all target directories
        for d in dirs {
            fs::create_dir_all(d)?;
        }

        // 2. Recreate symbolic links preserving exact targets
        for (src, dst) in symlinks {
            clone_symlink(&src, &dst)?;
        }

        // 3. Clone all regular files in parallel via Rayon with immediate short-circuit on error
        files
            .into_par_iter()
            .try_for_each(|(src, dst)| Self::clone_regular_file_fast(&src, &dst, strategy))?;

        Ok(())
    }
}
