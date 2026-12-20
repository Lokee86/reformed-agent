//! Integration tests for C2C-3 canonical NDJSON decision ledger, content-addressed
//! artifacts, external checkpoint anchoring, concurrency, and fail-closed verification.

use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use hermes_core::audit_ledger::store::FileDecisionLedger;
use hermes_core::audit_ledger::verify::verify_ledger_file;
use hermes_core::audit_ledger::{canonical_checkpoint_json, to_canonical_json, GENESIS_PREV_HASH};
use hermes_core::authority::{
    ActionKind, ApprovalPolicy, AuthorityDecision, AuthorityDecisionSink, DecisionOutcome,
    DecisionReason, ExecutionAttendance, ExecutionAuthority, ExecutionOrigin, NetworkPolicy,
    PolicyRevision, PolicyRule, PrincipalId, PrincipalKind, ProfileId, RequestId, RequestScope,
    TargetDescriptor,
};

fn sample_decision(req: &str, outcome: DecisionOutcome) -> AuthorityDecision {
    let auth = ExecutionAuthority::new(
        ExecutionOrigin::Cron,
        PrincipalId::opaque(PrincipalKind::Cron, "nightly"),
        ProfileId::default_profile(),
        ExecutionAttendance::Unattended,
        ApprovalPolicy::Strict,
        NetworkPolicy::Restricted,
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
fn canonical_json_golden_vector_and_float_rejection() {
    let v = serde_json::json!({"b": 1, "a": "x\n\"y\"", "c": [true, null, -5]});
    let canon = to_canonical_json(&v).expect("canonical encode");
    assert_eq!(canon, r#"{"a":"x\n\"y\"","b":1,"c":[true,null,-5]}"#);

    let with_float = serde_json::json!({"x": 1.5});
    assert!(to_canonical_json(&with_float).is_err());
}

#[test]
fn ledger_roundtrip_artifacts_and_external_checkpoint_anchoring() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_path = dir.path().join("refusal-ledger.ndjson");
    let ledger = FileDecisionLedger::open(ledger_path.clone(), "ledger:prod-1").unwrap();

    let art = ledger
        .store_artifact("verification_output", b"all tests passed\n")
        .unwrap();
    let r1 = ledger
        .append_decision(
            &sample_decision("req-1", DecisionOutcome::Denied),
            vec![art],
        )
        .unwrap();
    assert_eq!(r1.seq, 1);
    assert_eq!(r1.prev_hash, GENESIS_PREV_HASH);

    ledger
        .record(&sample_decision("req-2", DecisionOutcome::Escalated))
        .unwrap();

    // Unanchored verification establishes structural validity, NOT external authenticity.
    let unanchored = verify_ledger_file(&ledger_path, None);
    assert!(unanchored.valid);
    assert!(!unanchored.authenticity_verified);
    assert_eq!(unanchored.record_count, 2);
    assert_eq!(unanchored.artifacts_checked, 1);

    // Anchored verification against trusted external checkpoint proves authenticity.
    let cp = ledger.checkpoint().unwrap();
    assert!(canonical_checkpoint_json(&cp)
        .unwrap()
        .contains("\"last_seq\":2"));
    let anchored = verify_ledger_file(&ledger_path, Some(&cp));
    assert!(anchored.valid && anchored.authenticity_verified);
    assert_eq!(anchored.reason_code, "ok_anchored");

    // Truncating the final record is caught by the external checkpoint.
    let raw = fs::read_to_string(&ledger_path).unwrap();
    let first_line_only = format!("{}\n", raw.lines().next().unwrap());
    fs::write(&ledger_path, &first_line_only).unwrap();
    let after_trunc = verify_ledger_file(&ledger_path, Some(&cp));
    assert!(!after_trunc.valid);
    assert_eq!(after_trunc.reason_code, "checkpoint_mismatch");
}

#[test]
fn verifier_detects_tampering_non_canonical_bom_duplicate_keys_and_corrupt_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_path = dir.path().join("refusal-ledger.ndjson");
    let ledger = FileDecisionLedger::open(ledger_path.clone(), "ledger:tamper").unwrap();
    let art = ledger
        .store_artifact("verification_output", b"evidence-bytes")
        .unwrap();
    ledger
        .append_decision(
            &sample_decision("req-1", DecisionOutcome::Denied),
            vec![art.clone()],
        )
        .unwrap();
    ledger
        .append_decision(&sample_decision("req-2", DecisionOutcome::Denied), vec![])
        .unwrap();
    let good_bytes = fs::read(&ledger_path).unwrap();

    // 1. UTF-8 BOM rejected.
    let mut with_bom = vec![0xEF, 0xBB, 0xBF];
    with_bom.extend_from_slice(&good_bytes);
    fs::write(&ledger_path, &with_bom).unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "utf8_bom_prohibited"
    );

    // 2. Partial/unterminated final record rejected and writer fails closed.
    fs::write(&ledger_path, &good_bytes[..good_bytes.len() - 5]).unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "partial_final_record"
    );
    assert!(ledger
        .record(&sample_decision("req-3", DecisionOutcome::Denied))
        .is_err());

    // 3. Reordered records rejected.
    let text = String::from_utf8(good_bytes.clone()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    fs::write(&ledger_path, format!("{}\n{}\n", lines[1], lines[0])).unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "sequence_gap"
    );

    // 4. Modified field without recomputing hash rejected.
    let tampered = text.replacen("\"decision\":\"denied\"", "\"decision\":\"approved\"", 1);
    assert_ne!(tampered, text);
    fs::write(&ledger_path, tampered).unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "entry_hash_mismatch"
    );

    // 5. Non-canonical whitespace rejected even with valid JSON.
    let spaced = text.replacen(":", ": ", 1);
    fs::write(&ledger_path, spaced).unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "non_canonical_record"
    );

    // 6. Duplicate JSON key rejected.
    let dup_key = text.replacen("\"seq\":1", "\"seq\":1,\"seq\":1", 1);
    fs::write(&ledger_path, dup_key).unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "duplicate_json_key"
    );

    // 7. Restored ledger with modified artifact fails artifact verification.
    fs::write(&ledger_path, &good_bytes).unwrap();
    let art_path = dir
        .path()
        .join("artifacts")
        .join("sha256")
        .join(&art.sha256);
    fs::write(&art_path, b"corrupted-same").unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "artifact_digest_mismatch"
    );
}

#[test]
fn concurrent_appends_preserve_contiguous_sequence_and_valid_hash_chain() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_path = dir.path().join("concurrent.ndjson");
    let ledger = Arc::new(FileDecisionLedger::open(ledger_path.clone(), "ledger:conc").unwrap());
    let barrier = Arc::new(Barrier::new(4));

    let mut handles = Vec::new();
    for t in 0..4 {
        let l = Arc::clone(&ledger);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            for i in 0..5 {
                l.record(&sample_decision(
                    &format!("req-{t}-{i}"),
                    DecisionOutcome::Denied,
                ))
                .expect("locked append succeeds");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let report = verify_ledger_file(&ledger_path, None);
    assert!(report.valid, "concurrent ledger failed: {report:?}");
    assert_eq!(report.record_count, 20);
    assert_eq!(report.last_seq, 20);
}

#[test]
fn canonical_escapes_validation_and_store_edge_paths() {
    use hermes_core::audit_ledger::{
        canonical_record_line, compute_entry_hash, is_valid_utc_timestamp, validate_record_fields,
        ArtifactRef, LedgerRecord, MAX_RECORD_BYTES,
    };

    assert!(!is_valid_utc_timestamp("2026-01-01"));
    let escaped = to_canonical_json(&serde_json::json!("a\\b\u{08}\u{0C}\r\t\u{01}\"")).unwrap();
    assert_eq!(escaped, r#""a\\b\b\f\r\t\u0001\"""#);

    let dir = tempfile::tempdir().unwrap();
    let ledger_path = dir.path().join("edge.ndjson");
    let ledger = FileDecisionLedger::open(ledger_path.clone(), "ledger:edge").unwrap();
    assert_eq!(ledger.ledger_path(), ledger_path.as_path());
    assert_eq!(ledger.ledger_id(), "ledger:edge");
    assert!(ledger.checkpoint().is_err());

    // Empty file on disk: unanchored ok, checkpoint mismatch, append succeeds.
    fs::write(&ledger_path, b"").unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "ok_empty_unanchored"
    );

    // Idempotent artifact storage.
    let art1 = ledger.store_artifact("log", b"hello").unwrap();
    let art2 = ledger.store_artifact("log", b"hello").unwrap();
    assert_eq!(art1, art2);

    let mut rec = ledger
        .append_decision(
            &sample_decision("req-1", DecisionOutcome::Denied),
            vec![art1],
        )
        .unwrap();
    let cp = ledger.checkpoint().unwrap();

    // Reopen existing valid ledger with matching vs mismatched id.
    assert!(FileDecisionLedger::open(ledger_path.clone(), "ledger:edge").is_ok());
    assert!(FileDecisionLedger::open(ledger_path.clone(), "ledger:other").is_err());

    // Reopen corrupt ledger fails closed.
    let corrupt_path = dir.path().join("corrupt.ndjson");
    fs::write(&corrupt_path, b"not-json\n").unwrap();
    assert!(FileDecisionLedger::open(corrupt_path, "ledger:edge").is_err());

    // Mismatched ledger_id on disk during append fails closed.
    let other_path = dir.path().join("other.ndjson");
    let other = FileDecisionLedger::open(other_path.clone(), "ledger:other").unwrap();
    fs::copy(&ledger_path, &other_path).unwrap();
    assert!(other
        .record(&sample_decision("req-2", DecisionOutcome::Denied))
        .is_err());

    // Empty file with external checkpoint -> checkpoint_mismatch.
    let empty_path = dir.path().join("empty.ndjson");
    fs::write(&empty_path, b"").unwrap();
    assert_eq!(
        verify_ledger_file(&empty_path, Some(&cp)).reason_code,
        "checkpoint_mismatch"
    );

    // validate_record_fields error branches.
    let mut bad_ver = rec.clone();
    bad_ver.schema_version = 99;
    assert!(validate_record_fields(&bad_ver).is_err());

    let mut bad_seq = rec.clone();
    bad_seq.seq = 0;
    assert!(validate_record_fields(&bad_seq).is_err());

    let mut bad_ts = rec.clone();
    bad_ts.timestamp_utc = "bad".to_string();
    assert!(validate_record_fields(&bad_ts).is_err());

    let mut bad_hex = rec.clone();
    bad_hex.prev_hash = "not-hex".to_string();
    assert!(validate_record_fields(&bad_hex).is_err());

    let mut bad_art = rec.clone();
    bad_art.artifacts = vec![ArtifactRef {
        kind: "log".to_string(),
        sha256: "short".to_string(),
        byte_length: 1,
    }];
    assert!(validate_record_fields(&bad_art).is_err());

    // Oversized canonical record line rejected.
    rec.artifacts = (0..2500)
        .map(|_| ArtifactRef {
            kind: "log".to_string(),
            sha256: GENESIS_PREV_HASH.to_string(),
            byte_length: 1,
        })
        .collect();
    let err = canonical_record_line(&rec).unwrap_err();
    assert!(err.contains(&MAX_RECORD_BYTES.to_string()));

    // Verify all remaining verifier rejection codes.
    assert_eq!(
        verify_ledger_file(&dir.path().join("missing.ndjson"), None).reason_code,
        "ledger_read_error"
    );
    let cases: &[(&str, Vec<u8>, &str)] = &[
        ("crlf", b"{}\r\n".to_vec(), "crlf_prohibited"),
        ("utf8", vec![0xFF, 0xFE, b'\n'], "invalid_utf8"),
        ("blank", b"\n".to_vec(), "blank_line"),
        (
            "large",
            format!("{}\n", "a".repeat(MAX_RECORD_BYTES + 1)).into_bytes(),
            "record_too_large",
        ),
        ("malformed", b"{\"bad\":1}\n".to_vec(), "malformed_record"),
    ];
    for (name, bytes, expected_code) in cases {
        let p = dir.path().join(format!("{name}.ndjson"));
        fs::write(&p, bytes).unwrap();
        assert_eq!(
            verify_ledger_file(&p, None).reason_code,
            *expected_code,
            "case {name}"
        );
    }

    // Invalid record field, ledger_id_mismatch, and prev_hash_mismatch via valid JSON.
    let good_line = fs::read_to_string(&ledger_path).unwrap();
    let r1: LedgerRecord = serde_json::from_str(good_line.trim_end()).unwrap();

    let mut bad_field = r1.clone();
    bad_field.schema_version = 2;
    let p_bf = dir.path().join("bad_field.ndjson");
    fs::write(
        &p_bf,
        format!("{}\n", serde_json::to_string(&bad_field).unwrap()),
    )
    .unwrap();
    assert_eq!(
        verify_ledger_file(&p_bf, None).reason_code,
        "invalid_record_field"
    );

    let mut r2_id = r1.clone();
    r2_id.seq = 2;
    r2_id.ledger_id = "ledger:mismatch".to_string();
    r2_id.prev_hash = r1.entry_hash.clone();
    r2_id.entry_hash = compute_entry_hash(&r2_id).unwrap();
    let p_id = dir.path().join("id_mismatch.ndjson");
    fs::write(
        &p_id,
        format!("{good_line}{}\n", canonical_record_line(&r2_id).unwrap()),
    )
    .unwrap();
    assert_eq!(
        verify_ledger_file(&p_id, None).reason_code,
        "ledger_id_mismatch"
    );

    let mut r2_prev = r1.clone();
    r2_prev.seq = 2;
    r2_prev.prev_hash = GENESIS_PREV_HASH.to_string();
    r2_prev.entry_hash = compute_entry_hash(&r2_prev).unwrap();
    let p_prev = dir.path().join("prev_mismatch.ndjson");
    fs::write(
        &p_prev,
        format!("{good_line}{}\n", canonical_record_line(&r2_prev).unwrap()),
    )
    .unwrap();
    assert_eq!(
        verify_ledger_file(&p_prev, None).reason_code,
        "prev_hash_mismatch"
    );

    // Artifact length mismatch, non-regular file (directory), and missing artifact.
    let art_path = dir
        .path()
        .join("artifacts")
        .join("sha256")
        .join(&r1.artifacts[0].sha256);
    fs::write(&art_path, b"longer-than-hello").unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "artifact_length_mismatch"
    );
    fs::remove_file(&art_path).unwrap();
    fs::create_dir(&art_path).unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "artifact_not_regular_file"
    );
    fs::remove_dir(&art_path).unwrap();
    assert_eq!(
        verify_ledger_file(&ledger_path, None).reason_code,
        "artifact_missing"
    );

    // Sequence cap, root path rejection, and reopening existing empty file.
    use hermes_core::audit_ledger::store::allocate_next_seq;
    use hermes_core::audit_ledger::MAX_INTEROP_SEQ;
    assert!(allocate_next_seq(MAX_INTEROP_SEQ).is_err());
    assert!(FileDecisionLedger::open(std::path::PathBuf::from("/"), "ledger:root").is_err());
    assert!(FileDecisionLedger::open(empty_path.clone(), "ledger:empty").is_ok());

    #[cfg(unix)]
    {
        let link_target = dir.path().join("target.bin");
        fs::write(&link_target, b"hello").unwrap();
        std::os::unix::fs::symlink(&link_target, &art_path).unwrap();
        assert_eq!(
            verify_ledger_file(&ledger_path, None).reason_code,
            "artifact_symlink_prohibited"
        );
    }
}
