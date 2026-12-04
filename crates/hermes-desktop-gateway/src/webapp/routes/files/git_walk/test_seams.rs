//! Entry points that let tests drive single steps of the metadata and work tree walks.

use std::collections::{BTreeSet, HashSet};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::super::roots::DevIno;
use super::{
    descend_git_subdir_with, descend_worktree_dir, validate_git_metadata_until,
    validate_head_with_refused, walk_git_tree_bounded_with, walk_worktree_bounded, WalkCtx,
    WalkLimits, MAX_GIT_META_ENTRIES,
};

pub(crate) fn validate_git_metadata_with_refused(
    git_dir_fd: &OwnedFd,
    common_dir_fd: &OwnedFd,
    has_no_lazy_fetch: bool,
    refused_ids: &[DevIno],
) -> Option<BTreeSet<String>> {
    validate_git_metadata_until(
        git_dir_fd,
        common_dir_fd,
        has_no_lazy_fetch,
        refused_ids,
        Instant::now() + Duration::from_secs(10),
    )
}

pub(crate) fn validate_git_metadata(
    git_dir_fd: &OwnedFd,
    common_dir_fd: &OwnedFd,
    has_no_lazy_fetch: bool,
) -> Option<BTreeSet<String>> {
    validate_git_metadata_with_refused(git_dir_fd, common_dir_fd, has_no_lazy_fetch, &[])
}

pub(crate) fn descend_git_subdir(
    dir_fd: BorrowedFd<'_>,
    bytes: &[u8],
    depth: usize,
    visited: &mut usize,
    alt_stage: u8,
    max_entries: usize,
) -> bool {
    let limits = WalkLimits {
        max_entries,
        refused_ids: &HashSet::new(),
        deadline: Instant::now() + Duration::from_secs(10),
        skip_dot_git: false,
    };
    let mut rel_path = PathBuf::new();
    let mut ctx = WalkCtx {
        depth,
        visited,
        alt_stage,
        rel_path: &mut rel_path,
    };
    descend_git_subdir_with(dir_fd, bytes, &mut ctx, limits)
}

pub(crate) fn walk_git_tree_bounded(
    dir_fd: BorrowedFd<'_>,
    depth: usize,
    visited: &mut usize,
    alt_stage: u8,
    max_entries: usize,
) -> bool {
    let limits = WalkLimits {
        max_entries,
        refused_ids: &HashSet::new(),
        deadline: Instant::now() + Duration::from_secs(10),
        skip_dot_git: false,
    };
    let mut rel_path = PathBuf::new();
    let mut ctx = WalkCtx {
        depth,
        visited,
        alt_stage,
        rel_path: &mut rel_path,
    };
    walk_git_tree_bounded_with(dir_fd, &mut ctx, limits)
}

pub(crate) fn worktree_walk_for_test(
    top_fd: &OwnedFd,
    depth: usize,
    refused_file_ids: &[DevIno],
    max_entries: usize,
    deadline: Instant,
) -> bool {
    let mut visited = 0usize;
    walk_worktree_bounded(
        top_fd.as_fd(),
        depth,
        &mut visited,
        WalkLimits {
            max_entries,
            refused_ids: &refused_file_ids.iter().copied().collect(),
            deadline,
            skip_dot_git: true,
        },
    )
}

pub(crate) fn descend_worktree_dir_for_test(
    dir_fd: BorrowedFd<'_>,
    name: &std::ffi::CStr,
    refused_file_ids: &[DevIno],
    deadline: Instant,
) -> bool {
    let mut visited = 0usize;
    descend_worktree_dir(
        dir_fd,
        name,
        0,
        &mut visited,
        WalkLimits {
            max_entries: MAX_GIT_META_ENTRIES,
            refused_ids: &refused_file_ids.iter().copied().collect(),
            deadline,
            skip_dot_git: true,
        },
    )
}

pub(crate) fn validate_head(git_dir_fd: &OwnedFd) -> bool {
    validate_head_with_refused(git_dir_fd, &[])
}
