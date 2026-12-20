//! Per-turn Git checkpoint capture, diff inspection and journalled crash-recoverable
//! coordinated revert (`T3C-1` / PR 10 & PR 11).
//!
//! Concurrency & recovery contract: `SessionLockGuard` serialises coordinator operations
//! for a session, and workspace revert/recovery operates under the same single-writer
//! assumption as `hermes_tools::git_checkpoint::restore_checkpoint`. External workspace
//! edits are detected synchronously before mutation via `expected_current_tree_oid`, and
//! `Pending` crash recovery fails closed whenever any path matches neither `pre_revert_backup`
//! nor `target_record`. Uncoordinated external editors writing bytes identical to
//! `target_record` during a crash window before mutation begins are outside this
//! single-writer guarantee.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_tools::git_checkpoint::{
    capture_checkpoint_preserving, diff_checkpoints, list_session_checkpoints,
    prune_session_checkpoints, restore_checkpoint, rollback_pending_checkpoint,
    validate_identifier, CheckpointDiffEntry, CheckpointLimits,
};

#[cfg(test)]
#[path = "turn_checkpoints_edge_tests.rs"]
mod edge_tests;
#[path = "turn_checkpoints_journal.rs"]
mod journal;
#[cfg(test)]
#[path = "turn_checkpoints_recovery_tests.rs"]
mod recovery_tests;
#[cfg(test)]
#[path = "turn_checkpoints_tests.rs"]
mod tests;
#[path = "turn_checkpoints_types.rs"]
mod types;

pub use journal::TurnCheckpointError;
use journal::*;
pub use types::{
    RecoveryAction, RevertJournal, RevertJournalState, RevertOutcome, TurnCheckpointEntry,
};

const BACKUP_TURN_PREFIX: &str = "sys-backup-";

/// Coordinates per-turn Git checkpoints and crash-recoverable workspace + history reverts.
pub struct TurnCheckpointCoordinator {
    worktree_root: PathBuf,
    journal_dir: PathBuf,
    session_id: String,
    limits: CheckpointLimits,
    entries: Vec<TurnCheckpointEntry>,
    revert_seq: u64,
    #[cfg(test)]
    fail_next_index_persist: std::cell::Cell<bool>,
}

impl TurnCheckpointCoordinator {
    /// Creates a new coordinator after validating `session_id`.
    pub fn new(
        worktree_root: impl Into<PathBuf>,
        journal_dir: impl Into<PathBuf>,
        session_id: impl Into<String>,
        limits: CheckpointLimits,
    ) -> Result<Self, TurnCheckpointError> {
        let session_id = session_id.into();
        validate_identifier(&session_id)
            .map_err(|e| TurnCheckpointError::InvalidIdentifier(e.to_string()))?;
        Ok(Self {
            worktree_root: worktree_root.into(),
            journal_dir: journal_dir.into(),
            session_id,
            limits,
            entries: Vec::new(),
            revert_seq: 0,
            #[cfg(test)]
            fail_next_index_persist: std::cell::Cell::new(false),
        })
    }

    #[cfg(test)]
    pub(super) fn fail_next_index_persist(&self) {
        self.fail_next_index_persist.set(true);
    }

    #[must_use]
    pub fn entries(&self) -> &[TurnCheckpointEntry] {
        &self.entries
    }

    #[must_use]
    pub fn journal_path(&self) -> PathBuf {
        self.journal_dir
            .join(format!("{}-revert.json", self.session_id))
    }

    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.journal_dir
            .join(format!("{}-revert.lock", self.session_id))
    }

    #[must_use]
    pub fn manifest_path(&self) -> PathBuf {
        self.journal_dir
            .join(format!("{}-checkpoints.json", self.session_id))
    }

    fn persist_index(
        &self,
        active_revert: Option<PersistedRevertBinding>,
    ) -> Result<(), TurnCheckpointError> {
        #[cfg(test)]
        if self.fail_next_index_persist.replace(false) {
            return Err(TurnCheckpointError::JournalIo(
                "injected index persistence failure".into(),
            ));
        }
        let index = PersistedCheckpointIndex {
            session_id: self.session_id.clone(),
            worktree_root: self.worktree_root.clone(),
            entries: self.entries.clone(),
            active_revert,
        };
        write_index_atomic(&self.manifest_path(), &index)?;
        Ok(())
    }

    fn sync_entries_under_lock(&mut self) -> Result<(), TurnCheckpointError> {
        if let Some(index) = load_existing_index_if_present(
            &self.manifest_path(),
            &self.session_id,
            &self.worktree_root,
        )? {
            if self.entries.is_empty() {
                self.entries = index.entries;
            } else if self.entries != index.entries {
                return Err(TurnCheckpointError::JournalOwnershipMismatch(
                    "in-memory checkpoint entries diverged from persisted checkpoint index".into(),
                ));
            }
        }
        Ok(())
    }

    /// Captures and records a bounded Git checkpoint at the boundary of `turn_id`.
    pub fn capture_turn_checkpoint(
        &mut self,
        turn_id: &str,
        message_count: usize,
        explicit_paths: &[PathBuf],
    ) -> Result<&TurnCheckpointEntry, TurnCheckpointError> {
        validate_identifier(turn_id)
            .map_err(|e| TurnCheckpointError::InvalidIdentifier(e.to_string()))?;
        if turn_id.starts_with(BACKUP_TURN_PREFIX) {
            return Err(TurnCheckpointError::InvalidIdentifier(format!(
                "turn_id '{turn_id}' uses reserved prefix '{BACKUP_TURN_PREFIX}'"
            )));
        }
        let _lock = SessionLockGuard::acquire(self.lock_path())?;
        let journal_path = self.journal_path();
        if journal_path.exists() {
            return Err(TurnCheckpointError::UnresolvedJournal(journal_path));
        }
        self.sync_entries_under_lock()?;
        if self.entries.iter().any(|e| e.turn_id == turn_id) {
            return Err(TurnCheckpointError::DuplicateTurn(turn_id.to_owned()));
        }
        if let Some(last) = self.entries.last() {
            if message_count < last.message_count {
                return Err(TurnCheckpointError::NonMonotonicHistory {
                    last: last.message_count,
                    attempted: message_count,
                });
            }
        }
        let preserve_refs: Vec<&str> = self
            .entries
            .iter()
            .map(|e| e.record.ref_name.as_str())
            .collect();
        let record = capture_checkpoint_preserving(
            &self.worktree_root,
            &self.session_id,
            turn_id,
            explicit_paths,
            &self.limits,
            &preserve_refs,
        )?;
        let prev_entries = self.entries.clone();
        self.entries.push(TurnCheckpointEntry {
            turn_id: turn_id.to_owned(),
            message_count,
            record,
        });
        if self.limits.max_retained_turns > 0 && self.entries.len() > self.limits.max_retained_turns
        {
            let drop_n = self.entries.len() - self.limits.max_retained_turns;
            self.entries.drain(..drop_n);
        }
        if let Err(err) = self.persist_index(None) {
            self.entries = prev_entries;
            return Err(err);
        }
        if self.limits.max_retained_turns > 0 {
            let retained_refs: Vec<&str> = self
                .entries
                .iter()
                .map(|e| e.record.ref_name.as_str())
                .collect();
            let _ = prune_session_checkpoints(
                &self.worktree_root,
                &self.session_id,
                &retained_refs,
                &self.limits,
            );
        }
        Ok(self.entries.last().expect("entry was just pushed"))
    }

    /// Lists hidden checkpoint refs persisted in the repository for this session.
    pub fn list_persisted_refs(&self) -> Result<Vec<String>, TurnCheckpointError> {
        Ok(list_session_checkpoints(
            &self.worktree_root,
            &self.session_id,
            &self.limits,
        )?)
    }

    /// Computes the file-level diff between two recorded turns.
    pub fn diff_turns(
        &self,
        from_turn_id: &str,
        to_turn_id: &str,
    ) -> Result<Vec<CheckpointDiffEntry>, TurnCheckpointError> {
        let from = self
            .entries
            .iter()
            .find(|e| e.turn_id == from_turn_id)
            .ok_or_else(|| TurnCheckpointError::UnknownTurn(from_turn_id.to_owned()))?;
        let to = self
            .entries
            .iter()
            .find(|e| e.turn_id == to_turn_id)
            .ok_or_else(|| TurnCheckpointError::UnknownTurn(to_turn_id.to_owned()))?;
        Ok(diff_checkpoints(
            &self.worktree_root,
            &from.record.ref_name,
            &to.record.ref_name,
            &self.limits,
        )?)
    }

    /// Performs a locked, journalled, crash-recoverable revert of workspace files and history.
    pub fn revert_to_turn<F>(
        &mut self,
        target_turn_id: &str,
        active_tool_calls: usize,
        expected_current_tree_oid: Option<&str>,
        restore_paths: Option<&[PathBuf]>,
        truncate_history: F,
    ) -> Result<RevertOutcome, TurnCheckpointError>
    where
        F: FnMut(usize) -> Result<(), String>,
    {
        self.revert_to_turn_inner(
            target_turn_id,
            active_tool_calls,
            expected_current_tree_oid,
            restore_paths,
            truncate_history,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn revert_to_turn_with_pre_restore_hook<F, H>(
        &mut self,
        target_turn_id: &str,
        active_tool_calls: usize,
        expected_current_tree_oid: Option<&str>,
        restore_paths: Option<&[PathBuf]>,
        truncate_history: F,
        mut pre_restore_hook: H,
    ) -> Result<RevertOutcome, TurnCheckpointError>
    where
        F: FnMut(usize) -> Result<(), String>,
        H: FnMut(),
    {
        self.revert_to_turn_inner(
            target_turn_id,
            active_tool_calls,
            expected_current_tree_oid,
            restore_paths,
            truncate_history,
            Some(&mut pre_restore_hook),
        )
    }

    fn revert_to_turn_inner<F>(
        &mut self,
        target_turn_id: &str,
        active_tool_calls: usize,
        expected_current_tree_oid: Option<&str>,
        restore_paths: Option<&[PathBuf]>,
        mut truncate_history: F,
        pre_restore_hook: Option<&mut dyn FnMut()>,
    ) -> Result<RevertOutcome, TurnCheckpointError>
    where
        F: FnMut(usize) -> Result<(), String>,
    {
        if active_tool_calls > 0 {
            return Err(TurnCheckpointError::ActiveToolCalls(active_tool_calls));
        }
        let _lock = SessionLockGuard::acquire(self.lock_path())?;
        let journal_path = self.journal_path();
        if journal_path.exists() {
            return Err(TurnCheckpointError::UnresolvedJournal(journal_path));
        }
        self.sync_entries_under_lock()?;
        let target_idx = self
            .entries
            .iter()
            .position(|e| e.turn_id == target_turn_id)
            .ok_or_else(|| TurnCheckpointError::UnknownTurn(target_turn_id.to_owned()))?;
        let target = self.entries[target_idx].clone();

        self.revert_seq = self.revert_seq.saturating_add(1);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            % 1_000_000_000;
        let id_tag = short_id_hash(&target.turn_id);
        let backup_turn_id = format!(
            "{BACKUP_TURN_PREFIX}{id_tag}-{}-{}-{}",
            std::process::id(),
            millis,
            self.revert_seq
        );
        let mut tracked_captured = BTreeSet::new();
        for p in &target.record.captured_paths {
            tracked_captured.insert(p.clone());
        }
        for entry in &self.entries[target_idx + 1..] {
            for p in &entry.record.captured_paths {
                tracked_captured.insert(p.clone());
            }
        }
        let backup_explicit: Vec<PathBuf> = match restore_paths {
            Some(custom) => {
                let mut seen = BTreeSet::new();
                custom
                    .iter()
                    .filter(|p| seen.insert((*p).clone()))
                    .cloned()
                    .collect()
            }
            None => tracked_captured.iter().map(PathBuf::from).collect(),
        };
        let preserve_refs: Vec<&str> = self
            .entries
            .iter()
            .map(|e| e.record.ref_name.as_str())
            .collect();
        let backup = capture_checkpoint_preserving(
            &self.worktree_root,
            &self.session_id,
            &backup_turn_id,
            &backup_explicit,
            &self.limits,
            &preserve_refs,
        )?;
        let effective_paths = match restore_paths {
            Some(_) => backup_explicit,
            None => compute_revert_paths(
                &self.worktree_root,
                &target.record,
                &backup,
                &tracked_captured,
                &self.limits,
            )?,
        };

        let mut revert_binding = PersistedRevertBinding {
            target_turn_id: target.turn_id.clone(),
            backup_ref_name: backup.ref_name.clone(),
            backup_commit_oid: backup.commit_oid.clone(),
            backup_tree_oid: backup.tree_oid.clone(),
            effective_paths: effective_paths.clone(),
            stage: RevertJournalState::Pending,
        };
        self.persist_index(Some(revert_binding.clone()))?;

        let mut journal = RevertJournal {
            session_id: self.session_id.clone(),
            target_turn_id: target.turn_id.clone(),
            target_message_count: target.message_count,
            effective_paths: effective_paths.clone(),
            target_record: target.record.clone(),
            pre_revert_backup: backup.clone(),
            state: RevertJournalState::Pending,
        };
        write_journal_atomic(&journal_path, &journal)?;

        if let Some(hook) = pre_restore_hook {
            hook();
        }

        // Distinguish guaranteed pre-mutation rejections (e.g. drift protection) from
        // potential mid-write failures so recovery never overwrites external edits.
        let restored_paths = match restore_checkpoint(
            &self.worktree_root,
            &target.record,
            expected_current_tree_oid,
            Some(&effective_paths),
            &self.limits,
        ) {
            Ok(paths) => paths,
            Err(err) => {
                if is_guaranteed_pre_mutation_error(&err) {
                    revert_binding.stage = RevertJournalState::Aborted;
                    self.persist_index(Some(revert_binding))?;
                    journal.state = RevertJournalState::Aborted;
                    write_journal_atomic(&journal_path, &journal)?;
                    self.persist_index(None)?;
                    remove_journal_durable(&journal_path)?;
                }
                return Err(err.into());
            }
        };

        revert_binding.stage = RevertJournalState::WorkspaceRestored;
        self.persist_index(Some(revert_binding.clone()))?;
        journal.state = RevertJournalState::WorkspaceRestored;
        write_journal_atomic(&journal_path, &journal)?;

        if let Err(err) = truncate_history(target.message_count) {
            return Err(TurnCheckpointError::HistoryTruncationFailed(err));
        }

        self.entries.truncate(target_idx + 1);
        revert_binding.stage = RevertJournalState::Completed;
        self.persist_index(Some(revert_binding))?;
        journal.state = RevertJournalState::Completed;
        write_journal_atomic(&journal_path, &journal)?;
        self.persist_index(None)?;
        remove_journal_durable(&journal_path)?;

        Ok(RevertOutcome {
            target_turn_id: target.turn_id,
            restored_paths,
            truncated_to_messages: target.message_count,
            pre_revert_backup_ref: backup.ref_name,
        })
    }

    /// Recovers from an interrupted revert journal after validating lock, active tools,
    /// ownership and the independently persisted checkpoint history boundary.
    pub fn recover_interrupted_revert<F>(
        &mut self,
        active_tool_calls: usize,
        mut truncate_history: F,
    ) -> Result<Option<RecoveryAction>, TurnCheckpointError>
    where
        F: FnMut(usize) -> Result<(), String>,
    {
        if active_tool_calls > 0 {
            return Err(TurnCheckpointError::ActiveToolCalls(active_tool_calls));
        }
        let _lock = SessionLockGuard::acquire(self.lock_path())?;
        let journal_path = self.journal_path();
        if !journal_path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&journal_path)?;
        let mut journal: RevertJournal = serde_json::from_str(&raw)
            .map_err(|e| TurnCheckpointError::JournalIo(e.to_string()))?;
        validate_journal_ownership(&self.session_id, &self.worktree_root, &journal)?;
        let (mut persisted_index, target_pos, effective_stage) =
            validate_journal_against_persisted_index(
                &self.manifest_path(),
                &self.session_id,
                &self.worktree_root,
                &journal,
            )?;

        match effective_stage {
            RevertJournalState::Pending => {
                let restored_paths = rollback_pending_checkpoint(
                    &self.worktree_root,
                    &journal.pre_revert_backup,
                    &journal.target_record,
                    &journal.effective_paths,
                    &self.limits,
                )?;
                finish_terminal_recovery(
                    &self.manifest_path(),
                    &journal_path,
                    &mut persisted_index,
                    &mut journal,
                    RevertJournalState::Aborted,
                )?;
                self.entries = persisted_index.entries;
                Ok(Some(RecoveryAction::RolledBackPending { restored_paths }))
            }
            RevertJournalState::WorkspaceRestored => {
                truncate_history(journal.target_message_count)
                    .map_err(TurnCheckpointError::HistoryTruncationFailed)?;
                persisted_index.entries.truncate(target_pos + 1);
                finish_terminal_recovery(
                    &self.manifest_path(),
                    &journal_path,
                    &mut persisted_index,
                    &mut journal,
                    RevertJournalState::Completed,
                )?;
                self.entries = persisted_index.entries;
                Ok(Some(RecoveryAction::CompletedHistoryTruncation {
                    message_count: journal.target_message_count,
                }))
            }
            RevertJournalState::Completed | RevertJournalState::Aborted => {
                if persisted_index.active_revert.is_some() {
                    persisted_index.active_revert = None;
                    write_index_atomic(&self.manifest_path(), &persisted_index)?;
                }
                self.entries = persisted_index.entries;
                remove_journal_durable(&journal_path)?;
                Ok(Some(RecoveryAction::CleanedStaleJournal))
            }
        }
    }
}
