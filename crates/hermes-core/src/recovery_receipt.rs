//! Crash-safe external write receipt journal and post-restart reconciliation.
//!
//! Records every side-effecting external write intent (`InFlight`) durably
//! before dispatch so a gateway or client crash before acknowledgement never
//! replays an unacknowledged write. After restart, callers reconcile against
//! external service state (`Reconciled`) or transition to `OutcomeUnknown`
//! with an inspection reference while always returning `ReplayPolicy::DoNotReplay`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[path = "recovery_receipt_fs.rs"]
mod fs_ops;

use fs_ops::{
    check_journal_size, ensure_journal_dir, open_journal_lock, read_cached_result,
    read_regular_bounded_file, sanitize_bounded_text, sync_parent_dir, validate_identifier,
    write_atomic_file,
};

/// Maximum accepted byte length for session, intent, tool, key, and receipt IDs.
pub const MAX_ID_LEN: usize = 128;
/// Maximum retained character count for sanitized receipt summaries and reasons.
pub const MAX_TEXT_CHARS: usize = 512;
/// Maximum accepted on-disk journal file size in bytes (1 MiB).
pub const MAX_JOURNAL_BYTES: u64 = 1_048_576;
/// Maximum accepted byte size of a cached confirmed tool result sidecar (256 KiB).
pub const MAX_CACHED_RESULT_BYTES: usize = 262_144;

// `inspect_ref` is `receipt:<session_id>:<intent_id>`, which is longer than a
// single receipt ID (`MAX_ID_LEN`). Each retained non-control scalar takes at
// most four JSON bytes; the remaining 256 cover field names, pretty-printed
// indentation, punctuation, a u64 timestamp, and headroom for future fields.
const MAX_INSPECT_REF_LEN: usize = "receipt::".len() + 2 * MAX_ID_LEN;
const MAX_OUTCOME_GROWTH: u64 = (MAX_INSPECT_REF_LEN + 4 * MAX_TEXT_CHARS + 256) as u64;
const JOURNAL_VERSION: u32 = 1;

/// Durable lifecycle state for an external write intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WriteOutcome {
    InFlight,
    Confirmed {
        receipt_id: String,
        summary: String,
        confirmed_at_ms: u64,
    },
    Reconciled {
        receipt_id: String,
        summary: String,
        reconciled_at_ms: u64,
    },
    OutcomeUnknown {
        reason: String,
        inspect_ref: String,
        marked_at_ms: u64,
    },
}

impl WriteOutcome {
    fn is_unresolved(&self) -> bool {
        matches!(self, Self::InFlight | Self::OutcomeUnknown { .. })
    }
}

/// Caller replay directive returned during recovery and reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayPolicy {
    SafeToRetry,
    DoNotReplay,
}

/// Determine replay safety for a write intent lookup.
///
/// Any persisted record (`InFlight`, `Confirmed`, `Reconciled`, or
/// `OutcomeUnknown`) strictly returns `ReplayPolicy::DoNotReplay`.
pub fn replay_policy_for_recorded(record: Option<&WriteReceiptRecord>) -> ReplayPolicy {
    if record.is_some() {
        ReplayPolicy::DoNotReplay
    } else {
        ReplayPolicy::SafeToRetry
    }
}

/// Receipt returned by an external service during post-restart reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalReceipt {
    pub receipt_id: String,
    pub idempotency_key: String,
    pub summary: String,
}

/// Persisted journal entry for one external write intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteReceiptRecord {
    pub intent_id: String,
    pub tool_name: String,
    pub idempotency_key: String,
    pub args_hash: String,
    pub dispatched_at_ms: u64,
    pub outcome: WriteOutcome,
}

/// Errors produced by [`WriteReceiptJournal`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RecoveryReceiptError {
    #[error("invalid {field}: {detail}")]
    InvalidIdentifier { field: &'static str, detail: String },
    #[error("duplicate write dispatch refused: {detail}")]
    DuplicateDispatch { detail: String },
    #[error("write intent '{intent_id}' not found")]
    NotFound { intent_id: String },
    #[error("invalid state transition for write intent '{intent_id}': {detail}")]
    InvalidTransition { intent_id: String, detail: String },
    #[error("external receipt idempotency key does not match write intent '{intent_id}'")]
    ReceiptKeyMismatch { intent_id: String },
    #[error("write receipt journal I/O error: {0}")]
    Io(String),
    #[error("write receipt journal is corrupt: {0}")]
    CorruptJournal(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalDocument {
    version: u32,
    records: BTreeMap<String, WriteReceiptRecord>,
}

/// Per-session durable external write receipt journal.
#[derive(Debug, Clone)]
pub struct WriteReceiptJournal {
    session_id: String,
    journal_path: PathBuf,
}

impl WriteReceiptJournal {
    /// Open or prepare the receipt journal under
    /// `<state_root>/sessions/<validated_session_id>/write_receipts.json`.
    /// The caller supplies an existing, durable state root. Reads create
    /// nothing. A write creates and syncs only the two journal directories.
    pub fn open(
        state_root: impl AsRef<Path>,
        session_id: &str,
    ) -> Result<Self, RecoveryReceiptError> {
        let valid_session = validate_identifier("session_id", session_id)?;
        let journal_path = state_root
            .as_ref()
            .join("sessions")
            .join(&valid_session)
            .join("write_receipts.json");
        Ok(Self {
            session_id: valid_session,
            journal_path,
        })
    }

    /// Return the on-disk path of the session's write receipt journal.
    pub fn path(&self) -> &Path {
        &self.journal_path
    }

    /// Persist a new `InFlight` write intent before dispatching to an external service.
    ///
    /// Refuses duplicate `intent_id` or `idempotency_key` values so a prior
    /// write can never be replayed under the same identity.
    /// Dispatch only on success. A directory sync can fail after the intent
    /// becomes visible, so inspect the existing intent on an I/O error.
    pub fn record_dispatch(
        &self,
        intent_id: &str,
        tool_name: &str,
        idempotency_key: &str,
        args_hash: &str,
        dispatched_at_ms: u64,
    ) -> Result<WriteReceiptRecord, RecoveryReceiptError> {
        let record = new_in_flight_record(
            intent_id,
            tool_name,
            idempotency_key,
            args_hash,
            dispatched_at_ms,
        )?;
        let _guard = open_journal_lock(&self.journal_path)?;
        let mut records = self.load_records()?;
        ensure_unique_dispatch(&records, &record.intent_id, &record.idempotency_key)?;
        records.insert(record.intent_id.clone(), record.clone());
        // Admission must leave every unfinished write room to settle, even if
        // each receives a maximum-length receipt. Older journals may still
        // record any settlement that fits without meeting this new reserve.
        let unfinished = records
            .values()
            .filter(|r| r.outcome.is_unresolved())
            .count();
        self.save_records(records, unfinished as u64 * MAX_OUTCOME_GROWTH)?;
        Ok(record)
    }

    /// Transition an `InFlight` write intent to `Confirmed` once acknowledged.
    pub fn record_confirmed(
        &self,
        intent_id: &str,
        receipt_id: &str,
        summary: &str,
        confirmed_at_ms: u64,
    ) -> Result<WriteReceiptRecord, RecoveryReceiptError> {
        self.record_confirmed_with_result(intent_id, receipt_id, summary, None, confirmed_at_ms)
    }

    /// Transition an `InFlight` write intent to `Confirmed`, durably persisting
    /// an optional bounded cached result before committing the journal state.
    pub fn record_confirmed_with_result(
        &self,
        intent_id: &str,
        receipt_id: &str,
        summary: &str,
        cached_result: Option<&str>,
        confirmed_at_ms: u64,
    ) -> Result<WriteReceiptRecord, RecoveryReceiptError> {
        let intent_id = validate_identifier("intent_id", intent_id)?;
        let receipt_id = validate_identifier("receipt_id", receipt_id)?;
        let summary = sanitize_bounded_text(summary);

        let _guard = open_journal_lock(&self.journal_path)?;
        let mut records = self.load_records()?;
        let record = expect_in_flight_mut(&mut records, &intent_id, "Confirmed")?;
        self.maybe_write_cached_result(&intent_id, cached_result)?;
        record.outcome = WriteOutcome::Confirmed {
            receipt_id,
            summary,
            confirmed_at_ms,
        };
        let updated = record.clone();
        self.save_records(records, 0)?;
        Ok(updated)
    }

    /// Load a previously stored bounded result for `intent_id`, if present.
    pub fn load_confirmed_result(
        &self,
        intent_id: &str,
    ) -> Result<Option<String>, RecoveryReceiptError> {
        let intent_id = validate_identifier("intent_id", intent_id)?;
        match ensure_journal_dir(&self.journal_path, false) {
            Ok(_) => read_cached_result(&self.cached_result_path(&intent_id)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(RecoveryReceiptError::Io(e.to_string())),
        }
    }

    /// Transition an `InFlight` write intent to `OutcomeUnknown` when dispatch
    /// fails without a confirmed external acknowledgement.
    pub fn record_outcome_unknown(
        &self,
        intent_id: &str,
        reason: &str,
        marked_at_ms: u64,
    ) -> Result<WriteReceiptRecord, RecoveryReceiptError> {
        let intent_id = validate_identifier("intent_id", intent_id)?;
        let sanitized = sanitize_bounded_text(reason);
        let reason = if sanitized.is_empty() {
            "external write outcome unknown".to_string()
        } else {
            sanitized
        };

        let _guard = open_journal_lock(&self.journal_path)?;
        let mut records = self.load_records()?;
        let record = expect_in_flight_mut(&mut records, &intent_id, "OutcomeUnknown")?;
        record.outcome = WriteOutcome::OutcomeUnknown {
            reason,
            inspect_ref: format!("receipt:{}:{}", self.session_id, record.intent_id),
            marked_at_ms,
        };
        let updated = record.clone();
        self.save_records(records, 0)?;
        Ok(updated)
    }

    /// Reconcile a persisted write intent after a restart or dropped connection.
    ///
    /// Always returns `ReplayPolicy::DoNotReplay` so unacknowledged writes are
    /// never silently replayed.
    pub fn reconcile_after_restart(
        &self,
        intent_id: &str,
        external_receipt: Option<ExternalReceipt>,
        now_ms: u64,
    ) -> Result<(WriteReceiptRecord, ReplayPolicy), RecoveryReceiptError> {
        let intent_id = validate_identifier("intent_id", intent_id)?;
        let _guard = open_journal_lock(&self.journal_path)?;
        let mut records = self.load_records()?;
        let updated =
            self.apply_reconciliation(&mut records, &intent_id, external_receipt, now_ms)?;
        Ok((updated, ReplayPolicy::DoNotReplay))
    }

    /// Return the persisted receipt record for `intent_id`, if present.
    pub fn get_record(
        &self,
        intent_id: &str,
    ) -> Result<Option<WriteReceiptRecord>, RecoveryReceiptError> {
        let intent_id = validate_identifier("intent_id", intent_id)?;
        let mut records = self.load_existing_records()?;
        Ok(records.remove(&intent_id))
    }

    /// Return all unresolved (`InFlight` or `OutcomeUnknown`) records sorted by `intent_id`.
    pub fn inspect_unresolved(&self) -> Result<Vec<WriteReceiptRecord>, RecoveryReceiptError> {
        let records = self.load_existing_records()?;
        Ok(records
            .into_values()
            .filter(|r| r.outcome.is_unresolved())
            .collect())
    }

    fn cached_result_path(&self, intent_id: &str) -> PathBuf {
        self.journal_path
            .with_file_name(format!("receipt-{intent_id}.result"))
    }

    fn maybe_write_cached_result(
        &self,
        intent_id: &str,
        cached_result: Option<&str>,
    ) -> Result<(), RecoveryReceiptError> {
        let Some(body) = cached_result.filter(|s| s.len() <= MAX_CACHED_RESULT_BYTES) else {
            return Ok(());
        };
        write_atomic_file(
            &self.cached_result_path(intent_id),
            &format!("receipt-{intent_id}"),
            body.as_bytes(),
        )
    }

    fn apply_reconciliation(
        &self,
        records: &mut BTreeMap<String, WriteReceiptRecord>,
        intent_id: &str,
        external_receipt: Option<ExternalReceipt>,
        now_ms: u64,
    ) -> Result<WriteReceiptRecord, RecoveryReceiptError> {
        let record = records
            .get_mut(intent_id)
            .ok_or_else(|| RecoveryReceiptError::NotFound {
                intent_id: intent_id.to_string(),
            })?;
        if !record.outcome.is_unresolved() {
            // A previous attempt may have renamed the file but failed to
            // flush its directory. A visible receipt alone cannot prove that.
            sync_parent_dir(&self.journal_path)
                .map_err(|e| RecoveryReceiptError::Io(e.to_string()))?;
            return Ok(record.clone());
        }
        record.outcome =
            build_reconciled_outcome(&self.session_id, record, external_receipt, now_ms)?;
        let updated = record.clone();
        self.save_records(std::mem::take(records), 0)?;
        Ok(updated)
    }

    fn load_existing_records(
        &self,
    ) -> Result<BTreeMap<String, WriteReceiptRecord>, RecoveryReceiptError> {
        match ensure_journal_dir(&self.journal_path, false) {
            Ok(_) => self.load_records(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(RecoveryReceiptError::Io(e.to_string())),
        }
    }

    fn load_records(&self) -> Result<BTreeMap<String, WriteReceiptRecord>, RecoveryReceiptError> {
        let Some(bytes) = read_regular_bounded_file(
            &self.journal_path,
            MAX_JOURNAL_BYTES,
            "write receipt journal path",
        )?
        else {
            return Ok(BTreeMap::new());
        };
        parse_journal_document(&bytes)
    }

    fn save_records(
        &self,
        records: BTreeMap<String, WriteReceiptRecord>,
        reserved: u64,
    ) -> Result<(), RecoveryReceiptError> {
        let doc = JournalDocument {
            version: JOURNAL_VERSION,
            records,
        };
        let payload =
            serde_json::to_vec_pretty(&doc).map_err(|e| RecoveryReceiptError::Io(e.to_string()))?;
        check_journal_size(payload.len() as u64 + reserved)?;
        write_atomic_file(&self.journal_path, "write_receipts", &payload)
    }
}

fn new_in_flight_record(
    intent_id: &str,
    tool_name: &str,
    idempotency_key: &str,
    args_hash: &str,
    dispatched_at_ms: u64,
) -> Result<WriteReceiptRecord, RecoveryReceiptError> {
    Ok(WriteReceiptRecord {
        intent_id: validate_identifier("intent_id", intent_id)?,
        tool_name: validate_identifier("tool_name", tool_name)?,
        idempotency_key: validate_identifier("idempotency_key", idempotency_key)?,
        args_hash: validate_identifier("args_hash", args_hash)?,
        dispatched_at_ms,
        outcome: WriteOutcome::InFlight,
    })
}

fn ensure_unique_dispatch(
    records: &BTreeMap<String, WriteReceiptRecord>,
    intent_id: &str,
    idempotency_key: &str,
) -> Result<(), RecoveryReceiptError> {
    if records.contains_key(intent_id) {
        return Err(RecoveryReceiptError::DuplicateDispatch {
            detail: format!("intent_id '{intent_id}' already recorded"),
        });
    }
    if records
        .values()
        .any(|existing| existing.idempotency_key == idempotency_key)
    {
        return Err(RecoveryReceiptError::DuplicateDispatch {
            detail: format!("idempotency_key '{idempotency_key}' already recorded"),
        });
    }
    Ok(())
}

fn expect_in_flight_mut<'a>(
    records: &'a mut BTreeMap<String, WriteReceiptRecord>,
    intent_id: &str,
    target_state: &str,
) -> Result<&'a mut WriteReceiptRecord, RecoveryReceiptError> {
    let Some(record) = records.get_mut(intent_id) else {
        return Err(RecoveryReceiptError::NotFound {
            intent_id: intent_id.to_string(),
        });
    };
    if !matches!(record.outcome, WriteOutcome::InFlight) {
        return Err(RecoveryReceiptError::InvalidTransition {
            intent_id: intent_id.to_string(),
            detail: format!("only InFlight intents may transition to {target_state}"),
        });
    }
    Ok(record)
}

fn build_reconciled_outcome(
    session_id: &str,
    record: &WriteReceiptRecord,
    external_receipt: Option<ExternalReceipt>,
    now_ms: u64,
) -> Result<WriteOutcome, RecoveryReceiptError> {
    match external_receipt {
        Some(receipt) => {
            let receipt_id = validate_identifier("receipt_id", &receipt.receipt_id)?;
            let receipt_key = validate_identifier("idempotency_key", &receipt.idempotency_key)?;
            if receipt_key != record.idempotency_key {
                return Err(RecoveryReceiptError::ReceiptKeyMismatch {
                    intent_id: record.intent_id.clone(),
                });
            }
            Ok(WriteOutcome::Reconciled {
                receipt_id,
                summary: sanitize_bounded_text(&receipt.summary),
                reconciled_at_ms: now_ms,
            })
        }
        None => Ok(WriteOutcome::OutcomeUnknown {
            reason: "connection lost before external write acknowledgement".to_string(),
            inspect_ref: format!("receipt:{}:{}", session_id, record.intent_id),
            marked_at_ms: now_ms,
        }),
    }
}

fn parse_journal_document(
    bytes: &[u8],
) -> Result<BTreeMap<String, WriteReceiptRecord>, RecoveryReceiptError> {
    let doc: JournalDocument = serde_json::from_slice(bytes)
        .map_err(|e| RecoveryReceiptError::CorruptJournal(e.to_string()))?;
    if doc.version != JOURNAL_VERSION {
        return Err(RecoveryReceiptError::CorruptJournal(format!(
            "unsupported journal version {}",
            doc.version
        )));
    }
    Ok(doc.records)
}

#[cfg(test)]
#[path = "recovery_receipt_tests.rs"]
mod tests;
