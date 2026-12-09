pub mod entry;

pub use entry::ReflogEntry;

use crate::error::{RefError, ReflogError};
use crate::refs::validate::validate_full_ref_path;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::PathBuf;

/// Maximum number of entries retained automatically per reflog file.
const MAX_REFLOG_ENTRIES: usize = 10_000;
/// Byte size threshold above which automatic reflog bounding runs on append.
const REFLOG_TRIM_BYTE_THRESHOLD: u64 = 1_200_000;

#[cfg(unix)]
struct FlockGuard {
    fd: std::os::unix::io::RawFd,
}

#[cfg(unix)]
impl FlockGuard {
    fn lock_exclusive(file: &File) -> std::io::Result<Self> {
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { fd })
    }
}

#[cfg(unix)]
impl Drop for FlockGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::flock(self.fd, libc::LOCK_UN);
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReflogManager {
    dft_dir: PathBuf,
}

impl ReflogManager {
    pub fn new(dft_dir: impl Into<PathBuf>) -> Self {
        Self {
            dft_dir: dft_dir.into(),
        }
    }

    pub fn log_path(&self, ref_name: &str) -> PathBuf {
        self.dft_dir.join("logs").join(ref_name)
    }

    pub fn append(&self, ref_name: &str, entry: &ReflogEntry) -> Result<(), ReflogError> {
        validate_full_ref_path(ref_name)?;
        let path = self.log_path(ref_name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)?;

        #[cfg(unix)]
        let _guard = FlockGuard::lock_exclusive(&file)?;

        file.write_all(entry.format_line().as_bytes())?;
        file.flush()?;
        file.sync_all()?;

        // Keep reflog bounded when file grows past threshold
        if file
            .metadata()
            .map(|m| m.len() > REFLOG_TRIM_BYTE_THRESHOLD)
            .unwrap_or(false)
        {
            file.seek(SeekFrom::Start(0))?;
            let reader = BufReader::new(&file);
            let lines: Vec<String> = reader
                .lines()
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|l| !l.trim().is_empty())
                .collect();
            if lines.len() > MAX_REFLOG_ENTRIES {
                let keep_from = lines.len() - MAX_REFLOG_ENTRIES;
                let mut trimmed = String::new();
                for l in &lines[keep_from..] {
                    trimmed.push_str(l);
                    trimmed.push('\n');
                }
                let mut rewrite = OpenOptions::new().write(true).truncate(true).open(&path)?;
                rewrite.write_all(trimmed.as_bytes())?;
                rewrite.flush()?;
                rewrite.sync_all()?;
            }
        }

        Ok(())
    }

    pub fn read_all(&self, ref_name: &str) -> Result<Vec<ReflogEntry>, ReflogError> {
        validate_full_ref_path(ref_name)?;
        let path = self.log_path(ref_name);
        if !path.exists() {
            return Ok(Vec::new());
        }

        let file = fs::File::open(&path)?;
        let reader = BufReader::new(file);
        let mut entries = Vec::new();

        for line in reader.lines() {
            let line = line?;
            if !line.trim().is_empty() {
                entries.push(ReflogEntry::parse_line(&line)?);
            }
        }

        Ok(entries)
    }

    pub fn read_reverse(&self, ref_name: &str) -> Result<Vec<ReflogEntry>, ReflogError> {
        let mut entries = self.read_all(ref_name)?;
        entries.reverse();
        Ok(entries)
    }

    /// Trims a reflog to keep at most `max_entries` most recent entries.
    /// Returns the number of expired (removed) entries.
    pub fn expire(&self, ref_name: &str, max_entries: usize) -> Result<usize, RefError> {
        validate_full_ref_path(ref_name)?;
        let path = self.log_path(ref_name);
        if !path.exists() {
            return Ok(0);
        }

        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;

        #[cfg(unix)]
        let _guard = FlockGuard::lock_exclusive(&file)?;

        let lines: Vec<String> = BufReader::new(&file)
            .lines()
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|l| !l.trim().is_empty())
            .collect();

        if lines.len() <= max_entries {
            return Ok(0);
        }

        let removed = lines.len() - max_entries;
        let mut new_content = String::new();
        for l in &lines[removed..] {
            new_content.push_str(l);
            new_content.push('\n');
        }

        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(new_content.as_bytes())?;
        file.flush()?;
        file.sync_all()?;

        Ok(removed)
    }
}
