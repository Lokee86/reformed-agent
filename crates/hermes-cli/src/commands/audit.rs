//! Independent offline audit ledger verification CLI handler (C2C-3).
//!
//! Performs zero provider, credential, network, config-home, or agent-loop initialisation.

use std::io::Read;
use std::path::Path;

use hermes_core::audit_ledger::verify::{verify_ledger_file, VerificationReport};
use hermes_core::audit_ledger::{open_regular_file_nonblocking, LedgerCheckpoint};

/// Maximum permitted checkpoint JSON file size (16 KiB) to prevent unbounded memory reads.
const MAX_CHECKPOINT_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy)]
enum CheckpointStatus {
    NotSupplied,
    ReadOrParseError,
    Anchored,
    Mismatch,
    NotEvaluated,
}

fn checkpoint_error(reason_code: &str, message: String, json_output: bool) -> (i32, String) {
    let report = VerificationReport {
        valid: false,
        authenticity_verified: false,
        ledger_id: None,
        record_count: 0,
        last_seq: 0,
        head_hash: None,
        artifacts_checked: 0,
        reason_code: reason_code.to_string(),
        message,
    };
    (
        2,
        format_report(&report, json_output, CheckpointStatus::ReadOrParseError),
    )
}

fn read_bounded_checkpoint(path: &Path) -> Result<LedgerCheckpoint, (&'static str, String)> {
    let file = open_regular_file_nonblocking(path).map_err(|e| {
        (
            "checkpoint_read_error",
            format!("failed to read expected checkpoint file: {e}"),
        )
    })?;
    let mut raw = String::new();
    file.take(MAX_CHECKPOINT_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|e| {
            (
                "checkpoint_read_error",
                format!("failed to read expected checkpoint file: {e}"),
            )
        })?;
    if raw.len() as u64 > MAX_CHECKPOINT_BYTES {
        return Err((
            "checkpoint_too_large",
            format!("expected checkpoint exceeds maximum size ({MAX_CHECKPOINT_BYTES} bytes)"),
        ));
    }
    serde_json::from_str::<LedgerCheckpoint>(&raw).map_err(|e| {
        (
            "checkpoint_parse_error",
            format!("failed to parse expected checkpoint JSON: {e}"),
        )
    })
}

/// Runs offline ledger verification and returns `(exit_code, formatted_stdout)`.
pub fn run_verify_ledger(
    ledger_path: &Path,
    expected_checkpoint_path: Option<&Path>,
    json_output: bool,
) -> (i32, String) {
    let checkpoint = match expected_checkpoint_path {
        Some(cp_path) => match read_bounded_checkpoint(cp_path) {
            Ok(cp) => Some(cp),
            Err((code, msg)) => return checkpoint_error(code, msg, json_output),
        },
        None => None,
    };

    let report = verify_ledger_file(ledger_path, checkpoint.as_ref());
    let exit_code = if report.valid { 0 } else { 1 };
    let cp_status = if checkpoint.is_none() {
        CheckpointStatus::NotSupplied
    } else if report.authenticity_verified {
        CheckpointStatus::Anchored
    } else if report.reason_code == "checkpoint_mismatch" {
        CheckpointStatus::Mismatch
    } else {
        CheckpointStatus::NotEvaluated
    };
    (exit_code, format_report(&report, json_output, cp_status))
}

fn format_report(
    report: &VerificationReport,
    json_output: bool,
    cp_status: CheckpointStatus,
) -> String {
    if json_output {
        return serde_json::to_string(report).unwrap_or_default();
    }
    let status = if report.valid { "PASS" } else { "FAIL" };
    let auth_line = match cp_status {
        CheckpointStatus::NotSupplied => "External checkpoint: Not supplied (unanchored)",
        CheckpointStatus::ReadOrParseError => {
            "External checkpoint: FAIL (unreadable or invalid checkpoint)"
        }
        CheckpointStatus::Anchored => "External checkpoint: PASS (anchored)",
        CheckpointStatus::Mismatch => "External checkpoint: FAIL (checkpoint mismatch)",
        CheckpointStatus::NotEvaluated => {
            "External checkpoint: Not evaluated (ledger failed before checkpoint check)"
        }
    };
    format!(
        "Decision ledger verification: {status}\nRecords: {}\nLast seq: {}\nArtifacts checked: {}\n{auth_line}\nReason code: {}\n{}",
        report.record_count,
        report.last_seq,
        report.artifacts_checked,
        report.reason_code,
        report.message
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_rejects_non_utf8_expected_checkpoint_with_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.ndjson");
        std::fs::write(&ledger, "").unwrap();
        let bad_cp = dir.path().join("checkpoint.bin");
        std::fs::write(&bad_cp, [0xff, 0xfe, 0xfd]).unwrap();
        let (code, out) = run_verify_ledger(&ledger, Some(&bad_cp), true);
        assert_eq!(code, 2);
        assert!(out.contains("checkpoint_read_error"), "unexpected: {out}");
    }
}
