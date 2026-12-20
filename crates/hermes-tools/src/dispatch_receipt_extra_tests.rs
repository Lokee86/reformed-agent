use super::super::receipt::*;
use super::super::*;
use super::{counting_handler, make_call, register_test_tool};

use hermes_core::recovery_receipt::WriteOutcome;
use serde_json::Value;
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn fenced_dispatch_returns_cached_confirmed_result_on_matching_retry() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-clean").unwrap());
    let registry = Arc::new(ToolRegistry::new());
    let (write_handler, hits) = counting_handler("write_file", false);
    register_test_tool(&registry, "write_file", write_handler);

    let first = dispatch_tools_with_receipts(
        vec![make_call("call_1", "write_file", r#"{"path":"a"}"#)],
        registry.clone(),
        BudgetConfig::default(),
        2,
        Some(journal.clone()),
    )
    .await;
    assert!(!first[0].is_error && hits.load(Ordering::SeqCst) == 1);
    let rec = journal.get_record("call_1").unwrap().unwrap();
    assert!(rec.dispatched_at_ms > 1);
    assert!(matches!(
        rec.outcome,
        WriteOutcome::Confirmed { ref receipt_id, ref summary, confirmed_at_ms }
            if receipt_id.starts_with("ok-")
                && summary.contains("write_file")
                && confirmed_at_ms >= rec.dispatched_at_ms
    ));

    let cached = dispatch_single_with_receipts(
        make_call("call_1", "write_file", r#"{ "path": "a" }"#),
        registry,
        10_000,
        Some(journal),
    )
    .await;
    assert!(!cached.is_error && hits.load(Ordering::SeqCst) == 1);
    assert_eq!(cached.content, first[0].content);
}

#[tokio::test]
async fn confirmed_retry_refuses_mismatched_args_or_tool() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-mismatch").unwrap());
    let registry = Arc::new(ToolRegistry::new());
    let (write_handler, hits) = counting_handler("write_file", false);
    let (other_handler, other_hits) = counting_handler("send_message", false);
    register_test_tool(&registry, "write_file", write_handler);
    register_test_tool(&registry, "send_message", other_handler);

    let first = dispatch_single_with_receipts(
        make_call("call_1", "write_file", r#"{"path":"a"}"#),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    )
    .await;
    assert!(!first.is_error && hits.load(Ordering::SeqCst) == 1);

    let diff_args = dispatch_single_with_receipts(
        make_call("call_1", "write_file", r#"{"path":"b"}"#),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    )
    .await;
    let diff_args_json: Value = serde_json::from_str(&diff_args.content).unwrap();
    assert!(diff_args.is_error && hits.load(Ordering::SeqCst) == 1);
    assert_eq!(diff_args_json["replay_policy"], "do_not_replay");
    assert_eq!(diff_args_json["outcome"], "confirmed");

    let diff_tool = dispatch_single_with_receipts(
        make_call("call_1", "send_message", r#"{"path":"a"}"#),
        registry,
        10_000,
        Some(journal),
    )
    .await;
    assert!(diff_tool.is_error && other_hits.load(Ordering::SeqCst) == 0);
}

#[tokio::test]
async fn confirmed_cache_refuses_tampered_or_missing_sidecar() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-tamper").unwrap());
    let registry = Arc::new(ToolRegistry::new());
    let (write_handler, hits) = counting_handler("write_file", false);
    register_test_tool(&registry, "write_file", write_handler);

    let first = dispatch_single_with_receipts(
        make_call("c_tamper", "write_file", r#"{"k":1}"#),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    )
    .await;
    assert!(!first.is_error && hits.load(Ordering::SeqCst) == 1);
    let sidecar = journal.path().with_file_name("receipt-c_tamper.result");
    tokio::fs::write(&sidecar, b"tampered-output")
        .await
        .unwrap();
    let tampered = dispatch_single_with_receipts(
        make_call("c_tamper", "write_file", r#"{"k":1}"#),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    )
    .await;
    let tampered_json: Value = serde_json::from_str(&tampered.content).unwrap();
    assert!(tampered.is_error && tampered_json["outcome"] == "confirmed");

    tokio::fs::remove_file(&sidecar).await.unwrap();
    let missing_cache = dispatch_single_with_receipts(
        make_call("c_tamper", "write_file", r#"{"k":1}"#),
        registry,
        10_000,
        Some(journal),
    )
    .await;
    assert!(missing_cache.is_error && hits.load(Ordering::SeqCst) == 1);
}

#[tokio::test]
async fn confirmed_cache_refuses_foreign_idempotency_key() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-foreign").unwrap());
    let registry = Arc::new(ToolRegistry::new());
    let (write_handler, hits) = counting_handler("write_file", false);
    register_test_tool(&registry, "write_file", write_handler);

    let args_val: Value = serde_json::from_str(r#"{"k":1}"#).unwrap();
    let args_hash = hash_tool_arguments(r#"{"k":1}"#, Some(&args_val));
    journal
        .record_dispatch("c_foreign", "write_file", "foreign-idem", &args_hash, 10)
        .unwrap();
    let rid = confirmed_receipt_id("c_foreign", r#"{"result":"ok"}"#);
    journal
        .record_confirmed_with_result("c_foreign", &rid, "ok", Some(r#"{"result":"ok"}"#), 20)
        .unwrap();
    let foreign = dispatch_single_with_receipts(
        make_call("c_foreign", "write_file", r#"{"k":1}"#),
        registry,
        10_000,
        Some(journal),
    )
    .await;
    assert!(foreign.is_error && hits.load(Ordering::SeqCst) == 0);
}

#[tokio::test]
async fn fenced_dispatch_bypasses_readonly_and_missing_and_hashes_unsafe_ids() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-ro").unwrap());
    let registry = Arc::new(ToolRegistry::new());
    let (read_handler, read_hits) = counting_handler("read_file", false);
    let (custom_handler, custom_hits) = counting_handler("ns:custom/write", false);
    register_test_tool(&registry, "read_file", read_handler);
    register_test_tool(&registry, "ns:custom/write", custom_handler);

    for _ in 0..2 {
        let res = dispatch_single_with_receipts(
            make_call("ro_1", "read_file", r#"{"path":"a"}"#),
            registry.clone(),
            10_000,
            Some(journal.clone()),
        )
        .await;
        assert!(!res.is_error);
    }
    assert_eq!(read_hits.load(Ordering::SeqCst), 2);
    assert_eq!(journal.get_record("ro_1").unwrap(), None);

    let missing = dispatch_single_with_receipts(
        make_call("missing_1", "no_such_tool", "{}"),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    )
    .await;
    assert!(missing.is_error && missing.content.contains("Tool not found"));
    assert_eq!(journal.get_record("missing_1").unwrap(), None);

    let custom = dispatch_single_with_receipts(
        make_call("call:unsafe/1", "ns:custom/write", "{}"),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    )
    .await;
    let replay = dispatch_single_with_receipts(
        make_call("call:unsafe/1", "ns:custom/write", "{}"),
        registry,
        10_000,
        Some(journal),
    )
    .await;
    assert!(!custom.is_error && !replay.is_error);
    assert_eq!(replay.content, custom.content);
    assert_eq!(custom_hits.load(Ordering::SeqCst), 1);
}

#[test]
fn duplicate_recovery_failure_rereads_observed_state_and_reports_sync_error() {
    let root = tempfile::tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-reread").unwrap();
    let stale_snapshot = journal
        .record_dispatch("dup_1", "write_file", "idem-1", "hash-1", 10)
        .unwrap();
    journal
        .record_outcome_unknown("dup_1", "renamed before dir sync", 20)
        .unwrap();

    let lock_path = journal.path().with_extension("lock");
    std::fs::remove_file(&lock_path).unwrap();
    std::fs::create_dir(&lock_path).unwrap();

    let (observed, recovery_err) =
        reconcile_stale_duplicate(&journal, "dup_1", Some(stale_snapshot));
    let observed_outcome = observed.as_ref().map(|r| &r.outcome);
    assert!(matches!(
        observed_outcome,
        Some(WriteOutcome::OutcomeUnknown { .. })
    ));
    assert!(recovery_err.is_some());

    let refusal = format_duplicate_refusal(
        "write_file",
        "dup_1",
        observed_outcome,
        recovery_err.as_deref(),
    );
    let parsed: Value = serde_json::from_str(&refusal).unwrap();
    assert_eq!(parsed["outcome"], "outcome_unknown");
    assert_eq!(parsed["inspect_ref"], "receipt:sess-reread:dup_1");
    assert_eq!(parsed["durability_unverified"], true);
    assert!(parsed["recovery_error"].as_str().is_some());
    assert_eq!(
        reconcile_stale_duplicate(&journal, "absent", None),
        (None, None)
    );
}

#[test]
fn settlement_invalid_transition_and_handler_error_annotations() {
    let root = tempfile::tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-inv").unwrap();
    journal
        .record_dispatch("inv_1", "write_file", "idem-inv", "hash-inv", 10)
        .unwrap();
    journal
        .record_outcome_unknown("inv_1", "preempted", 55)
        .unwrap();
    let (body, is_err) = settle_dispatch_outcome(
        &journal,
        "write_file",
        "inv_1",
        crate::registry::ToolExecutionOutcome::Success("ok".into()),
    );
    let settled_json: Value = serde_json::from_str(&body).unwrap();
    assert!(is_err);
    assert_eq!(settled_json["outcome"], "outcome_unknown");
    assert_eq!(settled_json["replay_policy"], "do_not_replay");

    let unverified = annotate_handler_error("plain failure".into(), "inv_2", None, Some("io err"));
    let unv_json: Value = serde_json::from_str(&unverified).unwrap();
    assert_eq!(unv_json["error"], "plain failure");
    assert_eq!(unv_json["replay_policy"], "do_not_replay");
    assert_eq!(unv_json["intent_id"], "inv_2");
    assert_eq!(unv_json["outcome"], "unverified");
    assert_eq!(unv_json["settlement_error"], "io err");

    let structured = annotate_handler_error(
        r#"{"error":"boom","code":"E42"}"#.into(),
        "inv_3",
        Some(&WriteOutcome::InFlight),
        None,
    );
    let str_json: Value = serde_json::from_str(&structured).unwrap();
    assert_eq!(str_json["error"], "boom");
    assert_eq!(str_json["code"], "E42");
    assert_eq!(str_json["outcome"], "in_flight");
}

#[tokio::test]
async fn run_blocking_fenced_maps_worker_panic_to_do_not_replay_error() {
    let err = run_blocking_fenced("panic_id", || -> () { panic!("worker boom") })
        .await
        .unwrap_err();
    assert!(err.1);
    let parsed: Value = serde_json::from_str(&err.0).unwrap();
    assert_eq!(parsed["replay_policy"], "do_not_replay");
    assert_eq!(parsed["intent_id"], "panic_id");
    assert!(parsed["error"]
        .as_str()
        .unwrap()
        .contains("write receipt worker failed"));
}

#[test]
fn receipt_env_config_distinguishes_unset_from_blank_and_non_unicode() {
    assert_eq!(
        parse_receipt_env(Err(std::env::VarError::NotPresent)),
        EnvVarState::Unset
    );
    assert_eq!(
        parse_receipt_env(Err(std::env::VarError::NotUnicode(OsString::from("bad")))),
        EnvVarState::Invalid("value is not valid UTF-8")
    );
    assert_eq!(
        parse_receipt_env(Ok("   ".into())),
        EnvVarState::Invalid("value must not be empty")
    );
    assert_eq!(
        parse_receipt_env(Ok("  ok  ".into())),
        EnvVarState::Valid("ok".into())
    );

    let root = tempfile::tempdir().unwrap();
    let root_str = root.path().to_string_lossy().into_owned();
    assert!(matches!(
        configured_receipt_journal_from(EnvVarState::Unset, EnvVarState::Unset),
        ReceiptFencing::Disabled
    ));
    assert!(matches!(
        configured_receipt_journal_from(
            EnvVarState::Valid(root_str.clone()),
            EnvVarState::Valid("sess-ok".into()),
        ),
        ReceiptFencing::Active(_)
    ));
    for (r, s) in [
        (EnvVarState::Invalid("blank"), EnvVarState::Unset),
        (EnvVarState::Unset, EnvVarState::Invalid("blank")),
        (
            EnvVarState::Valid(root_str.clone()),
            EnvVarState::Valid("../bad".into()),
        ),
        (EnvVarState::Valid(root_str), EnvVarState::Unset),
        (EnvVarState::Unset, EnvVarState::Valid("sess-only".into())),
    ] {
        assert!(matches!(
            configured_receipt_journal_from(r, s),
            ReceiptFencing::ConfigError(_)
        ));
    }
}

#[tokio::test]
async fn config_error_fails_closed_for_writes_and_allows_readonly_and_missing() {
    let root = tempfile::tempdir().unwrap();
    let missing_sess = configured_receipt_journal_from(
        EnvVarState::Valid(root.path().to_string_lossy().into_owned()),
        EnvVarState::Unset,
    );
    let registry = Arc::new(ToolRegistry::new());
    let (write_handler, write_hits) = counting_handler("write_file", false);
    let (read_handler, _) = counting_handler("read_file", false);
    register_test_tool(&registry, "write_file", write_handler);
    register_test_tool(&registry, "read_file", read_handler);

    let cfg_refused = dispatch_single_inner(
        make_call("cfg_1", "write_file", "{}"),
        registry.clone(),
        10_000,
        missing_sess.clone(),
    )
    .await;
    assert!(cfg_refused.is_error);
    assert!(cfg_refused
        .content
        .contains("invalid write receipt configuration"));
    assert_eq!(write_hits.load(Ordering::SeqCst), 0);

    let cfg_missing = dispatch_single_inner(
        make_call("cfg_missing", "unregistered_write", "{}"),
        registry.clone(),
        10_000,
        missing_sess.clone(),
    )
    .await;
    assert!(cfg_missing.is_error);
    assert!(cfg_missing.content.contains("Tool not found"));

    let cfg_ro = dispatch_single_inner(
        make_call("cfg_ro", "read_file", "{}"),
        registry,
        10_000,
        missing_sess,
    )
    .await;
    assert!(!cfg_ro.is_error);
}

#[test]
fn env_wrappers_honor_unset_and_blank_configuration() {
    let registry = Arc::new(ToolRegistry::new());
    let (write_handler, hits) = counting_handler("write_file", false);
    let (read_handler, _) = counting_handler("read_file", false);
    register_test_tool(&registry, "write_file", write_handler);
    register_test_tool(&registry, "read_file", read_handler);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    crate::test_env::with_env(
        &[
            (WRITE_RECEIPT_ROOT_ENV, None),
            (WRITE_RECEIPT_SESSION_ID_ENV, None),
        ],
        || {
            let res = rt.block_on(dispatch_single(
                make_call("env_1", "write_file", "{}"),
                registry.clone(),
                10_000,
            ));
            assert!(!res.is_error && hits.load(Ordering::SeqCst) == 1);
        },
    );

    crate::test_env::with_env(
        &[
            (WRITE_RECEIPT_ROOT_ENV, Some(Path::new("   "))),
            (WRITE_RECEIPT_SESSION_ID_ENV, None),
        ],
        || {
            let res = rt.block_on(dispatch_tools(
                vec![
                    make_call("env_2", "write_file", "{}"),
                    make_call("env_ro", "read_file", "{}"),
                ],
                registry,
                BudgetConfig::default(),
                2,
            ));
            let w = res.iter().find(|r| r.tool_call_id == "env_2").unwrap();
            let r = res.iter().find(|r| r.tool_call_id == "env_ro").unwrap();
            assert!(w.is_error && w.content.contains("invalid write receipt configuration"));
            assert!(!r.is_error);
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        },
    );
}

#[test]
fn env_wrappers_fence_and_return_cached_result_when_active() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let (write_handler, hits) = counting_handler("write_file", false);
    register_test_tool(&registry, "write_file", write_handler);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    crate::test_env::with_env(
        &[
            (WRITE_RECEIPT_ROOT_ENV, Some(root.path())),
            (WRITE_RECEIPT_SESSION_ID_ENV, Some(Path::new("sess-env"))),
        ],
        || {
            let first = rt.block_on(dispatch_single(
                make_call("env_3", "write_file", r#"{"x":1}"#),
                registry.clone(),
                10_000,
            ));
            let retry = rt.block_on(dispatch_single(
                make_call("env_3", "write_file", r#"{"x":1}"#),
                registry,
                10_000,
            ));
            assert!(!first.is_error && !retry.is_error);
            assert_eq!(first.content, retry.content);
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        },
    );
}
