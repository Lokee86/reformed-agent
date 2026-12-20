//! Read-only diff inspection between two checkpoint refs or trees (`T3C-1`).

use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::fs_ops::verify_tree_oid;
use super::limits::{
    empty_hooks_dir, hardened_git_cmd, resolve_worktree_info, run_git_checked,
    validate_checkpoint_ref_or_oid, CheckpointError, CheckpointLimits, MAX_META_STDOUT_BYTES,
};

/// Change classification between two checkpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffStatus {
    Added,
    Modified,
    Deleted,
}

/// Single changed path observed between two checkpoint refs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointDiffEntry {
    pub path: String,
    pub status: DiffStatus,
}

/// Computes a deterministic, read-only diff between `from_ref` and `to_ref`
/// without invoking external diff helpers or modifying repository state.
pub fn diff_checkpoints(
    worktree_root: &Path,
    from_ref: &str,
    to_ref: &str,
    limits: &CheckpointLimits,
) -> Result<Vec<CheckpointDiffEntry>, CheckpointError> {
    let deadline = Instant::now() + limits.command_timeout;
    let from_valid = validate_checkpoint_ref_or_oid(from_ref)?;
    let to_valid = validate_checkpoint_ref_or_oid(to_ref)?;
    let hooks_dir = empty_hooks_dir()?;
    let info = resolve_worktree_info(worktree_root, hooks_dir.path(), deadline)?;
    let from_tree = verify_tree_oid(&info.top, hooks_dir.path(), from_valid, deadline)?;
    let to_tree = verify_tree_oid(&info.top, hooks_dir.path(), to_valid, deadline)?;

    let mut cmd = hardened_git_cmd(&info.top, hooks_dir.path(), None)?;
    cmd.args([
        "diff-tree",
        "-r",
        "--no-commit-id",
        "--name-status",
        "--no-renames",
        "-z",
        &from_tree,
        &to_tree,
        "--",
    ]);
    let raw = run_git_checked(cmd, None, deadline, MAX_META_STDOUT_BYTES)?;
    let mut parts = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
    let mut entries = Vec::new();
    while let (Some(code_bytes), Some(path_bytes)) = (parts.next(), parts.next()) {
        if entries.len() >= limits.max_files {
            return Err(CheckpointError::BudgetExceeded {
                detail: format!("diff exceeded max_files {}", limits.max_files),
            });
        }
        let path = std::str::from_utf8(path_bytes)
            .map_err(|_| CheckpointError::InvalidPath("non-UTF-8 path in diff-tree".into()))?
            .to_owned();
        let status = match code_bytes.first().copied() {
            Some(b'A') => DiffStatus::Added,
            Some(b'D') => DiffStatus::Deleted,
            _ => DiffStatus::Modified,
        };
        entries.push(CheckpointDiffEntry { path, status });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}
