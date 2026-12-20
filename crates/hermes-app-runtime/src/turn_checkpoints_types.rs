//! Public data types for per-turn Git checkpoint capture and crash-recoverable revert.

use std::path::PathBuf;

use hermes_tools::git_checkpoint::CheckpointRecord;
use serde::{Deserialize, Serialize};

/// A recorded per-turn workspace checkpoint paired with the conversation message boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCheckpointEntry {
    pub turn_id: String,
    pub message_count: usize,
    pub record: CheckpointRecord,
}

/// Crash-recovery state persisted before workspace restore or history truncation begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevertJournalState {
    Pending,
    WorkspaceRestored,
    Completed,
    Aborted,
}

/// Durable journal written atomically to disk to coordinate workspace and history revert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevertJournal {
    pub session_id: String,
    pub target_turn_id: String,
    pub target_message_count: usize,
    pub effective_paths: Vec<PathBuf>,
    pub target_record: CheckpointRecord,
    pub pre_revert_backup: CheckpointRecord,
    pub state: RevertJournalState,
}

/// Result of a completed coordinated revert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertOutcome {
    pub target_turn_id: String,
    pub restored_paths: Vec<String>,
    pub truncated_to_messages: usize,
    pub pre_revert_backup_ref: String,
}

/// Action taken when recovering an interrupted revert journal on startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    RolledBackPending { restored_paths: Vec<String> },
    CompletedHistoryTruncation { message_count: usize },
    CleanedStaleJournal,
}
