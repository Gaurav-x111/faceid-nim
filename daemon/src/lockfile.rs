use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

const LOCK_FILE: &str = "/run/faceid-nim/daemon.lock";
const RUNTIME_DIR: &str = "/run/faceid-nim";

type LockError = String;

pub fn prepare_runtime_dir() -> Result<(), LockError> {
    let _ = fs::create_dir_all(RUNTIME_DIR);
    // Set permissions: root-owned, not writable by others.
    // Use explicit mode bits since Permissions::from_mode may not be available.
    if let Err(e) = fs::set_permissions(
        Path::new(RUNTIME_DIR),
        std::fs::Permissions::from_mode(0o755),
    ) {
        return Err(format!("set runtime directory permissions: {}", e));
    }
    // Verify the directory is root-owned.
    let metadata =
        fs::metadata(RUNTIME_DIR).map_err(|e| format!("read runtime dir metadata: {}", e))?;
    if metadata.uid() != 0 {
        return Err(format!(
            "runtime directory is not root-owned (uid={})",
            metadata.uid()
        ));
    }
    Ok(())
}

pub struct DaemonLock(fs::File);

impl DaemonLock {
    pub fn acquire() -> Result<Self, LockError> {
        let lock_path = Path::new(LOCK_FILE);
        if lock_path.exists() {
            if !lock_path.is_file() {
                return Err(format!(
                    "lock file exists but is not a regular file: {:?}",
                    lock_path
                ));
            }
            let meta =
                fs::metadata(lock_path).map_err(|e| format!("read lock file metadata: {}", e))?;
            if meta.uid() != 0 {
                return Err(format!("lock file is not root-owned (uid={})", meta.uid()));
            }
            let perms = meta.mode();
            if perms & 0o077 != 0o000 {
                return Err(format!("lock file has unsafe permissions: {:o}, expected mode with no group/other write", perms));
            }
        }
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|e| format!("open lock file: {}", e))?;
        // Set restrictive permissions: only root should be able to write.
        // Apply to the file path directly since &fs::File does not implement AsRef<Path>.
        if let Err(e) = fs::set_permissions(lock_path, std::fs::Permissions::from_mode(0o600)) {
            return Err(format!("set lock file permissions: {}", e));
        }
        // Verify ownership after setting permissions.
        let meta = f
            .metadata()
            .map_err(|e| format!("read lock file metadata: {}", e))?;
        if meta.uid() != 0 {
            return Err(format!("lock file is not root-owned (uid={})", meta.uid()));
        }
        // Apply an exclusive flock with a bounded timeout.
        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(30);
        loop {
            let fd = f.as_raw_fd();
            let result = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(DaemonLock(f));
            }
            if start.elapsed() >= timeout {
                return Err(format!(
                    "timed out acquiring daemon lock after {}s; another daemon may be running",
                    timeout.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        // The kernel releases the flock when the file descriptor is closed.
        // Touch it here so ownership of the fd is explicit and the field is
        // not reported as dead.
        let _ = self.0.as_raw_fd();
    }
}
