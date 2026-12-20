//! One window per Hermes home: an advisory lock on `<home>/desktop.lock`,
//! held for the life of the process and released by the operating system when
//! it ends, however it ends.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::{fmt, io};

pub const LOCK_FILE: &str = "desktop.lock";

/// Holds the lock until dropped.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // Explicit unlock ensures a concurrently forked child cannot keep the flock alive.
        let _ = self._file.unlock();
    }
}

#[derive(Debug)]
pub struct LockError {
    /// The lock file, or the home when `creating_home`.
    pub path: PathBuf,
    pub source: io::Error,
    /// The home was missing and could not be created.
    pub creating_home: bool,
}

impl LockError {
    /// Another process holds the lock.
    pub fn already_open(&self) -> bool {
        self.source.kind() == io::ErrorKind::WouldBlock
    }
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.creating_home {
            write!(
                f,
                "Couldn't create the home {}: {}",
                self.path.display(),
                self.source
            )
        } else if self.already_open() {
            write!(
                f,
                "Reformed Agent Desktop is already open for this home (lock {}). Switch to that window.",
                self.path.display()
            )
        } else {
            write!(
                f,
                "Couldn't take the lock {}: {}",
                self.path.display(),
                self.source
            )
        }
    }
}

/// Locks `<home>/desktop.lock` without waiting. A missing `home` is created
/// owner-only; an existing one is left as it is, as the gateway does.
pub fn acquire(home: &Path) -> Result<InstanceLock, LockError> {
    if !home.exists() {
        hermes_config::create_dir_owner_only(home).map_err(|source| LockError {
            path: home.to_path_buf(),
            source,
            creating_home: true,
        })?;
    }
    let path = home.join(LOCK_FILE);
    let error = |source| LockError {
        path: path.clone(),
        source,
        creating_home: false,
    };
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(error)?;
    file.try_lock().map_err(io::Error::from).map_err(error)?;
    Ok(InstanceLock { _file: file })
}
