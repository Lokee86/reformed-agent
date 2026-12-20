//! Repository-owned project history and Git snapshots.
//!
//! Git remains authoritative for repository identity, revisions, trees, and file
//! bytes. Reads use an exact Git tree. Snapshots preserve the user's index and HEAD.
//!
//! Adapted from Reliquary for Mercury. Lore projects are refused to avoid
//! importing the Lore network stack. Each Git snapshot uses a private index
//! directory so concurrent snapshots cannot share or remove each other's files.

mod git_history;
mod git_repository;

pub use git_history::{read_git_revision_file, read_project_file_reference};
pub use git_repository::{current_git_revision, snapshot_git_project_file};

use reliquary_archive::{ProjectFileRef, ProjectRevisionRef};
use std::path::Path;

const NO_LORE: &str = "Lore project history is not available in this build";

fn validate_object_id(value: &str, error: &str) -> Result<(), String> {
    if matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(error.to_owned())
    }
}

pub fn read_lore_project_file(
    _project_dir: &Path,
    _reference: &ProjectFileRef,
) -> Result<Vec<u8>, String> {
    Err(NO_LORE.into())
}

pub fn checkpoint_lore_project(_project_dir: &Path) -> Result<ProjectRevisionRef, String> {
    Err(NO_LORE.into())
}
