//! Input validation, private directory/file creation, atomic writes, and advisory file locking.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
const LOCK_EX: i32 = 2;
#[cfg(unix)]
const LOCK_NB: i32 = 4;
#[cfg(unix)]
const LOCK_UN: i32 = 8;

#[cfg(unix)]
extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
    fn geteuid() -> u32;
}

#[cfg(unix)]
pub fn current_euid() -> u32 {
    // SAFETY: `geteuid(2)` is always safe to call and has no failure mode.
    unsafe { geteuid() }
}

pub fn validate_task_id(id: &str) -> Result<String, String> {
    if id.is_empty() || id.len() > 96 {
        return Err(format!(
            "invalid task id {id:?}: must be 1..=96 characters"
        ));
    }
    if id == "."
        || id == ".."
        || id.starts_with('-')
        || id.starts_with('.')
        || id.ends_with('.')
        || id.ends_with(".lock")
        || id.contains("..")
    {
        return Err(format!(
            "invalid task id {id:?}: must not start with '-' or '.', end with '.' or '.lock', or contain '..'"
        ));
    }
    for b in id.bytes() {
        let ok = b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
        if !ok {
            return Err(format!(
                "invalid task id {id:?}: only [A-Za-z0-9._-] characters are allowed"
            ));
        }
    }
    Ok(id.to_string())
}

pub fn create_private_dir_all(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(path)
        .map_err(|e| format!("failed to create directory {}: {e}", path.display()))
}

/// Creates a private `0o700` directory (if missing) and strictly verifies that it is
/// NOT a symlink, IS a directory, is owned by the current effective UID, and has no
/// group/other permission bits set. Required for fallback directories under shared `/tmp`.
pub fn ensure_private_dir_secure(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("private directory path cannot be empty".to_string());
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to use symlink as private directory: {}",
                path.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "expected private directory but found non-directory: {}",
                path.display()
            ));
        }
    } else {
        create_private_dir_all(path)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("failed to inspect private directory {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "private directory {} is not a real directory",
                path.display()
            ));
        }
        let euid = current_euid();
        if meta.uid() != euid {
            return Err(format!(
                "refusing to use directory {} owned by uid {} (expected {})",
                path.display(),
                meta.uid(),
                euid
            ));
        }
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            let mut perms = meta.permissions();
            perms.set_mode(0o700);
            fs::set_permissions(path, perms).map_err(|e| {
                format!(
                    "failed to tighten permissions on private directory {} (mode {:04o}): {e}",
                    path.display(),
                    mode
                )
            })?;
            let recheck = fs::symlink_metadata(path).map_err(|e| {
                format!("failed to re-check private directory {}: {e}", path.display())
            })?;
            if (recheck.permissions().mode() & 0o077) != 0 {
                return Err(format!(
                    "private directory {} has unsafe permissions {:04o}",
                    path.display(),
                    recheck.permissions().mode() & 0o777
                ));
            }
        }
    }

    Ok(())
}

/// Recursively removes `path`, handling read-only (`0o555`/`0o444`) directories and files
/// cleanly without ever following symlinks.
pub fn remove_dir_all_writable(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_tree_owner_writable(path);
            fs::remove_dir_all(path)
        }
        Err(e) => Err(e),
    }
}

fn make_tree_owner_writable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.is_dir() {
            let mode = meta.permissions().mode();
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    make_tree_owner_writable(&entry.path());
                }
            }
        } else {
            let mode = meta.permissions().mode();
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

pub fn open_private_file_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    opts.mode(0o600);
    opts
}

pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if parent != Path::new(".") {
        create_private_dir_all(parent)?;
    }

    let pid = std::process::id();
    let mut tmp_path = None;
    let mut file = None;
    for _ in 0..64 {
        let count = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".tmp.{pid}.{count}"));
        match open_private_file_options()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                tmp_path = Some(candidate);
                file = Some(f);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create temp file {}: {e}",
                    candidate.display()
                ))
            }
        }
    }

    let tmp_path = tmp_path.ok_or_else(|| {
        format!(
            "failed to allocate unique temp file in {}",
            parent.display()
        )
    })?;
    let mut f = file.expect("file opened alongside tmp_path");

    let write_res = (|| -> io::Result<()> {
        f.write_all(bytes)?;
        f.sync_data()?;
        Ok(())
    })();
    drop(f);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to write temp file {}: {e}",
            tmp_path.display()
        ));
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ));
    }

    Ok(())
}

#[derive(Debug)]
pub struct FileLock {
    #[allow(dead_code)]
    file: File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: `self.file` owns a valid open file descriptor until it is dropped
            // immediately after this `Drop::drop` returns; `LOCK_UN` is a valid flock op.
            unsafe {
                let _ = flock(self.file.as_raw_fd(), LOCK_UN);
            }
        }
    }
}

pub fn acquire_lock(lock_path: &Path) -> Result<FileLock, String> {
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir_all(parent)?;
    }

    let file = open_private_file_options()
        .read(true)
        .write(true)
        .create(true)
        .open(lock_path)
        .map_err(|e| format!("failed to open lock file {}: {e}", lock_path.display()))?;

    #[cfg(unix)]
    {
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` is a valid open file descriptor borrowed from `file`, and
            // `LOCK_EX` is a valid constant operation flag for POSIX/BSD `flock(2)`.
            let rc = unsafe { flock(fd, LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!(
                "failed to acquire flock on {}: {err}",
                lock_path.display()
            ));
        }
    }

    Ok(FileLock { file })
}

/// Attempts a non-blocking exclusive advisory lock (`LOCK_EX | LOCK_NB`).
/// Returns `Ok(None)` if another process currently holds the lock.
pub fn try_acquire_lock(lock_path: &Path) -> Result<Option<FileLock>, String> {
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir_all(parent)?;
    }

    let file = open_private_file_options()
        .read(true)
        .write(true)
        .create(true)
        .open(lock_path)
        .map_err(|e| format!("failed to open lock file {}: {e}", lock_path.display()))?;

    #[cfg(unix)]
    {
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` is a valid open file descriptor borrowed from `file`, and
            // `LOCK_EX | LOCK_NB` is a valid non-blocking flock operation.
            let rc = unsafe { flock(fd, LOCK_EX | LOCK_NB) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(format!(
                "failed to acquire non-blocking flock on {}: {err}",
                lock_path.display()
            ));
        }
    }

    Ok(Some(FileLock { file }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yylo-flow-lock-{tag}-{}-{nanos}",
            std::process::id()
        ));
        create_private_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_task_id_accepts_and_rejects() {
        assert_eq!(validate_task_id("T-123").unwrap(), "T-123");
        assert_eq!(validate_task_id("feat_01.rc1").unwrap(), "feat_01.rc1");
        assert_eq!(validate_task_id(&"a".repeat(96)).unwrap().len(), 96);

        for bad in [
            "",
            ".",
            "..",
            "-flag",
            ".hidden",
            "a..b",
            "a/b",
            "a\\b",
            "a b",
            "a\tb",
            "a\0b",
            "task@1",
            "trailing.",
            "branch.lock",
            &"x".repeat(97),
        ] {
            assert!(validate_task_id(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn try_acquire_lock_returns_none_when_contended_and_secure_dir_rejects_symlink() {
        let dir = make_temp_dir("trylock");
        let lp = dir.join("daemon.lock");
        let guard = try_acquire_lock(&lp).unwrap().expect("first lock succeeds");
        assert!(try_acquire_lock(&lp).unwrap().is_none(), "second lock must not block");
        drop(guard);
        assert!(try_acquire_lock(&lp).unwrap().is_some(), "lock succeeds after drop");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real = dir.join("real");
            fs::create_dir_all(&real).unwrap();
            let link = dir.join("link_dir");
            symlink(&real, &link).unwrap();
            assert!(ensure_private_dir_secure(&link).is_err(), "symlink must be rejected");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_private_write_and_permissions() {
        let dir = make_temp_dir("atomic");
        let target = dir.join("sub").join("data.json");
        write_atomic_private(&target, b"{\"ok\":true}\n").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"{\"ok\":true}\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let sub_mode = fs::metadata(dir.join("sub")).unwrap().permissions().mode() & 0o777;
            assert_eq!(sub_mode, 0o700);
        }

        write_atomic_private(&target, b"updated").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"updated");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flock_serializes_concurrent_threads() {
        let dir = make_temp_dir("flock");
        let lock_path = dir.join("flow.lock");
        let shared = Arc::new(AtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let lp = lock_path.clone();
            let sh = Arc::clone(&shared);
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                b.wait();
                let _guard = acquire_lock(&lp).unwrap();
                let prev = sh.fetch_add(1, Ordering::SeqCst);
                assert_eq!(prev, 0, "two threads held exclusive lock simultaneously");
                thread::sleep(std::time::Duration::from_millis(25));
                sh.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
