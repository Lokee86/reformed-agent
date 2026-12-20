//! Hardening regression tests for C2C-3 decision ledger (RFC 8785 bounds, JSON nesting,
//! descriptor-anchored symlink rejection, intermediate directory replacement, and input bounds).

use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use hermes_core::audit_ledger::store::FileDecisionLedger;
use hermes_core::audit_ledger::verify::verify_ledger_file;
use hermes_core::audit_ledger::{
    is_valid_utc_timestamp, to_canonical_json, validate_record_fields, ArtifactRef,
    GENESIS_PREV_HASH, MAX_INTEROP_SEQ, MAX_RECORD_BYTES,
};
use hermes_core::authority::{
    ActionKind, ApprovalPolicy, AuthorityDecision, AuthorityDecisionSink, DecisionOutcome,
    DecisionReason, ExecutionAttendance, ExecutionAuthority, ExecutionOrigin, NetworkPolicy,
    PolicyRevision, PolicyRule, PrincipalId, PrincipalKind, ProfileId, RequestId, RequestScope,
    TargetDescriptor,
};

fn sample_decision(req: &str, outcome: DecisionOutcome) -> AuthorityDecision {
    let auth = ExecutionAuthority::new(
        ExecutionOrigin::Cron,
        PrincipalId::opaque(PrincipalKind::Cron, "job-harden"),
        ProfileId::default_profile(),
        ExecutionAttendance::Unattended,
        ApprovalPolicy::Strict,
        NetworkPolicy::LocalOnly,
    );
    AuthorityDecision::from_authority(
        &auth,
        RequestId::opaque(RequestScope::Req, req),
        ActionKind::ShipCode,
        TargetDescriptor::ShipCodeGitPush,
        outcome,
        PolicyRule::UnattendedShipCode,
        PolicyRevision::V1,
        DecisionReason::InteractiveApprovalRequired,
    )
}

#[test]
fn rfc8785_unicode_order_safe_ints_calendar_nesting_and_artifact_guards() {
    // 1. UTF-16 key ordering across supplementary Unicode characters (U+10000 surrogate 0xD800 < U+E000).
    let uni = serde_json::json!({"\u{E000}": 1, "\u{10000}": 2});
    assert_eq!(
        to_canonical_json(&uni).unwrap(),
        "{\"\u{10000}\":2,\"\u{E000}\":1}"
    );

    // 2. Non-interoperable integers rejected in canonical encoder and artifact byte_length.
    assert!(to_canonical_json(&serde_json::json!(MAX_INTEROP_SEQ + 1)).is_err());
    assert!(to_canonical_json(&serde_json::json!(-(MAX_INTEROP_SEQ as i64) - 1)).is_err());

    // 3. Calendar-invalid UTC timestamps rejected despite matching 24-byte syntax.
    assert!(!is_valid_utc_timestamp("2026-99-99T99:99:99.999Z"));
    assert!(!is_valid_utc_timestamp("2026-02-30T00:00:00.000Z"));
    assert!(is_valid_utc_timestamp("2026-02-28T23:59:59.999Z"));

    let dir = tempfile::tempdir().unwrap();
    // 4. Escaped duplicate JSON key rejected.
    let esc_dup = dir.path().join("esc_dup.ndjson");
    fs::write(&esc_dup, "{\"seq\":1,\"\\u0073eq\":1}\n").unwrap();
    assert_eq!(
        verify_ledger_file(&esc_dup, None).reason_code,
        "duplicate_json_key"
    );

    // 5. Deeply nested JSON rejected before stack exhaustion.
    let deep = dir.path().join("deep.ndjson");
    let nested = format!("{}{}\n", "[".repeat(40), "]".repeat(40));
    fs::write(&deep, nested).unwrap();
    assert_eq!(
        verify_ledger_file(&deep, None).reason_code,
        "json_nesting_exceeded"
    );

    // 6. append_decision rejects invalid incoming artifacts without corrupting on-disk ledger.
    let ledger_path = dir.path().join("guard.ndjson");
    let ledger = FileDecisionLedger::open(ledger_path.clone(), "ledger:guard").unwrap();
    let art = ledger.store_artifact("log", b"good-bytes").unwrap();
    let valid_rec = ledger
        .append_decision(
            &sample_decision("req-ok", DecisionOutcome::Denied),
            vec![art.clone()],
        )
        .unwrap();
    let mut bad_len_rec = valid_rec.clone();
    bad_len_rec.artifacts = vec![ArtifactRef {
        kind: "log".into(),
        sha256: GENESIS_PREV_HASH.into(),
        byte_length: MAX_INTEROP_SEQ + 1,
    }];
    assert!(validate_record_fields(&bad_len_rec).is_err());

    let missing_art = ArtifactRef {
        kind: "log".into(),
        sha256: GENESIS_PREV_HASH.into(),
        byte_length: 4,
    };
    assert!(ledger
        .append_decision(
            &sample_decision("req-bad", DecisionOutcome::Denied),
            vec![missing_art]
        )
        .is_err());
    let report = verify_ledger_file(&ledger_path, None);
    assert!(report.valid && report.record_count == 1);

    // 7. store_artifact rejects corrupted existing artifact rather than silently reusing it.
    let art_path = dir
        .path()
        .join("artifacts")
        .join("sha256")
        .join(&art.sha256);
    fs::write(&art_path, b"corrupted!").unwrap();
    assert!(ledger.store_artifact("log", b"good-bytes").is_err());

    // 8. Independent FileDecisionLedger handles serialize safely under file lock.
    let multi_path = dir.path().join("multi-handle.ndjson");
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for t in 0..3 {
        let p = multi_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let l = FileDecisionLedger::open(p, "ledger:multi").unwrap();
            b.wait();
            for i in 0..3 {
                l.record(&sample_decision(
                    &format!("mh-{t}-{i}"),
                    DecisionOutcome::Denied,
                ))
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let mr = verify_ledger_file(&multi_path, None);
    assert!(mr.valid && mr.record_count == 9 && mr.last_seq == 9);
}

#[test]
fn json_scanner_malformed_inputs_and_reader_edge_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        "{} trailing\n",
        "{1:2}\n",
        "{\"a\":\"unterminated}\n",
        "{}\n",
        "{\"a\" 1}\n",
        "{\"a\":1 2}\n",
        "{\"a\":[1,2]}\n",
        "{\"a\":[1 2]}\n",
        " \n",
    ];
    for (idx, body) in cases.iter().enumerate() {
        let p = dir.path().join(format!("malformed-{idx}.ndjson"));
        fs::write(&p, body).unwrap();
        let rep = verify_ledger_file(&p, None);
        assert!(!rep.valid, "case {idx} must fail verification");
    }

    // Oversize record without trailing newline hits Partial/TooLarge branch.
    let big_no_lf = dir.path().join("big-no-lf.ndjson");
    fs::write(&big_no_lf, "a".repeat(MAX_RECORD_BYTES + 16)).unwrap();
    assert_eq!(
        verify_ledger_file(&big_no_lf, None).reason_code,
        "record_too_large"
    );

    // Passing a directory as ledger_path fails closed with ledger_read_error.
    assert_eq!(
        verify_ledger_file(dir.path(), None).reason_code,
        "ledger_read_error"
    );

    // Non-directory ancestor (`artifacts` replaced with a regular file) rejected fail-closed.
    let nd_dir = dir.path().join("non-dir-ancestor");
    fs::create_dir(&nd_dir).unwrap();
    let nd_ledger = FileDecisionLedger::open(nd_dir.join("l.ndjson"), "ledger:nd").unwrap();
    fs::write(nd_dir.join("artifacts"), b"not-a-dir").unwrap();
    assert!(nd_ledger.store_artifact("log", b"x").is_err());

    #[cfg(unix)]
    {
        // Intermediate directory (`artifacts` and `artifacts/sha256`) replaced with symlink.
        let sym_dir = dir.path().join("sym-store");
        fs::create_dir(&sym_dir).unwrap();
        let target_dir = dir.path().join("real-art");
        fs::create_dir(&target_dir).unwrap();
        std::os::unix::fs::symlink(&target_dir, sym_dir.join("artifacts")).unwrap();
        let l = FileDecisionLedger::open(sym_dir.join("l.ndjson"), "ledger:sym").unwrap();
        assert!(l.store_artifact("log", b"x").is_err());

        // Replace `artifacts/sha256` with a symlink after valid write; verifier rejects it.
        let swap_dir = dir.path().join("swap-sha");
        fs::create_dir(&swap_dir).unwrap();
        let swap_ledger_path = swap_dir.join("swap.ndjson");
        let swap_ledger =
            FileDecisionLedger::open(swap_ledger_path.clone(), "ledger:swap").unwrap();
        let art = swap_ledger.store_artifact("log", b"authentic").unwrap();
        swap_ledger
            .append_decision(
                &sample_decision("req-swap", DecisionOutcome::Denied),
                vec![art],
            )
            .unwrap();
        let outside_sha = dir.path().join("outside-sha");
        fs::rename(swap_dir.join("artifacts").join("sha256"), &outside_sha).unwrap();
        std::os::unix::fs::symlink(&outside_sha, swap_dir.join("artifacts").join("sha256"))
            .unwrap();
        assert_eq!(
            verify_ledger_file(&swap_ledger_path, None).reason_code,
            "artifact_symlink_prohibited"
        );

        // Export root itself replaced with a symlink is rejected on both verify and store.
        let real_root = dir.path().join("real-root");
        fs::create_dir(&real_root).unwrap();
        let real_ledger_path = real_root.join("root.ndjson");
        let real_ledger =
            FileDecisionLedger::open(real_ledger_path.clone(), "ledger:root").unwrap();
        let real_art = real_ledger.store_artifact("log", b"root-payload").unwrap();
        real_ledger
            .append_decision(
                &sample_decision("req-root", DecisionOutcome::Denied),
                vec![real_art],
            )
            .unwrap();
        let sym_root = dir.path().join("sym-root");
        std::os::unix::fs::symlink(&real_root, &sym_root).unwrap();
        assert_eq!(
            verify_ledger_file(&sym_root.join("root.ndjson"), None).reason_code,
            "artifact_symlink_prohibited"
        );
        let sym_ledger =
            FileDecisionLedger::open(sym_root.join("new.ndjson"), "ledger:sym-root").unwrap();
        assert!(sym_ledger.store_artifact("log", b"x").is_err());

        // Non-regular FIFO input is rejected without blocking.
        let fifo_path = dir.path().join("ledger.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            verify_ledger_file(&fifo_path, None).reason_code,
            "ledger_read_error"
        );
    }
}
