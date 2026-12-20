//! SQLite-backed, owner-scoped durable profile Inbox for scheduled cron jobs.
//!
//! Enforces strict `(profile_id, owner_key)` isolation derived from a
//! fire-validated [`CronJobOwner`], atomic `(profile_id, owner_key, job_id, run_id)`
//! deduplication for crash/restart publication replay, UTF-8-safe preview and
//! payload caps, same-owner oldest pruning, and fail-closed profile quota
//! rejection (never evicting another owner's entries).

pub mod delivery;
pub mod store;

use serde::{Deserialize, Serialize};

use crate::job::CronJob;
use crate::owner::{is_known_external_platform, CronJobOwner, LOCAL_CLI_OWNER_PLATFORM};

pub use delivery::{
    publish_inbox_delivery, publish_inbox_delivery_with_ack, replay_pending_inbox_publications,
    replay_pending_inbox_publications_for_profile, InboxDeliveryConfig,
};
pub use store::CronInboxStore;

/// Kind of scheduled job delivery recorded in the durable Inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxItemKind {
    Result,
    Error,
}

impl InboxItemKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Result => "result",
            Self::Error => "error",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self, InboxError> {
        match raw {
            "result" => Ok(Self::Result),
            "error" => Ok(Self::Error),
            other => Err(InboxError::Corrupted(format!(
                "unknown inbox kind: {other}"
            ))),
        }
    }
}

/// Two-phase publication state so crash/restart replay never duplicates items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationStatus {
    Pending,
    Published,
}

impl PublicationStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Published => "published",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self, InboxError> {
        match raw {
            "pending" => Ok(Self::Pending),
            "published" => Ok(Self::Published),
            other => Err(InboxError::Corrupted(format!(
                "unknown publication status: {other}"
            ))),
        }
    }
}

/// Immutable owner scope derived strictly from a validated [`CronJobOwner`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InboxOwnerScope {
    profile_id: String,
    owner_key: String,
}

pub(crate) fn validate_segment(label: &str, raw: &str) -> Result<String, InboxError> {
    if raw.chars().any(char::is_control) {
        return Err(InboxError::InvalidOwner(format!(
            "{label} contains control characters"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('*') || trimmed.contains(':') {
        return Err(InboxError::InvalidOwner(format!(
            "{label} must be non-empty without '*' or ':'"
        )));
    }
    Ok(trimmed.to_string())
}

impl InboxOwnerScope {
    /// Derive an immutable inbox scope from a trusted `profile_id` and
    /// fire-validated `owner`. Rejects ownerless jobs, unknown platforms,
    /// control characters, wildcards and non-local `local_cli` spoofing.
    pub fn from_validated_owner(
        profile_id: &str,
        owner: &CronJobOwner,
    ) -> Result<Self, InboxError> {
        let profile = validate_segment("profile_id", profile_id)?;
        let platform = validate_segment("platform", &owner.platform)?.to_ascii_lowercase();
        let owner_key = if platform == LOCAL_CLI_OWNER_PLATFORM {
            if !owner.is_local_cli() {
                return Err(InboxError::InvalidOwner(
                    "local_cli inbox scope cannot carry chat_id or user_id".to_string(),
                ));
            }
            LOCAL_CLI_OWNER_PLATFORM.to_string()
        } else {
            if !is_known_external_platform(&platform) {
                return Err(InboxError::InvalidOwner(format!(
                    "unknown inbox owner platform '{platform}'"
                )));
            }
            let chat = owner
                .chat_id
                .as_deref()
                .ok_or_else(|| {
                    InboxError::InvalidOwner("external inbox owner requires chat_id".to_string())
                })
                .and_then(|v| validate_segment("chat_id", v))?;
            let user = owner
                .user_id
                .as_deref()
                .ok_or_else(|| {
                    InboxError::InvalidOwner("external inbox owner requires user_id".to_string())
                })
                .and_then(|v| validate_segment("user_id", v))?;
            format!("{platform}:{chat}:{user}")
        };
        Ok(Self {
            profile_id: profile,
            owner_key,
        })
    }

    pub(crate) fn from_stored_scope(profile_id: &str, owner_key: &str) -> Result<Self, InboxError> {
        let owner = if owner_key == LOCAL_CLI_OWNER_PLATFORM {
            CronJobOwner::local_cli(Vec::new())
        } else {
            let mut parts = owner_key.split(':');
            let (Some(platform), Some(chat), Some(user), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(InboxError::Corrupted(format!(
                    "invalid stored inbox owner_key '{owner_key}'"
                )));
            };
            CronJobOwner {
                platform: platform.to_string(),
                chat_id: Some(chat.to_string()),
                user_id: Some(user.to_string()),
                tool_scope: Vec::new(),
            }
        };
        let scope = Self::from_validated_owner(profile_id, &owner)?;
        if scope.owner_key() != owner_key {
            return Err(InboxError::Corrupted(format!(
                "non-canonical stored inbox owner_key '{owner_key}'"
            )));
        }
        Ok(scope)
    }

    #[must_use]
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    #[must_use]
    pub fn owner_key(&self) -> &str {
        &self.owner_key
    }
}

/// Retention and payload limits enforced atomically on every insert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboxLimits {
    pub max_preview_bytes: usize,
    pub max_output_bytes: usize,
    pub max_rows_per_owner: usize,
    pub max_bytes_per_owner: usize,
    pub max_rows_per_profile: usize,
    pub max_bytes_per_profile: usize,
}

impl Default for InboxLimits {
    fn default() -> Self {
        Self {
            max_preview_bytes: 280,
            max_output_bytes: 65_536,
            max_rows_per_owner: 200,
            max_bytes_per_owner: 4 * 1024 * 1024,
            max_rows_per_profile: 1_000,
            max_bytes_per_profile: 16 * 1024 * 1024,
        }
    }
}

/// Input payload for recording one scheduled job delivery.
#[derive(Debug, Clone)]
pub struct InboxDeliveryRequest {
    pub job_id: String,
    pub job_name: Option<String>,
    pub run_id: String,
    pub session_id: Option<String>,
    pub kind: InboxItemKind,
    pub output: String,
}

impl InboxDeliveryRequest {
    /// Build a delivery request from a scheduled job and run identifier.
    #[must_use]
    pub fn for_job(
        job: &CronJob,
        run_id: impl Into<String>,
        kind: InboxItemKind,
        output: String,
    ) -> Self {
        Self {
            job_id: job.id.clone(),
            job_name: job.name.clone(),
            run_id: run_id.into(),
            session_id: None,
            kind,
            output,
        }
    }
}

/// One persisted Inbox entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxItem {
    pub id: String,
    pub profile_id: String,
    pub owner_key: String,
    pub job_id: String,
    pub job_name: Option<String>,
    pub run_id: String,
    pub session_id: Option<String>,
    pub kind: InboxItemKind,
    pub preview: String,
    pub output: String,
    pub status: PublicationStatus,
    pub unread: bool,
    pub delivered_at: String,
    pub read_at: Option<String>,
}

/// One cursor-paginated slice of durable inbox results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxPage {
    pub items: Vec<InboxItem>,
    pub next_cursor: Option<String>,
}

/// Errors returned by [`CronInboxStore`].
#[derive(Debug, thiserror::Error)]
pub enum InboxError {
    #[error("invalid inbox owner or scope: {0}")]
    InvalidOwner(String),
    #[error("invalid inbox delivery payload: {0}")]
    InvalidPayload(String),
    #[error("profile inbox quota exceeded (refusing to evict other owners)")]
    ProfileQuotaExceeded,
    #[error("corrupted inbox record: {0}")]
    Corrupted(String),
    #[error("inbox I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite inbox error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

pub(crate) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod store_tests;

#[cfg(test)]
#[path = "store_edge_tests.rs"]
mod store_edge_tests;

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod delivery_tests;

#[cfg(test)]
#[path = "delivery_recovery_tests.rs"]
mod delivery_recovery_tests;
