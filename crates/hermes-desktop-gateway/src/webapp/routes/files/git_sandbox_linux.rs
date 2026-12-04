use std::collections::{BTreeSet, HashSet};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::FileType;

use super::fs::stat_id;
use super::git::PinnedRepo;
use super::git_mount::{mount_overlaps_refused, overlay_in_play, read_self_mountinfo, MountInfo};
use super::git_sandbox::{
    apply_git_env, apply_git_isolation, resolve_git_binary, syscall_ok, SandboxedGit,
};
use super::git_sandbox_elf::{pin_system_path, read_pinned, runtime_files_with};
use super::roots::{same_root_prefix, DevIno, RefusedEntry};
use hermes_core::git::{GitRead, LazyFetchGuard};

const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: libc::c_uint = 1;
const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;
const ACCESS_READ_EXEC_DIR: u64 = (1 << 0) | (1 << 2) | (1 << 3);
pub(crate) const ACCESS_READ_EXEC_FILE: u64 = (1 << 0) | (1 << 2);
pub(crate) const ACCESS_READ_FILE: u64 = 1 << 2;
const ACCESS_DEV_NULL: u64 = (1 << 1) | (1 << 2) | LANDLOCK_ACCESS_FS_TRUNCATE;
const ACCESS_REPO_DIR: u64 = (1 << 2) | (1 << 3);
pub(crate) const LANDLOCK_HANDLED_FS_V1: u64 = (1 << 13) - 1;
pub(crate) const LANDLOCK_HANDLED_FS_V2: u64 = (1 << 14) - 1;
pub(crate) const LANDLOCK_HANDLED_FS_V3: u64 = (1 << 15) - 1;
pub(crate) const LANDLOCK_HANDLED_NET_V4: u64 = (1 << 0) | (1 << 1);

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: libc::c_int,
}

fn add_landlock_fd(ruleset: &OwnedFd, fd: impl AsFd, access: u64) -> Option<()> {
    let attr = LandlockPathBeneathAttr {
        allowed_access: access,
        parent_fd: fd.as_fd().as_raw_fd(),
    };
    // SAFETY: `ruleset` and `parent_fd` are valid open descriptors and `attr` is initialized.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const LandlockPathBeneathAttr,
            0 as libc::c_uint,
        )
    };
    (rc == 0).then_some(())
}

pub(crate) fn allow_system_path_with(
    ruleset: &OwnedFd,
    path: &Path,
    want: FileType,
    access: u64,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
    mountinfo: Option<&[MountInfo]>,
) -> Option<()> {
    match pin_system_path(path, want, refused, tree_ids, mountinfo)? {
        Some(fd) => add_landlock_fd(ruleset, &fd, access),
        None => Some(()),
    }
}

#[cfg(test)]
pub(crate) fn allow_system_path(
    ruleset: &OwnedFd,
    path: &Path,
    want: FileType,
    access: u64,
    refused: &[RefusedEntry],
) -> Option<()> {
    let mounts = (!refused.is_empty()).then(read_self_mountinfo).flatten();
    let none = HashSet::new();
    allow_system_path_with(
        ruleset,
        path,
        want,
        access,
        refused,
        &none,
        mounts.as_deref(),
    )
}

fn allow_git_bin_paths(
    ruleset: &OwnedFd,
    git_bin: &Path,
    fs_mask: u64,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
    mounts: Option<&[MountInfo]>,
) -> Option<()> {
    let dir_acc = ACCESS_READ_EXEC_DIR & fs_mask;
    let file_acc = ACCESS_READ_EXEC_FILE & fs_mask;
    allow_system_path_with(
        ruleset,
        git_bin,
        FileType::RegularFile,
        file_acc,
        refused,
        tree_ids,
        mounts,
    )?;
    for rel in ["libexec/git-core", "lib/git-core"] {
        if let Some(core) = git_bin
            .parent()
            .and_then(Path::parent)
            .map(|prefix| prefix.join(rel))
            .filter(|dir| dir.is_dir())
        {
            allow_system_path_with(
                ruleset,
                &core,
                FileType::Directory,
                dir_acc,
                refused,
                tree_ids,
                mounts,
            )?;
        }
    }
    Some(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn allow_runtime_paths_masked(
    ruleset: &OwnedFd,
    git_bin: &Path,
    sys_paths: &[(PathBuf, u64)],
    dev_null: &Path,
    dev_urandom: &Path,
    fs_mask: u64,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
) -> Option<()> {
    let mounts = (!refused.is_empty()).then(read_self_mountinfo).flatten();
    for (sys, access) in sys_paths {
        allow_system_path_with(
            ruleset,
            sys,
            FileType::RegularFile,
            access & fs_mask,
            refused,
            tree_ids,
            mounts.as_deref(),
        )?;
    }
    allow_git_bin_paths(
        ruleset,
        git_bin,
        fs_mask,
        refused,
        tree_ids,
        mounts.as_deref(),
    )?;
    for (dev, access) in [
        (dev_null, ACCESS_DEV_NULL & fs_mask),
        (dev_urandom, ACCESS_READ_FILE & fs_mask),
    ] {
        allow_system_path_with(
            ruleset,
            dev,
            FileType::CharacterDevice,
            access,
            refused,
            tree_ids,
            mounts.as_deref(),
        )?;
    }
    Some(())
}

#[cfg(test)]
pub(crate) fn allow_runtime_paths_with(
    ruleset: &OwnedFd,
    git_bin: &Path,
    sys_paths: &[(PathBuf, u64)],
    dev_null: &Path,
    dev_urandom: &Path,
    refused: &[RefusedEntry],
) -> Option<()> {
    allow_runtime_paths_masked(
        ruleset,
        git_bin,
        sys_paths,
        dev_null,
        dev_urandom,
        LANDLOCK_HANDLED_FS_V1,
        refused,
        &HashSet::new(),
    )
}

fn allow_runtime_paths(
    ruleset: &OwnedFd,
    git_bin: &Path,
    fs_mask: u64,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
) -> Option<()> {
    let mounts = (!refused.is_empty()).then(read_self_mountinfo).flatten();
    let files = runtime_files_with(git_bin, refused, tree_ids, mounts.as_deref(), read_pinned)?;
    allow_runtime_paths_masked(
        ruleset,
        git_bin,
        &files,
        Path::new("/dev/null"),
        Path::new("/dev/urandom"),
        fs_mask,
        refused,
        tree_ids,
    )
}

pub(crate) fn ruleset_spec_for_abi(abi: i64) -> Option<(u64, u64, usize)> {
    match abi {
        ..=0 => None,
        1 => Some((LANDLOCK_HANDLED_FS_V1, 0, std::mem::size_of::<u64>())),
        2 => Some((LANDLOCK_HANDLED_FS_V2, 0, std::mem::size_of::<u64>())),
        3 => Some((LANDLOCK_HANDLED_FS_V3, 0, std::mem::size_of::<u64>())),
        _ => Some((
            LANDLOCK_HANDLED_FS_V3,
            LANDLOCK_HANDLED_NET_V4,
            std::mem::size_of::<LandlockRulesetAttr>(),
        )),
    }
}

pub(crate) fn landlock_abi() -> i64 {
    // SAFETY: `LANDLOCK_CREATE_RULESET_VERSION` queries the kernel ABI version with null attr.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<LandlockRulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        ) as i64
    }
}

fn new_ruleset(
    handled_access_fs: u64,
    handled_access_net: u64,
    attr_size: usize,
) -> Option<OwnedFd> {
    let attr = LandlockRulesetAttr {
        handled_access_fs,
        handled_access_net,
    };
    // SAFETY: `attr` is initialized and `attr_size` matches the selected Landlock ABI layout.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let raw = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const LandlockRulesetAttr,
            attr_size,
            0 as libc::c_uint,
        )
    };
    if raw < 0 {
        return None;
    }
    // SAFETY: `raw` is a newly created descriptor from `landlock_create_ruleset`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    Some(unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) })
}

fn fill_ruleset(
    ruleset: OwnedFd,
    git_bin: &Path,
    repo: &PinnedRepo,
    handled_access_fs: u64,
    refused: &[RefusedEntry],
) -> Option<OwnedFd> {
    allow_runtime_paths(
        &ruleset,
        git_bin,
        handled_access_fs,
        refused,
        &repo.tree_ids,
    )?;
    add_landlock_fd(&ruleset, &repo.top_fd, ACCESS_REPO_DIR)?;
    add_landlock_fd(&ruleset, &repo.git_dir_fd, ACCESS_REPO_DIR)?;
    let git_st = rustix::fs::fstat(&repo.git_dir_fd).ok()?;
    let common_st = rustix::fs::fstat(&repo.common_dir_fd).ok()?;
    if stat_id(&git_st) != stat_id(&common_st) {
        add_landlock_fd(&ruleset, &repo.common_dir_fd, ACCESS_REPO_DIR)?;
    }
    Some(ruleset)
}

#[cfg(test)]
pub(crate) fn create_ruleset_with_access(
    git_bin: &Path,
    repo: &PinnedRepo,
    handled_access_fs: u64,
) -> Option<OwnedFd> {
    let ruleset = new_ruleset(handled_access_fs, 0, std::mem::size_of::<u64>())?;
    fill_ruleset(ruleset, git_bin, repo, handled_access_fs, &[])
}

/// The highest ruleset up to `max_abi` the kernel can create, with its handled file accesses.
fn new_ruleset_for_abi(max_abi: i64) -> Option<(OwnedFd, u64)> {
    [4, 3, 2, 1]
        .into_iter()
        .filter(|&v| v <= max_abi)
        .filter_map(ruleset_spec_for_abi)
        .find_map(|(fs, net, sz)| Some((new_ruleset(fs, net, sz)?, fs)))
}

/// Falls back to a lower ABI only when the kernel cannot create the ruleset: any later refusal
/// refuses, so a ruleset never silently loses its network rules.
pub(crate) fn create_ruleset_for_abi(
    git_bin: &Path,
    repo: &PinnedRepo,
    max_abi: i64,
    refused: &[RefusedEntry],
) -> Option<(OwnedFd, u64)> {
    let (ruleset, fs) = new_ruleset_for_abi(max_abi)?;
    fill_ruleset(ruleset, git_bin, repo, fs, refused).map(|fd| (fd, fs))
}

pub(crate) fn check_repo_sandbox_isolation_with(
    repo: &PinnedRepo,
    refused: &[RefusedEntry],
    mountinfo: Option<&[MountInfo]>,
) -> Option<()> {
    let dirs = repo.verified_dirs(refused)?;
    let repo_paths = [&dirs.top_real, &dirs.git_real, &dirs.common_real].map(PathBuf::as_path);
    if overlay_in_play(repo_paths, refused, mountinfo) {
        return None;
    }
    for (real, id) in [
        (&dirs.top_real, dirs.top_id),
        (&dirs.git_real, dirs.git_id),
        (&dirs.common_real, dirs.common_id),
    ] {
        if refused.iter().any(|r| {
            let icase = repo.case_insensitive || r.case_insensitive;
            r.dev_ino == Some(id)
                || same_root_prefix(&r.path, real, icase)
                || same_root_prefix(real, &r.path, icase)
        }) || mount_overlaps_refused(real, true, refused, mountinfo)
        {
            return None;
        }
    }
    Some(())
}

/// Fails closed whenever any refused path, inode, or mount alias overlaps `top_fd`,
/// `git_dir_fd`, or `common_dir_fd` (since Landlock cannot carve nested denied subtrees out).
pub(crate) fn check_repo_sandbox_isolation(
    repo: &PinnedRepo,
    refused: &[RefusedEntry],
) -> Option<()> {
    let mounts = (!refused.is_empty()).then(read_self_mountinfo).flatten();
    check_repo_sandbox_isolation_with(repo, refused, mounts.as_deref())
}

pub(crate) fn apply_landlock_child_fds(
    top_raw: libc::c_int,
    git_raw: libc::c_int,
    common_raw: libc::c_int,
    ruleset_raw: libc::c_int,
) -> std::io::Result<()> {
    // SAFETY: performs only async-signal-safe syscalls on integer descriptors passed to child.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        for fd in [top_raw, git_raw, common_raw] {
            syscall_ok(libc::fcntl(fd, libc::F_SETFD, 0 as libc::c_int) != -1)?;
        }
        syscall_ok(libc::fchdir(top_raw) != -1)?;
    }
    restrict_self(ruleset_raw)
}

/// Applies the ruleset `ruleset_raw` to the calling process. An error leaves the process
/// unconfined, so a pre-exec caller fails the spawn and nothing runs.
fn restrict_self(ruleset_raw: libc::c_int) -> std::io::Result<()> {
    // SAFETY: performs only async-signal-safe syscalls on an integer descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        syscall_ok(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0)?;
        let rc = libc::syscall(
            libc::SYS_landlock_restrict_self,
            ruleset_raw as libc::c_long,
            0 as libc::c_uint,
        );
        syscall_ok(rc == 0)?;
        let _ = libc::close(ruleset_raw);
    }
    Ok(())
}

fn attach_linux_pre_exec(
    cmd: &mut Command,
    top_raw: libc::c_int,
    git_raw: libc::c_int,
    common_raw: libc::c_int,
    ruleset_raw: libc::c_int,
) {
    // SAFETY: runs post-fork before exec; `apply_landlock_child_fds` runs async-signal-safe syscalls.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        cmd.pre_exec(move || apply_landlock_child_fds(top_raw, git_raw, common_raw, ruleset_raw));
    }
}

/// `git_bin` confined by `ruleset`, with the cleared environment repository commands get: the
/// version probe's command. Nothing runs unless the ruleset applies.
pub(crate) fn probe_command(git_bin: &Path, ruleset: OwnedFd) -> SandboxedGit {
    let mut cmd = Command::new(git_bin);
    apply_git_env(&mut cmd, &BTreeSet::new());
    cmd.stdin(Stdio::null());
    let ruleset_raw = ruleset.as_raw_fd();
    // SAFETY: runs post-fork before exec; `restrict_self` runs async-signal-safe syscalls.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        cmd.pre_exec(move || restrict_self(ruleset_raw));
    }
    SandboxedGit {
        cmd,
        _guard: Some(ruleset),
    }
}

/// The version probe sandboxed as repository commands are, with the same runtime grants up to
/// `max_abi` and no repository folder.
pub(crate) fn build_probe_command(
    git_bin: &Path,
    max_abi: i64,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
) -> Option<SandboxedGit> {
    let (ruleset, fs) = new_ruleset_for_abi(max_abi)?;
    allow_runtime_paths(&ruleset, git_bin, fs, refused, tree_ids)?;
    Some(probe_command(git_bin, ruleset))
}

pub(crate) fn build_sandboxed_command(
    guard: LazyFetchGuard,
    read: GitRead,
    drivers: &BTreeSet<String>,
    repo: &PinnedRepo,
    refused: &[RefusedEntry],
) -> Option<SandboxedGit> {
    check_repo_sandbox_isolation(repo, refused)?;
    let git_bin = resolve_git_binary()?;
    let (ruleset, _) = create_ruleset_for_abi(&git_bin, repo, landlock_abi(), refused)?;
    let top_raw = repo.top_fd.as_raw_fd();
    let git_raw = repo.git_dir_fd.as_raw_fd();
    let common_raw = repo.common_dir_fd.as_raw_fd();
    let mut cmd = Command::new(&git_bin);
    apply_git_isolation(&mut cmd, guard, read, drivers);
    cmd.env("GIT_WORK_TREE", format!("/proc/self/fd/{top_raw}"))
        .env("GIT_DIR", format!("/proc/self/fd/{git_raw}"))
        .env("GIT_COMMON_DIR", format!("/proc/self/fd/{common_raw}"));
    attach_linux_pre_exec(&mut cmd, top_raw, git_raw, common_raw, ruleset.as_raw_fd());
    Some(SandboxedGit {
        cmd,
        _guard: Some(ruleset),
    })
}
