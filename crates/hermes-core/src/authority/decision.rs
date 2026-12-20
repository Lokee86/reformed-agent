use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{
    ExecutionAttendance, ExecutionAuthority, ExecutionOrigin, PolicyRevision, PrincipalId,
    ProfileId, RequestId,
};

/// Closed semantic descriptor for security-relevant targets (never raw commands or secrets).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetDescriptor {
    ShipCodeGitPush,
    ShipCodeGhPrMerge,
    ShipCodeGhReleaseWrite,
    ShipCodeGhApiWrite,
    ShipCodeGithubHttpWrite,
    ShipCodePackagePublish,
    ShipCodeUnparsedWrapper,
    WinFloorDiskWipe,
    WinFloorDriveRootDelete,
    WinFloorSystemShutdown,
    WinFloorFetchThenRun,
    WinFloorEncodedPowershell,
    WinFloorUnparsedCommand,
    YoloEnable,
    YoloDisable,
    YoloBypass,
    ProtectedCommand,
}

impl TargetDescriptor {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ShipCodeGitPush => "ship_code:git_push",
            Self::ShipCodeGhPrMerge => "ship_code:gh_pr_merge",
            Self::ShipCodeGhReleaseWrite => "ship_code:gh_release_write",
            Self::ShipCodeGhApiWrite => "ship_code:gh_api_write",
            Self::ShipCodeGithubHttpWrite => "ship_code:github_http_write",
            Self::ShipCodePackagePublish => "ship_code:package_publish",
            Self::ShipCodeUnparsedWrapper => "ship_code:unparsed_wrapper",
            Self::WinFloorDiskWipe => "win_floor:disk_wipe",
            Self::WinFloorDriveRootDelete => "win_floor:drive_root_delete",
            Self::WinFloorSystemShutdown => "win_floor:system_shutdown",
            Self::WinFloorFetchThenRun => "win_floor:fetch_then_run",
            Self::WinFloorEncodedPowershell => "win_floor:encoded_powershell",
            Self::WinFloorUnparsedCommand => "win_floor:unparsed_command",
            Self::YoloEnable => "yolo_enable",
            Self::YoloDisable => "yolo_disable",
            Self::YoloBypass => "yolo_bypass",
            Self::ProtectedCommand => "protected_command",
        }
    }
}

/// Closed policy rule identifier for authoritative decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyRule {
    UnattendedShipCode,
    UnattendedWindowsFloor,
    CommandApproval,
    InteractiveApproval,
    YoloUnattendedRefused,
    YoloAdminRequired,
    YoloPrivateDmRequired,
    YoloAdminPrivateDm,
    YoloDisableAlwaysAllowed,
}

impl PolicyRule {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnattendedShipCode => "v1_1b:unattended_ship_code",
            Self::UnattendedWindowsFloor => "v1_1b:unattended_windows_floor",
            Self::CommandApproval => "v1_1b:command_approval",
            Self::InteractiveApproval => "v1_1b:interactive_approval",
            Self::YoloUnattendedRefused => "v1_1b:yolo_unattended_refused",
            Self::YoloAdminRequired => "v1_1b:yolo_admin_required",
            Self::YoloPrivateDmRequired => "v1_1b:yolo_private_dm_required",
            Self::YoloAdminPrivateDm => "v1_1b:yolo_admin_private_dm",
            Self::YoloDisableAlwaysAllowed => "v1_1b:yolo_disable_always_allowed",
        }
    }
}

/// Closed reason code for authoritative decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionReason {
    InteractiveApprovalRequired,
    YoloBypass,
    UserApproved,
    UserDenied,
    AuditSinkUnavailable,
    UnattendedOriginRefused,
    AdminPrivilegesRequired,
    SharedChatRefused,
    AdminEnabledYolo,
    SessionYoloDisabled,
}

impl DecisionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InteractiveApprovalRequired => "interactive_approval_required",
            Self::YoloBypass => "yolo_bypass",
            Self::UserApproved => "user_approved",
            Self::UserDenied => "user_denied",
            Self::AuditSinkUnavailable => "audit_sink_unavailable",
            Self::UnattendedOriginRefused => "unattended_origin_refused",
            Self::AdminPrivilegesRequired => "admin_privileges_required",
            Self::SharedChatRefused => "shared_chat_refused",
            Self::AdminEnabledYolo => "admin_enabled_yolo",
            Self::SessionYoloDisabled => "session_yolo_disabled",
        }
    }
}

/// Authoritative policy decision outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionOutcome {
    Approved,
    Denied,
    Escalated,
}

/// Closed taxonomy of security-relevant action kinds evaluated by execution authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    CommandExec,
    ShipCode,
    YoloToggle,
    McpToolCall,
    CloudEscalation,
    Uninstall,
}

/// Closed-vocabulary decision event produced by `V1-1B` policy enforcement and consumed
/// by `C2C-3` audit sinks. All semantic and identity fields are typed so raw commands,
/// secrets, and arbitrary strings cannot be represented.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityDecision {
    request_id: RequestId,
    principal: PrincipalId,
    origin: ExecutionOrigin,
    profile_id: ProfileId,
    attendance: ExecutionAttendance,
    action_kind: ActionKind,
    target_descriptor: TargetDescriptor,
    decision: DecisionOutcome,
    policy_rule: PolicyRule,
    policy_revision: PolicyRevision,
    reason: DecisionReason,
}

impl AuthorityDecision {
    #[allow(clippy::too_many_arguments)]
    pub fn from_authority(
        authority: &ExecutionAuthority,
        request_id: RequestId,
        action_kind: ActionKind,
        target_descriptor: TargetDescriptor,
        decision: DecisionOutcome,
        policy_rule: PolicyRule,
        policy_revision: PolicyRevision,
        reason: DecisionReason,
    ) -> Self {
        Self {
            request_id,
            principal: authority.principal().clone(),
            origin: authority.origin(),
            profile_id: authority.profile_id().clone(),
            attendance: authority.attendance(),
            action_kind,
            target_descriptor,
            decision,
            policy_rule,
            policy_revision,
            reason,
        }
    }

    pub fn request_id(&self) -> &RequestId {
        &self.request_id
    }
    pub fn principal(&self) -> &PrincipalId {
        &self.principal
    }
    pub fn origin(&self) -> ExecutionOrigin {
        self.origin
    }
    pub fn profile_id(&self) -> &ProfileId {
        &self.profile_id
    }
    pub fn attendance(&self) -> ExecutionAttendance {
        self.attendance
    }
    pub fn action_kind(&self) -> ActionKind {
        self.action_kind
    }
    pub fn target_descriptor(&self) -> TargetDescriptor {
        self.target_descriptor
    }
    pub fn decision(&self) -> DecisionOutcome {
        self.decision
    }
    pub fn policy_rule(&self) -> PolicyRule {
        self.policy_rule
    }
    pub fn policy_revision(&self) -> PolicyRevision {
        self.policy_revision
    }
    pub fn reason(&self) -> DecisionReason {
        self.reason
    }
}

/// Sink interface for observing or durably recording authoritative policy decisions.
/// Fail-closed sinks return `Err(reason)` when a decision cannot be durably persisted.
pub trait AuthorityDecisionSink: Send + Sync {
    fn record(&self, decision: &AuthorityDecision) -> Result<(), String>;
}

/// Default no-op sink used until a durable audit ledger sink (C2C-3) is configured.
#[derive(Debug, Default)]
pub struct NoopDecisionSink;

impl AuthorityDecisionSink for NoopDecisionSink {
    fn record(&self, _decision: &AuthorityDecision) -> Result<(), String> {
        Ok(())
    }
}

pub type SharedDecisionSink = Arc<dyn AuthorityDecisionSink>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{ApprovalPolicy, NetworkPolicy, PrincipalKind};

    #[test]
    fn unattended_authority_cannot_hold_yolo_and_child_narrowing_is_monotonic() {
        let principal = PrincipalId::opaque(PrincipalKind::Cron, "nightly");
        assert!(ExecutionAuthority::try_new(
            ExecutionOrigin::Cron,
            principal.clone(),
            ProfileId::default_profile(),
            ExecutionAttendance::Unattended,
            ApprovalPolicy::Yolo,
            NetworkPolicy::Restricted,
        )
        .is_err());

        let bad_json = format!(
            r#"{{"origin":"cron","principal":"{}","profile_id":"default","attendance":"unattended","approval_policy":"yolo","network_policy":"restricted"}}"#,
            principal.as_str()
        );
        assert!(serde_json::from_str::<ExecutionAuthority>(&bad_json).is_err());

        let parent = ExecutionAuthority::new(
            ExecutionOrigin::Cli,
            PrincipalId::opaque(PrincipalKind::Cli, "operator"),
            ProfileId::default_profile(),
            ExecutionAttendance::Interactive,
            ApprovalPolicy::Strict,
            NetworkPolicy::Restricted,
        );
        let child = parent.narrow_for_child(
            ExecutionOrigin::Subagent,
            ExecutionAttendance::Interactive,
            ApprovalPolicy::Yolo,
            NetworkPolicy::Full,
        );
        assert_eq!(child.approval_policy(), ApprovalPolicy::Strict);
        assert_eq!(child.network_policy(), NetworkPolicy::Restricted);
        assert!(!child.allows_yolo());
    }

    #[test]
    fn decision_event_uses_typed_opaque_ids_and_rejects_raw_text_in_json() {
        let p1 = PrincipalId::opaque(PrincipalKind::Cron, "job-a");
        let p2 = PrincipalId::opaque(PrincipalKind::Cron, "job-b");
        assert_ne!(p1, p2);
        assert!(p1.as_str().starts_with("cron:sha256:"));

        let auth = ExecutionAuthority::new(
            ExecutionOrigin::Cron,
            p1,
            ProfileId::try_new("work").unwrap(),
            ExecutionAttendance::Unattended,
            ApprovalPolicy::CronRecoverableApprove,
            NetworkPolicy::LocalOnly,
        );
        assert!(auth.allows_cron_recoverable_approve());
        assert!(!auth.allows_yolo());

        let ok = AuthorityDecision::from_authority(
            &auth,
            RequestId::opaque(crate::authority::RequestScope::Req, "r1"),
            ActionKind::ShipCode,
            TargetDescriptor::ShipCodeGitPush,
            DecisionOutcome::Denied,
            PolicyRule::UnattendedShipCode,
            PolicyRevision::V1,
            DecisionReason::InteractiveApprovalRequired,
        );
        let encoded = serde_json::to_string(&ok).expect("serialize");
        let decoded: AuthorityDecision = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, ok);
        assert!(NoopDecisionSink.record(&decoded).is_ok());

        // Raw secret-like string or raw command in JSON fails deserialization.
        let bad_principal = encoded.replace(ok.principal().as_str(), "sk-live-secret-token");
        assert!(serde_json::from_str::<AuthorityDecision>(&bad_principal).is_err());
        let bad_rev = encoded.replace("\"v1\"", "\"v999\"");
        assert!(serde_json::from_str::<AuthorityDecision>(&bad_rev).is_err());
    }
}
