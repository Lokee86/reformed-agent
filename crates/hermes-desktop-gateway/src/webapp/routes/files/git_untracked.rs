//! Line counts of the untracked files `git status` names, read from the pinned root without
//! following a link.

use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;

#[cfg(test)]
use super::fs::open_dir_walk;
use super::fs::{open_resolved, read_capped, Opened};
use super::git::PinnedRepo;
#[cfg(test)]
use super::git::GIT_TIMEOUT;
#[cfg(test)]
use super::roots::blocked_with;
use super::roots::{blocked_entry, relative_under, RefusedEntry, Resolved};

const UNTRACKED_SCAN_CAP: usize = 200;
pub(crate) const UNTRACKED_LINE_MAX_BYTES: u64 = 1024 * 1024;

pub(crate) fn untracked_lines_pinned_until(
    repo: &PinnedRepo,
    rel: &str,
    refused: &[RefusedEntry],
    deadline: Instant,
) -> Option<u64> {
    if Instant::now() >= deadline {
        return None;
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Some(0);
    }
    let path = repo.top.join(rel_path);
    if blocked_entry(&path, refused, repo.case_insensitive.then_some(true)) {
        return Some(0);
    }
    let Some(full_rel) = relative_under(&path, &repo.root, repo.case_insensitive) else {
        return Some(0);
    };
    let refused_ids = Arc::new(refused.iter().filter_map(|r| r.dev_ino).collect());
    let lines = count_file_lines(&Resolved {
        root: repo.root.clone(),
        root_fd: Arc::clone(&repo.root_fd),
        rel: full_rel,
        path,
        case_insensitive: repo.case_insensitive,
        refused: Arc::new(refused.to_vec()),
        refused_ids,
    });
    (Instant::now() < deadline).then_some(lines)
}

#[cfg(test)]
pub(crate) fn untracked_lines_pinned(
    repo: &PinnedRepo,
    rel: &str,
    refused: &[RefusedEntry],
) -> u64 {
    untracked_lines_pinned_until(repo, rel, refused, Instant::now() + GIT_TIMEOUT).unwrap_or(0)
}

pub(crate) fn sum_untracked_until(
    repo: &PinnedRepo,
    entries: &[(char, String, String)],
    refused: &[RefusedEntry],
    deadline: Instant,
) -> Option<u64> {
    let mut total = 0u64;
    for (_, _, p) in entries
        .iter()
        .filter(|(t, ..)| *t == '?')
        .take(UNTRACKED_SCAN_CAP)
    {
        if Instant::now() >= deadline {
            return None;
        }
        total = total.saturating_add(untracked_lines_pinned_until(repo, p, refused, deadline)?);
    }
    Some(total)
}

pub(crate) fn count_file_lines(resolved: &Resolved) -> u64 {
    let Ok(Opened::File(file, st)) = open_resolved(resolved) else {
        return 0;
    };
    if st.st_size as u64 > UNTRACKED_LINE_MAX_BYTES {
        return 0;
    }
    let Some(data) = read_capped(file, UNTRACKED_LINE_MAX_BYTES)
        .ok()
        .filter(|data| !data.contains(&0))
    else {
        return 0;
    };
    let lines = data.iter().filter(|&&b| b == b'\n').count() as u64;
    if !data.is_empty() && !data.ends_with(b"\n") {
        lines.saturating_add(1)
    } else {
        lines
    }
}

/// The line count of the untracked file `rel` (a path git printed, relative to the repository's
/// top `top`), walked from `root` without following a link; 0 when it leaves the root, is
/// sensitive or refused, or is not a small text file.
#[cfg(test)]
pub(crate) fn untracked_lines_with<P: AsRef<Path>>(
    root: &Path,
    top: &Path,
    rel: &str,
    refused: &[P],
    case_insensitive: bool,
) -> u64 {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return 0;
    }
    let path = top.join(rel_path);
    if blocked_with(&path, refused, case_insensitive) {
        return 0;
    }
    let Some(full_rel) = relative_under(&path, root, case_insensitive) else {
        return 0;
    };
    let Ok(root_fd) = open_dir_walk(root) else {
        return 0;
    };
    count_file_lines(&Resolved {
        root: root.to_path_buf(),
        root_fd: Arc::new(root_fd),
        rel: full_rel,
        path,
        case_insensitive,
        refused: Arc::new(Vec::new()),
        refused_ids: Arc::new(Vec::new()),
    })
}

#[cfg(test)]
pub(crate) fn untracked_lines<P: AsRef<Path>>(
    root: &Path,
    top: &Path,
    rel: &str,
    refused: &[P],
) -> u64 {
    untracked_lines_with(root, top, rel, refused, false)
}
