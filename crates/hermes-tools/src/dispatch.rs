//! Tool dispatch with parallel execution and crash-recovery write receipt fencing.
//!
//! Dispatches a batch of tool calls through the registry using `tokio::JoinSet`
//! for parallel execution, with configurable concurrency, budget enforcement, and
//! optional durable write-receipt fencing for side-effecting tool calls.
//!
//! Write-receipt fencing assumes single-process ownership of a `(state_root, session_id)`
//! journal: within a process, `ActiveIntentGuard` serialises concurrent calls sharing the
//! canonical journal path so a live `InFlight` intent is never clobbered, while a retry
//! after a crash transitions the abandoned `InFlight` intent to `OutcomeUnknown` with
//! `ReplayPolicy::DoNotReplay`.

use std::sync::Arc;
use std::time::Instant;

use hermes_core::recovery_receipt::{
    RecoveryReceiptError, WriteReceiptJournal, WriteReceiptRecord,
};
use hermes_core::{BudgetConfig, ToolCall, ToolResult};
use tokio::task::JoinSet;

#[path = "dispatch_receipt.rs"]
mod receipt;

use receipt::{
    canonical_journal_id, configured_receipt_journal, do_not_replay_error, execute_fenced_call,
    now_ms, recover_one_record, ReceiptFencing,
};

use crate::registry::ToolRegistry;
use crate::tools::tool_result_storage::{
    default_threshold_for_tool, enforce_turn_budget, maybe_persist_tool_result,
};

/// Environment variable specifying the durable state root for session write receipts.
pub const WRITE_RECEIPT_ROOT_ENV: &str = "HERMES_WRITE_RECEIPT_ROOT";
/// Environment variable specifying the session identifier for write receipts.
pub const WRITE_RECEIPT_SESSION_ID_ENV: &str = "HERMES_WRITE_RECEIPT_SESSION_ID";

/// Result of dispatching a single tool call, including timing information.
#[derive(Debug, Clone)]
pub struct DispatchedResult {
    /// The tool call ID.
    pub tool_call_id: String,
    /// The tool name that was called.
    pub tool_name: String,
    /// The result content (or error JSON).
    pub content: String,
    /// Whether the result is an error.
    pub is_error: bool,
    /// Time taken in milliseconds.
    pub duration_ms: u64,
}

impl From<DispatchedResult> for ToolResult {
    fn from(dr: DispatchedResult) -> Self {
        ToolResult {
            tool_call_id: dr.tool_call_id,
            content: dr.content,
            is_error: dr.is_error,
        }
    }
}

/// Returns `true` only when `name` (after canonical alias resolution) is
/// explicitly marked read-only in [`crate::mcp_hints::TOOL_HINTS`].
///
/// Unclassified, custom, and external MCP tools default to side-effecting
/// (fail-closed) so receipt fencing protects them against duplicate replay.
pub fn is_read_only_tool(name: &str) -> bool {
    let canonical = hermes_core::tool_schema::canonical_tool_name(name);
    crate::mcp_hints::mcp_tool_annotations(canonical)
        .is_some_and(|hints| hints.read_only_hint == Some(true))
}

/// Derive a deterministic, collision-free journal `intent_id` for `call_id`.
pub fn dispatch_intent_id(call_id: &str) -> Result<String, RecoveryReceiptError> {
    let trimmed = call_id.trim();
    if trimmed.is_empty() {
        return Err(RecoveryReceiptError::InvalidIdentifier {
            field: "intent_id",
            detail: "tool call id must not be empty when write receipts are enabled".to_string(),
        });
    }
    Ok(canonical_journal_id(trimmed))
}

/// Transition any lingering `InFlight` dispatch intents left behind by a crash
/// or abort to `OutcomeUnknown` (`ReplayPolicy::DoNotReplay`) and return all
/// unresolved records in deterministic `intent_id` order.
///
/// Active in-process intents guarded by `ActiveIntentGuard` are left
/// unchanged so live handlers can still settle to `Confirmed`.
pub fn recover_interrupted_dispatches(
    journal: &WriteReceiptJournal,
) -> Result<Vec<WriteReceiptRecord>, RecoveryReceiptError> {
    let unresolved = journal.inspect_unresolved()?;
    let ts = now_ms();
    let mut out = Vec::with_capacity(unresolved.len());
    for record in unresolved {
        if let Some(kept) = recover_one_record(journal, record, ts)? {
            out.push(kept);
        }
    }
    Ok(out)
}

async fn run_direct_call(call: &ToolCall, registry: &ToolRegistry) -> (String, bool) {
    let parsed_args = call
        .function
        .arguments
        .parse()
        .unwrap_or(serde_json::Value::Null);
    let outcome = registry
        .dispatch_async_outcome(&call.function.name, parsed_args)
        .await;
    let is_error = outcome.is_error();
    (outcome.into_content(), is_error)
}

async fn run_call(
    call: ToolCall,
    registry: Arc<ToolRegistry>,
    fencing: ReceiptFencing,
) -> DispatchedResult {
    let start = Instant::now();
    let canonical = hermes_core::tool_schema::canonical_tool_name(&call.function.name);
    let (content, is_error) = match &fencing {
        ReceiptFencing::Disabled => run_direct_call(&call, &registry).await,
        _ if is_read_only_tool(canonical) => run_direct_call(&call, &registry).await,
        _ if registry.get_tool(canonical).is_none() => (
            ToolRegistry::tool_error(&format!("Tool not found: {canonical}")),
            true,
        ),
        ReceiptFencing::Active(journal) => {
            execute_fenced_call(&call, canonical, &registry, Arc::clone(journal)).await
        }
        ReceiptFencing::ConfigError(detail) => do_not_replay_error(
            format!(
                "Refusing side-effecting tool '{canonical}': invalid write receipt configuration: {detail}"
            ),
            None,
        ),
    };
    DispatchedResult {
        tool_call_id: call.id,
        tool_name: call.function.name,
        content,
        is_error,
        duration_ms: start.elapsed().as_millis() as u64,
    }
}

fn collect_join_result(
    res: Result<DispatchedResult, tokio::task::JoinError>,
    budget: &BudgetConfig,
    results: &mut Vec<ToolResult>,
) {
    match res {
        Ok(dr) => {
            let content = maybe_persist_tool_result(
                &dr.content,
                &dr.tool_name,
                &dr.tool_call_id,
                default_threshold_for_tool(&dr.tool_name, budget.max_result_size_chars),
            );
            results.push(ToolResult {
                tool_call_id: dr.tool_call_id,
                content,
                is_error: dr.is_error,
            });
        }
        Err(e) => results.push(ToolResult::err("unknown", format!("Task join error: {e}"))),
    }
}

async fn dispatch_tools_inner(
    calls: Vec<ToolCall>,
    registry: Arc<ToolRegistry>,
    budget: BudgetConfig,
    pool_size: usize,
    fencing: ReceiptFencing,
) -> Vec<ToolResult> {
    let concurrency = pool_size.max(1);
    let mut join_set = JoinSet::new();
    let mut results = Vec::new();
    for call in calls {
        let (registry, fencing) = (registry.clone(), fencing.clone());
        join_set.spawn(async move { run_call(call, registry, fencing).await });
        if join_set.len() >= concurrency {
            if let Some(res) = join_set.join_next().await {
                collect_join_result(res, &budget, &mut results);
            }
        }
    }
    while let Some(res) = join_set.join_next().await {
        collect_join_result(res, &budget, &mut results);
    }
    enforce_turn_budget(&mut results, &budget);
    results
}

async fn dispatch_single_inner(
    call: ToolCall,
    registry: Arc<ToolRegistry>,
    max_result_size_chars: usize,
    fencing: ReceiptFencing,
) -> ToolResult {
    let dr = run_call(call, registry, fencing).await;
    let content = maybe_persist_tool_result(
        &dr.content,
        &dr.tool_name,
        &dr.tool_call_id,
        default_threshold_for_tool(&dr.tool_name, max_result_size_chars),
    );
    ToolResult {
        tool_call_id: dr.tool_call_id,
        content,
        is_error: dr.is_error,
    }
}

/// Dispatch multiple tool calls in parallel through the registry.
///
/// Uses `tokio::JoinSet` with a configurable pool size for concurrency control.
/// Results are truncated according to the budget config. When
/// `HERMES_WRITE_RECEIPT_ROOT` and `HERMES_WRITE_RECEIPT_SESSION_ID` are set,
/// side-effecting tool calls are fenced through [`WriteReceiptJournal`] under
/// single-process session ownership.
pub async fn dispatch_tools(
    calls: Vec<ToolCall>,
    registry: Arc<ToolRegistry>,
    budget: BudgetConfig,
    pool_size: usize,
) -> Vec<ToolResult> {
    let fencing = configured_receipt_journal();
    dispatch_tools_inner(calls, registry, budget, pool_size, fencing).await
}

/// Dispatch multiple tool calls in parallel with an explicit optional write
/// receipt journal for crash-recovery replay fencing (single-process session
/// ownership).
pub async fn dispatch_tools_with_receipts(
    calls: Vec<ToolCall>,
    registry: Arc<ToolRegistry>,
    budget: BudgetConfig,
    pool_size: usize,
    receipts: Option<Arc<WriteReceiptJournal>>,
) -> Vec<ToolResult> {
    let fencing = receipts.map_or(ReceiptFencing::Disabled, ReceiptFencing::Active);
    dispatch_tools_inner(calls, registry, budget, pool_size, fencing).await
}

/// Dispatch a single tool call through the registry (convenience wrapper).
///
/// Honors `HERMES_WRITE_RECEIPT_ROOT` and `HERMES_WRITE_RECEIPT_SESSION_ID`
/// when configured (single-process session ownership).
pub async fn dispatch_single(
    call: ToolCall,
    registry: Arc<ToolRegistry>,
    max_result_size_chars: usize,
) -> ToolResult {
    let fencing = configured_receipt_journal();
    dispatch_single_inner(call, registry, max_result_size_chars, fencing).await
}

/// Dispatch a single tool call with an explicit optional write receipt journal
/// for crash-recovery replay fencing (single-process session ownership).
pub async fn dispatch_single_with_receipts(
    call: ToolCall,
    registry: Arc<ToolRegistry>,
    max_result_size_chars: usize,
    receipts: Option<Arc<WriteReceiptJournal>>,
) -> ToolResult {
    let fencing = receipts.map_or(ReceiptFencing::Disabled, ReceiptFencing::Active);
    dispatch_single_inner(call, registry, max_result_size_chars, fencing).await
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
