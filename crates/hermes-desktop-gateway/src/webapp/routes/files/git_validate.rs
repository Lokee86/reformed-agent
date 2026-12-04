use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

use rustix::fs::{AtFlags, FileType, OFlags, Stat};
use sha2::{Digest, Sha256};

use super::fs::{
    fd_real_path, open_dir_walk_under, open_resolved, openat, read_capped, stat_id, Opened,
};
use super::git_config::CONFIG_MAX_BYTES;
use super::git_walk::validate_git_metadata_until;
pub(crate) use super::mount_snapshot::{
    load_mount_snapshot, path_overlaps_refused_mount, MountSnapshot,
};
use super::roots::{
    blocked_entry, is_refused_dev_ino, relative_under_pinned, resolve, DevIno, Refusal,
    RefusedEntry, Resolved, Roots,
};
use crate::webapp::api::ApiError;

pub(crate) const GITFILE_MAX_BYTES: u64 = 4096;

/// A repository folder a git route names: checked as `fs/list` checks a folder and held open.
pub(crate) struct RepoDir {
    pub(crate) resolved: Resolved,
    pub(crate) fd: OwnedFd,
}

/// The repository folder a git route names: a folder inside a root, resolved as `fs/list` does.
pub(crate) fn open_repo_dir(
    raw: &str,
    roots: &Roots,
    home: Option<&Path>,
) -> Result<RepoDir, Refusal> {
    let resolved = resolve(raw, roots, home)?;
    match open_resolved(&resolved)? {
        Opened::Dir(fd) => Ok(RepoDir { resolved, fd }),
        Opened::File(..) => Err(Refusal::NotADirectory),
    }
}

pub(crate) fn repo_dir(raw: &str, roots: &Roots, home: Option<&Path>) -> Result<RepoDir, ApiError> {
    Ok(open_repo_dir(raw, roots, home)?)
}

pub(crate) struct DiscoveredRepo {
    pub(crate) top: PathBuf,
    pub(crate) top_fd: OwnedFd,
    pub(crate) git_dir_fd: OwnedFd,
    pub(crate) common_dir_fd: OwnedFd,
}

pub(crate) fn read_regular_fd(
    fd: OwnedFd,
    expected_st: Option<&Stat>,
    refused_ids: &[DevIno],
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let st = rustix::fs::fstat(&fd).ok()?;
    if expected_st.is_some_and(|exp| stat_id(&st) != stat_id(exp))
        || FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
        || is_refused_dev_ino(stat_id(&st), refused_ids)
        || st.st_size as u64 > max_bytes
    {
        return None;
    }
    #[cfg(test)]
    READS.with_borrow_mut(|reads| reads.push(stat_id(&st)));
    read_capped(std::fs::File::from(fd), max_bytes).ok()
}

#[cfg(test)]
thread_local! {
    static READS: std::cell::RefCell<Vec<DevIno>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` and returns, with its result, the identity of each file [`read_regular_fd`] read on
/// this thread meanwhile.
#[cfg(test)]
pub(crate) fn reads_during<R>(f: impl FnOnce() -> R) -> (R, Vec<DevIno>) {
    READS.with_borrow_mut(Vec::clear);
    let out = f();
    (out, READS.with_borrow_mut(std::mem::take))
}

fn check_ancestor_dir(
    cur_fd: &OwnedFd,
    dir: &RepoDir,
    root_id: super::roots::DevIno,
    at_root: bool,
    refused: &[RefusedEntry],
) -> Option<PathBuf> {
    let cur_real = fd_real_path(cur_fd)?;
    let cur_st = rustix::fs::fstat(cur_fd).ok()?;
    let icase = dir.resolved.case_insensitive;
    if cur_st.st_nlink == 0
        || relative_under_pinned(&cur_real, &dir.resolved.root, &*dir.resolved.root_fd).is_none()
        || blocked_entry(&cur_real, refused, icase.then_some(true))
        || is_refused_dev_ino(stat_id(&cur_st), &dir.resolved.refused_ids)
    {
        return None;
    }
    if at_root && (stat_id(&cur_st) != root_id || cur_real != dir.resolved.root) {
        return None;
    }
    Some(cur_real)
}

/// What discovery checks the repository against.
pub(crate) struct Discovery<'a> {
    pub(crate) dir: &'a RepoDir,
    pub(crate) refused: &'a [RefusedEntry],
    /// The regular files in the refused folders, refused as metadata.
    pub(crate) tree_ids: &'a HashSet<DevIno>,
    pub(crate) has_no_lazy_fetch: bool,
    pub(crate) deadline: Instant,
    pub(crate) mounts: &'a MountSnapshot,
}

/// Discovers and validates the enclosing repository in pure Rust without invoking `git`, walking
/// upward from `dir` via `openat(..., O_NOFOLLOW)` and stopping at `dir.resolved.root`.
#[cfg(test)]
pub(crate) fn discover_repo(
    dir: &RepoDir,
    refused: &[RefusedEntry],
    has_no_lazy_fetch: bool,
) -> Option<DiscoveredRepo> {
    discover_repo_until(
        dir,
        refused,
        has_no_lazy_fetch,
        Instant::now() + Duration::from_secs(10),
    )
}

#[cfg(test)]
pub(crate) fn discover_repo_until(
    dir: &RepoDir,
    refused: &[RefusedEntry],
    has_no_lazy_fetch: bool,
    deadline: Instant,
) -> Option<DiscoveredRepo> {
    discover_repo_until_with(dir, refused, &HashSet::new(), has_no_lazy_fetch, deadline)
}

/// Discovery with `tree_ids`, the regular files in the refused folders, refused as metadata.
#[cfg(test)]
pub(crate) fn discover_repo_until_with(
    dir: &RepoDir,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
    has_no_lazy_fetch: bool,
    deadline: Instant,
) -> Option<DiscoveredRepo> {
    let mounts = load_mount_snapshot(refused);
    discover_repo_with_mounts(&Discovery {
        dir,
        refused,
        tree_ids,
        has_no_lazy_fetch,
        deadline,
        mounts: &mounts,
    })
}

pub(crate) fn discover_repo_with_mounts(ctx: &Discovery<'_>) -> Option<DiscoveredRepo> {
    let (dir, deadline) = (ctx.dir, ctx.deadline);
    let root_id = stat_id(&rustix::fs::fstat(&*dir.resolved.root_fd).ok()?);
    let max_steps = dir.resolved.rel.components().count();
    let mut cur_fd = openat(&dir.fd, OsStr::new("."), OFlags::RDONLY | OFlags::DIRECTORY).ok()?;
    let mut step = 0usize;
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let at_root = step == max_steps;
        let cur_real = check_ancestor_dir(&cur_fd, dir, root_id, at_root, ctx.refused)?;
        match rustix::fs::statat(&cur_fd, ".git", AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) if step < max_steps => {
                cur_fd = openat(
                    &cur_fd,
                    OsStr::new(".."),
                    OFlags::RDONLY | OFlags::DIRECTORY,
                )
                .ok()?;
                step += 1;
            }
            Err(_) => return None,
            Ok(dot_git_st) => return open_found_repo(cur_fd, cur_real, dot_git_st, ctx),
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn open_dot_git_dir(
    top_fd: &OwnedFd,
    top: &Path,
    dot_git_st: &Stat,
    dir: &RepoDir,
    refused: &[RefusedEntry],
    refused_ids: &[DevIno],
) -> Option<(PathBuf, OwnedFd)> {
    let candidate = top.join(".git");
    if blocked_entry(
        &candidate,
        refused,
        dir.resolved.case_insensitive.then_some(true),
    ) {
        return None;
    }
    let fd = openat(
        top_fd,
        OsStr::new(".git"),
        OFlags::RDONLY | OFlags::DIRECTORY,
    )
    .ok()?;
    let st = rustix::fs::fstat(&fd).ok()?;
    if stat_id(&st) != stat_id(dot_git_st)
        || is_refused_dev_ino(stat_id(&st), refused_ids)
        || fd_real_path(&fd).as_deref() != Some(&candidate)
    {
        return None;
    }
    Some((candidate, fd))
}

fn open_dot_git_file(
    top_fd: &OwnedFd,
    top: &Path,
    dot_git_st: &Stat,
    dir: &RepoDir,
    refused: &[RefusedEntry],
    refused_ids: &[DevIno],
) -> Option<(PathBuf, OwnedFd)> {
    let fd = openat(
        top_fd,
        OsStr::new(".git"),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
    )
    .ok()?;
    let bytes = read_regular_fd(fd, Some(dot_git_st), refused_ids, GITFILE_MAX_BYTES)?;
    let target = parse_single_line_target(bytes.strip_prefix(b"gitdir: ")?)?;
    resolve_pinned_dir(top, target, dir, refused)
}

fn open_dot_git_entry(
    top_fd: &OwnedFd,
    top: &Path,
    dot_git_st: &Stat,
    dir: &RepoDir,
    refused: &[RefusedEntry],
    refused_ids: &[DevIno],
    mounts: &MountSnapshot,
) -> Option<(PathBuf, OwnedFd)> {
    let dot_git_is_dir = match FileType::from_raw_mode(dot_git_st.st_mode) {
        FileType::Directory => true,
        FileType::RegularFile => false,
        _ => return None,
    };
    if path_overlaps_refused_mount(top, true, refused, mounts)
        || path_overlaps_refused_mount(&top.join(".git"), dot_git_is_dir, refused, mounts)
    {
        return None;
    }
    if dot_git_is_dir {
        open_dot_git_dir(top_fd, top, dot_git_st, dir, refused, refused_ids)
    } else {
        open_dot_git_file(top_fd, top, dot_git_st, dir, refused, refused_ids)
    }
}

fn open_found_repo(
    top_fd: OwnedFd,
    top: PathBuf,
    dot_git_st: Stat,
    ctx: &Discovery<'_>,
) -> Option<DiscoveredRepo> {
    let (dir, refused, mounts) = (ctx.dir, ctx.refused, ctx.mounts);
    let mut refused_ids: Vec<DevIno> = dir.resolved.refused_ids.iter().copied().collect();
    refused_ids.extend(refused.iter().filter_map(|r| r.dev_ino));
    refused_ids.extend(ctx.tree_ids);
    if is_refused_dev_ino(stat_id(&dot_git_st), &refused_ids) {
        return None;
    }
    let (git_dir, git_dir_fd) = open_dot_git_entry(
        &top_fd,
        &top,
        &dot_git_st,
        dir,
        refused,
        &refused_ids,
        mounts,
    )?;
    if path_overlaps_refused_mount(&git_dir, true, refused, mounts) {
        return None;
    }
    let (common_dir, common_dir_fd) =
        resolve_commondir(&git_dir_fd, &git_dir, dir, refused, &refused_ids)?;
    if path_overlaps_refused_mount(&common_dir, true, refused, mounts) {
        return None;
    }
    validate_git_metadata_until(
        &git_dir_fd,
        &common_dir_fd,
        ctx.has_no_lazy_fetch,
        &refused_ids,
        ctx.deadline,
    )?;
    Some(DiscoveredRepo {
        top,
        top_fd,
        git_dir_fd,
        common_dir_fd,
    })
}

fn parse_single_line_target(raw: &[u8]) -> Option<&[u8]> {
    let trimmed = raw
        .strip_suffix(b"\r\n")
        .or_else(|| raw.strip_suffix(b"\n"))
        .unwrap_or(raw);
    if trimmed.is_empty()
        || trimmed.iter().all(|b| b.is_ascii_whitespace())
        || trimmed.iter().any(|b| matches!(b, b'\0' | b'\n' | b'\r'))
    {
        return None;
    }
    Some(trimmed)
}

pub(crate) fn resolve_pinned_dir(
    base_dir: &Path,
    raw_target: &[u8],
    dir: &RepoDir,
    refused: &[RefusedEntry],
) -> Option<(PathBuf, OwnedFd)> {
    let target_os = OsStr::from_bytes(raw_target);
    let candidate = if Path::new(target_os).is_relative() {
        base_dir.join(target_os)
    } else {
        PathBuf::from(target_os)
    };
    let canon = std::fs::canonicalize(&candidate).ok()?;
    if relative_under_pinned(&canon, &dir.resolved.root, &*dir.resolved.root_fd).is_none()
        || blocked_entry(
            &canon,
            refused,
            dir.resolved.case_insensitive.then_some(true),
        )
    {
        return None;
    }
    let fd = open_dir_walk_under(
        &*dir.resolved.root_fd,
        &dir.resolved.root,
        dir.resolved.case_insensitive,
        &canon,
        refused,
    )?;
    Some((canon, fd))
}

fn resolve_commondir(
    git_dir_fd: &OwnedFd,
    git_dir: &Path,
    dir: &RepoDir,
    refused: &[RefusedEntry],
    refused_ids: &[DevIno],
) -> Option<(PathBuf, OwnedFd)> {
    match openat(
        git_dir_fd,
        OsStr::new("commondir"),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
    ) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => openat(
            git_dir_fd,
            OsStr::new("."),
            OFlags::RDONLY | OFlags::DIRECTORY,
        )
        .ok()
        .map(|fd| (git_dir.to_path_buf(), fd)),
        Ok(fd) => {
            let target = read_commondir_bytes(fd, refused_ids)?;
            resolve_pinned_dir(git_dir, &target, dir, refused)
        }
        Err(_) => None,
    }
}

pub(crate) fn read_commondir_bytes(fd: OwnedFd, refused_ids: &[DevIno]) -> Option<Vec<u8>> {
    let bytes = read_regular_fd(fd, None, refused_ids, GITFILE_MAX_BYTES)?;
    parse_single_line_target(&bytes).map(<[u8]>::to_vec)
}

pub(crate) type MetaDigest = Option<(DevIno, [u8; 32])>;

fn hash_metadata_file(
    dir_fd: &OwnedFd,
    name: &str,
    refused_ids: &[DevIno],
    max_bytes: u64,
) -> Option<MetaDigest> {
    let fd = match openat(
        dir_fd,
        OsStr::new(name),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
    ) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Ok(fd) => fd,
        Err(_) => return None,
    };
    let st = rustix::fs::fstat(&fd).ok()?;
    let bytes = read_regular_fd(fd, Some(&st), refused_ids, max_bytes)?;
    Some(Some((stat_id(&st), Sha256::digest(&bytes).into())))
}

pub(crate) fn snapshot_metadata_until(
    git_dir_fd: &OwnedFd,
    common_dir_fd: &OwnedFd,
    refused_ids: &[DevIno],
    deadline: Instant,
) -> Option<[MetaDigest; 4]> {
    if Instant::now() >= deadline {
        return None;
    }
    let out = [
        hash_metadata_file(git_dir_fd, "HEAD", refused_ids, GITFILE_MAX_BYTES)?,
        hash_metadata_file(git_dir_fd, "commondir", refused_ids, GITFILE_MAX_BYTES)?,
        hash_metadata_file(common_dir_fd, "config", refused_ids, CONFIG_MAX_BYTES)?,
        hash_metadata_file(git_dir_fd, "config.worktree", refused_ids, CONFIG_MAX_BYTES)?,
    ];
    (Instant::now() < deadline).then_some(out)
}

#[cfg(test)]
pub(crate) fn snapshot_metadata_files(
    git_dir_fd: &OwnedFd,
    common_dir_fd: &OwnedFd,
) -> Option<[MetaDigest; 4]> {
    snapshot_metadata_until(
        git_dir_fd,
        common_dir_fd,
        &[],
        Instant::now() + Duration::from_secs(10),
    )
}
