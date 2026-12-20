//! Durable two-phase Inbox delivery wiring for scheduled cron jobs.

use std::path::{Path, PathBuf};

use crate::inbox::{
    validate_segment, CronInboxStore, InboxDeliveryRequest, InboxError, InboxItem, InboxItemKind,
    InboxLimits, InboxOwnerScope, PublicationStatus,
};
use crate::job::{DeliverConfig, DeliverTarget};
use crate::owner::{validate_owner_for_delivery, CronJobOwner};
use crate::scheduler::CronError;
use crate::silent::has_silent_control_marker;

const DEFAULT_INBOX_PROFILE_ID: &str = "default";

/// Storage and retention settings for durable profile Inbox deliveries.
#[derive(Debug, Clone)]
pub struct InboxDeliveryConfig {
    pub db_path: PathBuf,
    pub profile_id: String,
    pub limits: InboxLimits,
}

impl InboxDeliveryConfig {
    /// Build a profile-scoped Inbox configuration rooted inside a cron data
    /// directory (for example `<HERMES_HOME>/cron/inbox.db`).
    #[must_use]
    pub fn for_cron_dir(cron_dir: &Path) -> Self {
        let profile_dir = cron_dir.parent().unwrap_or(cron_dir);
        Self {
            db_path: cron_dir.join("inbox.db"),
            profile_id: profile_id_from_dir(profile_dir),
            limits: InboxLimits::default(),
        }
    }
}

pub(crate) fn profile_id_from_dir(dir: &Path) -> String {
    dir.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| validate_segment("profile_id", name).ok())
        .unwrap_or_else(|| DEFAULT_INBOX_PROFILE_ID.to_string())
}

impl From<InboxError> for CronError {
    fn from(err: InboxError) -> Self {
        match err {
            InboxError::InvalidOwner(msg) | InboxError::InvalidPayload(msg) => {
                CronError::InvalidJob(msg)
            }
            other => CronError::Persistence(other.to_string()),
        }
    }
}

fn validate_request_identity(req: &InboxDeliveryRequest) -> Result<(), CronError> {
    if req.job_id.trim().is_empty() || req.run_id.trim().is_empty() {
        return Err(
            InboxError::InvalidPayload("job_id and run_id must be non-empty".to_string()).into(),
        );
    }
    Ok(())
}

fn should_suppress_inbox_item(kind: InboxItemKind, output: &str) -> bool {
    kind == InboxItemKind::Result && (output.trim().is_empty() || has_silent_control_marker(output))
}

fn commit_acknowledged_item(
    store: &mut CronInboxStore,
    scope: &InboxOwnerScope,
    item: &mut InboxItem,
) -> Result<(), CronError> {
    if !store.commit_published_by_id(scope, &item.id)? {
        return Err(CronError::Persistence(format!(
            "pending inbox item '{}' disappeared before publish commit",
            item.id
        )));
    }
    item.status = PublicationStatus::Published;
    Ok(())
}

/// Persist an Inbox delivery via two-phase publication:
/// 1. Fire-validate `owner`, `deliver`, scope, and request identifiers (fail closed).
/// 2. Suppress silent or empty `InboxItemKind::Result` payloads cleanly (`Ok(None)`),
///    never suppressing `InboxItemKind::Error` payloads.
/// 3. Atomically insert a `Pending` row via [`CronInboxStore::begin_pending_publication`].
/// 4. Return immediately if the deduplicated row is already `Published`.
/// 5. Invoke `ack` (if `ack` fails, the row remains durably `Pending` for replay).
/// 6. Transition the exact row ID to `Published` via [`CronInboxStore::commit_published_by_id`].
pub fn publish_inbox_delivery_with_ack<F>(
    config: &InboxDeliveryConfig,
    owner: Option<&CronJobOwner>,
    deliver: &DeliverConfig,
    req: &InboxDeliveryRequest,
    ack: F,
) -> Result<Option<InboxItem>, CronError>
where
    F: FnOnce(&InboxItem) -> Result<(), CronError>,
{
    if deliver.target != DeliverTarget::Inbox {
        return Err(CronError::InvalidJob(
            "inbox delivery requires DeliverTarget::Inbox".to_string(),
        ));
    }
    let validated = validate_owner_for_delivery(owner, deliver)?;
    let scope = InboxOwnerScope::from_validated_owner(&config.profile_id, validated)?;
    validate_request_identity(req)?;
    if should_suppress_inbox_item(req.kind, &req.output) {
        tracing::debug!("Suppressing silent cron Inbox delivery");
        return Ok(None);
    }
    let mut store = CronInboxStore::open(&config.db_path, config.limits)?;
    let mut item = store.begin_pending_publication(&scope, req)?;
    if item.status == PublicationStatus::Published {
        return Ok(Some(item));
    }
    ack(&item)?;
    commit_acknowledged_item(&mut store, &scope, &mut item)?;
    Ok(Some(item))
}

/// Persist and commit an Inbox delivery with immediate acknowledgement.
/// Returns `Ok(None)` when a silent or empty `InboxItemKind::Result` is suppressed.
pub fn publish_inbox_delivery(
    config: &InboxDeliveryConfig,
    owner: Option<&CronJobOwner>,
    deliver: &DeliverConfig,
    req: &InboxDeliveryRequest,
) -> Result<Option<InboxItem>, CronError> {
    publish_inbox_delivery_with_ack(config, owner, deliver, req, |_| Ok(()))
}

fn replay_scope_pending<F>(
    store: &mut CronInboxStore,
    scope: &InboxOwnerScope,
    ack: &mut F,
    committed: &mut Vec<InboxItem>,
) -> Result<(), CronError>
where
    F: FnMut(&InboxItem) -> Result<(), CronError>,
{
    for mut item in store.pending_publications_for_owner(scope)? {
        if should_suppress_inbox_item(item.kind, &item.output) {
            tracing::debug!("Discarding silent pending cron Inbox publication");
            store.delete_pending_by_id(scope, &item.id)?;
            continue;
        }
        ack(&item)?;
        commit_acknowledged_item(store, scope, &mut item)?;
        committed.push(item);
    }
    Ok(())
}

/// Replay unacknowledged (`Pending`) Inbox publications strictly for `owner`
/// without rerunning any cron job, discarding silent `Result` rows and
/// committing each audible item after `ack` succeeds.
pub fn replay_pending_inbox_publications<F>(
    config: &InboxDeliveryConfig,
    owner: Option<&CronJobOwner>,
    mut ack: F,
) -> Result<Vec<InboxItem>, CronError>
where
    F: FnMut(&InboxItem) -> Result<(), CronError>,
{
    let inbox_deliver = DeliverConfig {
        target: DeliverTarget::Inbox,
        platform: None,
    };
    let validated = validate_owner_for_delivery(owner, &inbox_deliver)?;
    let scope = InboxOwnerScope::from_validated_owner(&config.profile_id, validated)?;
    let mut store = CronInboxStore::open(&config.db_path, config.limits)?;
    let mut committed = Vec::new();
    replay_scope_pending(&mut store, &scope, &mut ack, &mut committed)?;
    Ok(committed)
}

fn replay_owner_pending<F>(
    store: &mut CronInboxStore,
    profile_id: &str,
    owner_key: &str,
    ack: &mut F,
    committed: &mut Vec<InboxItem>,
) -> Result<(), CronError>
where
    F: FnMut(&InboxItem) -> Result<(), CronError>,
{
    let scope = InboxOwnerScope::from_stored_scope(profile_id, owner_key)?;
    replay_scope_pending(store, &scope, ack, committed)
}

/// Replay all unacknowledged (`Pending`) Inbox publications strictly within
/// `config.profile_id` without rerunning any cron job, discarding silent `Result`
/// rows and isolating each stored owner scope so a corrupt row or failed
/// acknowledgement never strands other owners' valid pending rows, returning any
/// error after processing all owners.
pub fn replay_pending_inbox_publications_for_profile<F>(
    config: &InboxDeliveryConfig,
    mut ack: F,
) -> Result<Vec<InboxItem>, CronError>
where
    F: FnMut(&InboxItem) -> Result<(), CronError>,
{
    let mut store = CronInboxStore::open(&config.db_path, config.limits)?;
    let owner_keys = store.pending_owner_keys_for_profile(&config.profile_id)?;
    let mut committed = Vec::new();
    let mut first_err: Option<CronError> = None;
    for owner_entry in owner_keys {
        let result = owner_entry.map_err(CronError::from).and_then(|owner_key| {
            replay_owner_pending(
                &mut store,
                &config.profile_id,
                &owner_key,
                &mut ack,
                &mut committed,
            )
        });
        if let Err(err) = result {
            first_err.get_or_insert(err);
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(committed),
    }
}
