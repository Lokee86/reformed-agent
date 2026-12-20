//! Locked append-only decision ledger writer and `AuthorityDecisionSink` adapter (C2C-3).
//!
//! Acquires a profile-level interprocess file lock (`std::fs::File::lock`) across the entire
//! tail-validation -> sequence-allocation -> canonical-encode -> hash -> append -> sync
//! critical section. Fails closed on corruption, lock failure, or I/O errors.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::authority::{validate_audit_token, AuthorityDecision, AuthorityDecisionSink};

use super::verify::verify_ledger_file;
use super::{
    canonical_record_line, compute_entry_hash, now_utc_canonical, sha256_hex,
    validate_record_fields, ArtifactRef, LedgerCheckpoint, LedgerRecord, GENESIS_PREV_HASH,
    LEDGER_SCHEMA_VERSION, MAX_INTEROP_SEQ,
};

/// Durable append-only decision ledger backed by a local canonical NDJSON file.
#[derive(Debug, Clone)]
pub struct FileDecisionLedger {
    ledger_path: PathBuf,
    lock_path: PathBuf,
    ledger_id: String,
}

/// Allocates the next contiguous sequence number within the RFC 8785 / IEEE-754 safe integer cap.
pub fn allocate_next_seq(last_seq: u64) -> Result<u64, String> {
    if last_seq >= MAX_INTEROP_SEQ {
        return Err("ledger sequence limit reached".into());
    }
    Ok(last_seq + 1)
}

fn append_line_io(ledger_path: &Path, line: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ledger_path)?;
    file.write_all(line)?;
    file.sync_all()?;
    super::fs_ops::sync_parent_dir(ledger_path)
}

fn lock_file_io(lock_path: &Path) -> std::io::Result<File> {
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    lock_file.lock()?;
    Ok(lock_file)
}

impl FileDecisionLedger {
    /// Opens or prepares a decision ledger at `ledger_path` with a stable opaque `ledger_id`.
    /// Validates parent directory and fails closed if an existing ledger is corrupt.
    pub fn open(ledger_path: PathBuf, ledger_id: impl Into<String>) -> Result<Self, String> {
        let ledger_id = ledger_id.into();
        validate_audit_token(&ledger_id).map_err(|e| format!("invalid ledger_id: {e}"))?;
        let parent = super::fs_ops::effective_parent(&ledger_path);
        super::fs_ops::create_dir_all_durable(parent)
            .map_err(|e| format!("create ledger directory failed: {e}"))?;

        let mut lock_os = ledger_path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);

        let store = Self {
            ledger_path,
            lock_path,
            ledger_id,
        };
        store.with_exclusive_lock(|s| {
            if s.ledger_path.exists() {
                let report = verify_ledger_file(&s.ledger_path, None);
                if !report.valid {
                    return Err(format!(
                        "existing ledger failed integrity check ({}): {}",
                        report.reason_code, report.message
                    ));
                }
                if report
                    .ledger_id
                    .as_deref()
                    .is_some_and(|existing_id| existing_id != s.ledger_id)
                {
                    return Err(format!(
                        "ledger_id mismatch on disk ('{}' != '{}')",
                        report.ledger_id.unwrap_or_default(),
                        s.ledger_id
                    ));
                }
            }
            Ok(())
        })?;
        Ok(store)
    }

    pub fn ledger_path(&self) -> &Path {
        &self.ledger_path
    }

    pub fn ledger_id(&self) -> &str {
        &self.ledger_id
    }

    /// Stores an approved non-secret artifact under `<ledger_dir>/artifacts/sha256/<digest>`
    /// using descriptor-anchored atomic temp-file + rename and returns its [`ArtifactRef`].
    pub fn store_artifact(&self, kind: &str, bytes: &[u8]) -> Result<ArtifactRef, String> {
        validate_audit_token(kind).map_err(|e| format!("invalid artifact kind: {e}"))?;
        let digest = sha256_hex(bytes);
        let parent = super::fs_ops::effective_parent(&self.ledger_path);
        let artifact_ref = ArtifactRef {
            kind: kind.to_string(),
            sha256: digest.clone(),
            byte_length: bytes.len() as u64,
        };
        match super::verify::verify_artifact(parent, &artifact_ref) {
            Ok(()) => {
                super::fs_ops::sync_artifact_and_chain(parent, &digest)?;
                Ok(artifact_ref)
            }
            Err(("artifact_missing", _)) => {
                super::fs_ops::write_artifact_anchored(parent, &digest, bytes)?;
                Ok(artifact_ref)
            }
            Err((code, msg)) => Err(format!(
                "existing artifact failed validation ({code}): {msg}"
            )),
        }
    }

    /// Appends a decision with optional pre-stored artifacts atomically under the
    /// interprocess lock and returns the committed [`LedgerRecord`].
    pub fn append_decision(
        &self,
        decision: &AuthorityDecision,
        artifacts: Vec<ArtifactRef>,
    ) -> Result<LedgerRecord, String> {
        self.with_exclusive_lock(|s| {
            let (last_seq, prev_hash) = s.read_verified_tail()?;
            let next_seq = allocate_next_seq(last_seq)?;
            let mut record = LedgerRecord {
                schema_version: LEDGER_SCHEMA_VERSION,
                ledger_id: s.ledger_id.clone(),
                seq: next_seq,
                timestamp_utc: now_utc_canonical(),
                prev_hash,
                request_id: decision.request_id().as_str().to_string(),
                principal: decision.principal().as_str().to_string(),
                origin: decision.origin(),
                profile_id: decision.profile_id().as_str().to_string(),
                attendance: decision.attendance(),
                action_kind: decision.action_kind(),
                target_digest: sha256_hex(decision.target_descriptor().as_str().as_bytes()),
                decision: decision.decision(),
                policy_rule: decision.policy_rule().as_str().to_string(),
                policy_revision: decision.policy_revision().as_str().to_string(),
                reason: decision.reason().as_str().to_string(),
                artifacts,
                entry_hash: GENESIS_PREV_HASH.to_string(),
            };
            record.entry_hash = compute_entry_hash(&record)?;
            validate_record_fields(&record)?;
            let export_root = super::fs_ops::effective_parent(&s.ledger_path);
            for art in &record.artifacts {
                super::verify::verify_artifact(export_root, art)
                    .map_err(|(code, msg)| format!("invalid incoming artifact ({code}): {msg}"))?;
            }
            let mut line = canonical_record_line(&record)?;
            line.push('\n');
            append_line_io(&s.ledger_path, line.as_bytes())
                .map_err(|e| format!("append ledger record failed: {e}"))?;
            Ok(record)
        })
    }

    /// Captures a consistent verified [`LedgerCheckpoint`] under the interprocess lock.
    pub fn checkpoint(&self) -> Result<LedgerCheckpoint, String> {
        self.with_exclusive_lock(|s| {
            let (last_seq, head_hash) = s.read_verified_tail()?;
            if last_seq == 0 {
                return Err("cannot create checkpoint for an empty ledger".into());
            }
            Ok(LedgerCheckpoint {
                schema_version: LEDGER_SCHEMA_VERSION,
                ledger_id: s.ledger_id.clone(),
                last_seq,
                head_hash,
            })
        })
    }

    fn read_verified_tail(&self) -> Result<(u64, String), String> {
        if !self.ledger_path.exists() {
            return Ok((0, GENESIS_PREV_HASH.to_string()));
        }
        let report = verify_ledger_file(&self.ledger_path, None);
        if !report.valid {
            return Err(format!(
                "refusing append on corrupt ledger ({}): {}",
                report.reason_code, report.message
            ));
        }
        if report
            .ledger_id
            .as_deref()
            .is_some_and(|existing_id| existing_id != self.ledger_id)
        {
            return Err(format!(
                "ledger_id mismatch ('{}' != '{}')",
                report.ledger_id.unwrap_or_default(),
                self.ledger_id
            ));
        }
        Ok((
            report.last_seq,
            report
                .head_hash
                .unwrap_or_else(|| GENESIS_PREV_HASH.to_string()),
        ))
    }

    fn with_exclusive_lock<T, F>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce(&Self) -> Result<T, String>,
    {
        let lock_file = lock_file_io(&self.lock_path)
            .map_err(|e| format!("acquire exclusive ledger lock failed: {e}"))?;
        let res = f(self);
        let _ = lock_file.unlock();
        res
    }
}

impl AuthorityDecisionSink for FileDecisionLedger {
    fn record(&self, decision: &AuthorityDecision) -> Result<(), String> {
        self.append_decision(decision, Vec::new()).map(|_| ())
    }
}
