//! # hermes-cron
//!
//! Cron job scheduler for Hermes Agent (Requirement 13).
//!
//! Provides a cron-based scheduler that can create, manage, persist, and
//! execute recurring agent tasks. Jobs are defined by a cron expression
//! schedule, an agent prompt, and optional skill/model/deliver configurations.

pub mod backend;
pub mod blueprints;
pub mod chronos;
pub mod cli_support;
pub mod completion;
pub mod inbox;
pub mod job;
mod lifecycle_guard;
pub mod owner;
pub mod persistence;
pub mod runner;
pub mod scheduler;
pub mod silent;
pub mod suggestions;

// Re-export primary types
pub use backend::ScheduledCronjobBackend;
pub use blueprints::{
    catalog as blueprint_catalog, fill_blueprint, get_blueprint, resolve_blueprint_command,
    AutomationBlueprint, BlueprintCommandAction, BlueprintFillError, BlueprintJobSpec,
    BlueprintSlot, BlueprintSlotKind,
};
pub use chronos::{
    verify_nas_fire_token, ChronosConfig, ChronosFireClaims, ChronosNasCronProvider,
};
pub use cli_support::{cron_scheduler_for_data_dir, MinimalCronLlm};
pub use completion::CronCompletionEvent;
pub use inbox::{
    publish_inbox_delivery, publish_inbox_delivery_with_ack, replay_pending_inbox_publications,
    replay_pending_inbox_publications_for_profile, CronInboxStore, InboxDeliveryConfig,
    InboxDeliveryRequest, InboxError, InboxItem, InboxItemKind, InboxLimits, InboxOwnerScope,
    InboxPage, PublicationStatus,
};
pub use job::{CronJob, DeliverConfig, DeliverTarget, JobStatus, ModelConfig};
pub use owner::{
    validate_and_intersect_owner, validate_owner_for_delivery,
    validate_owner_identity_and_delivery, validate_owner_update, CronJobOwner,
    LOCAL_CLI_OWNER_PLATFORM,
};
pub use persistence::{FileJobPersistence, JobPersistence, SqliteJobPersistence};
pub use runner::{configured_cron_tool_scope, CronRunner, CRON_HARD_DISABLED_TOOLS};
pub use scheduler::{CronError, CronScheduler, ManagedCronProvider};
pub use silent::{has_silent_control_marker, SILENT_CONTROL_MARKER};
pub use suggestions::{
    SuggestionError, SuggestionJobSpec, SuggestionRecord, SuggestionStatus, SuggestionStore,
    MAX_PENDING_SUGGESTIONS,
};

#[cfg(test)]
pub(crate) fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
