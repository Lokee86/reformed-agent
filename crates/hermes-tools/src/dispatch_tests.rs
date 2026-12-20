use super::receipt::*;
use super::*;

use async_trait::async_trait;
use hermes_core::recovery_receipt::{WriteOutcome, MAX_ID_LEN};
use hermes_core::{tool_schema, FunctionCall, JsonSchema, ToolError, ToolHandler, ToolSchema};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::tools::tool_result_storage::PERSISTED_OUTPUT_TAG;

struct LargeHandler;

#[async_trait]
impl ToolHandler for LargeHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        Ok(format!("large-start-{}", "x".repeat(5_000)))
    }

    fn schema(&self) -> ToolSchema {
        tool_schema("large", "Large test output", JsonSchema::new("object"))
    }
}

#[test]
fn test_dispatched_result_conversion() {
    let dr = DispatchedResult {
        tool_call_id: "call_1".to_string(),
        tool_name: "test".to_string(),
        content: "result".to_string(),
        is_error: false,
        duration_ms: 100,
    };
    let tr: ToolResult = dr.into();
    assert_eq!(tr.tool_call_id, "call_1");
    assert!(!tr.is_error);
}

#[tokio::test]
async fn dispatch_batch_preserves_call_ids_and_reports_missing_tools() {
    let registry = Arc::new(ToolRegistry::new());
    register_test_tool(&registry, "large", Arc::new(LargeHandler));
    let calls: Vec<ToolCall> = [
        ("first", "large"),
        ("unknown-tool", "fixture-missing"),
        ("last", "large"),
    ]
    .into_iter()
    .map(|(id, name)| make_call(id, name, "{}"))
    .collect();

    for pool_size in [0, 2] {
        let results = dispatch_tools_with_receipts(
            calls.clone(),
            registry.clone(),
            BudgetConfig::default(),
            pool_size,
            None,
        )
        .await;
        assert_eq!(results.len(), calls.len());
        for call in &calls {
            let result = results.iter().find(|r| r.tool_call_id == call.id).unwrap();
            let content: Value = serde_json::from_str(&result.content).unwrap();
            if call.id == "unknown-tool" {
                assert!(result.is_error);
                assert_eq!(content["error"], "Tool not found: fixture-missing");
            } else {
                assert!(!result.is_error);
                assert_eq!(
                    content["result"].as_str().unwrap(),
                    format!("large-start-{}", "x".repeat(5_000))
                );
            }
        }
    }
}

#[test]
fn dispatch_single_persists_oversized_result() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::test_env::with_env(
        &[("HERMES_TOOL_RESULT_STORAGE_DIR", Some(tmp.path()))],
        || {
            let registry = Arc::new(ToolRegistry::new());
            register_test_tool(&registry, "large", Arc::new(LargeHandler));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let result = runtime.block_on(dispatch_single_with_receipts(
                make_call("large_call", "large", "{}"),
                registry,
                100,
                None,
            ));

            assert!(result.content.contains(PERSISTED_OUTPUT_TAG));
            assert!(result.content.contains("large-start"));
            let persisted = std::fs::read_to_string(tmp.path().join("large_call.txt"))
                .expect("persisted result");
            assert!(persisted.contains("large-start-"));
            assert!(persisted.contains(&"x".repeat(5_000)));
        },
    );
}

struct JsonErrorTextHandler;

#[async_trait]
impl ToolHandler for JsonErrorTextHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        Ok(r#"{"error":"literal-payload-from-ok-handler"}"#.to_string())
    }

    fn schema(&self) -> ToolSchema {
        tool_schema(
            "json_err_ok",
            "Returns JSON starting with error key as Ok",
            JsonSchema::new("object"),
        )
    }
}

#[tokio::test]
async fn dispatch_uses_typed_outcome_instead_of_string_sniffing() {
    let registry = Arc::new(ToolRegistry::new());
    register_test_tool(&registry, "json_err_ok", Arc::new(JsonErrorTextHandler));
    let call = make_call("c1", "json_err_ok", "{}");

    let single = dispatch_single_with_receipts(call.clone(), registry.clone(), 10_000, None).await;
    assert!(!single.is_error);

    let batch =
        dispatch_tools_with_receipts(vec![call], registry, BudgetConfig::default(), 2, None).await;
    assert_eq!(batch.len(), 1);
    assert!(!batch[0].is_error);
}

struct PanickingHandler;

#[async_trait]
impl ToolHandler for PanickingHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        panic!("simulated tool panic");
    }

    fn schema(&self) -> ToolSchema {
        tool_schema(
            "panicking_tool",
            "Panics on execute",
            JsonSchema::new("object"),
        )
    }
}

#[tokio::test]
async fn dispatch_tools_maps_panicking_task_to_join_error_result() {
    let registry = Arc::new(ToolRegistry::new());
    register_test_tool(&registry, "panicking_tool", Arc::new(PanickingHandler));
    let batch = dispatch_tools_with_receipts(
        vec![make_call("c-panic", "panicking_tool", "{}")],
        registry,
        BudgetConfig::default(),
        2,
        None,
    )
    .await;
    assert_eq!(batch.len(), 1);
    assert!(batch[0].is_error);
    assert!(batch[0].content.contains("Task join error"));
}

struct ConcurrencyProbeHandler {
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    barrier: Option<Arc<tokio::sync::Barrier>>,
}

#[async_trait]
impl ToolHandler for ConcurrencyProbeHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        let outcome = if let Some(ref barrier) = self.barrier {
            tokio::time::timeout(Duration::from_millis(500), barrier.wait())
                .await
                .map(|_| "barrier-ok".to_string())
                .map_err(|_| ToolError::ExecutionFailed("concurrency barrier timed out".into()))
        } else {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok("serial-ok".to_string())
        };
        self.active.fetch_sub(1, Ordering::SeqCst);
        outcome
    }

    fn schema(&self) -> ToolSchema {
        tool_schema("probe", "Concurrency probe", JsonSchema::new("object"))
    }
}

#[tokio::test]
async fn dispatch_tools_serializes_when_pool_size_is_one() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(ToolRegistry::new());
    register_test_tool(
        &registry,
        "probe",
        Arc::new(ConcurrencyProbeHandler {
            active,
            peak: peak.clone(),
            barrier: None,
        }),
    );
    let serial_calls = vec![
        make_call("s1", "probe", "{}"),
        make_call("s2", "probe", "{}"),
        make_call("s3", "probe", "{}"),
    ];
    let serial =
        dispatch_tools_with_receipts(serial_calls, registry, BudgetConfig::default(), 1, None)
            .await;
    assert!(serial.iter().all(|r| !r.is_error));
    assert_eq!(peak.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dispatch_tools_runs_two_calls_concurrently_for_pool_size_two() {
    let par_active = Arc::new(AtomicUsize::new(0));
    let par_peak = Arc::new(AtomicUsize::new(0));
    let par_registry = Arc::new(ToolRegistry::new());
    register_test_tool(
        &par_registry,
        "probe",
        Arc::new(ConcurrencyProbeHandler {
            active: par_active,
            peak: par_peak.clone(),
            barrier: Some(Arc::new(tokio::sync::Barrier::new(2))),
        }),
    );
    let par_calls = vec![
        make_call("p1", "probe", "{}"),
        make_call("p2", "probe", "{}"),
    ];
    let parallel =
        dispatch_tools_with_receipts(par_calls, par_registry, BudgetConfig::default(), 2, None)
            .await;
    assert!(parallel.iter().all(|r| !r.is_error));
    assert_eq!(par_peak.load(Ordering::SeqCst), 2);
}

pub(super) fn register_test_tool(
    registry: &ToolRegistry,
    name: &str,
    handler: Arc<dyn ToolHandler>,
) {
    registry.register(
        name,
        "test",
        handler.schema(),
        handler,
        Arc::new(|| true),
        vec![],
        false,
        name,
        "",
        None,
    );
}

pub(super) fn make_call(id: &str, name: &str, args: &str) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        function: FunctionCall {
            name: name.to_string(),
            arguments: args.to_string(),
        },
        extra_content: None,
    }
}

struct CountingHandler {
    name: String,
    hits: Arc<AtomicUsize>,
    fail: bool,
}

#[async_trait]
impl ToolHandler for CountingHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        let n = self.hits.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail {
            Err(ToolError::ExecutionFailed(format!("failed attempt {n}")))
        } else {
            Ok(format!("ok-{n}"))
        }
    }

    fn schema(&self) -> ToolSchema {
        tool_schema(&self.name, "Counting handler", JsonSchema::new("object"))
    }
}

pub(super) fn counting_handler(name: &str, fail: bool) -> (Arc<dyn ToolHandler>, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let handler: Arc<dyn ToolHandler> = Arc::new(CountingHandler {
        name: name.to_string(),
        hits: hits.clone(),
        fail,
    });
    (handler, hits)
}

#[test]
fn receipt_helpers_classify_tools_and_epoch_ms() {
    assert!(now_ms() > 1_000_000_000_000);
    for ro in [
        "read_file",
        "search_files",
        "web_search",
        "ha_get_state",
        "skills_list",
    ] {
        assert!(is_read_only_tool(ro), "{ro} should be read-only");
    }
    for rw in [
        "write_file",
        "patch",
        "terminal",
        "send_message",
        "cronjob_manage",
        "mcp__srv__create_issue",
        "unclassified_custom",
    ] {
        assert!(!is_read_only_tool(rw), "{rw} should require fencing");
    }
}

#[test]
fn receipt_helpers_canonicalize_ids_and_hash_args() {
    assert_eq!(dispatch_intent_id("call_1").unwrap(), "call_1");
    assert_eq!(dispatch_intent_id("a-b_c.1").unwrap(), "a-b_c.1");
    assert!(dispatch_intent_id("   ").is_err());
    assert!(canonical_journal_id("").starts_with(HASHED_ID_PREFIX));
    for unsafe_id in [
        ".",
        "a..b",
        "functions.write:0",
        &"a".repeat(MAX_ID_LEN + 1),
    ] {
        assert!(dispatch_intent_id(unsafe_id)
            .unwrap()
            .starts_with(HASHED_ID_PREFIX));
    }
    assert_ne!(dispatch_intent_id("h256-spoof").unwrap(), "h256-spoof");
    let max_ok = "a".repeat(MAX_ID_LEN);
    assert_eq!(dispatch_intent_id(&max_ok).unwrap(), max_ok);

    let v1: Value = serde_json::from_str(r#"{"a":1,"b":2}"#).unwrap();
    let v2: Value = serde_json::from_str(r#"{ "b": 2, "a": 1 }"#).unwrap();
    let v3: Value = serde_json::from_str(r#"{"a":1,"b":3}"#).unwrap();
    assert_eq!(
        hash_tool_arguments(r#"{"a":1,"b":2}"#, Some(&v1)),
        hash_tool_arguments(r#"{ "b": 2, "a": 1 }"#, Some(&v2))
    );
    assert_ne!(
        hash_tool_arguments(r#"{"a":1,"b":2}"#, Some(&v1)),
        hash_tool_arguments(r#"{"a":1,"b":3}"#, Some(&v3))
    );
    assert_ne!(
        hash_tool_arguments("not-json", None),
        hash_tool_arguments("null", Some(&Value::Null))
    );
}

#[test]
fn duplicate_refusal_and_outcome_label_cover_every_variant() {
    let cases = [
        (Some(WriteOutcome::InFlight), "in_flight", "in_flight"),
        (
            Some(WriteOutcome::Confirmed {
                receipt_id: "ok-1".into(),
                summary: "done".into(),
                confirmed_at_ms: 1,
            }),
            "confirmed",
            "confirmed",
        ),
        (
            Some(WriteOutcome::Reconciled {
                receipt_id: "ext-1".into(),
                summary: "matched".into(),
                reconciled_at_ms: 2,
            }),
            "reconciled",
            "reconciled",
        ),
        (
            Some(WriteOutcome::OutcomeUnknown {
                reason: "lost".into(),
                inspect_ref: "receipt:s:i".into(),
                marked_at_ms: 3,
            }),
            "outcome_unknown",
            "outcome_unknown",
        ),
        (None, "recorded", "unresolved"),
    ];
    for (outcome, refusal_state, label) in cases {
        assert_eq!(outcome_label(outcome.as_ref()), label);
        let parsed: Value = serde_json::from_str(&format_duplicate_refusal(
            "write_file",
            "i",
            outcome.as_ref(),
            None,
        ))
        .unwrap();
        assert_eq!(parsed["replay_policy"], "do_not_replay");
        assert_eq!(parsed["outcome"], refusal_state);
        assert_eq!(parsed["intent_id"], "i");
        assert!(parsed.get("recovery_error").is_none());
    }
}

#[test]
fn canonical_journal_key_converges_aliases_and_separates_sessions() {
    let root = tempfile::tempdir().unwrap();
    let sub = root.path().join("child");
    std::fs::create_dir(&sub).unwrap();
    let direct = WriteReceiptJournal::open(root.path(), "sess-a").unwrap();
    let other = WriteReceiptJournal::open(root.path(), "sess-b").unwrap();
    let via_dot = WriteReceiptJournal::open(root.path().join("."), "sess-a").unwrap();
    let via_parent = WriteReceiptJournal::open(sub.join(".."), "sess-a").unwrap();
    let direct_key = canonical_journal_key(direct.path());
    assert!(direct_key.ends_with("write_receipts.json"));
    assert_ne!(direct_key, canonical_journal_key(other.path()));
    assert_eq!(direct_key, canonical_journal_key(via_dot.path()));
    assert_eq!(direct_key, canonical_journal_key(via_parent.path()));

    let cwd = std::env::current_dir().unwrap();
    let rel_key = canonical_journal_key(Path::new("./sessions/sess-rel/write_receipts.json"));
    let bare_rel_key = canonical_journal_key(Path::new("sessions/sess-rel/write_receipts.json"));
    let abs_key = canonical_journal_key(&cwd.join("sessions/sess-rel/write_receipts.json"));
    assert_eq!(rel_key, abs_key);
    assert_eq!(bare_rel_key, abs_key);
    assert_eq!(normalize_lexical(Path::new("./a/../b")), PathBuf::from("b"));
}

#[cfg(unix)]
#[test]
fn canonical_journal_key_resolves_symlink_before_collapsing_parent_dir() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("dest");
    let child = dest.join("child");
    std::fs::create_dir_all(&child).unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&child, &alias).unwrap();

    let via_dest = WriteReceiptJournal::open(&dest, "sess-sym").unwrap();
    let via_alias_parent = WriteReceiptJournal::open(alias.join(".."), "sess-sym").unwrap();
    let via_root = WriteReceiptJournal::open(root.path(), "sess-sym").unwrap();

    assert_eq!(
        canonical_journal_key(via_alias_parent.path()),
        canonical_journal_key(via_dest.path())
    );
    assert_ne!(
        canonical_journal_key(via_alias_parent.path()),
        canonical_journal_key(via_root.path())
    );
}

#[path = "dispatch_receipt_tests.rs"]
mod receipt_tests;

#[path = "dispatch_receipt_extra_tests.rs"]
mod receipt_extra_tests;
