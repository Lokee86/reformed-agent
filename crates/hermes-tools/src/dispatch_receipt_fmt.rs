//! Identifier hashing, environment parsing, and JSON formatting for write receipts.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_core::recovery_receipt::{ReplayPolicy, WriteOutcome, WriteReceiptJournal, MAX_ID_LEN};
use sha2::{Digest, Sha256};

use super::super::{WRITE_RECEIPT_ROOT_ENV, WRITE_RECEIPT_SESSION_ID_ENV};
use super::ReceiptFencing;

pub(in crate::dispatch) const HASHED_ID_PREFIX: &str = "h256-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::dispatch) enum EnvVarState {
    Unset,
    Valid(String),
    Invalid(&'static str),
}

pub(in crate::dispatch) fn sha256_hex(input: &[u8]) -> String {
    hex::encode(Sha256::digest(input))
}

fn is_safe_journal_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_ID_LEN
        && raw != "."
        && !raw.contains("..")
        && !raw.starts_with(HASHED_ID_PREFIX)
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(in crate::dispatch) fn canonical_journal_id(raw: &str) -> String {
    if is_safe_journal_id(raw) {
        raw.to_string()
    } else {
        format!("{HASHED_ID_PREFIX}{}", sha256_hex(raw.as_bytes()))
    }
}

pub(in crate::dispatch) fn hash_tool_arguments(
    raw_args: &str,
    parsed: Option<&serde_json::Value>,
) -> String {
    match parsed {
        Some(val) => {
            let canonical = serde_json::to_string(val).unwrap_or_default();
            sha256_hex(format!("json:{canonical}").as_bytes())
        }
        None => sha256_hex(format!("raw:{raw_args}").as_bytes()),
    }
}

pub(in crate::dispatch) fn dispatch_idempotency_key(
    intent_id: &str,
    tool_name: &str,
    args_hash: &str,
) -> String {
    sha256_hex(format!("{intent_id}\0{tool_name}\0{args_hash}").as_bytes())
}

pub(in crate::dispatch) fn confirmed_receipt_id(intent_id: &str, content: &str) -> String {
    format!(
        "ok-{}",
        &sha256_hex(format!("{intent_id}\0{content}").as_bytes())[..32]
    )
}

pub(in crate::dispatch) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(in crate::dispatch) fn parse_receipt_env(
    var: Result<String, std::env::VarError>,
) -> EnvVarState {
    match var {
        Err(std::env::VarError::NotPresent) => EnvVarState::Unset,
        Err(std::env::VarError::NotUnicode(_)) => EnvVarState::Invalid("value is not valid UTF-8"),
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                EnvVarState::Invalid("value must not be empty")
            } else {
                EnvVarState::Valid(trimmed.to_string())
            }
        }
    }
}

pub(in crate::dispatch) fn read_receipt_env(name: &str) -> EnvVarState {
    parse_receipt_env(std::env::var(name))
}

pub(in crate::dispatch) fn configured_receipt_journal_from(
    root: EnvVarState,
    session_id: EnvVarState,
) -> ReceiptFencing {
    match (root, session_id) {
        (EnvVarState::Unset, EnvVarState::Unset) => ReceiptFencing::Disabled,
        (EnvVarState::Invalid(reason), _) => {
            ReceiptFencing::ConfigError(format!("{WRITE_RECEIPT_ROOT_ENV}: {reason}"))
        }
        (_, EnvVarState::Invalid(reason)) => {
            ReceiptFencing::ConfigError(format!("{WRITE_RECEIPT_SESSION_ID_ENV}: {reason}"))
        }
        (EnvVarState::Valid(root), EnvVarState::Valid(session_id)) => {
            WriteReceiptJournal::open(root, &session_id).map_or_else(
                |err| ReceiptFencing::ConfigError(err.to_string()),
                |journal| ReceiptFencing::Active(Arc::new(journal)),
            )
        }
        (EnvVarState::Valid(_), EnvVarState::Unset) => ReceiptFencing::ConfigError(format!(
            "{WRITE_RECEIPT_SESSION_ID_ENV} must be set when {WRITE_RECEIPT_ROOT_ENV} is configured"
        )),
        (EnvVarState::Unset, EnvVarState::Valid(_)) => ReceiptFencing::ConfigError(format!(
            "{WRITE_RECEIPT_ROOT_ENV} must be set when {WRITE_RECEIPT_SESSION_ID_ENV} is configured"
        )),
    }
}

pub(in crate::dispatch) fn configured_receipt_journal() -> ReceiptFencing {
    configured_receipt_journal_from(
        read_receipt_env(WRITE_RECEIPT_ROOT_ENV),
        read_receipt_env(WRITE_RECEIPT_SESSION_ID_ENV),
    )
}

pub(in crate::dispatch) fn outcome_label(outcome: Option<&WriteOutcome>) -> &'static str {
    match outcome {
        Some(WriteOutcome::InFlight) => "in_flight",
        Some(WriteOutcome::Confirmed { .. }) => "confirmed",
        Some(WriteOutcome::Reconciled { .. }) => "reconciled",
        Some(WriteOutcome::OutcomeUnknown { .. }) => "outcome_unknown",
        None => "unresolved",
    }
}

pub(in crate::dispatch) fn do_not_replay_error(
    error: String,
    intent_id: Option<&str>,
) -> (String, bool) {
    let payload = match intent_id {
        Some(id) => serde_json::json!({
            "error": error, "replay_policy": ReplayPolicy::DoNotReplay, "intent_id": id,
        }),
        None => serde_json::json!({
            "error": error, "replay_policy": ReplayPolicy::DoNotReplay,
        }),
    };
    (payload.to_string(), true)
}

fn duplicate_refusal_json(
    tool: &str,
    intent_id: &str,
    outcome: Option<&WriteOutcome>,
) -> serde_json::Value {
    let p = ReplayPolicy::DoNotReplay;
    match outcome {
        Some(WriteOutcome::InFlight) => serde_json::json!({
            "error": format!("Refusing duplicate replay of side-effecting tool '{tool}': dispatch '{intent_id}' is already in flight"),
            "replay_policy": p, "intent_id": intent_id, "outcome": "in_flight",
        }),
        Some(WriteOutcome::Confirmed {
            receipt_id,
            summary,
            ..
        }) => serde_json::json!({
            "error": format!("Refusing duplicate replay of side-effecting tool '{tool}': intent '{intent_id}' already confirmed ({receipt_id})"),
            "replay_policy": p, "intent_id": intent_id, "outcome": "confirmed",
            "receipt_id": receipt_id, "summary": summary,
        }),
        Some(WriteOutcome::Reconciled {
            receipt_id,
            summary,
            ..
        }) => serde_json::json!({
            "error": format!("Refusing duplicate replay of side-effecting tool '{tool}': intent '{intent_id}' already reconciled ({receipt_id})"),
            "replay_policy": p, "intent_id": intent_id, "outcome": "reconciled",
            "receipt_id": receipt_id, "summary": summary,
        }),
        Some(WriteOutcome::OutcomeUnknown {
            reason,
            inspect_ref,
            ..
        }) => serde_json::json!({
            "error": format!("Refusing duplicate replay of side-effecting tool '{tool}': prior outcome unknown ({inspect_ref}): {reason}"),
            "replay_policy": p, "intent_id": intent_id, "outcome": "outcome_unknown",
            "inspect_ref": inspect_ref, "reason": reason,
        }),
        None => serde_json::json!({
            "error": format!("Refusing duplicate replay of side-effecting tool '{tool}': intent '{intent_id}' already recorded"),
            "replay_policy": p, "intent_id": intent_id, "outcome": "recorded",
        }),
    }
}

pub(in crate::dispatch) fn format_duplicate_refusal(
    tool: &str,
    intent_id: &str,
    outcome: Option<&WriteOutcome>,
    recovery_error: Option<&str>,
) -> String {
    let mut payload = duplicate_refusal_json(tool, intent_id, outcome);
    if let Some(err) = recovery_error {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("recovery_error".to_string(), serde_json::json!(err));
            obj.insert("durability_unverified".to_string(), serde_json::json!(true));
        }
    }
    payload.to_string()
}

pub(in crate::dispatch) fn annotate_handler_error(
    content: String,
    intent_id: &str,
    persisted: Option<&WriteOutcome>,
    settlement_err: Option<&str>,
) -> String {
    let state = persisted.map_or("unverified", |o| outcome_label(Some(o)));
    let mut obj = match serde_json::from_str::<serde_json::Value>(&content) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => {
            let mut map = serde_json::Map::new();
            map.insert("error".to_string(), serde_json::Value::String(content));
            map
        }
    };
    obj.insert(
        "replay_policy".to_string(),
        serde_json::json!(ReplayPolicy::DoNotReplay),
    );
    obj.insert("intent_id".to_string(), serde_json::json!(intent_id));
    obj.insert("outcome".to_string(), serde_json::json!(state));
    if let Some(WriteOutcome::OutcomeUnknown { inspect_ref, .. }) = persisted {
        obj.insert("inspect_ref".to_string(), serde_json::json!(inspect_ref));
    }
    if let Some(err) = settlement_err {
        obj.insert("settlement_error".to_string(), serde_json::json!(err));
    }
    serde_json::Value::Object(obj).to_string()
}
