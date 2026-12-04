use std::collections::{BTreeSet, HashSet};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use rustix::fs::AtFlags;

use super::fs::{open_dir_walk_under, stat_id};
use super::git::PinnedRepo;
use super::git_sandbox::{
    apply_git_env, apply_git_isolation, probe_guard, resolve_git_binary, resolve_git_candidate,
    run_git_capped, SandboxedGit,
};
use super::roots::{any_ancestor_refused_id, same_root_prefix, DevIno, RefusedEntry};
use hermes_core::git::{GitRead, LazyFetchGuard};

// `/usr/bin/git` on macOS is an `xcselect` shim that forks and execs Xcode/CommandLineTools `git`,
// which may also invoke built-in `git` subcommands; Seatbelt retains fork/exec strictly under read-only
// toolchain prefixes while denying `network*`, all writes except `/dev/null`, and any `process-exec`
// under repository or refused trees. Pre- and post-execution descriptor checks narrow concurrent
// same-UID pathname swaps (an inherent CLI `git` same-UID boundary limitation).
const SEATBELT_PROLOGUE: &str = "(version 1)\n(deny default)\n(deny network*)\n(allow process-fork)\n(allow sysctl-read)\n(allow mach-lookup)\n(allow file-read-metadata)\n";

fn seatbelt_quote(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out.push('"');
    Some(out)
}

/// A refused path the profile cannot quote refuses the profile: other granted trees, such as
/// `/opt/homebrew`, may hold it.
fn append_seatbelt_denies(profile: &mut String, refused: &[RefusedEntry]) -> Option<()> {
    for entry in refused {
        if !entry.path.is_absolute() || entry.path.parent().is_none() {
            continue;
        }
        let q = seatbelt_quote(&entry.path)?;
        profile.push_str(&format!(
            "(deny file-read* (subpath {q}))\n(deny process-exec (subpath {q}))\n"
        ));
    }
    Some(())
}

pub(crate) fn build_seatbelt_profile(
    git_bin: &Path,
    top_real: &Path,
    git_real: &Path,
    common_real: &Path,
    refused: &[RefusedEntry],
) -> Option<String> {
    seatbelt_profile(git_bin, &[top_real, git_real, common_real], refused)
}

/// The profile granting the toolchain and the folders `repo` read-only, none of them executable,
/// and denying `refused`. With no folder it is the version probe's profile.
/// It grants the root folder entry itself, not its subtree: without it dyld aborts every start.
fn seatbelt_profile(git_bin: &Path, repo: &[&Path], refused: &[RefusedEntry]) -> Option<String> {
    let git_bin_dir = seatbelt_quote(git_bin.parent()?)?;
    let repo_q = repo
        .iter()
        .map(|dir| Some(format!(" (subpath {})", seatbelt_quote(dir)?)))
        .collect::<Option<String>>()?;
    let mut profile = format!(
        "{SEATBELT_PROLOGUE}(allow process-exec (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/System\") (subpath \"/Library\") (subpath \"/opt/homebrew\") (subpath \"/usr/local\") (subpath \"/Applications/Xcode.app\") (subpath {git_bin_dir}))\n(allow file-map-executable (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/System\") (subpath \"/Library\") (subpath \"/opt/homebrew\") (subpath \"/usr/local\") (subpath \"/Applications/Xcode.app\") (subpath {git_bin_dir}))\n(allow file-read* (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/System\") (subpath \"/Library\") (subpath \"/opt/homebrew\") (subpath \"/usr/local\") (subpath \"/Applications/Xcode.app\") (subpath \"/private/var/db\") (literal \"/\") (literal \"/dev/null\") (literal \"/dev/urandom\") (subpath {git_bin_dir}){repo_q})\n(allow file-write* (literal \"/dev/null\"))\n"
    );
    if !repo.is_empty() {
        profile.push_str(&format!("(deny process-exec{repo_q})\n"));
    }
    append_seatbelt_denies(&mut profile, refused)?;
    Some(profile)
}

fn verify_dir_reopen(
    repo: &PinnedRepo,
    fd: &OwnedFd,
    path: &Path,
    refused: &[RefusedEntry],
) -> Option<()> {
    let reopened = open_dir_walk_under(
        &*repo.root_fd,
        &repo.root,
        repo.case_insensitive,
        path,
        refused,
    )?;
    let st_orig = rustix::fs::fstat(fd).ok()?;
    let st_new = rustix::fs::fstat(&reopened).ok()?;
    (stat_id(&st_orig) == stat_id(&st_new)).then_some(())
}

fn verify_macos_dirs(
    repo: &PinnedRepo,
    refused: &[RefusedEntry],
) -> Option<(PathBuf, PathBuf, PathBuf, bool)> {
    let dirs = repo.verified_dirs(refused)?;
    let dot_git_ok = rustix::fs::statat(&repo.top_fd, ".git", AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|s| stat_id(&s) == dirs.git_id);
    let in_place_standard =
        dot_git_ok && dirs.git_id == dirs.common_id && dirs.git_real == dirs.top_real.join(".git");
    // Always re-verify `top_fd`, `git_dir_fd`, and `common_dir_fd` right before spawn; macOS
    // Seatbelt takes paths rather than `/proc/self/fd`.
    verify_dir_reopen(repo, &repo.top_fd, &dirs.top_real, refused)?;
    verify_dir_reopen(repo, &repo.git_dir_fd, &dirs.git_real, refused)?;
    verify_dir_reopen(repo, &repo.common_dir_fd, &dirs.common_real, refused)?;
    Some((
        dirs.top_real,
        dirs.git_real,
        dirs.common_real,
        in_place_standard,
    ))
}

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Whether git as found on `PATH` (`candidate`) or as run (`canonical`) is refused: by path, by a
/// refused ancestor, or by identity, a refused folder's or that of a file in one (`tree_ids`).
pub(crate) fn git_refused(
    candidate: &Path,
    canonical: &Path,
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
) -> bool {
    let Ok(st) = rustix::fs::stat(canonical) else {
        return true;
    };
    let id = stat_id(&st);
    tree_ids.contains(&id)
        || [candidate, canonical].into_iter().any(|path| {
            any_ancestor_refused_id(path, None, refused)
                || refused.iter().any(|r| {
                    r.dev_ino == Some(id) || same_root_prefix(path, &r.path, r.case_insensitive)
                })
        })
}

/// The lazy-fetch guard of a git that can start under Seatbelt clear of `refused` and `tree_ids`,
/// probed by `deadline` under the profile repository commands get, with no repository folder.
/// Runtime objects are not pinned: the profile grants the toolchain prefixes and denies the
/// refused folders by path.
pub(crate) fn sandbox_ready(
    refused: &[RefusedEntry],
    tree_ids: &HashSet<DevIno>,
    deadline: Instant,
) -> Option<LazyFetchGuard> {
    let sandbox_exec = Path::new(SANDBOX_EXEC);
    let (candidate, git_bin) = resolve_git_candidate()?;
    if !sandbox_exec.is_file() || git_refused(&candidate, &git_bin, refused, tree_ids) {
        return None;
    }
    let profile = seatbelt_profile(&git_bin, &[], refused)?;
    probe_guard(|args| {
        let mut cmd = Command::new(sandbox_exec);
        cmd.arg("-p")
            .arg(&profile)
            .arg(&git_bin)
            .stdin(Stdio::null());
        apply_git_env(&mut cmd, &BTreeSet::new());
        run_git_capped(SandboxedGit { cmd, _guard: None }, args, deadline)
    })
}

pub(crate) fn build_sandboxed_command(
    guard: LazyFetchGuard,
    read: GitRead,
    drivers: &BTreeSet<String>,
    repo: &PinnedRepo,
    refused: &[RefusedEntry],
) -> Option<SandboxedGit> {
    let sandbox_exec = Path::new(SANDBOX_EXEC);
    if !sandbox_exec.is_file() {
        return None;
    }
    let git_bin = resolve_git_binary()?;
    let (top_real, git_real, common_real, in_place_standard) = verify_macos_dirs(repo, refused)?;
    let profile = build_seatbelt_profile(&git_bin, &top_real, &git_real, &common_real, refused)?;
    let mut cmd = Command::new(sandbox_exec);
    cmd.arg("-p").arg(&profile).arg(&git_bin);
    apply_git_isolation(&mut cmd, guard, read, drivers);
    cmd.env("GIT_WORK_TREE", ".");
    if in_place_standard {
        cmd.env("GIT_DIR", ".git").env("GIT_COMMON_DIR", ".git");
    } else {
        cmd.env("GIT_DIR", &git_real)
            .env("GIT_COMMON_DIR", &common_real);
    }
    let top_raw = repo.top_fd.as_raw_fd();
    // SAFETY: runs post-fork before exec; `fchdir` is async-signal-safe.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        cmd.pre_exec(move || {
            if libc::fchdir(top_raw) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Some(SandboxedGit { cmd, _guard: None })
}
