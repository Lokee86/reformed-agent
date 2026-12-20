//! Caller-scoped ownership and fail-closed fire-time authorisation for cron jobs.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::job::{DeliverConfig, DeliverTarget};
use crate::runner::CRON_HARD_DISABLED_TOOLS;
use crate::scheduler::CronError;

/// Reserved trusted ownership platform assigned only by trusted local CLI paths.
pub const LOCAL_CLI_OWNER_PLATFORM: &str = "local_cli";

/// Recorded creator ownership and concrete tool-scope snapshot for a cron job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJobOwner {
    /// Originating platform identifier (for example `"local_cli"`, `"telegram"`, `"discord"`).
    pub platform: String,
    /// Originating chat or channel identifier for platform-originated jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    /// Originating user identifier for platform-originated jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// Concrete snapshot of canonical tool names authorised at job creation time.
    #[serde(default)]
    pub tool_scope: Vec<String>,
}

impl CronJobOwner {
    /// Construct a trusted local CLI owner with an explicit concrete tool scope.
    pub fn local_cli(tool_scope: Vec<String>) -> Self {
        Self {
            platform: LOCAL_CLI_OWNER_PLATFORM.to_string(),
            chat_id: None,
            user_id: None,
            tool_scope,
        }
    }

    /// True when this owner represents a trusted local CLI job.
    pub fn is_local_cli(&self) -> bool {
        self.platform
            .trim()
            .eq_ignore_ascii_case(LOCAL_CLI_OWNER_PLATFORM)
            && self.chat_id.is_none()
            && self.user_id.is_none()
    }
}

fn is_valid_owner_id(raw: Option<&str>) -> Option<&str> {
    let raw = raw?;
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('*') {
        return None;
    }
    Some(trimmed)
}

pub(crate) fn is_known_external_platform(platform: &str) -> bool {
    matches!(
        platform,
        "telegram"
            | "discord"
            | "slack"
            | "email"
            | "whatsapp"
            | "signal"
            | "matrix"
            | "mattermost"
            | "dingtalk"
            | "feishu"
            | "wecom"
            | "weixin"
            | "bluebubbles"
            | "sms"
            | "home_assistant"
            | "ntfy"
    )
}

pub(crate) fn same_owner_identity(a: &CronJobOwner, b: &CronJobOwner) -> bool {
    let same_platform = a.platform.trim().eq_ignore_ascii_case(b.platform.trim());
    let same_chat = a.chat_id.as_deref().map(str::trim) == b.chat_id.as_deref().map(str::trim);
    let same_user = a.user_id.as_deref().map(str::trim) == b.user_id.as_deref().map(str::trim);
    same_platform && same_chat && same_user
}

/// Prevent generic job updates from assigning ownership to legacy ownerless
/// jobs, clearing recorded ownership, reassigning identity or widening scope.
pub fn validate_owner_update(
    existing: Option<&CronJobOwner>,
    updated: Option<&CronJobOwner>,
) -> Result<(), CronError> {
    let Some(old) = existing else {
        if updated.is_some() {
            return Err(CronError::InvalidJob(
                "cron job update cannot adopt an ownerless job; recreate it explicitly".to_string(),
            ));
        }
        return Ok(());
    };
    let new = updated.ok_or_else(|| {
        CronError::InvalidJob("cron job update cannot clear recorded owner".to_string())
    })?;
    if !same_owner_identity(old, new) {
        return Err(CronError::InvalidJob(
            "cron job update cannot change recorded owner identity".to_string(),
        ));
    }
    let old_tools: HashSet<&str> = old.tool_scope.iter().map(|s| s.trim()).collect();
    for tool in &new.tool_scope {
        if !old_tools.contains(tool.trim()) {
            return Err(CronError::InvalidJob(format!(
                "cron job update cannot widen owner tool_scope with '{tool}'"
            )));
        }
    }
    Ok(())
}

/// Validate a job's recorded owner and optional delivery boundary, returning
/// the fire-validated [`CronJobOwner`].
///
/// Fails closed when `owner` is missing (`None`), malformed, lacks a concrete
/// `tool_scope`, uses a wildcard (`*`), attempts to deliver outside the
/// owner's authorised platform and chat boundary, or supplies a destination
/// override for [`DeliverTarget::Inbox`].
pub fn validate_owner_identity_and_delivery<'a>(
    owner: Option<&'a CronJobOwner>,
    deliver: Option<&DeliverConfig>,
) -> Result<&'a CronJobOwner, CronError> {
    let owner = owner.ok_or_else(|| {
        CronError::InvalidJob(
            "cron job has no recorded owner; adopt or recreate it before running".to_string(),
        )
    })?;

    let platform = owner.platform.trim().to_ascii_lowercase();
    if platform.is_empty() || platform.contains('*') || platform.chars().any(char::is_control) {
        return Err(CronError::InvalidJob(
            "cron job owner platform is empty or invalid".to_string(),
        ));
    }

    if platform == LOCAL_CLI_OWNER_PLATFORM {
        if owner.chat_id.is_some() || owner.user_id.is_some() {
            return Err(CronError::InvalidJob(
                "local_cli cron job owner must not set chat_id or user_id".to_string(),
            ));
        }
        if let Some(deliver) = deliver.filter(|d| d.target == DeliverTarget::Inbox) {
            validate_inbox_delivery(owner, deliver)?;
        }
    } else {
        if !is_known_external_platform(&platform) {
            return Err(CronError::InvalidJob(format!(
                "cron job owner platform '{platform}' is not an authorised external platform"
            )));
        }
        let chat_id = is_valid_owner_id(owner.chat_id.as_deref());
        let user_id = is_valid_owner_id(owner.user_id.as_deref());
        let (Some(chat_id), Some(_)) = (chat_id, user_id) else {
            return Err(CronError::InvalidJob(format!(
                "cron job owner for platform '{platform}' requires valid non-wildcard chat_id and user_id"
            )));
        };
        if let Some(deliver) = deliver.filter(|d| d.target == DeliverTarget::Inbox) {
            validate_inbox_delivery(owner, deliver)?;
        } else {
            validate_platform_delivery(&platform, chat_id, deliver)?;
        }
    }

    validate_owner_tool_scope(owner)?;
    Ok(owner)
}

fn validate_owner_tool_scope(owner: &CronJobOwner) -> Result<(), CronError> {
    if owner.tool_scope.is_empty() {
        return Err(CronError::InvalidJob(
            "cron job owner tool_scope cannot be empty".to_string(),
        ));
    }
    for raw_tool in &owner.tool_scope {
        let tool = raw_tool.trim();
        if tool.is_empty() || tool.contains('*') {
            return Err(CronError::InvalidJob(format!(
                "cron job owner tool_scope contains invalid or wildcard entry '{raw_tool}'"
            )));
        }
    }
    Ok(())
}

fn validate_inbox_delivery(owner: &CronJobOwner, deliver: &DeliverConfig) -> Result<(), CronError> {
    if deliver
        .platform
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        return Err(CronError::InvalidJob(
            "cron inbox delivery rejects destination overrides".to_string(),
        ));
    }
    crate::inbox::InboxOwnerScope::from_validated_owner("default", owner)
        .map(|_| ())
        .map_err(|e| CronError::InvalidJob(e.to_string()))
}

/// Fire-validate a recorded owner against a concrete delivery configuration
/// before delivering either a job result or a job error.
pub fn validate_owner_for_delivery<'a>(
    owner: Option<&'a CronJobOwner>,
    deliver: &DeliverConfig,
) -> Result<&'a CronJobOwner, CronError> {
    validate_owner_identity_and_delivery(owner, Some(deliver))
}

/// Validate that both the job's recorded owner and the supplied delivery owner
/// are valid for `deliver` and refer to the exact same owner identity.
pub fn validate_job_owner_for_delivery<'a>(
    job_owner: Option<&'a CronJobOwner>,
    supplied_owner: Option<&'a CronJobOwner>,
    deliver: &DeliverConfig,
) -> Result<&'a CronJobOwner, CronError> {
    let recorded = validate_owner_for_delivery(job_owner, deliver)?;
    let supplied = validate_owner_for_delivery(supplied_owner, deliver)?;
    if !same_owner_identity(recorded, supplied) {
        return Err(CronError::InvalidJob(
            "cron delivery owner does not match job's recorded owner".to_string(),
        ));
    }
    Ok(recorded)
}

/// Validate a job's recorded owner and compute its effective fire-time tool scope.
///
/// Fails closed when `owner` is missing (`None`), malformed, lacks a concrete
/// `tool_scope`, uses a wildcard (`*`), or attempts to deliver outside the
/// owner's authorised platform and chat boundary.
pub fn validate_and_intersect_owner(
    owner: Option<&CronJobOwner>,
    current_allowed: &HashSet<String>,
    deliver: Option<&DeliverConfig>,
) -> Result<HashSet<String>, CronError> {
    let owner = validate_owner_identity_and_delivery(owner, deliver)?;
    Ok(intersect_owner_tools(owner, current_allowed))
}

/// Intersect an already-validated owner's tool scope with `current_allowed`,
/// enforcing hard-disabled cron exclusions.
pub(crate) fn intersect_owner_tools(
    owner: &CronJobOwner,
    current_allowed: &HashSet<String>,
) -> HashSet<String> {
    owner
        .tool_scope
        .iter()
        .map(|s| s.trim())
        .filter(|tool| !CRON_HARD_DISABLED_TOOLS.contains(tool) && current_allowed.contains(*tool))
        .map(str::to_string)
        .collect()
}

fn validate_platform_delivery(
    owner_platform: &str,
    owner_chat_id: &str,
    deliver: Option<&DeliverConfig>,
) -> Result<(), CronError> {
    let Some(deliver) = deliver else {
        return Ok(());
    };
    let dest = deliver
        .platform
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if deliver.target == DeliverTarget::Origin {
        if let Some(dest) = dest {
            if dest != owner_chat_id {
                return Err(CronError::InvalidJob(format!(
                    "cron job delivery destination '{dest}' does not match owner chat_id"
                )));
            }
        }
        return Ok(());
    }
    let target_name = deliver_target_platform_name(&deliver.target);
    if target_name != owner_platform {
        return Err(CronError::InvalidJob(format!(
            "cron job delivery target '{target_name}' exceeds owner platform '{owner_platform}'"
        )));
    }
    let Some(dest) = dest else {
        return Err(CronError::InvalidJob(
            "cron job explicit platform delivery requires destination matching owner chat_id"
                .to_string(),
        ));
    };
    if dest != owner_chat_id {
        return Err(CronError::InvalidJob(format!(
            "cron job delivery destination '{dest}' does not match owner chat_id"
        )));
    }
    Ok(())
}

pub(crate) fn deliver_target_platform_name(target: &DeliverTarget) -> String {
    let raw = serde_json::to_value(target)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    if raw == "home_assistant" {
        raw
    } else {
        raw.replace('_', "")
    }
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;
