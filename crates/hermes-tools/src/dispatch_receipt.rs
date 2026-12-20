//! Write-receipt fencing runtime, active-intent tracking, and settlement.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use hermes_core::recovery_receipt::{
    RecoveryReceiptError, ReplayPolicy, WriteOutcome, WriteReceiptJournal, WriteReceiptRecord,
};
use hermes_core::sync::MutexExt;
use hermes_core::ToolCall;

use super::dispatch_intent_id;
use crate::registry::{ToolExecutionOutcome, ToolRegistry};

#[path = "dispatch_receipt_fmt.rs"]
mod fmt;

pub(super) use fmt::*;

static ACTIVE_INTENTS: LazyLock<Mutex<HashSet<(PathBuf, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

#[derive(Clone)]
pub(super) enum ReceiptFencing {
    Disabled,
    Active(Arc<WriteReceiptJournal>),
    ConfigError(String),
}

pub(super) struct ActiveIntentGuard {
    key: (PathBuf, String),
}

impl ActiveIntentGuard {
    pub(super) fn try_acquire(journal_path: &Path, intent_id: &str) -> Option<Self> {
        let key = (canonical_journal_key(journal_path), intent_id.to_string());
        if ACTIVE_INTENTS.lock_or_recover().insert(key.clone()) {
            Some(Self { key })
        } else {
            None
        }
    }
}

impl Drop for ActiveIntentGuard {
    fn drop(&mut self) {
        ACTIVE_INTENTS.lock_or_recover().remove(&self.key);
    }
}

pub(super) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                out.push(comp.as_os_str());
            }
        }
    }
    out
}

pub(super) fn canonical_journal_key(path: &Path) -> PathBuf {
    let abs = match (path.is_absolute(), std::env::current_dir()) {
        (false, Ok(cwd)) => cwd.join(path),
        _ => path.to_path_buf(),
    };
    let mut resolved = abs.clone();
    for ancestor in abs.ancestors() {
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            if let Ok(suffix) = abs.strip_prefix(ancestor) {
                resolved = canonical.join(suffix);
            }
            break;
        }
    }
    normalize_lexical(&resolved)
}

pub(super) fn recover_one_record(
    journal: &WriteReceiptJournal,
    record: WriteReceiptRecord,
    ts: u64,
) -> Result<Option<WriteReceiptRecord>, RecoveryReceiptError> {
    if !matches!(record.outcome, WriteOutcome::InFlight) {
        return Ok(Some(record));
    }
    let Some(_guard) = ActiveIntentGuard::try_acquire(journal.path(), &record.intent_id) else {
        return Ok(Some(record));
    };
    reconcile_acquired_record(journal, &record.intent_id, ts)
}

fn reconcile_acquired_record(
    journal: &WriteReceiptJournal,
    intent_id: &str,
    ts: u64,
) -> Result<Option<WriteReceiptRecord>, RecoveryReceiptError> {
    let Some(current) = journal.get_record(intent_id)? else {
        return Ok(None);
    };
    match current.outcome {
        WriteOutcome::InFlight => {
            let (updated, _) = journal.reconcile_after_restart(&current.intent_id, None, ts)?;
            Ok(Some(updated))
        }
        WriteOutcome::OutcomeUnknown { .. } => Ok(Some(current)),
        WriteOutcome::Confirmed { .. } | WriteOutcome::Reconciled { .. } => Ok(None),
    }
}

fn matches_confirmed_request(
    record: &WriteReceiptRecord,
    journal_tool: &str,
    args_hash: &str,
    key: &str,
) -> bool {
    record.tool_name == journal_tool
        && record.args_hash == args_hash
        && record.idempotency_key == key
}

fn try_cached_confirmed_result(
    journal: &WriteReceiptJournal,
    record: &WriteReceiptRecord,
    journal_tool: &str,
    args_hash: &str,
    key: &str,
) -> Option<String> {
    let WriteOutcome::Confirmed { receipt_id, .. } = &record.outcome else {
        return None;
    };
    if !matches_confirmed_request(record, journal_tool, args_hash, key) {
        return None;
    }
    let cached = journal.load_confirmed_result(&record.intent_id).ok()??;
    if confirmed_receipt_id(&record.intent_id, &cached) == *receipt_id {
        Some(cached)
    } else {
        None
    }
}

pub(super) fn reconcile_stale_duplicate(
    journal: &WriteReceiptJournal,
    intent_id: &str,
    existing: Option<WriteReceiptRecord>,
) -> (Option<WriteReceiptRecord>, Option<String>) {
    let Some(record) = existing else {
        return (None, None);
    };
    if !matches!(record.outcome, WriteOutcome::InFlight) {
        return (Some(record), None);
    }
    match journal.reconcile_after_restart(intent_id, None, now_ms()) {
        Ok((updated, _)) => (Some(updated), None),
        Err(err) => {
            let refreshed = journal
                .get_record(intent_id)
                .ok()
                .flatten()
                .or(Some(record));
            (refreshed, Some(err.to_string()))
        }
    }
}

fn resolve_duplicate_dispatch(
    journal: &WriteReceiptJournal,
    canonical_name: &str,
    journal_tool: &str,
    intent_id: &str,
    args_hash: &str,
    key: &str,
) -> (String, bool) {
    let existing = journal.get_record(intent_id).ok().flatten();
    if let Some(cached) = existing.as_ref().and_then(|record| {
        try_cached_confirmed_result(journal, record, journal_tool, args_hash, key)
    }) {
        return (cached, false);
    }
    let (observed, recovery_error) = reconcile_stale_duplicate(journal, intent_id, existing);
    let body = format_duplicate_refusal(
        canonical_name,
        intent_id,
        observed.as_ref().map(|r| &r.outcome),
        recovery_error.as_deref(),
    );
    (body, true)
}

fn settle_confirmed_outcome(
    journal: &WriteReceiptJournal,
    tool: &str,
    intent_id: &str,
    content: String,
    ts: u64,
) -> (String, bool) {
    let receipt_id = confirmed_receipt_id(intent_id, &content);
    let summary = format!("tool '{tool}' completed ({} bytes)", content.len());
    match journal.record_confirmed_with_result(intent_id, &receipt_id, &summary, Some(&content), ts)
    {
        Ok(_) => (content, false),
        Err(err) => {
            let persisted = journal.get_record(intent_id).ok().flatten();
            let state = outcome_label(persisted.as_ref().map(|r| &r.outcome));
            let body = serde_json::json!({
                "error": format!("Side-effecting tool '{tool}' executed but failed to settle write receipt '{intent_id}': {err}"),
                "replay_policy": ReplayPolicy::DoNotReplay,
                "intent_id": intent_id,
                "outcome": state,
            });
            (body.to_string(), true)
        }
    }
}

fn settle_errored_outcome(
    journal: &WriteReceiptJournal,
    tool: &str,
    intent_id: &str,
    content: String,
    ts: u64,
) -> (String, bool) {
    let reason = format!("tool '{tool}' returned an error before confirmation");
    match journal.record_outcome_unknown(intent_id, &reason, ts) {
        Ok(record) => (
            annotate_handler_error(content, intent_id, Some(&record.outcome), None),
            true,
        ),
        Err(err) => {
            tracing::warn!(tool, intent_id, error = %err, "Failed to mark errored dispatch as OutcomeUnknown");
            let err_msg = err.to_string();
            let persisted = journal.get_record(intent_id).ok().flatten();
            (
                annotate_handler_error(
                    content,
                    intent_id,
                    persisted.as_ref().map(|r| &r.outcome),
                    Some(&err_msg),
                ),
                true,
            )
        }
    }
}

pub(super) fn settle_dispatch_outcome(
    journal: &WriteReceiptJournal,
    tool: &str,
    intent_id: &str,
    outcome: ToolExecutionOutcome,
) -> (String, bool) {
    let ts = now_ms();
    match outcome {
        ToolExecutionOutcome::Success(content) => {
            settle_confirmed_outcome(journal, tool, intent_id, content, ts)
        }
        ToolExecutionOutcome::Error(content) => {
            settle_errored_outcome(journal, tool, intent_id, content, ts)
        }
    }
}

struct DispatchAdmission {
    canonical_name: String,
    journal_tool: String,
    intent_id: String,
    args_hash: String,
    key: String,
}

enum AdmissionOutcome {
    Proceed(ActiveIntentGuard),
    ShortCircuit(String, bool),
}

fn admit_fenced_dispatch(
    journal: &WriteReceiptJournal,
    req: &DispatchAdmission,
) -> AdmissionOutcome {
    let Some(guard) = ActiveIntentGuard::try_acquire(journal.path(), &req.intent_id) else {
        return AdmissionOutcome::ShortCircuit(
            format_duplicate_refusal(
                &req.canonical_name,
                &req.intent_id,
                Some(&WriteOutcome::InFlight),
                None,
            ),
            true,
        );
    };
    match journal.record_dispatch(
        &req.intent_id,
        &req.journal_tool,
        &req.key,
        &req.args_hash,
        now_ms(),
    ) {
        Ok(_) => AdmissionOutcome::Proceed(guard),
        Err(RecoveryReceiptError::DuplicateDispatch { .. }) => {
            let (body, is_err) = resolve_duplicate_dispatch(
                journal,
                &req.canonical_name,
                &req.journal_tool,
                &req.intent_id,
                &req.args_hash,
                &req.key,
            );
            AdmissionOutcome::ShortCircuit(body, is_err)
        }
        Err(err) => {
            let (body, is_err) = do_not_replay_error(
                format!(
                    "Refusing side-effecting tool '{}': failed to record write receipt: {err}",
                    req.canonical_name
                ),
                Some(&req.intent_id),
            );
            AdmissionOutcome::ShortCircuit(body, is_err)
        }
    }
}

pub(super) async fn run_blocking_fenced<T, F>(intent_id: &str, work: F) -> Result<T, (String, bool)>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(work).await.map_err(|err| {
        do_not_replay_error(
            format!("write receipt worker failed: {err}"),
            Some(intent_id),
        )
    })
}

async fn execute_fenced_call_inner(
    call: &ToolCall,
    canonical_name: &str,
    registry: &ToolRegistry,
    journal: Arc<WriteReceiptJournal>,
) -> Result<(String, bool), (String, bool)> {
    let intent_id = dispatch_intent_id(&call.id).map_err(|err| {
        do_not_replay_error(
            format!("Refusing side-effecting tool '{canonical_name}': {err}"),
            None,
        )
    })?;
    let parsed = serde_json::from_str::<serde_json::Value>(&call.function.arguments).ok();
    let args_hash = hash_tool_arguments(&call.function.arguments, parsed.as_ref());
    let parsed_args = parsed.unwrap_or(serde_json::Value::Null);
    let req = DispatchAdmission {
        canonical_name: canonical_name.to_string(),
        journal_tool: canonical_journal_id(canonical_name),
        intent_id: intent_id.clone(),
        args_hash: args_hash.clone(),
        key: dispatch_idempotency_key(&intent_id, canonical_name, &args_hash),
    };
    let admit_journal = Arc::clone(&journal);
    let admission = run_blocking_fenced(&intent_id, move || {
        admit_fenced_dispatch(&admit_journal, &req)
    })
    .await?;
    let _active_guard = match admission {
        AdmissionOutcome::Proceed(guard) => guard,
        AdmissionOutcome::ShortCircuit(body, is_err) => return Ok((body, is_err)),
    };
    let outcome = registry
        .dispatch_async_outcome(&call.function.name, parsed_args)
        .await;
    let settle_tool = canonical_name.to_string();
    let settle_id = intent_id.clone();
    run_blocking_fenced(&intent_id, move || {
        settle_dispatch_outcome(&journal, &settle_tool, &settle_id, outcome)
    })
    .await
}

pub(super) async fn execute_fenced_call(
    call: &ToolCall,
    canonical_name: &str,
    registry: &ToolRegistry,
    journal: Arc<WriteReceiptJournal>,
) -> (String, bool) {
    match execute_fenced_call_inner(call, canonical_name, registry, journal).await {
        Ok(result) | Err(result) => result,
    }
}
