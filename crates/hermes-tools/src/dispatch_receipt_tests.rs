use super::super::*;
use super::{counting_handler, make_call, register_test_tool};

use async_trait::async_trait;
use hermes_core::recovery_receipt::{ExternalReceipt, WriteOutcome};
use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct BlockingHandler {
    name: String,
    hits: Arc<AtomicUsize>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ToolHandler for BlockingHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        tokio::time::timeout(Duration::from_secs(2), self.release.notified())
            .await
            .map_err(|_| ToolError::ExecutionFailed("blocking handler timed out".into()))?;
        Ok("released".to_string())
    }

    fn schema(&self) -> ToolSchema {
        tool_schema(&self.name, "Blocking handler", JsonSchema::new("object"))
    }
}

fn setup_blocking_registry() -> (
    Arc<ToolRegistry>,
    Arc<AtomicUsize>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    let registry = Arc::new(ToolRegistry::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    register_test_tool(
        &registry,
        "send_message",
        Arc::new(BlockingHandler {
            name: "send_message".into(),
            hits: hits.clone(),
            entered: entered.clone(),
            release: release.clone(),
        }),
    );
    (registry, hits, entered, release)
}

async fn wait_for_handler_entry<T: std::fmt::Debug>(
    entered: &tokio::sync::Notify,
    handle: &mut tokio::task::JoinHandle<T>,
) {
    tokio::select! {
        _ = entered.notified() => {}
        res = handle => panic!("dispatch task finished before handler entered: {res:?}"),
        _ = tokio::time::sleep(Duration::from_secs(5)) => {
            panic!("timed out waiting for handler entry");
        }
    }
}

#[tokio::test]
async fn crash_before_ack_surfaces_unknown_outcome_and_blocks_replay() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-crash").unwrap());
    let (registry, hits, entered, _release) = setup_blocking_registry();

    let mut handle = tokio::spawn(dispatch_single_with_receipts(
        make_call("crash_1", "send_message", r#"{"to":"ops"}"#),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    ));
    wait_for_handler_entry(&entered, &mut handle).await;
    assert_eq!(
        journal.get_record("crash_1").unwrap().unwrap().outcome,
        WriteOutcome::InFlight
    );
    handle.abort();
    let _ = handle.await;

    let restarted = Arc::new(WriteReceiptJournal::open(root.path(), "sess-crash").unwrap());
    let retry = dispatch_single_with_receipts(
        make_call("crash_1", "send_message", r#"{"to":"ops"}"#),
        registry,
        10_000,
        Some(restarted),
    )
    .await;
    assert!(retry.is_error && hits.load(Ordering::SeqCst) == 1);
    let retry_json: Value = serde_json::from_str(&retry.content).unwrap();
    assert_eq!(retry_json["replay_policy"], "do_not_replay");
    assert_eq!(retry_json["outcome"], "outcome_unknown");
    assert_eq!(retry_json["inspect_ref"], "receipt:sess-crash:crash_1");
}

#[tokio::test]
async fn recover_interrupted_dispatches_and_reconciled_replay_refusal() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-rec").unwrap());
    journal
        .record_dispatch("inflight_a", "send_message", "idem-a", "hash-a", 1)
        .unwrap();
    journal
        .record_dispatch("unknown_b", "send_message", "idem-b", "hash-b", 2)
        .unwrap();
    journal
        .record_outcome_unknown("unknown_b", "prior error", 3)
        .unwrap();

    let unresolved = recover_interrupted_dispatches(&journal).unwrap();
    let ids: Vec<&str> = unresolved.iter().map(|r| r.intent_id.as_str()).collect();
    assert_eq!(ids, vec!["inflight_a", "unknown_b"]);
    assert!(unresolved
        .iter()
        .all(|r| matches!(r.outcome, WriteOutcome::OutcomeUnknown { .. })));

    journal
        .reconcile_after_restart(
            "inflight_a",
            Some(ExternalReceipt {
                receipt_id: "ext-42".into(),
                idempotency_key: "idem-a".into(),
                summary: "delivered externally".into(),
            }),
            99,
        )
        .unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let (handler, hits) = counting_handler("send_message", false);
    register_test_tool(&registry, "send_message", handler);
    let after = dispatch_single_with_receipts(
        make_call("inflight_a", "send_message", "{}"),
        registry,
        10_000,
        Some(journal),
    )
    .await;
    let rec_json: Value = serde_json::from_str(&after.content).unwrap();
    assert!(after.is_error && hits.load(Ordering::SeqCst) == 0);
    assert_eq!(rec_json["outcome"], "reconciled");
    assert_eq!(rec_json["receipt_id"], "ext-42");
}

#[tokio::test]
async fn recover_interrupted_dispatches_leaves_live_intents_intact() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-live-rec").unwrap());
    let (registry, hits, entered, release) = setup_blocking_registry();

    let mut winner = tokio::spawn(dispatch_single_with_receipts(
        make_call("live_rec", "send_message", "{}"),
        registry,
        10_000,
        Some(journal.clone()),
    ));
    wait_for_handler_entry(&entered, &mut winner).await;

    let unresolved = recover_interrupted_dispatches(&journal).unwrap();
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].outcome, WriteOutcome::InFlight);
    assert_eq!(
        journal.get_record("live_rec").unwrap().unwrap().outcome,
        WriteOutcome::InFlight
    );

    release.notify_one();
    assert!(!winner.await.unwrap().is_error);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(matches!(
        journal.get_record("live_rec").unwrap().unwrap().outcome,
        WriteOutcome::Confirmed { .. }
    ));
}

#[test]
fn recover_one_record_handles_raced_transitions_and_missing_records() {
    let root = tempfile::tempdir().unwrap();
    let journal = WriteReceiptJournal::open(root.path(), "sess-race-rec").unwrap();
    let stale_confirmed = journal
        .record_dispatch("c1", "write_file", "idem-c1", "h1", 10)
        .unwrap();
    journal.record_confirmed("c1", "ok-1", "done", 20).unwrap();
    assert_eq!(
        recover_one_record(&journal, stale_confirmed, 30).unwrap(),
        None
    );

    let stale_unknown = journal
        .record_dispatch("u1", "write_file", "idem-u1", "h2", 10)
        .unwrap();
    let expected_u1 = journal.record_outcome_unknown("u1", "err", 20).unwrap();
    assert_eq!(
        recover_one_record(&journal, stale_unknown, 30).unwrap(),
        Some(expected_u1)
    );

    let mut phantom = journal
        .record_dispatch("p1", "write_file", "idem-p1", "h3", 10)
        .unwrap();
    phantom.intent_id = "missing_intent".to_string();
    assert_eq!(recover_one_record(&journal, phantom, 30).unwrap(), None);
}

#[tokio::test]
async fn concurrent_in_flight_duplicate_through_aliased_path_does_not_clobber_winner() {
    let root = tempfile::tempdir().unwrap();
    let child = root.path().join("alias_dir");
    tokio::fs::create_dir(&child).await.unwrap();
    let journal_a = Arc::new(WriteReceiptJournal::open(root.path(), "sess-live").unwrap());
    let journal_alias = Arc::new(WriteReceiptJournal::open(child.join(".."), "sess-live").unwrap());
    let journal_other = Arc::new(WriteReceiptJournal::open(root.path(), "sess-other").unwrap());
    let (registry, hits, entered, release) = setup_blocking_registry();
    let (other_handler, other_hits) = counting_handler("write_file", false);
    register_test_tool(&registry, "write_file", other_handler);

    let mut winner = tokio::spawn(dispatch_single_with_receipts(
        make_call("live_1", "send_message", "{}"),
        registry.clone(),
        10_000,
        Some(journal_a.clone()),
    ));
    wait_for_handler_entry(&entered, &mut winner).await;

    let distinct_session = dispatch_single_with_receipts(
        make_call("live_1", "write_file", "{}"),
        registry.clone(),
        10_000,
        Some(journal_other),
    )
    .await;
    assert!(!distinct_session.is_error && other_hits.load(Ordering::SeqCst) == 1);

    let dup_live = dispatch_single_with_receipts(
        make_call("live_1", "send_message", "{}"),
        registry,
        10_000,
        Some(journal_alias),
    )
    .await;
    let dup_json: Value = serde_json::from_str(&dup_live.content).unwrap();
    assert!(dup_live.is_error);
    assert_eq!(dup_json["outcome"], "in_flight");
    assert_eq!(dup_json["replay_policy"], "do_not_replay");
    release.notify_one();
    assert!(!winner.await.unwrap().is_error);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(matches!(
        journal_a.get_record("live_1").unwrap().unwrap().outcome,
        WriteOutcome::Confirmed { .. }
    ));
}

#[tokio::test]
async fn fenced_dispatch_marks_handler_errors_unknown_and_refuses_replay() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-err").unwrap());
    let registry = Arc::new(ToolRegistry::new());
    let (fail_handler, hits) = counting_handler("write_file", true);
    register_test_tool(&registry, "write_file", fail_handler);

    let err_res = dispatch_single_with_receipts(
        make_call("err_1", "write_file", "{}"),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    )
    .await;
    assert!(err_res.is_error);
    let err_json: Value = serde_json::from_str(&err_res.content).unwrap();
    assert!(err_json["error"]
        .as_str()
        .unwrap()
        .contains("failed attempt 1"));
    assert_eq!(err_json["replay_policy"], "do_not_replay");
    assert_eq!(err_json["intent_id"], "err_1");
    assert_eq!(err_json["outcome"], "outcome_unknown");
    assert_eq!(err_json["inspect_ref"], "receipt:sess-err:err_1");
    let before = journal.get_record("err_1").unwrap().unwrap();
    assert!(before.dispatched_at_ms > 1);

    let err_replay = dispatch_single_with_receipts(
        make_call("err_1", "write_file", "{}"),
        registry,
        10_000,
        Some(journal.clone()),
    )
    .await;
    assert!(err_replay.is_error && hits.load(Ordering::SeqCst) == 1);
    let replay_json: Value = serde_json::from_str(&err_replay.content).unwrap();
    assert_eq!(replay_json["replay_policy"], "do_not_replay");
    assert_eq!(replay_json["outcome"], "outcome_unknown");
    assert!(replay_json["reason"]
        .as_str()
        .unwrap()
        .contains("returned an error before confirmation"));
    assert_eq!(journal.get_record("err_1").unwrap().unwrap(), before);
}

#[tokio::test]
async fn fenced_dispatch_refuses_empty_call_id_and_unwritable_state_root() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-bad").unwrap());
    let registry = Arc::new(ToolRegistry::new());
    let (handler, hits) = counting_handler("write_file", false);
    register_test_tool(&registry, "write_file", handler);

    let empty_id = dispatch_single_with_receipts(
        make_call("  ", "write_file", "{}"),
        registry.clone(),
        10_000,
        Some(journal),
    )
    .await;
    assert!(empty_id.is_error && hits.load(Ordering::SeqCst) == 0);

    let missing_root =
        Arc::new(WriteReceiptJournal::open(root.path().join("missing-root"), "sess-bad").unwrap());
    let io_refused = dispatch_single_with_receipts(
        make_call("io_1", "write_file", "{}"),
        registry,
        10_000,
        Some(missing_root),
    )
    .await;
    assert!(io_refused.is_error && hits.load(Ordering::SeqCst) == 0);
    assert!(io_refused
        .content
        .contains("failed to record write receipt"));
}

struct LockSabotageHandler {
    name: String,
    lock_path: PathBuf,
    fail: bool,
}

#[async_trait]
impl ToolHandler for LockSabotageHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        let _ = tokio::fs::remove_file(&self.lock_path).await;
        tokio::fs::create_dir(&self.lock_path).await.unwrap();
        if self.fail {
            Err(ToolError::ExecutionFailed("boom".into()))
        } else {
            Ok("executed".into())
        }
    }

    fn schema(&self) -> ToolSchema {
        tool_schema(&self.name, "Sabotage settlement", JsonSchema::new("object"))
    }
}

#[tokio::test]
async fn settlement_failures_preserve_in_flight_fence_and_report_state() {
    let root = tempfile::tempdir().unwrap();
    let journal = Arc::new(WriteReceiptJournal::open(root.path(), "sess-sab").unwrap());
    let lock_path = journal.path().with_extension("lock");
    let registry = Arc::new(ToolRegistry::new());
    for (name, fail) in [("sabotage_ok", false), ("sabotage_err", true)] {
        register_test_tool(
            &registry,
            name,
            Arc::new(LockSabotageHandler {
                name: name.into(),
                lock_path: lock_path.clone(),
                fail,
            }),
        );
    }

    let ok_err = dispatch_single_with_receipts(
        make_call("sab_ok", "sabotage_ok", "{}"),
        registry.clone(),
        10_000,
        Some(journal.clone()),
    )
    .await;
    let ok_json: Value = serde_json::from_str(&ok_err.content).unwrap();
    assert!(ok_err.is_error && ok_json["outcome"] == "in_flight");
    tokio::fs::remove_dir(&lock_path).await.unwrap();

    let err_err = dispatch_single_with_receipts(
        make_call("sab_err", "sabotage_err", "{}"),
        registry,
        10_000,
        Some(journal.clone()),
    )
    .await;
    let err_json: Value = serde_json::from_str(&err_err.content).unwrap();
    assert!(err_err.is_error && err_json["error"].as_str().unwrap().contains("boom"));
    assert_eq!(err_json["replay_policy"], "do_not_replay");
    assert_eq!(err_json["intent_id"], "sab_err");
    assert_eq!(err_json["outcome"], "in_flight");
    assert!(err_json["settlement_error"].as_str().is_some());
    tokio::fs::remove_dir(&lock_path).await.unwrap();
    assert_eq!(
        journal.get_record("sab_err").unwrap().unwrap().outcome,
        WriteOutcome::InFlight
    );
}
