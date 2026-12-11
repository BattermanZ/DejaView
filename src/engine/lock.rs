//! One run at a time per downloads folder. Two link runs racing each other
//! fail each other's pairs with "source changed", the last to save the cache
//! drops the other's hashes, and `cache cleanup-temp` can delete a temp link
//! another run is about to rename. Scan, link and cleanup-temp take an
//! exclusive lock on `<downloads>/.dejaview_lock` without waiting; a run that
//! cannot take it does nothing and exits with code 3 (ADR 0003).

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

use crate::logger;

const LOCK_FILE: &str = ".dejaview_lock";

/// Held for as long as the run lasts; the lock is released when it drops.
pub struct RunLock {
    _file: Option<File>,
}

/// The error a run returns when another run holds the lock.
#[derive(Debug)]
pub struct LockHeld {
    path: PathBuf,
}

impl fmt::Display for LockHeld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "another DejaView run holds the lock {}, so this run did nothing; it can run once that one ends",
            self.path.display()
        )
    }
}

impl std::error::Error for LockHeld {}

/// Take the lock, retrying for a moment before calling it held. A process that
/// forks shares its open files with the child until the child's exec closes
/// them, so a lock this process just released can stay held for that instant
/// when another thread is starting a process.
fn try_lock_briefly(file: &File) -> std::result::Result<(), TryLockError> {
    const ATTEMPTS: u32 = 10;
    for _ in 1..ATTEMPTS {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            other => return other,
        }
    }
    file.try_lock()
}

/// Open the lock file for writing, creating it if it is missing. NFS emulates
/// flock with POSIX locks, and an exclusive POSIX lock needs a handle open for
/// writing. A local flock needs only a handle, so when writing is refused, as
/// for a lock file root made on an earlier run, open it read-only instead: that
/// still locks everywhere but NFS. A read-only mount is refused the same way.
fn open_lock_file(path: &Path) -> std::io::Result<File> {
    use std::io::ErrorKind;
    let read_write = || OpenOptions::new().read(true).write(true).clone();
    // Create only a missing file: asking to create one that exists is refused
    // in a shared sticky folder when another user owns it (protected_regular).
    let opened = match read_write().open(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            read_write().create(true).truncate(false).open(path)
        }
        opened => opened,
    };
    match opened {
        Err(refused)
            if matches!(
                refused.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            // A missing file is the case the refusal explains, not the open.
            File::open(path).map_err(|err| {
                if err.kind() == ErrorKind::NotFound {
                    refused
                } else {
                    err
                }
            })
        }
        opened => opened,
    }
}

pub fn acquire(downloads: &Path) -> Result<RunLock> {
    let path = downloads.join(LOCK_FILE);
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(anyhow!(
            "refusing to use the lock file {}: it is a symlink; delete it and run again",
            path.display()
        ));
    }
    let file = open_lock_file(&path).map_err(|err| {
        anyhow!(
            "cannot open the lock file {}: {err}; check that this user can read and write the downloads folder",
            path.display()
        )
    })?;
    match try_lock_briefly(&file) {
        Ok(()) => Ok(RunLock { _file: Some(file) }),
        Err(TryLockError::WouldBlock) => Err(LockHeld { path }.into()),
        // Some network filesystems cannot lock at all. Refusing every run there
        // would make DejaView unusable, so run unlocked and say so.
        Err(TryLockError::Error(err)) => {
            let message = format!(
                "cannot lock {} ({err}); running without protection against a second run at the same time",
                path.display()
            );
            logger::warn("lock", &message);
            super::report::print_err(format_args!("warning: {message}"));
            Ok(RunLock { _file: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::TempDir;
    use std::time::Duration;

    fn hold(dir: &Path) -> File {
        let file = open_lock_file(&dir.join(LOCK_FILE)).expect("open lock");
        file.try_lock().expect("take lock");
        file
    }

    #[test]
    fn a_lock_released_a_moment_later_is_taken() {
        let dir = TempDir::new("lock_brief");
        let held = hold(&dir);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(held);
        });
        assert!(acquire(&dir).is_ok(), "waits out a release in progress");
        releaser.join().expect("releaser");
    }

    #[test]
    fn a_lock_still_held_is_reported_as_held() {
        let dir = TempDir::new("lock_held");
        let _held = hold(&dir);
        let err = acquire(&dir).err().expect("held lock refuses");
        assert!(err.is::<LockHeld>(), "{err}");
    }

    /// Whether the handle was opened for writing: a zero-byte write is refused
    /// on a read-only handle and changes nothing on a writable one.
    fn opened_for_writing(mut file: &File) -> bool {
        use std::io::Write;
        file.write(&[]).is_ok()
    }

    #[test]
    fn an_existing_lock_file_is_opened_for_writing() {
        // NFS emulates flock with POSIX locks, and an exclusive POSIX lock
        // needs a handle open for writing.
        let dir = TempDir::new("lock_existing_rw");
        let path = dir.join(LOCK_FILE);
        fs::write(&path, b"").expect("create lock file");
        let file = open_lock_file(&path).expect("open lock file");
        assert!(opened_for_writing(&file));
    }

    #[test]
    fn a_missing_lock_file_is_created_open_for_writing() {
        let dir = TempDir::new("lock_missing_rw");
        let path = dir.join(LOCK_FILE);
        let file = open_lock_file(&path).expect("create lock file");
        assert!(path.exists());
        assert!(opened_for_writing(&file));
    }

    #[test]
    fn a_lock_file_this_user_cannot_write_still_locks() {
        // Root made it 0644 on an earlier run; a run as another user opens it
        // read-only, which a local flock accepts (NFS does not). Run as root,
        // the file opens read-write, so only `just test`'s rerun as nobody
        // reaches the fallback.
        let dir = TempDir::new("lock_read_only");
        let path = dir.join(LOCK_FILE);
        fs::write(&path, b"").expect("create lock file");
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms).expect("chmod 0444");
        let _first = acquire(&dir).expect("first run locks");
        let err = acquire(&dir).err().expect("second run is refused");
        assert!(err.is::<LockHeld>(), "{err}");
    }

    #[test]
    fn a_lock_file_that_cannot_be_created_names_the_refusal() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("lock_no_create");
        fs::set_permissions(&*dir, fs::Permissions::from_mode(0o555)).expect("chmod dir 0555");
        let writable = fs::write(dir.join("probe"), b"").is_ok();
        let err = acquire(&dir).err();
        fs::set_permissions(&*dir, fs::Permissions::from_mode(0o755)).expect("chmod dir back");
        if writable {
            return; // root writes anyway; `just test` reruns this as nobody
        }
        let err = err.expect("no lock file can be made").to_string();
        assert!(err.contains("ermission denied"), "{err}");
    }
}
