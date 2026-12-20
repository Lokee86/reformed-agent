use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermes_core::git::{GitRead, LazyFetchGuard};
use rustix::fs::OFlags;
use serde_json::{json, Value};

use super::fs::{fd_real_path, openat, stat_id};
pub(crate) use super::git_parse::classify;
use super::git_parse::{
    filter_status_entries, git_pathspecs_entries, numstat_counts_bytes, parse_branch_headers,
    with_pathspecs,
};
#[cfg(test)]
pub(crate) use super::git_parse::{
    git_pathspecs, git_pathspecs_with, hidden_repo_path_with, numstat_counts, walk_entries,
};
#[cfg(test)]
use super::git_sandbox::SandboxedGit;
use super::git_sandbox::{build_sandboxed_command, run_git_capped, sandbox_ready};
pub(crate) use super::git_untracked::sum_untracked_until;
#[cfg(test)]
pub(crate) use super::git_untracked::{
    untracked_lines, untracked_lines_pinned, untracked_lines_pinned_until, untracked_lines_with,
    UNTRACKED_LINE_MAX_BYTES,
};
use super::git_validate::{
    discover_repo_with_mounts, load_mount_snapshot, path_overlaps_refused_mount,
    read_commondir_bytes, snapshot_metadata_until, Discovery, MetaDigest, MountSnapshot,
};
pub(crate) use super::git_validate::{open_repo_dir, repo_dir, RepoDir};
use super::git_walk::{validate_git_metadata_until, worktree_clean_of_refused_files};
use super::mount_snapshot::overlay_touches;
use super::refused_alias::{refused_id_sets, refused_tree_file_ids};
use super::roots::{
    any_ancestor_refused_id, blocked_entry, is_refused_dev_ino, refresh_refused,
    relative_under_pinned, DevIno, RefusedEntry,
};

pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(5);
const GIT_STATUS_BUDGET: Duration = Duration::from_secs(10);
const STATUS_FILES_MAX: usize = 200;

/// A ref as `rev-parse` may take it: plain ref characters, no option and no range.
pub(crate) fn valid_ref(r: &str) -> bool {
    (1..=256).contains(&r.len())
        && !r.starts_with('-')
        && !r.contains("..")
        && r.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/@{}^~-".contains(&b))
}

/// `status` options as `git/status` runs it. A submodule has its own configuration, which the
/// overrides do not reach, so status never looks inside one: `=all` follows and outranks the
/// `=dirty` guard [`GitRead::Status`] puts first.
pub(crate) const STATUS_ARGS: [&str; 4] = [
    "--porcelain=v2",
    "--branch",
    "-z",
    "--ignore-submodules=all",
];

/// The line counts of tracked changes, never inside a submodule.
pub(crate) const DIFF_ARGS: [&str; 6] = [
    "--no-ext-diff",
    "--no-textconv",
    "--numstat",
    "-z",
    "--ignore-submodules=all",
    "HEAD",
];

/// `rev-parse` options for a ref `valid_ref` passed, after `--end-of-options` all the same.
pub(crate) fn rev_parse_args(wanted: &str) -> [&str; 3] {
    ["--verify", "--end-of-options", wanted]
}

/// A validated repository whose work tree, git folder and common folder are held as open
/// descriptors, pinning subsequent git commands against `.git` and directory swaps.
pub(crate) struct PinnedRepo {
    pub(crate) root: PathBuf,
    pub(crate) root_fd: Arc<OwnedFd>,
    pub(crate) case_insensitive: bool,
    pub(crate) top: PathBuf,
    pub(crate) top_fd: OwnedFd,
    pub(crate) git_dir_fd: OwnedFd,
    pub(crate) common_dir_fd: OwnedFd,
    guard: LazyFetchGuard,
    refused: Vec<RefusedEntry>,
    /// The regular files in the refused folders when the repository was opened, walked before any
    /// of its metadata was read.
    pub(crate) tree_ids: HashSet<DevIno>,
}

#[derive(PartialEq, Eq)]
pub(crate) struct VerifiedRepoDirs {
    pub(crate) top_id: DevIno,
    pub(crate) top_real: PathBuf,
    pub(crate) git_id: DevIno,
    pub(crate) git_real: PathBuf,
    pub(crate) common_id: DevIno,
    pub(crate) common_real: PathBuf,
}

pub(crate) struct RepoSnapshot {
    dirs: VerifiedRepoDirs,
    digests: [MetaDigest; 4],
    drivers: BTreeSet<String>,
    refused_ids: Vec<DevIno>,
    refused_file_ids: Vec<DevIno>,
}

impl PinnedRepo {
    fn commondir_check(&self, refused_ids: &[DevIno]) -> Option<bool> {
        let git_real = fd_real_path(&self.git_dir_fd)?;
        let common_real = fd_real_path(&self.common_dir_fd)?;
        Some(
            match openat(
                &self.git_dir_fd,
                OsStr::new("commondir"),
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
            ) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => common_real == git_real,
                Ok(fd) => {
                    let target = read_commondir_bytes(fd, refused_ids)?;
                    let joined = git_real.join(OsStr::from_bytes(&target));
                    std::fs::canonicalize(joined).ok().as_ref() == Some(&common_real)
                }
                Err(_) => false,
            },
        )
    }

    pub(crate) fn verified_dirs(&self, refused: &[RefusedEntry]) -> Option<VerifiedRepoDirs> {
        self.verified_dirs_with(refused, &load_mount_snapshot(refused))
    }

    /// The repository folders, each still inside the root and clear of the refused folders, their
    /// mounts and any overlay mount, checked before git or a snapshot reads them.
    pub(crate) fn verified_dirs_with(
        &self,
        refused: &[RefusedEntry],
        mounts: &MountSnapshot,
    ) -> Option<VerifiedRepoDirs> {
        let refused_ids: Vec<DevIno> = refused
            .iter()
            .chain(self.refused.iter())
            .filter_map(|r| r.dev_ino)
            .chain(self.tree_ids.iter().copied())
            .collect();
        let top_real = fd_real_path(&self.top_fd)?;
        let git_real = fd_real_path(&self.git_dir_fd)?;
        let common_real = fd_real_path(&self.common_dir_fd)?;
        let top_id = stat_id(&rustix::fs::fstat(&self.top_fd).ok()?);
        let git_id = stat_id(&rustix::fs::fstat(&self.git_dir_fd).ok()?);
        let common_id = stat_id(&rustix::fs::fstat(&self.common_dir_fd).ok()?);
        for (real, id) in [
            (&top_real, top_id),
            (&git_real, git_id),
            (&common_real, common_id),
        ] {
            if relative_under_pinned(real, &self.root, &*self.root_fd).is_none()
                || is_refused_dev_ino(id, &refused_ids)
                || blocked_entry(real, refused, self.case_insensitive.then_some(true))
                || any_ancestor_refused_id(real, None, refused)
                || path_overlaps_refused_mount(real, true, refused, mounts)
            {
                return None;
            }
        }
        let paths = [&top_real, &git_real, &common_real].map(PathBuf::as_path);
        if overlay_touches(&paths, refused, mounts) {
            return None;
        }
        if !self.commondir_check(&refused_ids).unwrap_or(false) {
            return None;
        }
        Some(VerifiedRepoDirs {
            top_id,
            top_real,
            git_id,
            git_real,
            common_id,
            common_real,
        })
    }

    pub(crate) fn snapshot_and_verify(
        &self,
        refused: &[RefusedEntry],
        deadline: Instant,
    ) -> Option<RepoSnapshot> {
        if Instant::now() >= deadline {
            return None;
        }
        let dirs = self.verified_dirs(refused)?;
        let (refused_ids, refused_file_ids) = refused_id_sets(refused, &self.tree_ids);
        let has_flag = self.guard == LazyFetchGuard::Flag;
        let drivers = validate_git_metadata_until(
            &self.git_dir_fd,
            &self.common_dir_fd,
            has_flag,
            &refused_ids,
            deadline,
        )?;
        if !worktree_clean_of_refused_files(&self.top_fd, &refused_file_ids, deadline) {
            return None;
        }
        let (git_fd, com_fd) = (&self.git_dir_fd, &self.common_dir_fd);
        let digests = snapshot_metadata_until(git_fd, com_fd, &refused_ids, deadline)?;
        Some(RepoSnapshot {
            dirs,
            digests,
            drivers,
            refused_ids,
            refused_file_ids,
        })
    }

    fn verify_unchanged(
        &self,
        pre: &RepoSnapshot,
        refused: &[RefusedEntry],
        deadline: Instant,
    ) -> bool {
        if Instant::now() >= deadline {
            return false;
        }
        let Some(dirs) = self.verified_dirs(refused) else {
            return false;
        };
        dirs == pre.dirs
            && worktree_clean_of_refused_files(&self.top_fd, &pre.refused_file_ids, deadline)
            && snapshot_metadata_until(
                &self.git_dir_fd,
                &self.common_dir_fd,
                &pre.refused_ids,
                deadline,
            )
            .as_ref()
                == Some(&pre.digests)
    }

    #[cfg(test)]
    pub(crate) fn git(&self, read: GitRead) -> Option<SandboxedGit> {
        let live_refused = refresh_refused(&self.refused)?;
        let snap = self.snapshot_and_verify(&live_refused, Instant::now() + GIT_TIMEOUT)?;
        build_sandboxed_command(self.guard, read, &snap.drivers, self, &live_refused)
    }

    #[cfg(test)]
    pub(crate) fn out_until_with<S: AsRef<OsStr>>(
        &self,
        read: GitRead,
        args: &[S],
        deadline: Instant,
        refused: &[RefusedEntry],
        after_run: impl FnOnce(),
    ) -> Option<(bool, Vec<u8>)> {
        self.out_until_inner(read, args, deadline, refused, after_run)
    }

    fn out_until<S: AsRef<OsStr>>(
        &self,
        read: GitRead,
        args: &[S],
        deadline: Instant,
        refused: &[RefusedEntry],
    ) -> Option<(bool, Vec<u8>)> {
        self.out_until_inner(read, args, deadline, refused, || {})
    }

    fn out_until_inner<S: AsRef<OsStr>>(
        &self,
        read: GitRead,
        args: &[S],
        deadline: Instant,
        refused: &[RefusedEntry],
        after_run: impl FnOnce(),
    ) -> Option<(bool, Vec<u8>)> {
        deadline.checked_duration_since(Instant::now())?;
        let live_refused = refresh_refused(refused)?;
        let pre = self.snapshot_and_verify(&live_refused, deadline)?;
        let cmd = build_sandboxed_command(self.guard, read, &pre.drivers, self, &live_refused)?;
        let res = run_git_capped(cmd, args, deadline.min(Instant::now() + GIT_TIMEOUT))?;
        after_run();
        if !self.verify_unchanged(&pre, &live_refused, deadline) {
            return None;
        }
        Some(res)
    }

    #[cfg(test)]
    pub(crate) fn line(&self, read: GitRead, args: &[&str]) -> Option<String> {
        self.line_until(read, args, Instant::now() + GIT_TIMEOUT)
    }

    fn line_until(&self, read: GitRead, args: &[&str], deadline: Instant) -> Option<String> {
        let (true, out) = self.out_until(read, args, deadline, &self.refused)? else {
            return None;
        };
        let first = out.split(|&b| b == b'\n').next()?;
        let text = std::str::from_utf8(first).ok()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}

/// Validates that `dir` sits inside a repository whose work tree, git folder and common folder
/// stay inside the allowed root, outside `refused` and sensitive trees, and anchored to an
/// ancestor of `dir` carrying its own `.git` entry without unsafe metadata, then pins descriptors.
pub(crate) fn open_repo_until(
    dir: &RepoDir,
    refused: &[RefusedEntry],
    deadline: Instant,
) -> Option<PinnedRepo> {
    open_repo_with(dir, refused, deadline, sandbox_ready, load_mount_snapshot)
}

/// [`open_repo_until`] with the mount table `mounts` and `ready`, which gives the lazy-fetch guard
/// of a git it found can run sandboxed clear of the refused folders, probed in that sandbox. No
/// overlay may cover or lie beneath the root or a refused folder, and the refused folders are
/// walked, before `ready` runs or any repository metadata is read.
pub(crate) fn open_repo_with(
    dir: &RepoDir,
    refused: &[RefusedEntry],
    deadline: Instant,
    ready: impl FnOnce(&[RefusedEntry], &HashSet<DevIno>, Instant) -> Option<LazyFetchGuard>,
    mounts: impl FnOnce(&[RefusedEntry]) -> MountSnapshot,
) -> Option<PinnedRepo> {
    deadline.checked_duration_since(Instant::now())?;
    let live_refused = refresh_refused(refused)?;
    let mounts = mounts(&live_refused);
    if overlay_touches(&[dir.resolved.root.as_path()], &live_refused, &mounts) {
        return None;
    }
    let tree_ids = refused_tree_file_ids(&live_refused, deadline)?;
    let guard = ready(&live_refused, &tree_ids, deadline)?;
    let disc = discover_repo_with_mounts(&Discovery {
        dir,
        refused: &live_refused,
        tree_ids: &tree_ids,
        has_no_lazy_fetch: guard == LazyFetchGuard::Flag,
        deadline,
        mounts: &mounts,
    })?;
    (Instant::now() < deadline).then_some(PinnedRepo {
        root: dir.resolved.root.clone(),
        root_fd: Arc::clone(&dir.resolved.root_fd),
        case_insensitive: dir.resolved.case_insensitive,
        top: disc.top,
        top_fd: disc.top_fd,
        git_dir_fd: disc.git_dir_fd,
        common_dir_fd: disc.common_dir_fd,
        guard,
        refused: live_refused.into_owned(),
        tree_ids,
    })
}

#[cfg(test)]
pub(crate) fn open_repo(dir: &RepoDir, refused: &[RefusedEntry]) -> Option<PinnedRepo> {
    open_repo_until(dir, refused, Instant::now() + GIT_STATUS_BUDGET)
}

/// Resolves a single ref under one total `GIT_TIMEOUT` budget covering discovery, validation,
/// sandbox execution, and post-run verification.
pub(crate) fn rev_parse_ref(
    dir: &RepoDir,
    refused: &[RefusedEntry],
    wanted: &str,
) -> Option<String> {
    let deadline = Instant::now() + GIT_TIMEOUT;
    let repo = open_repo_until(dir, refused, deadline)?;
    repo.line_until(GitRead::RevParse, &rev_parse_args(wanted), deadline)
}

fn default_branch(repo: &PinnedRepo, deadline: Instant) -> Option<String> {
    if let Some(branch) = repo
        .line_until(
            GitRead::RevParse,
            &["--abbrev-ref", "origin/HEAD"],
            deadline,
        )
        .and_then(|head| {
            head.strip_prefix("origin/")
                .filter(|b| !b.is_empty() && *b != "HEAD")
                .map(str::to_owned)
        })
    {
        return Some(branch);
    }
    [
        "refs/heads/main",
        "refs/heads/master",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ]
    .into_iter()
    .find(|r| {
        repo.out_until(
            GitRead::RevParse,
            &["--verify", "--quiet", *r],
            deadline,
            &repo.refused,
        )
        .is_some_and(|(ok, _)| ok)
    })
    .map(|r| r.rsplit('/').next().unwrap_or(r).to_owned())
}

fn diff_counts_if_head(
    repo: &PinnedRepo,
    specs: &[OsString],
    has_head: bool,
    deadline: Instant,
    refused: &[RefusedEntry],
) -> Option<(u64, u64)> {
    if !has_head {
        return Some((0, 0));
    }
    let diff_args = with_pathspecs(&DIFF_ARGS, specs);
    let (_, diff_out) = repo
        .out_until(GitRead::Diff, &diff_args, deadline, refused)
        .filter(|(ok, _)| *ok)?;
    Some(numstat_counts_bytes(
        &diff_out,
        &repo.top,
        repo.case_insensitive,
        refused,
    ))
}

pub(crate) fn repo_status_pinned_until(
    repo: &PinnedRepo,
    refused: &[RefusedEntry],
    deadline: Instant,
) -> Option<Value> {
    repo_status_pinned_until_with(repo, refused, deadline, || {})
}

pub(crate) fn repo_status_pinned_until_with(
    repo: &PinnedRepo,
    refused: &[RefusedEntry],
    deadline: Instant,
    after_default: impl FnOnce(),
) -> Option<Value> {
    let specs = git_pathspecs_entries(&repo.top, repo.case_insensitive, refused);
    let status_args = with_pathspecs(&STATUS_ARGS, &specs);
    let (_, raw) = repo
        .out_until(GitRead::Status, &status_args, deadline, refused)
        .filter(|(ok, _)| *ok)?;
    let (branch, detached, ahead, behind, has_head) = parse_branch_headers(&raw);
    let entries = filter_status_entries(&raw, &repo.top, repo.case_insensitive, refused);
    let files: Vec<Value> = entries
        .iter()
        .map(|(t, xy, p)| classify(*t, xy, p))
        .collect();
    let (diff_added, removed) = diff_counts_if_head(repo, &specs, has_head, deadline, refused)?;
    let added = diff_added.saturating_add(sum_untracked_until(repo, &entries, refused, deadline)?);
    let branch_default = default_branch(repo, deadline);
    after_default();
    if Instant::now() >= deadline {
        return None;
    }
    let count = |flag: &str| files.iter().filter(|f| f[flag] == true).count();
    Some(json!({
        "branch": branch,
        "defaultBranch": branch_default,
        "detached": detached,
        "ahead": ahead,
        "behind": behind,
        "staged": count("staged"),
        "unstaged": count("unstaged"),
        "untracked": count("untracked"),
        "conflicted": count("conflicted"),
        "changed": files.len(),
        "added": added,
        "removed": removed,
        "files": files.into_iter().take(STATUS_FILES_MAX).collect::<Vec<_>>(),
    }))
}

/// Upstream's `repo_status` on an already-pinned repository: refused and sensitive paths are
/// excluded at git execution and filtered defensively from parsed output. Fails closed (`None`)
/// if `git diff` fails, times out, or metadata mutates during execution.
#[cfg(test)]
pub(crate) fn repo_status_pinned(repo: &PinnedRepo, refused: &[RefusedEntry]) -> Option<Value> {
    repo_status_pinned_until(repo, refused, Instant::now() + GIT_STATUS_BUDGET)
}

/// Upstream's `repo_status`: `None` for a folder outside any repository.
pub(crate) fn repo_status(dir: &RepoDir, refused: &[RefusedEntry]) -> Option<Value> {
    let deadline = Instant::now() + GIT_STATUS_BUDGET;
    let repo = open_repo_until(dir, refused, deadline)?;
    repo_status_pinned_until(&repo, &repo.refused, deadline)
}

#[test]
fn post_read_verification_rejects_an_unchanged_snapshot_after_its_deadline() {
    use super::tests::{at, commit_all, roots, run, tree};

    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    let roots = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &roots, Some(&t.root)).unwrap();
    let pinned = open_repo(&dir, &roots.refused).unwrap();
    let deadline = Instant::now() + GIT_TIMEOUT;
    let snapshot = pinned
        .snapshot_and_verify(&roots.refused, deadline)
        .unwrap();
    assert!(pinned.verify_unchanged(&snapshot, &roots.refused, deadline));
    assert!(!pinned.verify_unchanged(&snapshot, &roots.refused, Instant::now()));
}
