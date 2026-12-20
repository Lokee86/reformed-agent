//! WhatsApp Cloud API delivery status (`statuses[]`) callback validation.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Map, Value};
use tracing::warn;

use super::context_trust::identity::{clean_str, is_valid_cloud_recipient};
use super::normalize_cloud_recipient;

pub(super) const DEFAULT_MAX_TRACKED_STATUS_MESSAGES: usize = 4096;

/// Valid WhatsApp Cloud API delivery statuses reported in `statuses[]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhatsAppDeliveryStatus {
    Sent,
    Delivered,
    Read,
    Failed,
    Deleted,
}

impl WhatsAppDeliveryStatus {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "sent" => Some(Self::Sent),
            "delivered" => Some(Self::Delivered),
            "read" => Some(Self::Read),
            "failed" => Some(Self::Failed),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Delivered => "delivered",
            Self::Read => "read",
            Self::Failed => "failed",
            Self::Deleted => "deleted",
        }
    }

    /// Returns whether transitioning from `self` to `next` is valid for a
    /// single WhatsApp Cloud message lifecycle.
    pub fn can_transition_to(self, next: Self) -> bool {
        match self {
            Self::Sent => true,
            Self::Delivered => matches!(next, Self::Delivered | Self::Read | Self::Deleted),
            Self::Read => matches!(next, Self::Read | Self::Deleted),
            Self::Failed => matches!(next, Self::Failed),
            Self::Deleted => matches!(next, Self::Deleted),
        }
    }
}

/// Validated delivery status callback from a WhatsApp Cloud webhook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhatsAppStatusCallback {
    pub message_id: String,
    pub recipient_id: String,
    pub status: WhatsAppDeliveryStatus,
    pub timestamp: u64,
    pub error_codes: Vec<i64>,
}

/// Reason a WhatsApp Cloud `statuses[]` callback was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhatsAppStatusRejectionReason {
    InvalidEnvelope,
    PhoneNumberIdMismatch,
    MalformedEntry,
    MissingMessageId,
    MissingRecipientId,
    InvalidStatus,
    InvalidTimestamp,
    MalformedErrors,
    ContradictoryErrorsOnNonFailedStatus,
    RecipientMismatch,
    ContradictoryTransition,
    TimestampRegression,
    ConflictingBatchEntries,
}

/// Rejected WhatsApp Cloud delivery status callback with diagnostic reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedStatusCallback {
    pub message_id: Option<String>,
    pub reason: WhatsAppStatusRejectionReason,
}

/// Result of validating a WhatsApp Cloud webhook's `statuses[]` payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WhatsAppStatusBatch {
    pub accepted: Vec<WhatsAppStatusCallback>,
    pub rejected: Vec<RejectedStatusCallback>,
}

/// Bounded in-memory tracker enforcing monotonic delivery status transitions.
#[derive(Debug)]
pub(super) struct WhatsAppStatusTracker {
    max_entries: usize,
    entries: HashMap<String, WhatsAppStatusCallback>,
    order: VecDeque<String>,
    rejected_count: u64,
}

impl WhatsAppStatusTracker {
    pub(super) fn with_capacity(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
            rejected_count: 0,
        }
    }

    pub(super) fn recorded(&self, message_id: &str) -> Option<WhatsAppStatusCallback> {
        self.entries.get(message_id).cloned()
    }

    pub(super) fn rejected_count(&self) -> u64 {
        self.rejected_count
    }

    pub(super) fn record(&mut self, callback: &WhatsAppStatusCallback) {
        if !self.entries.contains_key(&callback.message_id) {
            if self.entries.len() >= self.max_entries {
                let evicted = self
                    .order
                    .pop_front()
                    .expect("bounded tracker has an entry to evict");
                self.entries.remove(&evicted);
            }
            self.order.push_back(callback.message_id.clone());
        }
        self.entries
            .insert(callback.message_id.clone(), callback.clone());
    }

    pub(super) fn record_rejections(&mut self, rejected: &[RejectedStatusCallback]) {
        self.rejected_count = self.rejected_count.saturating_add(rejected.len() as u64);
        for item in rejected {
            let message_id = item.message_id.as_deref().unwrap_or("<missing>");
            let reason = item.reason;
            warn!(
                message_id,
                ?reason,
                "Rejected WhatsApp Cloud delivery status callback"
            );
        }
    }
}

pub(super) fn validate_status_batch(
    body: &Value,
    expected_phone_number_id: Option<&str>,
    tracker: Option<&mut WhatsAppStatusTracker>,
) -> WhatsAppStatusBatch {
    let mut parsed = Vec::new();
    let mut rejected = Vec::new();
    collect_raw_statuses(body, expected_phone_number_id, &mut parsed, &mut rejected);
    reconcile_status_groups(parsed, rejected, tracker)
}

fn collect_raw_statuses(
    body: &Value,
    expected_phone_number_id: Option<&str>,
    parsed: &mut Vec<WhatsAppStatusCallback>,
    rejected: &mut Vec<RejectedStatusCallback>,
) {
    let top_object_valid = optional_exact_str(body.get("object"), "whatsapp_business_account");
    let Some(entries) = body.get("entry").and_then(Value::as_array) else {
        return;
    };

    for entry in entries {
        let Some(changes) = entry.get("changes").and_then(Value::as_array) else {
            continue;
        };
        for change in changes {
            collect_change_statuses(
                change,
                top_object_valid,
                expected_phone_number_id,
                parsed,
                rejected,
            );
        }
    }
}

fn collect_change_statuses(
    change: &Value,
    top_object_valid: bool,
    expected_phone_number_id: Option<&str>,
    parsed: &mut Vec<WhatsAppStatusCallback>,
    rejected: &mut Vec<RejectedStatusCallback>,
) {
    let Some(value) = change.get("value") else {
        return;
    };
    let Some(statuses_val) = value.get("statuses") else {
        return;
    };
    let Some(statuses) = statuses_val.as_array() else {
        rejected.push(RejectedStatusCallback {
            message_id: None,
            reason: WhatsAppStatusRejectionReason::InvalidEnvelope,
        });
        return;
    };

    if let Err(reason) =
        validate_change_envelope(change, value, top_object_valid, expected_phone_number_id)
    {
        for item in statuses {
            rejected.push(RejectedStatusCallback {
                message_id: extract_optional_id(item),
                reason,
            });
        }
        return;
    }

    for item in statuses {
        match parse_single_status(item) {
            Ok(status) => parsed.push(status),
            Err(rejection) => rejected.push(rejection),
        }
    }
}

fn validate_change_envelope(
    change: &Value,
    value: &Value,
    top_object_valid: bool,
    expected_phone_number_id: Option<&str>,
) -> Result<(), WhatsAppStatusRejectionReason> {
    let field_valid = optional_exact_str(change.get("field"), "messages");
    let product_valid = optional_exact_str(value.get("messaging_product"), "whatsapp");
    if !top_object_valid || !field_valid || !product_valid {
        return Err(WhatsAppStatusRejectionReason::InvalidEnvelope);
    }

    let expected_phone = match expected_phone_number_id {
        Some(raw) => {
            Some(clean_str(raw).ok_or(WhatsAppStatusRejectionReason::PhoneNumberIdMismatch)?)
        }
        None => None,
    };
    validate_phone_metadata(value, expected_phone)
}

fn validate_phone_metadata(
    value: &Value,
    expected_phone: Option<&str>,
) -> Result<(), WhatsAppStatusRejectionReason> {
    let Some(metadata) = value.get("metadata").filter(|m| !m.is_null()) else {
        return require_unpinned_phone(expected_phone);
    };
    let meta_obj = metadata
        .as_object()
        .ok_or(WhatsAppStatusRejectionReason::InvalidEnvelope)?;
    let Some(raw_phone) = meta_obj.get("phone_number_id") else {
        return require_unpinned_phone(expected_phone);
    };
    let phone_id = clean_non_empty_str(Some(raw_phone))
        .ok_or(WhatsAppStatusRejectionReason::PhoneNumberIdMismatch)?;
    if expected_phone.is_some_and(|expected| phone_id != expected) {
        return Err(WhatsAppStatusRejectionReason::PhoneNumberIdMismatch);
    }
    Ok(())
}

fn require_unpinned_phone(
    expected_phone: Option<&str>,
) -> Result<(), WhatsAppStatusRejectionReason> {
    if expected_phone.is_some() {
        Err(WhatsAppStatusRejectionReason::PhoneNumberIdMismatch)
    } else {
        Ok(())
    }
}

fn parse_single_status(item: &Value) -> Result<WhatsAppStatusCallback, RejectedStatusCallback> {
    let Some(obj) = item.as_object() else {
        return Err(RejectedStatusCallback {
            message_id: None,
            reason: WhatsAppStatusRejectionReason::MalformedEntry,
        });
    };
    let Some(message_id) = clean_non_empty_str(obj.get("id")) else {
        return Err(RejectedStatusCallback {
            message_id: None,
            reason: WhatsAppStatusRejectionReason::MissingMessageId,
        });
    };
    parse_status_fields(obj, message_id)
}

fn parse_status_fields(
    obj: &Map<String, Value>,
    message_id: String,
) -> Result<WhatsAppStatusCallback, RejectedStatusCallback> {
    let reject = |reason| RejectedStatusCallback {
        message_id: Some(message_id.clone()),
        reason,
    };
    let Some(recipient_id) = parse_recipient_id(obj.get("recipient_id")) else {
        return Err(reject(WhatsAppStatusRejectionReason::MissingRecipientId));
    };
    let Some(status) = obj
        .get("status")
        .and_then(Value::as_str)
        .and_then(WhatsAppDeliveryStatus::parse)
    else {
        return Err(reject(WhatsAppStatusRejectionReason::InvalidStatus));
    };
    let Some(timestamp) = parse_unix_timestamp(obj.get("timestamp")) else {
        return Err(reject(WhatsAppStatusRejectionReason::InvalidTimestamp));
    };
    let Some(error_codes) = parse_status_errors(obj.get("errors")) else {
        return Err(reject(WhatsAppStatusRejectionReason::MalformedErrors));
    };
    if !error_codes.is_empty() && status != WhatsAppDeliveryStatus::Failed {
        return Err(reject(
            WhatsAppStatusRejectionReason::ContradictoryErrorsOnNonFailedStatus,
        ));
    }

    Ok(WhatsAppStatusCallback {
        message_id,
        recipient_id,
        status,
        timestamp,
        error_codes,
    })
}

fn reconcile_status_groups(
    parsed: Vec<WhatsAppStatusCallback>,
    mut rejected: Vec<RejectedStatusCallback>,
    tracker: Option<&mut WhatsAppStatusTracker>,
) -> WhatsAppStatusBatch {
    let poisoned_ids: HashSet<String> = rejected
        .iter()
        .filter_map(|item| item.message_id.clone())
        .collect();
    let (group_order, mut groups) = group_statuses_by_id(parsed);
    let mut accepted = Vec::new();
    let mut pending_updates = Vec::new();

    for message_id in group_order {
        let group = groups
            .remove(&message_id)
            .expect("grouped message id exists");
        if poisoned_ids.contains(&message_id) {
            push_group_rejections(
                &group,
                WhatsAppStatusRejectionReason::ConflictingBatchEntries,
                &mut rejected,
            );
            continue;
        }
        let prior = tracker.as_deref().and_then(|t| t.recorded(&message_id));
        match simulate_status_group(prior, &group) {
            Ok(final_state) => {
                pending_updates.push(final_state);
                accepted.extend(group);
            }
            Err(reason) => push_group_rejections(&group, reason, &mut rejected),
        }
    }

    if let Some(t) = tracker {
        for final_state in &pending_updates {
            t.record(final_state);
        }
        t.record_rejections(&rejected);
    }
    WhatsAppStatusBatch { accepted, rejected }
}

fn group_statuses_by_id(
    parsed: Vec<WhatsAppStatusCallback>,
) -> (Vec<String>, HashMap<String, Vec<WhatsAppStatusCallback>>) {
    let mut order = Vec::new();
    let mut groups: HashMap<String, Vec<WhatsAppStatusCallback>> = HashMap::new();
    for item in parsed {
        if !groups.contains_key(&item.message_id) {
            order.push(item.message_id.clone());
        }
        groups
            .entry(item.message_id.clone())
            .or_default()
            .push(item);
    }
    (order, groups)
}

fn simulate_status_group(
    mut current: Option<WhatsAppStatusCallback>,
    group: &[WhatsAppStatusCallback],
) -> Result<WhatsAppStatusCallback, WhatsAppStatusRejectionReason> {
    for (idx, item) in group.iter().enumerate() {
        if let Some(prev) = &current {
            if let Err(reason) = validate_status_transition(prev, item) {
                return Err(if idx > 0 {
                    WhatsAppStatusRejectionReason::ConflictingBatchEntries
                } else {
                    reason
                });
            }
        }
        current = Some(item.clone());
    }
    Ok(current.expect("non-empty status group produces a final state"))
}

fn validate_status_transition(
    prev: &WhatsAppStatusCallback,
    next: &WhatsAppStatusCallback,
) -> Result<(), WhatsAppStatusRejectionReason> {
    if prev.recipient_id != next.recipient_id {
        return Err(WhatsAppStatusRejectionReason::RecipientMismatch);
    }
    if !prev.status.can_transition_to(next.status) {
        return Err(WhatsAppStatusRejectionReason::ContradictoryTransition);
    }
    if next.timestamp < prev.timestamp {
        return Err(WhatsAppStatusRejectionReason::TimestampRegression);
    }
    Ok(())
}

fn push_group_rejections(
    group: &[WhatsAppStatusCallback],
    reason: WhatsAppStatusRejectionReason,
    rejected: &mut Vec<RejectedStatusCallback>,
) {
    for item in group {
        rejected.push(RejectedStatusCallback {
            message_id: Some(item.message_id.clone()),
            reason,
        });
    }
}

fn optional_exact_str(value: Option<&Value>, expected: &str) -> bool {
    match value {
        None => true,
        Some(Value::String(actual)) => actual == expected,
        Some(_) => false,
    }
}

fn clean_non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .and_then(clean_str)
        .map(str::to_string)
}

fn extract_optional_id(item: &Value) -> Option<String> {
    item.as_object()
        .and_then(|obj| clean_non_empty_str(obj.get("id")))
}

fn parse_recipient_id(value: Option<&Value>) -> Option<String> {
    let raw = clean_non_empty_str(value)?;
    is_valid_cloud_recipient(&raw).then(|| normalize_cloud_recipient(&raw))
}

fn parse_unix_timestamp(value: Option<&Value>) -> Option<u64> {
    let parsed = match value? {
        Value::String(raw) => {
            let trimmed = clean_str(raw)?;
            if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            trimmed.parse::<u64>().ok()?
        }
        Value::Number(num) => num.as_u64()?,
        _ => return None,
    };
    (parsed > 0).then_some(parsed)
}

fn parse_status_errors(value: Option<&Value>) -> Option<Vec<i64>> {
    let Some(raw) = value.filter(|v| !v.is_null()) else {
        return Some(Vec::new());
    };
    let arr = raw.as_array()?;
    let mut codes = Vec::with_capacity(arr.len());
    for entry in arr {
        let code = entry
            .as_object()?
            .get("code")?
            .as_i64()
            .filter(|&c| c > 0)?;
        codes.push(code);
    }
    Some(codes)
}
