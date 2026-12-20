//! Hardened internal Git checkpoint primitives (`T3C-1`).
//!
//! Captures, diffs and restores bounded workspace snapshots using isolated
//! temporary indexes and hidden refs under `refs/reformed-checkpoints/` without
//! modifying the user's `HEAD`, staging index, or stash and without invoking
//! repository hooks, filters or network fetches.

pub mod capture;
pub mod diff;
mod fs_ops;
pub mod limits;
pub mod restore;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_edge;
#[cfg(test)]
mod tests_security;

pub use capture::{
    capture_checkpoint, capture_checkpoint_preserving, list_session_checkpoints,
    prune_session_checkpoints, CheckpointRecord,
};
pub use diff::{diff_checkpoints, CheckpointDiffEntry, DiffStatus};
pub use limits::{
    validate_identifier, validate_rel_path, CheckpointError, CheckpointLimits,
    CHECKPOINT_REF_PREFIX,
};
pub use restore::{restore_checkpoint, rollback_pending_checkpoint};
