//! Aliases of refused trees that pathname and folder-identity checks miss: a hard link of a file
//! inside a refused folder, and (on Linux) a mount of part of one.

use std::collections::HashSet;
use std::ffi::{CStr, OsStr};
use std::io::ErrorKind;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, Dir, FileType, OFlags};

use super::fs::{fd_real_path, open_dir_walk, openat, stat_id};
use super::mount_snapshot::{overlay_touches, path_overlaps_refused_mount, MountSnapshot};
use super::roots::{DevIno, RefusedEntry};

/// The most entries a walk of the refused trees inspects, and how deep it goes, before it fails.
const MAX_REFUSED_TREE_ENTRIES: usize = 100_000;
const MAX_REFUSED_TREE_DEPTH: usize = 64;
/// How long one direct read may spend walking the refused trees.
const DIRECT_WALK_BUDGET: Duration = Duration::from_secs(2);

struct TreeWalk {
    ids: HashSet<DevIno>,
    visited: usize,
    deadline: Instant,
}

impl TreeWalk {
    fn in_time(&self) -> Option<()> {
        (Instant::now() < self.deadline).then_some(())
    }

    fn dir(&mut self, fd: BorrowedFd<'_>, depth: usize) -> Option<()> {
        self.in_time()?;
        let stream = openat(fd, OsStr::new("."), OFlags::RDONLY | OFlags::DIRECTORY).ok()?;
        for entry in Dir::new(stream).ok()? {
            self.entry(fd, entry.ok()?.file_name(), depth)?;
        }
        Some(())
    }

    fn entry(&mut self, dir: BorrowedFd<'_>, name: &CStr, depth: usize) -> Option<()> {
        if matches!(name.to_bytes(), b"." | b"..") {
            return Some(());
        }
        self.visited += 1;
        let within = self.visited <= MAX_REFUSED_TREE_ENTRIES && depth < MAX_REFUSED_TREE_DEPTH;
        within.then_some(())?;
        self.in_time()?;
        let st = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                let flags = OFlags::RDONLY | OFlags::DIRECTORY;
                let sub = openat(dir, OsStr::from_bytes(name.to_bytes()), flags).ok()?;
                self.dir(sub.as_fd(), depth + 1)
            }
            FileType::RegularFile => {
                self.ids.insert(stat_id(&st));
                Some(())
            }
            _ => Some(()),
        }
    }
}

/// The refused folder `r` opened for a walk: `Some(None)` when it is proven absent, or is a link
/// whose target is listed in `refused` itself; `None` when it exists but cannot be opened, or no
/// longer has its recorded identity.
fn refused_root(r: &RefusedEntry, refused: &[RefusedEntry]) -> Option<Option<OwnedFd>> {
    let Some(id) = r.dev_ino else {
        return match std::fs::canonicalize(&r.path) {
            Err(err) if err.kind() == ErrorKind::NotFound => Some(None),
            Ok(target) if target != r.path && refused.iter().any(|o| o.path == target) => {
                Some(None)
            }
            _ => None,
        };
    };
    let fd = open_dir_walk(&r.path).ok()?;
    (stat_id(&rustix::fs::fstat(&fd).ok()?) == id).then_some(Some(fd))
}

/// The identities of the regular files under the refused folders, walked without following links:
/// a hard link to one shows refused bytes under another name, and a link count can understate its
/// links. Every device is walked, as overlayfs reports a file's and its folder's devices
/// differently. `None` when a refused folder exists but cannot be walked, or a walk fails or passes
/// its limits or `deadline`, so callers refuse.
pub(crate) fn refused_tree_file_ids(
    refused: &[RefusedEntry],
    deadline: Instant,
) -> Option<HashSet<DevIno>> {
    let mut walk = TreeWalk {
        ids: HashSet::new(),
        visited: 0,
        deadline,
    };
    for r in refused.iter().filter(|r| !r.is_file) {
        if let Some(fd) = refused_root(r, refused)? {
            walk.dir(fd.as_fd(), 0)?;
        }
    }
    walk.in_time()?;
    Some(walk.ids)
}

/// Every refused identity, and those of the regular files: each refused file's own and those of
/// the files in refused folders, `tree_ids`, so no hard link of one reaches git.
pub(crate) fn refused_id_sets(
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
) -> (Vec<DevIno>, Vec<DevIno>) {
    let ids = refused.iter().filter_map(|r| r.dev_ino);
    let files = refused
        .iter()
        .filter(|r| r.is_file)
        .filter_map(|r| r.dev_ino);
    let tree = tree_ids.iter().copied();
    (
        ids.chain(tree.clone()).collect(),
        files.chain(tree).collect(),
    )
}

/// Whether an opened folder or file aliases a refused tree: it sits in a mount of part of one, an
/// overlay mount covers or lies beneath it or a refused folder, or it is the regular file whose
/// identity is `file`, found in one or not ruled out of one. A folder is otherwise checked as
/// itself only: a listing shows its own entries, and each is checked again when opened.
pub(crate) fn opened_alias_refused(
    fd: BorrowedFd<'_>,
    file: Option<DevIno>,
    refused: &[RefusedEntry],
    mounts: &MountSnapshot,
) -> bool {
    fd_real_path(fd).is_none_or(|real| {
        path_overlaps_refused_mount(&real, false, refused, mounts)
            || overlay_touches(&[real.as_path()], refused, mounts)
    }) || file.is_some_and(|id| {
        refused_tree_file_ids(refused, Instant::now() + DIRECT_WALK_BUDGET)
            .is_none_or(|ids| ids.contains(&id))
    })
}
