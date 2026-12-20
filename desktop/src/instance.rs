//! Zero-D-Bus single-instance lock: an advisory file lock on `<home>/desktop.lock`,
//! held for the process lifetime and released automatically on drop or exit.

use std::fmt;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::path::PathBuf;

/// Lock filename inside the active Hermes home directory.
pub const LOCK_FILE: &str = "desktop.lock";

/// Holds the advisory single-instance lock until dropped.
#[derive(Debug)]
pub struct InstanceLock {
    file: File,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // Explicit unlock ensures a concurrently forked child cannot keep the flock alive.
        let _ = self.file.unlock();
    }
}

/// Failure while preparing the home directory or acquiring the lock file.
#[derive(Debug)]
pub struct LockError {
    /// Lock file path, or the home directory when `creating_home` is true.
    pub path: PathBuf,
    /// Underlying OS error.
    pub source: io::Error,
    /// True when creating the missing home directory itself failed.
    pub creating_home: bool,
}

impl LockError {
    /// Returns true when another desktop instance currently holds the lock.
    #[must_use]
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

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Acquires `<home>/desktop.lock` without blocking and without D-Bus.
pub fn acquire(home: &Path) -> Result<InstanceLock, LockError> {
    if !home.exists() {
        create_dir_owner_only(home).map_err(|source| LockError {
            path: home.to_path_buf(),
            source,
            creating_home: true,
        })?;
    }
    let path = home.join(LOCK_FILE);
    let make_err = |source| LockError {
        path: path.clone(),
        source,
        creating_home: false,
    };
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(make_err)?;
    file.try_lock().map_err(io::Error::from).map_err(make_err)?;
    Ok(InstanceLock { file })
}

#[cfg(unix)]
fn create_dir_owner_only(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_dir_owner_only(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;

    use tempfile::TempDir;

    use super::LOCK_FILE;
    use super::acquire;

    #[test]
    fn acquires_blocks_second_instance_and_releases_on_drop() {
        let temp = TempDir::new().expect("tempdir should create");
        let home = temp.path().join("hermes-home");

        let first = acquire(&home).expect("first lock acquisition should succeed");
        let second = acquire(&home).expect_err("second lock acquisition must conflict");
        assert!(second.already_open(), "conflict must report already_open");
        assert!(
            second.to_string().contains("already open"),
            "display message must describe existing instance"
        );
        assert!(second.source().is_some(), "error must preserve io source");

        drop(first);
        let third = acquire(&home).expect("lock should succeed after drop");
        drop(third);
    }

    #[test]
    fn reports_creating_home_error_when_parent_is_a_file() {
        let temp = TempDir::new().expect("tempdir should create");
        let blocker = temp.path().join("blocker");
        fs::write(&blocker, b"x").expect("blocker file should write");
        let impossible_home = blocker.join("nested");

        let err = acquire(&impossible_home).expect_err("nested home under file must fail");
        assert!(err.creating_home, "failure must flag creating_home");
        assert!(!err.already_open(), "home creation failure is not conflict");
        assert!(
            err.to_string().contains("Couldn't create the home"),
            "display must mention home creation failure"
        );
    }

    #[test]
    fn reports_open_error_when_lock_path_is_a_directory() {
        let temp = TempDir::new().expect("tempdir should create");
        let dir_lock = temp.path().join(LOCK_FILE);
        fs::create_dir(&dir_lock).expect("lock directory obstacle should create");

        let err = acquire(temp.path()).expect_err("directory at lock path must fail");
        assert!(!err.creating_home, "home already existed");
        assert!(!err.already_open(), "directory obstacle is not WouldBlock");
        assert!(
            err.to_string().contains("Couldn't take the lock"),
            "display must describe generic lock failure"
        );
    }
}
