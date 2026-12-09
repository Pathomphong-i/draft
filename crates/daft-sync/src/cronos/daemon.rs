use crate::error::SyncError;
use crate::io_util::atomic_write_bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub status: String,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopResult {
    pub pid: Option<u32>,
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LockMetadata {
    pid: u32,
    acquired_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exe: Option<String>,
}

pub struct DaemonManager {
    dft_dir: PathBuf,
    cronos_dir: PathBuf,
    lock_file: Arc<Mutex<Option<fs::File>>>,
}

#[cfg(target_os = "macos")]
extern "C" {
    fn proc_pidpath(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
}

impl DaemonManager {
    pub fn new(dft_dir: &Path) -> Self {
        Self {
            dft_dir: dft_dir.to_path_buf(),
            cronos_dir: dft_dir.join("cronos"),
            lock_file: Arc::new(Mutex::new(None)),
        }
    }

    fn pid_file(&self) -> PathBuf {
        self.cronos_dir.join("daemon.pid")
    }

    fn legacy_pid_file(&self) -> PathBuf {
        self.dft_dir.join("cronos.pid")
    }

    fn state_file(&self) -> PathBuf {
        self.cronos_dir.join("state.json")
    }

    pub fn lock_file(&self) -> PathBuf {
        self.cronos_dir.join("daemon.lock")
    }

    fn is_valid_user_pid(pid: u32) -> bool {
        pid > 1 && pid <= i32::MAX as u32
    }

    /// Checks whether a user-space PID is currently alive.
    ///
    /// Rejects `0`, `1` (init/launchd), and any value exceeding `i32::MAX` so `libc::kill`
    /// is never invoked with `0`, `1`, `-1`, or a negative process-group ID.
    pub fn is_pid_alive(pid: u32) -> bool {
        if !Self::is_valid_user_pid(pid) {
            return false;
        }
        #[cfg(unix)]
        {
            let ret = unsafe { libc::kill(pid as i32, 0) };
            if ret == 0 {
                true
            } else {
                std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            }
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            false
        }
    }

    fn holds_lock(&self) -> bool {
        let guard = self.lock_file.lock().unwrap_or_else(|e| e.into_inner());
        guard.is_some()
    }

    fn read_pid_from_file(path: &Path) -> Option<u32> {
        let content = fs::read_to_string(path).ok()?;
        let pid = content.trim().parse::<u32>().ok()?;
        if Self::is_valid_user_pid(pid) {
            Some(pid)
        } else {
            None
        }
    }

    fn read_lock_metadata(&self) -> Option<LockMetadata> {
        let content = fs::read_to_string(self.lock_file()).ok()?;
        if content.trim().is_empty() {
            return None;
        }
        serde_json::from_str::<LockMetadata>(&content).ok()
    }

    fn read_pid_from_lock_or_files(&self) -> Option<u32> {
        if let Some(meta) = self.read_lock_metadata() {
            if Self::is_pid_alive(meta.pid) {
                return Some(meta.pid);
            }
        }
        for path in [self.pid_file(), self.legacy_pid_file()] {
            if let Some(pid) = Self::read_pid_from_file(&path) {
                if Self::is_pid_alive(pid) {
                    return Some(pid);
                }
            }
        }
        None
    }

    fn cleanup_stale_pid_files(&self) {
        let _ = fs::remove_file(self.pid_file());
        let _ = fs::remove_file(self.legacy_pid_file());
    }

    /// Probes whether another open file description currently holds an exclusive `flock`
    /// on `daemon.lock`. If the lock file is unlocked, truncates stale metadata and releases
    /// the probe lock immediately without unlinking `daemon.lock`.
    fn is_lock_held_by_other(&self) -> bool {
        let lock_path = self.lock_file();
        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => match OpenOptions::new().read(true).open(&lock_path) {
                Ok(f) => f,
                Err(_) => return false,
            },
        };

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            loop {
                let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if ret == 0 {
                    // Nobody else holds the lock; clear stale lock metadata and unlock.
                    let _ = file.set_len(0);
                    unsafe {
                        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                    }
                    return false;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                if matches!(
                    err.raw_os_error(),
                    Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
                ) {
                    return true;
                }
                return false;
            }
        }

        #[cfg(not(unix))]
        {
            let _ = file;
            false
        }
    }

    #[cfg(unix)]
    fn query_process_exe(pid: u32) -> Option<PathBuf> {
        if !Self::is_valid_user_pid(pid) {
            return None;
        }

        #[cfg(target_os = "macos")]
        {
            // PROC_PIDPATHINFO_MAXSIZE is 4 * MAXPATHLEN = 4096 bytes on macOS.
            let mut buf = vec![0u8; 4096];
            let ret = unsafe {
                proc_pidpath(
                    pid as libc::c_int,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len() as u32,
                )
            };
            if ret > 0 {
                let len = (ret as usize).min(buf.len());
                if let Ok(path_str) = std::str::from_utf8(&buf[..len]) {
                    let trimmed = path_str.trim_end_matches('\0');
                    if !trimmed.is_empty() {
                        return Some(PathBuf::from(trimmed));
                    }
                }
            }
            None
        }

        #[cfg(target_os = "linux")]
        {
            if let Ok(link) = fs::read_link(format!("/proc/{}/exe", pid)) {
                return Some(link);
            }
            if let Ok(bytes) = fs::read(format!("/proc/{}/cmdline", pid)) {
                if let Some(first) = bytes.split(|&b| b == 0).next() {
                    if let Ok(arg0) = std::str::from_utf8(first) {
                        if !arg0.is_empty() {
                            return Some(PathBuf::from(arg0));
                        }
                    }
                }
            }
            None
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            if let Ok(link) = fs::read_link(format!("/proc/{}/exe", pid)) {
                return Some(link);
            }
            None
        }
    }

    /// Best-effort verification that `pid` actually belongs to a `dft`/`daft` (or matching test)
    /// binary and matches lock metadata (if present) before delivering any signal.
    #[cfg(unix)]
    fn is_verified_daemon_process(pid: u32, lock_meta: Option<&LockMetadata>) -> bool {
        if !Self::is_valid_user_pid(pid) {
            return false;
        }

        let Some(actual_exe) = Self::query_process_exe(pid) else {
            return false;
        };

        let actual_canon = actual_exe
            .canonicalize()
            .unwrap_or_else(|_| actual_exe.clone());

        if let Some(meta) = lock_meta {
            if meta.pid != pid {
                return false;
            }
            if let Some(ref expected_exe) = meta.exe {
                let expected_path = PathBuf::from(expected_exe);
                let expected_canon = expected_path
                    .canonicalize()
                    .unwrap_or_else(|_| expected_path.clone());
                if actual_canon != expected_canon && actual_exe != expected_path {
                    return false;
                }
            }
        }

        let matches_self_exe = std::env::current_exe()
            .ok()
            .map(|me| {
                let me_canon = me.canonicalize().unwrap_or(me);
                me_canon == actual_canon
            })
            .unwrap_or(false);

        if matches_self_exe {
            return true;
        }

        let file_name = actual_canon
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let is_daft_binary = file_name == "dft"
            || file_name == "daft"
            || file_name.starts_with("dft-")
            || file_name.starts_with("daft-")
            || file_name.starts_with("daft_");

        if is_daft_binary {
            return true;
        }

        #[cfg(target_os = "linux")]
        {
            if let Ok(bytes) = fs::read(format!("/proc/{}/cmdline", pid)) {
                let cmdline = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                if cmdline.contains("cronos")
                    && (cmdline.contains("dft") || cmdline.contains("daft"))
                {
                    return true;
                }
            }
        }

        false
    }

    pub fn get_running_pid(&self) -> Option<u32> {
        if self.holds_lock() {
            for path in [self.pid_file(), self.legacy_pid_file()] {
                if let Some(pid) = Self::read_pid_from_file(&path) {
                    if Self::is_pid_alive(pid) {
                        return Some(pid);
                    }
                }
            }
            return None;
        }

        if !self.is_lock_held_by_other() {
            // Lock is not held by any live daemon: any lingering PID file is stale.
            self.cleanup_stale_pid_files();
            return None;
        }

        self.read_pid_from_lock_or_files()
    }

    pub fn is_running(&self) -> bool {
        self.get_running_pid().is_some()
    }

    pub fn start(&self) -> Result<DaemonInfo, SyncError> {
        fs::create_dir_all(&self.cronos_dir)?;

        if self.holds_lock() {
            return Err(SyncError::DaemonAlreadyRunning {
                pid: std::process::id(),
            });
        }

        // Acquire advisory kernel lock FIRST before reading/writing PID files to eliminate TOCTOU.
        let lock_path = self.lock_file();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            loop {
                let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if ret == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                if matches!(
                    err.raw_os_error(),
                    Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
                ) {
                    let pid = self.read_pid_from_lock_or_files().unwrap_or(0);
                    return Err(SyncError::DaemonAlreadyRunning { pid });
                }
                return Err(SyncError::Io(err));
            }
        }

        let current_pid = std::process::id();
        let started_at = Utc::now();

        // Inscribe lock metadata under exclusive lock.
        let lock_meta = LockMetadata {
            pid: current_pid,
            acquired_at: started_at,
            exe: std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
        };
        let lock_json = serde_json::to_string(&lock_meta)?;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(lock_json.as_bytes())?;
        file.flush()?;
        file.sync_data()?;

        // Atomically write PID files and state file; propagate errors before retaining lock.
        let pid_str = format!("{}\n", current_pid);
        atomic_write_bytes(&self.pid_file(), pid_str.as_bytes())?;
        atomic_write_bytes(&self.legacy_pid_file(), pid_str.as_bytes())?;

        let state = serde_json::json!({
            "status": "running",
            "pid": current_pid,
            "started_at": started_at,
        });
        let state_bytes = serde_json::to_string_pretty(&state)?;
        atomic_write_bytes(&self.state_file(), state_bytes.as_bytes())?;

        // Retain lock file descriptor for lifetime of this daemon instance.
        {
            let mut guard = self.lock_file.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(file);
        }

        Ok(DaemonInfo {
            pid: current_pid,
            status: "running".to_string(),
            started_at,
        })
    }

    pub fn stop(&self) -> Result<StopResult, SyncError> {
        let held_locally = self.holds_lock();
        let pid_opt = self.get_running_pid();
        let lock_meta = self.read_lock_metadata();

        #[cfg(unix)]
        if let Some(pid) = pid_opt {
            if pid != std::process::id() {
                if !Self::is_valid_user_pid(pid) {
                    return Err(SyncError::ProcessError(format!(
                        "Refusing to signal invalid PID {}",
                        pid
                    )));
                }
                if !Self::is_verified_daemon_process(pid, lock_meta.as_ref()) {
                    return Err(SyncError::ProcessError(format!(
                        "Refusing to signal PID {}: process could not be verified as a Cronos daemon",
                        pid
                    )));
                }

                let term_ret = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                if term_ret != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::ESRCH) {
                        return Err(SyncError::ProcessError(format!(
                            "Failed to send SIGTERM to PID {}: {}",
                            pid, err
                        )));
                    }
                }

                // Gracefully poll every 50ms up to 3s for exit or lock release.
                let mut exited = !Self::is_pid_alive(pid) || !self.is_lock_held_by_other();
                if !exited {
                    for _ in 0..60 {
                        std::thread::sleep(Duration::from_millis(50));
                        if !Self::is_pid_alive(pid) || !self.is_lock_held_by_other() {
                            exited = true;
                            break;
                        }
                    }
                }

                // Escalate to SIGKILL only if the verified daemon process is still alive.
                if !exited
                    && Self::is_pid_alive(pid)
                    && Self::is_verified_daemon_process(pid, lock_meta.as_ref())
                {
                    let kill_ret = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                    if kill_ret != 0 {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() != Some(libc::ESRCH) {
                            return Err(SyncError::ProcessError(format!(
                                "Failed to send SIGKILL to PID {}: {}",
                                pid, err
                            )));
                        }
                    }
                    for _ in 0..10 {
                        std::thread::sleep(Duration::from_millis(50));
                        if !Self::is_pid_alive(pid) || !self.is_lock_held_by_other() {
                            break;
                        }
                    }
                }
            }
        }

        // Release kernel advisory lock if held locally (NEVER unlink daemon.lock!).
        {
            let mut guard = self.lock_file.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(file) = guard.take() {
                let _ = file.set_len(0);
                #[cfg(unix)]
                {
                    use std::os::unix::io::AsRawFd;
                    unsafe {
                        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                    }
                }
            }
        }

        // Clean up PID files only when no other daemon still holds the lock.
        if held_locally || !self.is_lock_held_by_other() {
            self.cleanup_stale_pid_files();
        }

        // Update state file atomically.
        if self.cronos_dir.exists() || fs::create_dir_all(&self.cronos_dir).is_ok() {
            let state = serde_json::json!({
                "status": "stopped",
                "stopped_at": Utc::now(),
            });
            let state_bytes = serde_json::to_string_pretty(&state)?;
            atomic_write_bytes(&self.state_file(), state_bytes.as_bytes())?;
        }

        Ok(StopResult {
            pid: pid_opt,
            success: true,
            message: "Cronos background daemon stopped".to_string(),
        })
    }
}

impl Drop for DaemonManager {
    fn drop(&mut self) {
        let mut guard = self.lock_file.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = guard.take() {
            let my_pid = std::process::id();
            if Self::read_pid_from_file(&self.pid_file()) == Some(my_pid) {
                let _ = fs::remove_file(self.pid_file());
            }
            if Self::read_pid_from_file(&self.legacy_pid_file()) == Some(my_pid) {
                let _ = fs::remove_file(self.legacy_pid_file());
            }
            let _ = file.set_len(0);
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
            }
        }
    }
}
