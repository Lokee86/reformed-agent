//! Bounded workspace checkpoint capture using isolated temporary indexes (`T3C-1`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use super::fs_ops::{
    hash_file_blob_oid, open_regular_nofollow, reject_submodules, reject_symbolic_ref,
};
use super::limits::{
    check_deadline, empty_hooks_dir, hardened_git_cmd, resolve_worktree_info, run_git_checked,
    validate_hex_oid, validate_identifier, validate_rel_path_excluding, CheckpointError,
    CheckpointLimits, WorktreeInfo, CHECKPOINT_REF_PREFIX, MAX_META_STDOUT_BYTES,
};

/// Durable metadata describing a single captured workspace checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub repo_common_dir: PathBuf,
    pub worktree_root: PathBuf,
    pub session_id: String,
    pub turn_id: String,
    pub ref_name: String,
    pub commit_oid: String,
    pub tree_oid: String,
    pub head_oid: Option<String>,
    pub captured_paths: Vec<String>,
    pub total_bytes: u64,
    pub complete: bool,
}

pub(crate) fn parse_ls_files_stage_z(
    raw: &[u8],
) -> Result<BTreeMap<String, (String, String)>, CheckpointError> {
    let mut entries = BTreeMap::new();
    for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let tab = entry
            .iter()
            .position(|&b| b == b'\t')
            .ok_or_else(|| CheckpointError::GitFailed("malformed ls-files entry".into()))?;
        let header = std::str::from_utf8(&entry[..tab])
            .map_err(|_| CheckpointError::GitFailed("non-UTF-8 ls-files header".into()))?;
        let mut parts = header.split_whitespace();
        let mode = parts
            .next()
            .ok_or_else(|| CheckpointError::GitFailed("missing mode in ls-files".into()))?;
        let oid = parts
            .next()
            .ok_or_else(|| CheckpointError::GitFailed("missing oid in ls-files".into()))?;
        let path = std::str::from_utf8(&entry[tab + 1..])
            .map_err(|_| CheckpointError::InvalidPath("non-UTF-8 path in ls-files".into()))?;
        entries.insert(path.to_owned(), (mode.to_owned(), oid.to_owned()));
    }
    Ok(entries)
}

pub(crate) fn parse_ls_tree_r_z(
    raw: &[u8],
) -> Result<BTreeMap<String, (String, String)>, CheckpointError> {
    let mut entries = BTreeMap::new();
    for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let tab = entry
            .iter()
            .position(|&b| b == b'\t')
            .ok_or_else(|| CheckpointError::GitFailed("malformed ls-tree entry".into()))?;
        let header = std::str::from_utf8(&entry[..tab])
            .map_err(|_| CheckpointError::GitFailed("non-UTF-8 ls-tree header".into()))?;
        let mut parts = header.split_whitespace();
        let mode = parts
            .next()
            .ok_or_else(|| CheckpointError::GitFailed("missing mode in ls-tree".into()))?;
        let _kind = parts
            .next()
            .ok_or_else(|| CheckpointError::GitFailed("missing kind in ls-tree".into()))?;
        let oid = parts
            .next()
            .ok_or_else(|| CheckpointError::GitFailed("missing oid in ls-tree".into()))?;
        let path = std::str::from_utf8(&entry[tab + 1..])
            .map_err(|_| CheckpointError::InvalidPath("non-UTF-8 path in ls-tree".into()))?;
        entries.insert(path.to_owned(), (mode.to_owned(), oid.to_owned()));
    }
    Ok(entries)
}

#[cfg(unix)]
fn file_git_mode(meta: &std::fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        "100755"
    } else {
        "100644"
    }
}

#[cfg(not(unix))]
fn file_git_mode(_meta: &std::fs::Metadata) -> &'static str {
    "100644"
}

#[cfg(unix)]
fn worktree_mode_differs(meta: &std::fs::Metadata, index_mode: &str) -> bool {
    file_git_mode(meta) != index_mode
}

#[cfg(not(unix))]
fn worktree_mode_differs(_meta: &std::fs::Metadata, _index_mode: &str) -> bool {
    false
}

/// Discovers modified/added/deleted tracked paths purely from Git index/tree
/// metadata and raw streaming Rust blob hashing, never invoking `git status`
/// or repository-configured clean/process filters.
fn collect_tracked_dirty_paths(
    info: &WorktreeInfo,
    hooks_dir: &Path,
    deadline: Instant,
) -> Result<Vec<String>, CheckpointError> {
    let mut idx_cmd = hardened_git_cmd(&info.top, hooks_dir, None)?;
    idx_cmd.args(["ls-files", "--stage", "-z"]);
    let idx_raw = run_git_checked(idx_cmd, None, deadline, MAX_META_STDOUT_BYTES)?;
    let index_entries = parse_ls_files_stage_z(&idx_raw)?;

    let head_entries = if let Some(ref head) = info.head_oid {
        let mut tree_cmd = hardened_git_cmd(&info.top, hooks_dir, None)?;
        tree_cmd.args(["ls-tree", "-r", "-z", head]);
        let tree_raw = run_git_checked(tree_cmd, None, deadline, MAX_META_STDOUT_BYTES)?;
        parse_ls_tree_r_z(&tree_raw)?
    } else {
        BTreeMap::new()
    };

    let excluded = [info.git_dir.as_path(), info.common_dir.as_path()];
    let mut dirty = BTreeSet::new();
    for (path, head_entry) in &head_entries {
        if index_entries.get(path) != Some(head_entry) {
            dirty.insert(path.clone());
        }
    }
    for (path, (mode, oid)) in &index_entries {
        check_deadline(deadline)?;
        if mode == "120000" {
            return Err(CheckpointError::SymlinkOrSpecialFile(path.clone()));
        }
        if head_entries.get(path) != Some(&(mode.clone(), oid.clone())) {
            dirty.insert(path.clone());
            continue;
        }
        if mode == "160000" {
            continue;
        }
        let safe_rel = validate_rel_path_excluding(&info.top, Path::new(path), &excluded)?;
        let abs = info.top.join(&safe_rel);
        match open_regular_nofollow(&abs, &safe_rel)? {
            None => {
                dirty.insert(safe_rel);
            }
            Some(file) => {
                let meta = file.metadata()?;
                if worktree_mode_differs(&meta, mode)
                    || hash_file_blob_oid(&info.top, hooks_dir, file, deadline)? != *oid
                {
                    dirty.insert(safe_rel);
                }
            }
        }
    }
    Ok(dirty.into_iter().collect())
}

pub(super) fn read_regular_bounded(
    top: &Path,
    rel: &str,
    max_file_bytes: u64,
) -> Result<Option<(Vec<u8>, &'static str)>, CheckpointError> {
    let abs = top.join(rel);
    let Some(file) = open_regular_nofollow(&abs, rel)? else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    let mut buf = Vec::new();
    file.take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_file_bytes {
        return Err(CheckpointError::FileTooLarge {
            path: rel.to_owned(),
            bytes: buf.len() as u64,
            limit: max_file_bytes,
        });
    }
    Ok(Some((buf, file_git_mode(&meta))))
}

/// Captures a bounded workspace snapshot into an isolated temporary index and
/// records a hidden ref under `refs/reformed-checkpoints/<session_id>/<turn_id>`.
///
/// Reads raw file bytes directly in Rust (bypassing all Git clean/smudge/process
/// filters), never modifies the user's `HEAD`, real staging index, or stash, and
/// never automatically captures arbitrary untracked or ignored files.
pub fn capture_checkpoint(
    worktree_root: &Path,
    session_id: &str,
    turn_id: &str,
    explicit_paths: &[PathBuf],
    limits: &CheckpointLimits,
) -> Result<CheckpointRecord, CheckpointError> {
    capture_checkpoint_preserving(
        worktree_root,
        session_id,
        turn_id,
        explicit_paths,
        limits,
        &[],
    )
}

/// Captures a bounded workspace snapshot whilst guaranteeing that every ref in
/// `preserve_refs` is exempt from `max_retained_turns` pruning.
pub fn capture_checkpoint_preserving(
    worktree_root: &Path,
    session_id: &str,
    turn_id: &str,
    explicit_paths: &[PathBuf],
    limits: &CheckpointLimits,
    preserve_refs: &[&str],
) -> Result<CheckpointRecord, CheckpointError> {
    let deadline = Instant::now() + limits.command_timeout;
    let session = validate_identifier(session_id)?;
    let turn = validate_identifier(turn_id)?;
    let hooks_dir = empty_hooks_dir()?;
    let info = resolve_worktree_info(worktree_root, hooks_dir.path(), deadline)?;
    let excluded = [info.git_dir.as_path(), info.common_dir.as_path()];

    let mut candidate_set: BTreeSet<String> = BTreeSet::new();
    for p in collect_tracked_dirty_paths(&info, hooks_dir.path(), deadline)? {
        let safe = validate_rel_path_excluding(&info.top, Path::new(&p), &excluded)?;
        candidate_set.insert(safe);
    }
    for rel in explicit_paths {
        candidate_set.insert(validate_rel_path_excluding(&info.top, rel, &excluded)?);
    }
    if candidate_set.len() > limits.max_files {
        return Err(CheckpointError::BudgetExceeded {
            detail: format!(
                "{} files exceeds max_files {}",
                candidate_set.len(),
                limits.max_files
            ),
        });
    }

    let captured_paths: Vec<String> = candidate_set.into_iter().collect();
    let head_trees: Vec<&str> = info.head_oid.as_deref().into_iter().collect();
    reject_submodules(
        &info.top,
        hooks_dir.path(),
        &head_trees,
        &captured_paths,
        deadline,
    )?;

    let mut total_bytes: u64 = 0;
    let mut existing: Vec<(String, Vec<u8>, &'static str)> = Vec::new();
    let mut deleted: Vec<String> = Vec::new();
    for rel in &captured_paths {
        check_deadline(deadline)?;
        match read_regular_bounded(&info.top, rel, limits.max_file_bytes)? {
            Some((bytes, mode)) => {
                total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                if total_bytes > limits.max_total_bytes {
                    return Err(CheckpointError::BudgetExceeded {
                        detail: format!(
                            "{total_bytes} bytes exceeds max_total_bytes {}",
                            limits.max_total_bytes
                        ),
                    });
                }
                existing.push((rel.clone(), bytes, mode));
            }
            None => deleted.push(rel.clone()),
        }
    }

    // Isolated temporary index inside a private directory owned for the full capture.
    let index_dir = TempDir::new()?;
    let idx_path = index_dir.path().join("index");

    if let Some(ref head) = info.head_oid {
        let mut rt = hardened_git_cmd(&info.top, hooks_dir.path(), Some(&idx_path))?;
        rt.args(["read-tree", head]);
        run_git_checked(rt, None, deadline, MAX_META_STDOUT_BYTES)?;
    }

    if !existing.is_empty() {
        let mut index_info = Vec::new();
        for (rel, bytes, mode) in existing {
            let mut ho = hardened_git_cmd(&info.top, hooks_dir.path(), None)?;
            ho.args(["hash-object", "-w", "--no-filters", "--stdin"]);
            let oid_raw = run_git_checked(ho, Some(bytes), deadline, MAX_META_STDOUT_BYTES)?;
            let blob_oid = validate_hex_oid(String::from_utf8_lossy(&oid_raw).trim())?.to_owned();
            index_info.extend_from_slice(format!("{mode} {blob_oid}\t{rel}\0").as_bytes());
        }
        let mut ui = hardened_git_cmd(&info.top, hooks_dir.path(), Some(&idx_path))?;
        ui.args(["update-index", "-z", "--index-info"]);
        run_git_checked(ui, Some(index_info), deadline, MAX_META_STDOUT_BYTES)?;
    }
    if !deleted.is_empty() {
        let mut rm = hardened_git_cmd(&info.top, hooks_dir.path(), Some(&idx_path))?;
        rm.args(["update-index", "--force-remove", "--"]);
        rm.args(&deleted);
        run_git_checked(rm, None, deadline, MAX_META_STDOUT_BYTES)?;
    }

    let mut wt = hardened_git_cmd(&info.top, hooks_dir.path(), Some(&idx_path))?;
    wt.arg("write-tree");
    let tree_raw = run_git_checked(wt, None, deadline, MAX_META_STDOUT_BYTES)?;
    let tree_oid = validate_hex_oid(String::from_utf8_lossy(&tree_raw).trim())?.to_owned();

    let mut ct = hardened_git_cmd(&info.top, hooks_dir.path(), None)?;
    ct.args(["commit-tree", &tree_oid]);
    if let Some(ref head) = info.head_oid {
        ct.args(["-p", head]);
    }
    ct.args(["-m", &format!("reformed-checkpoint {session}/{turn}")]);
    let commit_raw = run_git_checked(ct, None, deadline, MAX_META_STDOUT_BYTES)?;
    let commit_oid = validate_hex_oid(String::from_utf8_lossy(&commit_raw).trim())?.to_owned();

    let ref_name = format!("{CHECKPOINT_REF_PREFIX}/{session}/{turn}");
    reject_symbolic_ref(&info.top, hooks_dir.path(), &ref_name, deadline)?;
    let mut ur = hardened_git_cmd(&info.top, hooks_dir.path(), None)?;
    ur.args(["update-ref", "--no-deref", &ref_name, &commit_oid]);
    run_git_checked(ur, None, deadline, MAX_META_STDOUT_BYTES)?;

    let hd = hooks_dir.path();
    let mut keep_refs: Vec<&str> = Vec::with_capacity(preserve_refs.len() + 1);
    keep_refs.push(&ref_name);
    keep_refs.extend_from_slice(preserve_refs);
    prune_session_refs(&info.top, hd, session, &keep_refs, limits, deadline)?;

    Ok(CheckpointRecord {
        repo_common_dir: info.common_dir,
        worktree_root: info.top,
        session_id: session.to_owned(),
        turn_id: turn.to_owned(),
        ref_name,
        commit_oid,
        tree_oid,
        head_oid: info.head_oid,
        captured_paths,
        total_bytes,
        complete: true,
    })
}

/// Lists hidden checkpoint refs retained for `session_id` in chronological order.
pub fn list_session_checkpoints(
    worktree_root: &Path,
    session_id: &str,
    limits: &CheckpointLimits,
) -> Result<Vec<String>, CheckpointError> {
    let deadline = Instant::now() + limits.command_timeout;
    let session = validate_identifier(session_id)?;
    let hooks_dir = empty_hooks_dir()?;
    let info = resolve_worktree_info(worktree_root, hooks_dir.path(), deadline)?;
    list_refs_chronological(&info.top, hooks_dir.path(), session, deadline)
}

/// Prunes excess hidden checkpoint refs for `session_id` beyond `limits.max_retained_turns`
/// whilst preserving every ref listed in `keep_refs`.
pub fn prune_session_checkpoints(
    worktree_root: &Path,
    session_id: &str,
    keep_refs: &[&str],
    limits: &CheckpointLimits,
) -> Result<(), CheckpointError> {
    let deadline = Instant::now() + limits.command_timeout;
    let session = validate_identifier(session_id)?;
    let hooks_dir = empty_hooks_dir()?;
    let info = resolve_worktree_info(worktree_root, hooks_dir.path(), deadline)?;
    prune_session_refs(
        &info.top,
        hooks_dir.path(),
        session,
        keep_refs,
        limits,
        deadline,
    )
}

fn list_refs_chronological(
    top: &Path,
    hooks_dir: &Path,
    session: &str,
    deadline: Instant,
) -> Result<Vec<String>, CheckpointError> {
    let prefix = format!("{CHECKPOINT_REF_PREFIX}/{session}/");
    let mut cmd = hardened_git_cmd(top, hooks_dir, None)?;
    // Git treats the last `--sort` key as primary: sort by creatordate primary, refname tie-breaker.
    cmd.args([
        "for-each-ref",
        "--format=%(refname)",
        "--sort=refname",
        "--sort=creatordate",
        &prefix,
    ]);
    let raw = run_git_checked(cmd, None, deadline, MAX_META_STDOUT_BYTES)?;
    Ok(String::from_utf8_lossy(&raw)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

fn prune_session_refs(
    top: &Path,
    hooks_dir: &Path,
    session: &str,
    keep_refs: &[&str],
    limits: &CheckpointLimits,
    deadline: Instant,
) -> Result<(), CheckpointError> {
    if limits.max_retained_turns == 0 {
        return Ok(());
    }
    let refs = list_refs_chronological(top, hooks_dir, session, deadline)?;
    if refs.len() <= limits.max_retained_turns {
        return Ok(());
    }
    let excess = refs.len() - limits.max_retained_turns;
    for old_ref in refs
        .into_iter()
        .filter(|r| !keep_refs.iter().any(|k| k == r))
        .take(excess)
    {
        reject_symbolic_ref(top, hooks_dir, &old_ref, deadline)?;
        let mut del = hardened_git_cmd(top, hooks_dir, None)?;
        del.args(["update-ref", "--no-deref", "-d", &old_ref]);
        run_git_checked(del, None, deadline, MAX_META_STDOUT_BYTES)?;
    }
    Ok(())
}
