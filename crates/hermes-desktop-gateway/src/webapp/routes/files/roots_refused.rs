use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, CWD};

use super::roots::{
    io_refusal, select_allowed_root, sensitive, stat_id, DevIno, Refusal, RefusedEntry, Roots,
};
use super::roots_case::same_root_prefix;

const MAX_LINK_HOPS: usize = 40;

pub(crate) fn is_refused_dev_ino(id: DevIno, refused_ids: &[DevIno]) -> bool {
    refused_ids.contains(&id)
}

pub(crate) fn is_refused_entry(
    path: &Path,
    refused: &[RefusedEntry],
    case_override: Option<bool>,
) -> bool {
    refused
        .iter()
        .any(|r| same_root_prefix(path, &r.path, case_override.unwrap_or(r.case_insensitive)))
}

#[cfg(test)]
pub(crate) fn blocked_with<P: AsRef<Path>>(
    path: &Path,
    refused: &[P],
    case_insensitive: bool,
) -> bool {
    sensitive(path)
        || refused
            .iter()
            .any(|r| same_root_prefix(path, r.as_ref(), case_insensitive))
}

pub(crate) fn blocked_entry(
    path: &Path,
    refused: &[RefusedEntry],
    case_override: Option<bool>,
) -> bool {
    sensitive(path) || is_refused_entry(path, refused, case_override)
}

pub(crate) fn has_refused_ancestor_id(path: &Path, stop_at: Option<&Path>, ids: &[DevIno]) -> bool {
    if ids.is_empty() {
        return false;
    }
    for anc in path.ancestors() {
        if let Ok(st) = rustix::fs::statat(CWD, anc, AtFlags::SYMLINK_NOFOLLOW) {
            if is_refused_dev_ino(stat_id(&st), ids) {
                return true;
            }
        }
        if stop_at.is_some_and(|stop| anc == stop) {
            break;
        }
    }
    false
}

pub(crate) fn any_ancestor_refused_id(
    path: &Path,
    stop_at: Option<&Path>,
    refused: &[RefusedEntry],
) -> bool {
    let ids: Vec<DevIno> = refused.iter().filter_map(|r| r.dev_ino).collect();
    has_refused_ancestor_id(path, stop_at, &ids)
}

fn push_reversed_components(pending: &mut Vec<OsString>, path: &Path) {
    pending.extend(
        path.components()
            .rev()
            .filter(|c| !matches!(c, Component::RootDir | Component::CurDir))
            .map(|c| c.as_os_str().to_os_string()),
    );
}

enum TraceOutcome {
    Exact(PathBuf),
    Ambiguous(PathBuf),
}

fn follow_trace_link(
    cur: &mut PathBuf,
    last_existing_dir: &mut PathBuf,
    saw_missing: &mut bool,
    pending: &mut Vec<OsString>,
    hops: &mut usize,
    target: &Path,
) -> bool {
    *hops += 1;
    if *hops > MAX_LINK_HOPS {
        return false;
    }
    if target.is_absolute() {
        *cur = PathBuf::from("/");
        *last_existing_dir = PathBuf::from("/");
        *saw_missing = false;
    } else {
        cur.pop();
    }
    push_reversed_components(pending, target);
    true
}

fn canonicalize_trace_step(
    cur: &mut PathBuf,
    last_existing_dir: &mut PathBuf,
    saw_missing: &mut bool,
) {
    match std::fs::canonicalize(&*cur) {
        Ok(real) => {
            *cur = real;
            if std::fs::symlink_metadata(&*cur).is_ok_and(|m| m.is_dir()) {
                *last_existing_dir = cur.clone();
            } else {
                *saw_missing = true;
            }
        }
        Err(_) => *saw_missing = true,
    }
}

fn trace_components(requested: &Path) -> TraceOutcome {
    let mut cur = PathBuf::from("/");
    let mut last_existing_dir = PathBuf::from("/");
    let mut saw_missing = false;
    let mut pending = Vec::new();
    push_reversed_components(&mut pending, requested);
    let mut hops = 0usize;
    while let Some(part) = pending.pop() {
        if part.as_os_str() == ".." {
            if !std::fs::symlink_metadata(&cur).is_ok_and(|m| m.is_dir()) {
                return TraceOutcome::Ambiguous(last_existing_dir);
            }
            cur.pop();
            if !saw_missing {
                last_existing_dir = cur.clone();
            }
            continue;
        }
        cur.push(&part);
        if let Ok(target) = std::fs::read_link(&cur) {
            if !follow_trace_link(
                &mut cur,
                &mut last_existing_dir,
                &mut saw_missing,
                &mut pending,
                &mut hops,
                &target,
            ) {
                return TraceOutcome::Ambiguous(last_existing_dir);
            }
        } else if !saw_missing {
            canonicalize_trace_step(&mut cur, &mut last_existing_dir, &mut saw_missing);
        }
    }
    TraceOutcome::Exact(cur)
}

pub(crate) enum NormalizedRefused {
    Entry(RefusedEntry),
    RefuseAll,
}

fn anchor_refused_path(path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        cwd.filter(|c| c.is_absolute()).map(|base| base.join(path))
    }
}

pub(crate) fn normalize_refused_with(path: &Path, cwd: Option<&Path>) -> NormalizedRefused {
    let Some(abs) = anchor_refused_path(path, cwd) else {
        return NormalizedRefused::RefuseAll;
    };
    if let Ok(canon) = std::fs::canonicalize(&abs) {
        return NormalizedRefused::Entry(RefusedEntry::from_existing(canon));
    }
    match trace_components(&abs) {
        TraceOutcome::Exact(traced) => {
            NormalizedRefused::Entry(RefusedEntry::from_existing(traced))
        }
        TraceOutcome::Ambiguous(ancestor) => {
            if ancestor.parent().is_some() {
                NormalizedRefused::Entry(RefusedEntry::from_existing(ancestor))
            } else {
                NormalizedRefused::RefuseAll
            }
        }
    }
}

pub(crate) fn normalize_refused_entries_with(
    path: &Path,
    cwd: Option<&Path>,
) -> Option<Vec<RefusedEntry>> {
    let abs = anchor_refused_path(path, cwd)?;
    let resolved = match normalize_refused_with(&abs, Some(&abs)) {
        NormalizedRefused::Entry(e) => e,
        NormalizedRefused::RefuseAll => return None,
    };
    let mut entries = Vec::new();
    if abs != resolved.path {
        entries.push(RefusedEntry {
            path: abs,
            dev_ino: None,
            case_insensitive: true,
            is_file: false,
        });
    }
    entries.push(resolved);
    Some(entries)
}

pub(crate) fn normalize_refused_entries(path: &Path) -> Option<Vec<RefusedEntry>> {
    let cwd = std::env::current_dir().ok();
    normalize_refused_entries_with(path, cwd.as_deref())
}

fn push_unique_refused(out: &mut Vec<RefusedEntry>, entry: RefusedEntry) {
    if !out.contains(&entry) {
        out.push(entry);
    }
}

pub(crate) fn refresh_refused(
    refused: &[RefusedEntry],
) -> Option<std::borrow::Cow<'_, [RefusedEntry]>> {
    let mut out = Vec::with_capacity(refused.len());
    for entry in refused {
        push_unique_refused(&mut out, entry.clone());
        for updated in normalize_refused_entries(&entry.path)? {
            push_unique_refused(&mut out, updated);
        }
    }
    Some(std::borrow::Cow::Owned(out))
}

/// Resolves `requested` component by component, following links via `read_link` even when their
/// target does not exist, so a dangling link out of the roots or into a sensitive/refused tree
/// yields its intended path rather than stopping at an innocent parent. Existing non-symlink
/// components are canonicalised so case-insensitive parents resolve to their canonical spelling.
/// Returns `None` on a link loop.
pub(crate) fn trace_path(requested: &Path) -> Option<PathBuf> {
    let mut cur = PathBuf::from("/");
    let mut pending = Vec::new();
    push_reversed_components(&mut pending, requested);
    let mut hops = 0usize;
    while let Some(part) = pending.pop() {
        if part.as_os_str() == ".." {
            if !std::fs::symlink_metadata(&cur).is_ok_and(|m| m.is_dir()) {
                break;
            }
            cur.pop();
            continue;
        }
        cur.push(&part);
        if let Ok(target) = std::fs::read_link(&cur) {
            hops += 1;
            if hops > MAX_LINK_HOPS {
                return None;
            }
            if target.is_absolute() {
                cur = PathBuf::from("/");
            } else {
                cur.pop();
            }
            push_reversed_components(&mut pending, &target);
        } else if let Ok(real) = std::fs::canonicalize(&cur) {
            cur = real;
        }
    }
    Some(cur)
}

#[cfg(test)]
pub(crate) fn unresolved_refusal_with(
    requested: &Path,
    roots: &Roots,
    err: &std::io::Error,
    case_insensitive: bool,
) -> Refusal {
    unresolved_refusal_mode(requested, roots, err, Some(case_insensitive))
}

pub(crate) fn unresolved_refusal_mode(
    requested: &Path,
    roots: &Roots,
    err: &std::io::Error,
    case_override: Option<bool>,
) -> Refusal {
    if roots.refuse_all {
        return Refusal::Sensitive;
    }
    let Some(live_refused) = refresh_refused(&roots.refused) else {
        return Refusal::Sensitive;
    };
    let Some(traced) = trace_path(requested) else {
        return Refusal::Outside;
    };
    if is_refused_entry(&traced, &live_refused, case_override)
        || any_ancestor_refused_id(&traced, None, &live_refused)
    {
        Refusal::Sensitive
    } else if let Some(root) = select_allowed_root(&traced, roots, case_override) {
        let icase = case_override.unwrap_or(root.case_insensitive);
        let refused_case = case_override.or_else(|| icase.then_some(true));
        if blocked_entry(&traced, &live_refused, refused_case) {
            Refusal::Sensitive
        } else {
            io_refusal(err)
        }
    } else {
        Refusal::Outside
    }
}
