//! Crash-durable journal & checkpoint-index persistence, OS-backed exclusive session locking
//! and ownership validation.
//!
//! Session locking uses OS-kernel exclusive file locks (`File::try_lock`), which are
//! automatically released by the kernel on process termination (`SIGKILL` / crash).
//! Atomic replacement syncs the temporary file before rename and syncs the containing
//! directory (and every newly created ancestor directory level) on Unix; on Windows, file
//! data is synced before atomic `MoveFileExW` rename (directory handle sync is a kernel no-op).

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hermes_tools::git_checkpoint::{
    diff_checkpoints, validate_identifier, CheckpointError, CheckpointLimits, CheckpointRecord,
};
use serde::{Deserialize, Serialize};

use super::{RevertJournal, RevertJournalState, TurnCheckpointEntry};

/// Typed errors for turn checkpoint orchestration and coordinated revert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnCheckpointError {
    InvalidIdentifier(String),
    DuplicateTurn(String),
    NonMonotonicHistory { last: usize, attempted: usize },
    UnknownTurn(String),
    ActiveToolCalls(usize),
    OperationInProgress(PathBuf),
    UnresolvedJournal(PathBuf),
    JournalOwnershipMismatch(String),
    JournalIo(String),
    Checkpoint(String),
    HistoryTruncationFailed(String),
}

impl fmt::Display for TurnCheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidIdentifier(m) => write!(f, "invalid checkpoint identifier: {m}"),
            Self::DuplicateTurn(id) => write!(f, "checkpoint already recorded for turn '{id}'"),
            Self::NonMonotonicHistory { last, attempted } => write!(
                f,
                "turn message_count {attempted} precedes previous checkpoint boundary {last}"
            ),
            Self::UnknownTurn(id) => write!(f, "no recorded checkpoint for turn '{id}'"),
            Self::ActiveToolCalls(n) => {
                write!(f, "cannot revert while {n} tool call(s) are still active")
            }
            Self::OperationInProgress(p) => {
                write!(f, "another revert or recovery holds lock {}", p.display())
            }
            Self::UnresolvedJournal(p) => write!(
                f,
                "unresolved revert journal at {}; run crash recovery first",
                p.display()
            ),
            Self::JournalOwnershipMismatch(m) => {
                write!(f, "revert journal ownership mismatch: {m}")
            }
            Self::JournalIo(m) => write!(f, "revert journal I/O failure: {m}"),
            Self::Checkpoint(m) => write!(f, "git checkpoint failure: {m}"),
            Self::HistoryTruncationFailed(m) => {
                write!(f, "workspace restored but history truncation failed: {m}")
            }
        }
    }
}

impl std::error::Error for TurnCheckpointError {}

impl From<CheckpointError> for TurnCheckpointError {
    fn from(err: CheckpointError) -> Self {
        Self::Checkpoint(err.to_string())
    }
}

impl From<std::io::Error> for TurnCheckpointError {
    fn from(err: std::io::Error) -> Self {
        Self::JournalIo(err.to_string())
    }
}

pub(super) fn is_guaranteed_pre_mutation_error(err: &CheckpointError) -> bool {
    matches!(
        err,
        CheckpointError::NotAGitRepo
            | CheckpointError::UnsupportedGitVersion
            | CheckpointError::InvalidIdentifier(_)
            | CheckpointError::ProvenanceMismatch(_)
            | CheckpointError::SubmoduleUnsupported(_)
            | CheckpointError::FileTooLarge { .. }
            | CheckpointError::BudgetExceeded { .. }
            | CheckpointError::WorkspaceDiverged
    )
}

static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

/// Independently persisted binding for an in-flight revert transaction so recovery
/// rejects any substituted same-session backup, forged stage transition or altered path list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PersistedRevertBinding {
    pub(super) target_turn_id: String,
    pub(super) backup_ref_name: String,
    pub(super) backup_commit_oid: String,
    pub(super) backup_tree_oid: String,
    pub(super) effective_paths: Vec<PathBuf>,
    pub(super) stage: RevertJournalState,
}

/// Authoritative per-session checkpoint metadata persisted independently of revert journals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PersistedCheckpointIndex {
    pub(super) session_id: String,
    pub(super) worktree_root: PathBuf,
    pub(super) entries: Vec<TurnCheckpointEntry>,
    #[serde(default)]
    pub(super) active_revert: Option<PersistedRevertBinding>,
}

/// OS-kernel-backed exclusive session lock automatically released on process crash/exit.
pub(super) struct SessionLockGuard {
    _file: File,
}

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

pub(super) fn map_try_lock_error(err: std::fs::TryLockError, path: PathBuf) -> TurnCheckpointError {
    match err {
        std::fs::TryLockError::WouldBlock => TurnCheckpointError::OperationInProgress(path),
        std::fs::TryLockError::Error(io) => TurnCheckpointError::JournalIo(io.to_string()),
    }
}

impl SessionLockGuard {
    pub(super) fn acquire(path: PathBuf) -> Result<Self, TurnCheckpointError> {
        ensure_dir_durable(path.parent())?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock()
            .map_err(|err| map_try_lock_error(err, path))?;
        Ok(Self { _file: file })
    }
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(super) fn validate_journal_ownership(
    expected_session: &str,
    expected_worktree: &Path,
    journal: &RevertJournal,
) -> Result<(), TurnCheckpointError> {
    if journal.session_id != expected_session
        || journal.target_record.session_id != expected_session
        || journal.pre_revert_backup.session_id != expected_session
    {
        return Err(TurnCheckpointError::JournalOwnershipMismatch(format!(
            "journal session '{}' does not match coordinator session '{expected_session}'",
            journal.session_id
        )));
    }
    validate_identifier(&journal.target_turn_id)
        .map_err(|e| TurnCheckpointError::InvalidIdentifier(e.to_string()))?;
    if journal.target_record.turn_id != journal.target_turn_id {
        return Err(TurnCheckpointError::JournalOwnershipMismatch(format!(
            "journal target_turn_id '{}' does not match target_record.turn_id '{}'",
            journal.target_turn_id, journal.target_record.turn_id
        )));
    }
    let canon_expected = canonical_or_raw(expected_worktree);
    let canon_target = canonical_or_raw(&journal.target_record.worktree_root);
    let canon_backup = canonical_or_raw(&journal.pre_revert_backup.worktree_root);
    if canon_target != canon_expected || canon_backup != canon_expected {
        return Err(TurnCheckpointError::JournalOwnershipMismatch(
            "journal checkpoint records do not belong to this coordinator worktree".into(),
        ));
    }
    Ok(())
}

/// Loads and validates an existing persisted checkpoint index if present on disk.
pub(super) fn load_existing_index_if_present(
    index_path: &Path,
    expected_session: &str,
    expected_worktree: &Path,
) -> Result<Option<PersistedCheckpointIndex>, TurnCheckpointError> {
    let raw = match fs::read_to_string(index_path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(TurnCheckpointError::JournalIo(err.to_string())),
    };
    let index: PersistedCheckpointIndex = serde_json::from_str(&raw).map_err(|err| {
        TurnCheckpointError::JournalOwnershipMismatch(format!(
            "malformed persisted checkpoint index {}: {err}",
            index_path.display()
        ))
    })?;
    if index.session_id != expected_session
        || canonical_or_raw(&index.worktree_root) != canonical_or_raw(expected_worktree)
    {
        return Err(TurnCheckpointError::JournalOwnershipMismatch(
            "persisted checkpoint index does not belong to this session or worktree".into(),
        ));
    }
    Ok(Some(index))
}

/// Validates a revert journal against the independently persisted checkpoint index,
/// including on cold-start recovery when the coordinator's in-memory `entries` is empty.
pub(super) fn validate_journal_against_persisted_index(
    index_path: &Path,
    expected_session: &str,
    expected_worktree: &Path,
    journal: &RevertJournal,
) -> Result<(PersistedCheckpointIndex, usize, RevertJournalState), TurnCheckpointError> {
    let index = load_existing_index_if_present(index_path, expected_session, expected_worktree)?
        .ok_or_else(|| {
            TurnCheckpointError::JournalOwnershipMismatch(format!(
                "cannot verify history boundary from missing checkpoint index {}",
                index_path.display()
            ))
        })?;
    let Some(pos) = index
        .entries
        .iter()
        .position(|e| e.turn_id == journal.target_turn_id)
    else {
        return Err(TurnCheckpointError::JournalOwnershipMismatch(format!(
            "journal target_turn_id '{}' is absent from persisted checkpoint index",
            journal.target_turn_id
        )));
    };
    let entry = &index.entries[pos];
    if entry.message_count != journal.target_message_count {
        return Err(TurnCheckpointError::JournalOwnershipMismatch(format!(
            "journal message_count {} does not match persisted checkpoint boundary {}",
            journal.target_message_count, entry.message_count
        )));
    }
    if entry.record != journal.target_record {
        return Err(TurnCheckpointError::JournalOwnershipMismatch(
            "journal target_record does not match persisted checkpoint record".into(),
        ));
    }
    let binding_identity_matches = |b: &PersistedRevertBinding| {
        b.target_turn_id == journal.target_turn_id
            && b.backup_ref_name == journal.pre_revert_backup.ref_name
            && b.backup_commit_oid == journal.pre_revert_backup.commit_oid
            && b.backup_tree_oid == journal.pre_revert_backup.tree_oid
            && b.effective_paths == journal.effective_paths
    };
    let effective_stage = match (&index.active_revert, journal.state) {
        (Some(binding), j_stage) if binding_identity_matches(binding) => {
            // The persisted index stage is authoritative and advances strictly before the
            // journal file is rewritten. Accept either an exact match or a single-step crash
            // window where the index advanced before the journal was updated; reject any
            // journal stage that claims to be ahead of the index (e.g. forged Pending -> WorkspaceRestored).
            match (binding.stage, j_stage) {
                (s, j) if s == j => s,
                (RevertJournalState::WorkspaceRestored, RevertJournalState::Pending) => {
                    RevertJournalState::WorkspaceRestored
                }
                (RevertJournalState::Aborted, RevertJournalState::Pending) => {
                    RevertJournalState::Aborted
                }
                (RevertJournalState::Completed, RevertJournalState::WorkspaceRestored) => {
                    RevertJournalState::Completed
                }
                _ => {
                    return Err(TurnCheckpointError::JournalOwnershipMismatch(
                        "journal stage is inconsistent with authoritative persisted revert binding"
                            .into(),
                    ));
                }
            }
        }
        (None, RevertJournalState::Completed | RevertJournalState::Aborted) => journal.state,
        (Some(_), _) => {
            return Err(TurnCheckpointError::JournalOwnershipMismatch(
                "journal backup or effective_paths does not match persisted revert binding".into(),
            ));
        }
        (None, RevertJournalState::Pending | RevertJournalState::WorkspaceRestored) => {
            return Err(TurnCheckpointError::JournalOwnershipMismatch(
                "in-flight revert journal lacks persisted revert binding in checkpoint index"
                    .into(),
            ));
        }
    };
    Ok((index, pos, effective_stage))
}

fn write_bytes_atomic(path: &Path, prefix: &str, bytes: &[u8]) -> Result<(), std::io::Error> {
    ensure_dir_durable(path.parent())?;
    let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{prefix}-{}-{nonce}.tmp", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, path)?;
    sync_parent_dir(path)?;
    Ok(())
}

pub(super) fn write_journal_atomic(
    path: &Path,
    journal: &RevertJournal,
) -> Result<(), std::io::Error> {
    let bytes =
        serde_json::to_vec_pretty(journal).expect("RevertJournal JSON serialisation is infallible");
    write_bytes_atomic(path, &journal.session_id, &bytes)
}

pub(super) fn write_index_atomic(
    path: &Path,
    index: &PersistedCheckpointIndex,
) -> Result<(), std::io::Error> {
    let bytes = serde_json::to_vec_pretty(index)
        .expect("PersistedCheckpointIndex JSON serialisation is infallible");
    write_bytes_atomic(path, &format!("{}-idx", index.session_id), &bytes)
}

pub(super) fn remove_journal_durable(path: &Path) -> Result<(), std::io::Error> {
    match fs::remove_file(path) {
        Ok(()) => sync_parent_dir(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(super) fn ensure_dir_durable(dir: Option<&Path>) -> Result<(), std::io::Error> {
    let Some(dir) = dir else {
        return Ok(());
    };
    if dir.as_os_str().is_empty() || dir.exists() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cursor = Some(dir);
    while let Some(path) = cursor {
        if path.as_os_str().is_empty() || path.exists() {
            break;
        }
        missing.push(path.to_path_buf());
        cursor = path.parent();
    }
    missing.reverse();
    for level in missing {
        match fs::create_dir(&level) {
            Ok(()) => sync_parent_dir(&level)?,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

pub(super) fn short_id_hash(value: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in value.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub(super) fn compute_revert_paths(
    worktree_root: &Path,
    target: &CheckpointRecord,
    current: &CheckpointRecord,
    extra_paths: &BTreeSet<String>,
    limits: &CheckpointLimits,
) -> Result<Vec<PathBuf>, TurnCheckpointError> {
    let mut paths = BTreeSet::new();
    for p in &target.captured_paths {
        paths.insert(p.clone());
    }
    for p in extra_paths {
        paths.insert(p.clone());
    }
    for entry in diff_checkpoints(worktree_root, &target.ref_name, &current.ref_name, limits)? {
        paths.insert(entry.path);
    }
    Ok(paths.into_iter().map(PathBuf::from).collect())
}

pub(super) fn finish_terminal_recovery(
    manifest_path: &Path,
    journal_path: &Path,
    persisted_index: &mut PersistedCheckpointIndex,
    journal: &mut RevertJournal,
    terminal_stage: RevertJournalState,
) -> Result<(), TurnCheckpointError> {
    if let Some(binding) = persisted_index.active_revert.as_mut() {
        binding.stage = terminal_stage;
    }
    write_index_atomic(manifest_path, persisted_index)?;
    journal.state = terminal_stage;
    write_journal_atomic(journal_path, journal)?;
    persisted_index.active_revert = None;
    write_index_atomic(manifest_path, persisted_index)?;
    remove_journal_durable(journal_path)?;
    Ok(())
}

pub(super) fn parent_dir_for_sync(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> Result<(), std::io::Error> {
    let parent = parent_dir_for_sync(path);
    fs::File::open(parent)?.sync_all()
}

#[cfg(windows)]
fn sync_parent_dir(path: &Path) -> Result<(), std::io::Error> {
    use std::os::windows::fs::OpenOptionsExt;
    const DIR_SYNC_ACCESS: u32 = 0x0010_0083;
    const DIR_SYNC_FLAGS: u32 = 0x0220_0000;
    let parent = parent_dir_for_sync(path);
    OpenOptions::new()
        .access_mode(DIR_SYNC_ACCESS)
        .custom_flags(DIR_SYNC_FLAGS)
        .open(parent)?
        .sync_all()
}
