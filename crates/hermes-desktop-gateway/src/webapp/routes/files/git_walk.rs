use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::Instant;

use rustix::fs::{AtFlags, Dir, FileType, OFlags};

use super::fs::{fd_real_path, openat, stat_id};
use super::git_config::validate_git_dirs_ready;
use super::git_validate::{read_regular_fd, GITFILE_MAX_BYTES};
use super::roots::{has_refused_ancestor_id, is_refused_dev_ino, sensitive, DevIno};

#[cfg(test)]
mod test_seams;
#[cfg(test)]
pub(crate) use test_seams::{
    descend_git_subdir, descend_worktree_dir_for_test, validate_git_metadata,
    validate_git_metadata_with_refused, validate_head, walk_git_tree_bounded,
    worktree_walk_for_test,
};

pub(crate) const MAX_GIT_META_ENTRIES: usize = 10_000;
pub(crate) const MAX_GIT_META_DEPTH: usize = 32;

fn git_dirs_clean(
    git_dir_fd: &OwnedFd,
    common_dir_fd: &OwnedFd,
    refused_ids: &[DevIno],
) -> Option<bool> {
    let git_st = rustix::fs::fstat(git_dir_fd).ok()?;
    let common_st = rustix::fs::fstat(common_dir_fd).ok()?;
    let git_real = fd_real_path(git_dir_fd)?;
    let common_real = fd_real_path(common_dir_fd)?;
    if is_refused_dev_ino(stat_id(&git_st), refused_ids)
        || is_refused_dev_ino(stat_id(&common_st), refused_ids)
        || has_refused_ancestor_id(&git_real, None, refused_ids)
        || has_refused_ancestor_id(&common_real, None, refused_ids)
    {
        return None;
    }
    Some(stat_id(&git_st) == stat_id(&common_st))
}

/// Validates `git_dir_fd` and `common_dir_fd` before spawning `git`: bounded traversal rejecting
/// any symlink, special file, sensitive relative path, refused-inode file or directory,
/// `objects/info/{alternates, http-alternates}`, validating `HEAD`, and parsing `config` /
/// `config.worktree` in pure Rust.
pub(crate) fn validate_git_metadata_until(
    git_dir_fd: &OwnedFd,
    common_dir_fd: &OwnedFd,
    has_no_lazy_fetch: bool,
    refused_ids: &[DevIno],
    deadline: Instant,
) -> Option<BTreeSet<String>> {
    if Instant::now() >= deadline {
        return None;
    }
    let same_dir = git_dirs_clean(git_dir_fd, common_dir_fd, refused_ids)?;
    let mut visited = 0usize;
    let id_set: HashSet<DevIno> = refused_ids.iter().copied().collect();
    let limits = WalkLimits {
        max_entries: MAX_GIT_META_ENTRIES,
        refused_ids: &id_set,
        deadline,
        skip_dot_git: false,
    };
    let mut rel_path = PathBuf::new();
    let mut git_ctx = WalkCtx {
        depth: 0,
        visited: &mut visited,
        alt_stage: 0,
        rel_path: &mut rel_path,
    };
    if !walk_git_tree_bounded_with(git_dir_fd.as_fd(), &mut git_ctx, limits) {
        return None;
    }
    if !same_dir {
        let mut common_rel = PathBuf::new();
        let mut common_ctx = WalkCtx {
            depth: 0,
            visited: &mut visited,
            alt_stage: 0,
            rel_path: &mut common_rel,
        };
        if !walk_git_tree_bounded_with(common_dir_fd.as_fd(), &mut common_ctx, limits) {
            return None;
        }
    }
    validate_git_dirs_ready(
        git_dir_fd,
        common_dir_fd,
        has_no_lazy_fetch,
        refused_ids,
        deadline,
    )
}

pub(crate) fn entry_kind_checked(
    dir_fd: BorrowedFd<'_>,
    name: &std::ffi::CStr,
    kind: FileType,
    alt_stage: u8,
) -> Option<FileType> {
    let bytes = name.to_bytes();
    if kind == FileType::Symlink {
        return None;
    }
    if alt_stage == 2
        && (bytes.eq_ignore_ascii_case(b"alternates")
            || bytes.eq_ignore_ascii_case(b"http-alternates"))
    {
        return None;
    }
    if kind == FileType::Unknown {
        let st = rustix::fs::statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        return Some(FileType::from_raw_mode(st.st_mode));
    }
    Some(kind)
}

fn regular_file_allowed(
    dir_fd: BorrowedFd<'_>,
    name: &std::ffi::CStr,
    refused_ids: &HashSet<DevIno>,
) -> bool {
    if refused_ids.is_empty() {
        return true;
    }
    rustix::fs::statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW)
        .ok()
        .is_some_and(|st| {
            FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
                && !refused_ids.contains(&stat_id(&st))
        })
}

/// `refused_ids` is a set: a walk looks up every entry, and the refused trees can hold many files.
#[derive(Clone, Copy)]
struct WalkLimits<'a> {
    max_entries: usize,
    refused_ids: &'a HashSet<DevIno>,
    deadline: Instant,
    skip_dot_git: bool,
}

struct WalkCtx<'a> {
    depth: usize,
    visited: &'a mut usize,
    alt_stage: u8,
    rel_path: &'a mut PathBuf,
}

fn descend_git_subdir_with(
    dir_fd: BorrowedFd<'_>,
    bytes: &[u8],
    ctx: &mut WalkCtx<'_>,
    limits: WalkLimits<'_>,
) -> bool {
    let next_stage = match ctx.alt_stage {
        0 if ctx.depth == 0 && bytes.eq_ignore_ascii_case(b"objects") => 1,
        1 if bytes.eq_ignore_ascii_case(b"info") => 2,
        _ => 0,
    };
    let Ok(sub) = openat(
        dir_fd,
        OsStr::from_bytes(bytes),
        OFlags::RDONLY | OFlags::DIRECTORY,
    ) else {
        return false;
    };
    if !limits.refused_ids.is_empty()
        && rustix::fs::fstat(&sub)
            .ok()
            .is_none_or(|st| limits.refused_ids.contains(&stat_id(&st)))
    {
        return false;
    }
    let mut sub_ctx = WalkCtx {
        depth: ctx.depth + 1,
        visited: ctx.visited,
        alt_stage: next_stage,
        rel_path: ctx.rel_path,
    };
    walk_git_tree_bounded_with(sub.as_fd(), &mut sub_ctx, limits)
}

fn check_walk_entry_kind(
    dir_fd: BorrowedFd<'_>,
    entry: &rustix::fs::DirEntry,
    ctx: &mut WalkCtx<'_>,
    limits: WalkLimits<'_>,
) -> Option<bool> {
    let kind = entry_kind_checked(dir_fd, entry.file_name(), entry.file_type(), ctx.alt_stage)?;
    Some(match kind {
        FileType::RegularFile => {
            regular_file_allowed(dir_fd, entry.file_name(), limits.refused_ids)
        }
        FileType::Directory => {
            descend_git_subdir_with(dir_fd, entry.file_name().to_bytes(), ctx, limits)
        }
        _ => false,
    })
}

fn check_walk_entry(
    dir_fd: BorrowedFd<'_>,
    entry: &rustix::fs::DirEntry,
    ctx: &mut WalkCtx<'_>,
    limits: WalkLimits<'_>,
) -> Option<bool> {
    let bytes = entry.file_name().to_bytes();
    if bytes == b"." || bytes == b".." {
        return Some(true);
    }
    *ctx.visited += 1;
    if *ctx.visited > limits.max_entries || Instant::now() >= limits.deadline {
        return Some(false);
    }
    ctx.rel_path.push(OsStr::from_bytes(bytes));
    let ok =
        !sensitive(ctx.rel_path) && check_walk_entry_kind(dir_fd, entry, ctx, limits) == Some(true);
    ctx.rel_path.pop();
    Some(ok)
}

fn walk_git_tree_bounded_with(
    dir_fd: BorrowedFd<'_>,
    ctx: &mut WalkCtx<'_>,
    limits: WalkLimits<'_>,
) -> bool {
    if ctx.depth > MAX_GIT_META_DEPTH || Instant::now() >= limits.deadline {
        return false;
    }
    let Ok(stream) = openat(dir_fd, OsStr::new("."), OFlags::RDONLY | OFlags::DIRECTORY)
        .and_then(|fd| Dir::new(fd).map_err(std::io::Error::from))
    else {
        return false;
    };
    for entry in stream {
        let Ok(entry) = entry else { return false };
        if check_walk_entry(dir_fd, &entry, ctx, limits) != Some(true) {
            return false;
        }
    }
    true
}

pub(crate) fn worktree_entry_kind(
    dir_fd: BorrowedFd<'_>,
    name: &std::ffi::CStr,
    kind: FileType,
) -> Option<FileType> {
    if kind == FileType::Unknown {
        let st = rustix::fs::statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        return Some(FileType::from_raw_mode(st.st_mode));
    }
    Some(kind)
}

fn descend_worktree_dir(
    dir_fd: BorrowedFd<'_>,
    name: &std::ffi::CStr,
    depth: usize,
    visited: &mut usize,
    limits: WalkLimits<'_>,
) -> bool {
    let Ok(sub) = openat(
        dir_fd,
        OsStr::from_bytes(name.to_bytes()),
        OFlags::RDONLY | OFlags::DIRECTORY,
    ) else {
        return false;
    };
    if rustix::fs::fstat(&sub)
        .ok()
        .is_none_or(|st| limits.refused_ids.contains(&stat_id(&st)))
    {
        return false;
    }
    walk_worktree_bounded(sub.as_fd(), depth + 1, visited, limits)
}

fn worktree_entry_clean(
    dir_fd: BorrowedFd<'_>,
    entry: &rustix::fs::DirEntry,
    depth: usize,
    visited: &mut usize,
    limits: WalkLimits<'_>,
) -> Option<bool> {
    let bytes = entry.file_name().to_bytes();
    if bytes == b"." || bytes == b".." || (limits.skip_dot_git && depth == 0 && bytes == b".git") {
        return Some(true);
    }
    *visited += 1;
    if *visited > limits.max_entries || Instant::now() >= limits.deadline {
        return Some(false);
    }
    let kind = worktree_entry_kind(dir_fd, entry.file_name(), entry.file_type())?;
    Some(match kind {
        FileType::Directory => {
            descend_worktree_dir(dir_fd, entry.file_name(), depth, visited, limits)
        }
        FileType::RegularFile => {
            regular_file_allowed(dir_fd, entry.file_name(), limits.refused_ids)
        }
        _ => true,
    })
}

fn walk_worktree_bounded(
    dir_fd: BorrowedFd<'_>,
    depth: usize,
    visited: &mut usize,
    limits: WalkLimits<'_>,
) -> bool {
    if depth > MAX_GIT_META_DEPTH || Instant::now() >= limits.deadline {
        return false;
    }
    let Ok(stream) = openat(dir_fd, OsStr::new("."), OFlags::RDONLY | OFlags::DIRECTORY)
        .and_then(|fd| Dir::new(fd).map_err(std::io::Error::from))
    else {
        return false;
    };
    for entry in stream {
        let Ok(entry) = entry else { return false };
        if worktree_entry_clean(dir_fd, &entry, depth, visited, limits) != Some(true) {
            return false;
        }
    }
    true
}

fn clean_of_refused_files(
    dir_fd: &OwnedFd,
    refused_file_ids: &[DevIno],
    skip_dot_git: bool,
    deadline: Instant,
) -> bool {
    if refused_file_ids.is_empty() {
        return true;
    }
    let mut visited = 0usize;
    let id_set: HashSet<DevIno> = refused_file_ids.iter().copied().collect();
    let limits = WalkLimits {
        max_entries: MAX_GIT_META_ENTRIES,
        refused_ids: &id_set,
        deadline,
        skip_dot_git,
    };
    walk_worktree_bounded(dir_fd.as_fd(), 0, &mut visited, limits)
}

/// Bounded `openat(..., O_NOFOLLOW)` traversal of `top_fd` (skipping `.git`) that rejects any
/// hardlink or file/directory alias matching a regular-file refused inode in `refused_file_ids`.
pub(crate) fn worktree_clean_of_refused_files(
    top_fd: &OwnedFd,
    refused_file_ids: &[DevIno],
    deadline: Instant,
) -> bool {
    clean_of_refused_files(top_fd, refused_file_ids, true, deadline)
}

#[cfg(target_os = "linux")]
pub(crate) fn dir_clean_of_refused_files(
    dir_fd: &OwnedFd,
    refused_file_ids: &[DevIno],
    deadline: Instant,
) -> bool {
    clean_of_refused_files(dir_fd, refused_file_ids, false, deadline)
}

pub(crate) fn validate_head_with_refused(git_dir_fd: &OwnedFd, refused_ids: &[DevIno]) -> bool {
    let Ok(fd) = openat(
        git_dir_fd,
        OsStr::new("HEAD"),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
    ) else {
        return false;
    };
    let Some(bytes) = read_regular_fd(fd, None, refused_ids, GITFILE_MAX_BYTES) else {
        return false;
    };
    let first = bytes.split(|&b| b == b'\n').next().unwrap_or(&[]);
    let line = first.strip_suffix(b"\r").unwrap_or(first);
    if let Some(after_ref) = line.strip_prefix(b"ref:") {
        let target = after_ref.trim_ascii_start();
        return target.starts_with(b"refs/")
            && !target.iter().any(|b| matches!(b, b'\0' | b'\n' | b'\r'));
    }
    matches!(line.len(), 40 | 64) && line.iter().all(u8::is_ascii_hexdigit)
}
