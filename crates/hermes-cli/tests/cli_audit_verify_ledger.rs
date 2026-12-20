//! Integration tests for offline `reformed audit verify-ledger` CLI command (C2C-3).

use std::fs;
use std::process::Command;

use hermes_core::audit_ledger::canonical_checkpoint_json;
use hermes_core::audit_ledger::store::FileDecisionLedger;
use hermes_core::authority::{
    ActionKind, ApprovalPolicy, AuthorityDecision, AuthorityDecisionSink, DecisionOutcome,
    DecisionReason, ExecutionAttendance, ExecutionAuthority, ExecutionOrigin, NetworkPolicy,
    PolicyRevision, PolicyRule, PrincipalId, PrincipalKind, ProfileId, RequestId, RequestScope,
    TargetDescriptor,
};

fn build_sample_ledger(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let ledger_path = dir.join("refusal-ledger.ndjson");
    let ledger = FileDecisionLedger::open(ledger_path.clone(), "ledger:cli-test").unwrap();
    let auth = ExecutionAuthority::new(
        ExecutionOrigin::Cron,
        PrincipalId::opaque(PrincipalKind::Cron, "job-1"),
        ProfileId::default_profile(),
        ExecutionAttendance::Unattended,
        ApprovalPolicy::Strict,
        NetworkPolicy::LocalOnly,
    );
    let decision = AuthorityDecision::from_authority(
        &auth,
        RequestId::opaque(RequestScope::Req, "cli-1"),
        ActionKind::ShipCode,
        TargetDescriptor::ShipCodeGitPush,
        DecisionOutcome::Denied,
        PolicyRule::UnattendedShipCode,
        PolicyRevision::V1,
        DecisionReason::InteractiveApprovalRequired,
    );
    ledger.record(&decision).unwrap();

    let cp = ledger.checkpoint().unwrap();
    let cp_path = dir.join("trusted-checkpoint.json");
    fs::write(&cp_path, canonical_checkpoint_json(&cp).unwrap()).unwrap();
    (ledger_path, cp_path)
}

#[test]
fn cli_audit_verify_ledger_offline_json_anchored_and_tamper_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let (ledger_path, cp_path) = build_sample_ledger(dir.path());
    let bin = env!("CARGO_BIN_EXE_reformed");

    // 1. Unanchored verification succeeds (exit 0) and marks authenticity_verified = false.
    let unanchored = Command::new(bin)
        .args(["audit", "verify-ledger"])
        .arg(&ledger_path)
        .arg("--json")
        .output()
        .expect("run reformed audit verify-ledger");
    assert_eq!(unanchored.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&unanchored.stdout).unwrap();
    assert_eq!(v["valid"], true);
    assert_eq!(v["authenticity_verified"], false);
    assert_eq!(v["reason_code"], "ok_unanchored");

    // 2. Anchored verification with matching checkpoint succeeds (exit 0) and proves authenticity.
    let anchored = Command::new(bin)
        .args(["audit", "verify-ledger"])
        .arg(&ledger_path)
        .arg("--expected-checkpoint")
        .arg(&cp_path)
        .arg("--json")
        .output()
        .expect("run anchored verify-ledger");
    assert_eq!(anchored.status.code(), Some(0));
    let v2: serde_json::Value = serde_json::from_slice(&anchored.stdout).unwrap();
    assert_eq!(v2["valid"], true);
    assert_eq!(v2["authenticity_verified"], true);
    assert_eq!(v2["reason_code"], "ok_anchored");

    // 3. Tampered ledger exits non-zero with deterministic reason_code.
    let raw = fs::read_to_string(&ledger_path).unwrap();
    let tampered_raw = raw.replacen("\"decision\":\"denied\"", "\"decision\":\"approved\"", 1);
    assert_ne!(tampered_raw, raw);
    fs::write(&ledger_path, tampered_raw).unwrap();
    let tampered = Command::new(bin)
        .args(["audit", "verify-ledger"])
        .arg(&ledger_path)
        .arg("--json")
        .output()
        .expect("run tampered verify-ledger");
    assert_eq!(tampered.status.code(), Some(1));
    let v3: serde_json::Value = serde_json::from_slice(&tampered.stdout).unwrap();
    assert_eq!(v3["valid"], false);
    assert_eq!(v3["reason_code"], "entry_hash_mismatch");

    // 4. Missing checkpoint file exits non-zero.
    let missing_cp = Command::new(bin)
        .args(["audit", "verify-ledger"])
        .arg(&ledger_path)
        .arg("--expected-checkpoint")
        .arg(dir.path().join("does-not-exist.json"))
        .arg("--json")
        .output()
        .expect("run missing checkpoint");
    assert_eq!(missing_cp.status.code(), Some(2));

    // 5. Direct in-process coverage of human-readable and checkpoint error formatting.
    let dir2 = tempfile::tempdir().unwrap();
    let (lp2, cp2) = build_sample_ledger(dir2.path());
    let (code_u, out_u) = hermes_cli::commands::run_verify_ledger(&lp2, None, false);
    assert_eq!(code_u, 0);
    assert!(out_u.contains("PASS") && out_u.contains("Not supplied (unanchored)"));

    let (code_a, out_a) = hermes_cli::commands::run_verify_ledger(&lp2, Some(&cp2), false);
    assert_eq!(code_a, 0);
    assert!(out_a.contains("PASS (anchored)"));

    let wrong_cp_path = dir2.path().join("wrong-cp.json");
    let mut wrong_cp: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cp2).unwrap()).unwrap();
    wrong_cp["last_seq"] = serde_json::json!(99);
    fs::write(&wrong_cp_path, serde_json::to_string(&wrong_cp).unwrap()).unwrap();
    let (code_mm, out_mm) =
        hermes_cli::commands::run_verify_ledger(&lp2, Some(&wrong_cp_path), false);
    assert_eq!(code_mm, 1);
    assert!(out_mm.contains("External checkpoint: FAIL (checkpoint mismatch)"));

    let (code_miss, out_miss) =
        hermes_cli::commands::run_verify_ledger(&lp2, Some(&dir2.path().join("nope.json")), true);
    assert_eq!(code_miss, 2);
    assert!(out_miss.contains("checkpoint_read_error"));

    // Directory or oversized checkpoint file rejected fail-closed with exit code 2.
    let (code_dir, out_dir) =
        hermes_cli::commands::run_verify_ledger(&lp2, Some(dir2.path()), true);
    assert_eq!(code_dir, 2);
    assert!(out_dir.contains("checkpoint_read_error"));

    let big_cp = dir2.path().join("big-cp.json");
    fs::write(&big_cp, " ".repeat(20 * 1024)).unwrap();
    let (code_big, out_big) = hermes_cli::commands::run_verify_ledger(&lp2, Some(&big_cp), true);
    assert_eq!(code_big, 2);
    assert!(out_big.contains("checkpoint_too_large"));

    let bad_cp = dir2.path().join("bad-cp.json");
    fs::write(&bad_cp, "not-json").unwrap();
    let (code_parse, out_parse) =
        hermes_cli::commands::run_verify_ledger(&lp2, Some(&bad_cp), false);
    assert_eq!(code_parse, 2);
    assert!(
        out_parse.contains("External checkpoint: FAIL (unreadable or invalid checkpoint)")
            && out_parse.contains("checkpoint_parse_error")
    );

    // Valid checkpoint supplied against a ledger that fails earlier integrity check reports Not evaluated.
    let (code_ne, out_ne) =
        hermes_cli::commands::run_verify_ledger(&ledger_path, Some(&cp2), false);
    assert_eq!(code_ne, 1);
    assert!(out_ne
        .contains("External checkpoint: Not evaluated (ledger failed before checkpoint check)"));

    #[cfg(unix)]
    {
        let fifo_cp = dir2.path().join("checkpoint.fifo");
        let status = Command::new("mkfifo").arg(&fifo_cp).status().unwrap();
        assert!(status.success());
        let (code_fifo, out_fifo) =
            hermes_cli::commands::run_verify_ledger(&lp2, Some(&fifo_cp), true);
        assert_eq!(code_fifo, 2);
        assert!(out_fifo.contains("checkpoint_read_error"));
    }
}
