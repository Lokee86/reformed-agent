//! Crash-durable, symlink-safe, handle-anchored filesystem primitives and globally exclusive
//! OS-kernel per-skill mutation locks for skill proposals.
//!
//! Platform security & durability semantics:
//! - Both platforms retain verified open root directory handles (`File`) on `SkillProposalStore`
//!   for the lifetime of the store so ancestor symlink/junction swaps cannot redirect operations.
//! - On Unix, reads and directory scans use `openat`/`fdopendir`/`fstatat` with
//!   `O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, temp files use 128-bit unpredictable
//!   UUIDv4 names with open-fd `(st_dev, st_ino)` identity verification before `linkat`/`renameat`,
//!   and containing directory descriptors are `fsync`'d after every publish.
//! - On Windows, reads, directory scans and mutations use kernel handle-anchored
//!   `NtCreateFile(RootDirectory, OBJ_CASE_INSENSITIVE, FILE_OPEN_REPARSE_POINT)`,
//!   `GetFileInformationByHandleEx(FileFullDirectoryInfo)`, `NtSetInformationFile`
//!   (`FileLinkInformation` no-replace, `FileRenameInformation` replace) and
//!   `SetFileInformationByHandle(FileDispositionInfo)` unlink; temp files are synced before
//!   publish and both the published file handle and target directory handle (`FlushFileBuffers`)
//!   are flushed after publish to enforce crash-ordering barriers.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::guard::MAX_SINGLE_SKILL_FILE_BYTES;

use super::ProposalError;

#[cfg(unix)]
#[path = "proposals_fs_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "proposals_fs_win.rs"]
mod platform;

/// Upper bound on persisted proposal JSON records (original + proposed + diff + metadata).
pub(crate) const MAX_PROPOSAL_RECORD_BYTES: usize = MAX_SINGLE_SKILL_FILE_BYTES * 8 + 131_072;
/// Maximum serialised size allowed at initial staging, reserving headroom for lifecycle transitions.
pub(crate) const MAX_STAGED_PROPOSAL_RECORD_BYTES: usize = MAX_PROPOSAL_RECORD_BYTES - 128;

pub(super) const LOCKS_SUBDIR: &str = ".skill-locks";

/// OS-kernel-backed exclusive per-skill mutation lock rooted under `<skills_root>/.skill-locks/`.
pub(crate) struct SkillMutationLock {
    _file: File,
    locks_dir: File,
}

impl Drop for SkillMutationLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

impl SkillMutationLock {
    pub(super) fn from_locked_file(file: File, locks_dir: File) -> Self {
        Self {
            _file: file,
            locks_dir,
        }
    }

    pub(super) fn locks_dir(&self) -> &File {
        &self.locks_dir
    }
}

pub(super) fn next_temp_name() -> String {
    format!(".prop-{}.tmp", uuid::Uuid::new_v4().simple())
}

/// Opens a verified non-symlink/non-reparse directory handle alongside its canonical path.
pub(super) fn open_verified_dir_handle(dir: &Path) -> Result<(File, PathBuf), ProposalError> {
    platform::open_verified_dir_handle(dir)
}

/// Opens an existing non-symlink child directory relative to `parent`, or creates it when `create`.
pub(super) fn open_subdir_at(
    parent: &File,
    sub: &str,
    create: bool,
) -> Result<Option<File>, ProposalError> {
    platform::open_subdir_at(parent, sub, create)
}

/// Opens or creates a non-symlink child directory relative to `parent`.
pub(super) fn open_or_create_subdir(parent: &File, sub: &str) -> Result<File, ProposalError> {
    platform::open_or_create_subdir(parent, sub)
}

pub(super) fn map_try_lock_error(err: std::fs::TryLockError, lock_path: PathBuf) -> ProposalError {
    match err {
        std::fs::TryLockError::WouldBlock => ProposalError::LockBusy(lock_path),
        std::fs::TryLockError::Error(io) => ProposalError::Io(io.to_string()),
    }
}

/// Acquires the globally exclusive OS-kernel mutation lock for `skill_id` using a retained root handle.
pub(super) fn acquire_skill_mutation_lock_at(
    skills_dir: &File,
    skills_root_display: &Path,
    skill_id: &str,
) -> Result<SkillMutationLock, ProposalError> {
    platform::acquire_skill_mutation_lock_at(skills_dir, skills_root_display, skill_id)
}

/// Acquires the globally exclusive OS-kernel mutation lock for `skill_id` under `skills_root`.
pub(crate) fn acquire_skill_mutation_lock(
    skills_root: &Path,
    skill_id: &str,
) -> Result<SkillMutationLock, ProposalError> {
    let (root_dir, canon) = open_verified_dir_handle(skills_root)?;
    acquire_skill_mutation_lock_at(&root_dir, &canon, skill_id)
}

/// Lists `(name, is_real_dir)` entries directly from a retained open directory handle.
pub(super) fn list_dir_entries_at(dir: &File) -> Result<Vec<(String, bool)>, ProposalError> {
    platform::list_dir_entries_at(dir)
}

pub(super) fn regular_file_exists_contained_at(
    root_dir: &File,
    rel_components: &[&str],
) -> Result<bool, ProposalError> {
    Ok(platform::open_regular_nofollow_contained_at(root_dir, rel_components)?.is_some())
}

pub(super) fn read_optional_bounded_utf8_at(
    root_dir: &File,
    rel_components: &[&str],
    max_bytes: usize,
) -> Result<Option<String>, ProposalError> {
    let Some(file) = platform::open_regular_nofollow_contained_at(root_dir, rel_components)? else {
        return Ok(None);
    };
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(ProposalError::BudgetExceeded(format!(
            "file exceeds maximum byte limit of {max_bytes}"
        )));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| ProposalError::UnsafeFile("file is not valid UTF-8".into()))
}

/// Atomically publishes a brand-new file anchored to `root_dir` without replacing an existing file.
pub(super) fn write_atomic_no_replace_at(
    root_dir: &File,
    rel_dir: Option<&str>,
    file_name: &str,
    already_exists_id: &str,
    bytes: &[u8],
) -> Result<(), ProposalError> {
    platform::write_atomic_no_replace_at(root_dir, rel_dir, file_name, already_exists_id, bytes)
}

/// Atomically replaces a regular file anchored to `root_dir` (optionally in `rel_dir`).
pub(super) fn write_atomic_replace_contained_at(
    root_dir: &File,
    root_display: &Path,
    rel_dir: Option<&str>,
    file_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, ProposalError> {
    platform::write_atomic_replace_contained_at(root_dir, root_display, rel_dir, file_name, bytes)
}

fn resolve_abs_dir(dir: &Path) -> Result<PathBuf, std::io::Error> {
    let raw = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    let mut norm = PathBuf::new();
    for comp in raw.components() {
        if comp != std::path::Component::CurDir {
            norm.push(comp.as_os_str());
        }
    }
    Ok(norm)
}

fn sync_ancestor_chain_with<B, S>(
    abs_dir: &Path,
    mut same_boundary: B,
    mut sync_fn: S,
) -> Result<(), std::io::Error>
where
    B: FnMut(&Path, &Path) -> Result<bool, std::io::Error>,
    S: FnMut(&Path) -> Result<(), std::io::Error>,
{
    let Some(first_parent) = abs_dir.parent() else {
        return Ok(());
    };
    if first_parent.as_os_str().is_empty() || first_parent == abs_dir {
        return Ok(());
    }
    if same_boundary(abs_dir, first_parent)? {
        sync_fn(first_parent)?;
    } else {
        return Ok(());
    }
    let mut cursor = first_parent;
    while let Some(parent) = cursor.parent() {
        if parent.as_os_str().is_empty() || parent == cursor {
            break;
        }
        if !same_boundary(abs_dir, parent)? {
            break;
        }
        sync_fn(parent)?;
        cursor = parent;
    }
    Ok(())
}

fn sync_ancestor_chain(abs_dir: &Path) -> Result<(), std::io::Error> {
    #[cfg(windows)]
    if platform::sync_profile_ancestors(abs_dir)? {
        return Ok(());
    }
    sync_ancestor_chain_with(
        abs_dir,
        platform::same_sync_boundary,
        platform::sync_dir_exact,
    )
}

fn sync_parent_if_same_boundary(
    level: &Path,
    parent: &Path,
    same_boundary: impl Fn(&Path, &Path) -> Result<bool, std::io::Error>,
    sync_fn: impl Fn(&Path) -> Result<(), std::io::Error>,
) -> Result<(), std::io::Error> {
    if same_boundary(level, parent)? {
        sync_fn(parent)?;
    }
    Ok(())
}

fn sync_level_parent(level: &Path, parent: &Path) -> Result<(), std::io::Error> {
    sync_parent_if_same_boundary(
        level,
        parent,
        platform::same_sync_boundary,
        platform::sync_dir_exact,
    )
}

pub(super) fn ensure_dir_durable(dir: Option<&Path>) -> Result<(), std::io::Error> {
    ensure_dir_durable_with(dir, sync_ancestor_chain)
}

fn ensure_dir_durable_with(
    dir: Option<&Path>,
    sync_chain: impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let Some(dir) = dir else {
        return Ok(());
    };
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let abs = resolve_abs_dir(dir)?;
    if abs.exists() {
        let canon = std::fs::canonicalize(&abs)?;
        return sync_chain(&canon);
    }
    let mut missing = Vec::new();
    let mut cursor = abs.as_path();
    while let Some(parent) = cursor.parent() {
        if cursor.exists() {
            break;
        }
        missing.push(cursor);
        cursor = parent;
    }
    // A previous attempt may have made a directory but failed to flush
    // its parent. Retry those barriers before adding anything below it.
    #[cfg(windows)]
    sync_chain(&std::fs::canonicalize(cursor)?)?;
    for level in missing.into_iter().rev() {
        match platform::create_dir_private(level) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        sync_level_parent(level, parent_dir_for_sync(level))?;
    }
    let canon = std::fs::canonicalize(&abs)?;
    sync_chain(&canon)
}

pub(super) fn parent_dir_for_sync(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

#[cfg(test)]
mod ancestor_sync_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn failed_parent_barrier_blocks_descendants_until_a_retry_succeeds() {
        let base = tempfile::tempdir().unwrap();
        let partial = base.path().join("partly created");
        std::fs::create_dir(&partial).unwrap();
        let existing = std::fs::canonicalize(&partial).unwrap();
        let store = partial.join("store");

        for _ in 0..2 {
            let err = ensure_dir_durable_with(Some(&store), |dir| {
                assert_eq!(dir, existing);
                Err(std::io::ErrorKind::PermissionDenied.into())
            })
            .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(!store.exists());
        }
        ensure_dir_durable(Some(&store)).unwrap();
        assert!(store.is_dir());
        let leaf = std::fs::canonicalize(&store).unwrap();
        let err = ensure_dir_durable_with(Some(&store), |dir| {
            assert_eq!(dir, leaf);
            Err(std::io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        ensure_dir_durable(Some(&store)).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_volume_root_outside_the_profile_needs_no_parent_flush() {
        sync_ancestor_chain(Path::new(r"C:\")).unwrap();
    }

    #[test]
    fn sync_ancestor_chain_resolves_relative_paths_and_propagates_errors() {
        let cwd = std::env::current_dir().unwrap();
        let rel = Path::new("outer/inner/skills");
        let abs = resolve_abs_dir(rel).unwrap();
        assert_eq!(abs, cwd.join("outer").join("inner").join("skills"));

        // Walk stops cleanly at an explicit boundary (here: right after `cwd`) and visits every
        // required ancestor including `outer/inner`, `outer`, and `cwd`.
        let mut visited = Vec::new();
        sync_ancestor_chain_with(
            &abs,
            |_, candidate| Ok(candidate.starts_with(&cwd)),
            |p| {
                visited.push(p.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            visited,
            vec![
                cwd.join("outer").join("inner"),
                cwd.join("outer"),
                cwd.clone()
            ]
        );

        // Injected failure on a higher in-boundary ancestor MUST propagate (never swallowed).
        let fail_target = cwd.join("outer");
        let err = sync_ancestor_chain_with(
            &abs,
            |_, candidate| Ok(candidate.starts_with(&cwd)),
            |p| {
                if p == fail_target {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected sync failure",
                    ))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        // ParentDir (`..`) components canonicalise cleanly before ancestor-chain traversal.
        let base = tempfile::tempdir().unwrap();
        let real_a = base.path().join("real").join("a");
        std::fs::create_dir_all(&real_a).unwrap();
        let with_dotdot = real_a.join("..").join("a").join("skills");
        ensure_dir_durable(Some(&with_dotdot)).unwrap();
        assert!(real_a.join("skills").is_dir());

        #[cfg(windows)]
        assert!(!platform::same_sync_boundary(Path::new(r"C:\foo"), Path::new(r"C:\")).unwrap());

        #[cfg(unix)]
        {
            let alias = base.path().join("alias");
            std::os::unix::fs::symlink(&real_a, &alias).unwrap();
            ensure_dir_durable(Some(&alias.join("via-sym"))).unwrap();
            assert!(real_a.join("via-sym").is_dir());
        }

        // Edge cases: root path (no parent), single relative segment (empty parent), immediate
        // boundary stop, and empty path passed to ensure_dir_durable.
        sync_ancestor_chain_with(Path::new("/"), |_, _| Ok(true), |_| Ok(())).unwrap();
        sync_ancestor_chain_with(Path::new("leaf"), |_, _| Ok(true), |_| Ok(())).unwrap();
        sync_ancestor_chain_with(&abs, |_, _| Ok(false), |_| Ok(())).unwrap();
        sync_ancestor_chain_with(Path::new("a/b"), |_, _| Ok(true), |_| Ok(())).unwrap();
        let synced = std::cell::Cell::new(0usize);
        let record_sync = |_: &Path| {
            synced.set(synced.get() + 1);
            Ok(())
        };
        sync_parent_if_same_boundary(
            Path::new("a/b"),
            Path::new("a"),
            |_, _| Ok(true),
            record_sync,
        )
        .unwrap();
        sync_parent_if_same_boundary(
            Path::new("a/b"),
            Path::new("a"),
            |_, _| Ok(false),
            record_sync,
        )
        .unwrap();
        assert_eq!(synced.get(), 1);
        let io_lock = map_try_lock_error(
            std::fs::TryLockError::Error(std::io::Error::other("lock io")),
            PathBuf::from("x.lock"),
        );
        assert!(matches!(io_lock, ProposalError::Io(_)));
        ensure_dir_durable(Some(Path::new(""))).unwrap();
    }
}
