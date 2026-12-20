//! Full branch coverage for `hermes_core::authority` types, descriptors and invariants.

use hermes_core::authority::{
    validate_audit_token, ActionKind, ApprovalPolicy, AuthorityDecision, DecisionOutcome,
    DecisionReason, ExecutionAttendance, ExecutionAuthority, ExecutionOrigin, NetworkPolicy,
    PolicyRevision, PolicyRule, PrincipalId, PrincipalKind, ProfileId, RequestId, RequestScope,
    TargetDescriptor,
};

#[test]
fn enum_descriptors_and_origins_cover_all_variants() {
    let origins = [
        (ExecutionOrigin::Cli, PrincipalKind::Cli, "cli"),
        (ExecutionOrigin::Gateway, PrincipalKind::Gateway, "gateway"),
        (ExecutionOrigin::Cron, PrincipalKind::Cron, "cron"),
        (ExecutionOrigin::Webhook, PrincipalKind::Webhook, "webhook"),
        (
            ExecutionOrigin::Subagent,
            PrincipalKind::Subagent,
            "subagent",
        ),
        (ExecutionOrigin::Desktop, PrincipalKind::Desktop, "desktop"),
    ];
    for (origin, kind, name) in origins {
        assert_eq!(origin.principal_kind(), kind);
        assert_eq!(kind.as_str(), name);
    }
    assert_eq!(PolicyRevision::V1.as_str(), "v1");

    let targets = [
        TargetDescriptor::ShipCodeGitPush,
        TargetDescriptor::ShipCodeGhPrMerge,
        TargetDescriptor::ShipCodeGhReleaseWrite,
        TargetDescriptor::ShipCodeGhApiWrite,
        TargetDescriptor::ShipCodeGithubHttpWrite,
        TargetDescriptor::ShipCodePackagePublish,
        TargetDescriptor::ShipCodeUnparsedWrapper,
        TargetDescriptor::WinFloorDiskWipe,
        TargetDescriptor::WinFloorDriveRootDelete,
        TargetDescriptor::WinFloorSystemShutdown,
        TargetDescriptor::WinFloorFetchThenRun,
        TargetDescriptor::WinFloorEncodedPowershell,
        TargetDescriptor::WinFloorUnparsedCommand,
        TargetDescriptor::YoloEnable,
        TargetDescriptor::YoloDisable,
        TargetDescriptor::YoloBypass,
        TargetDescriptor::ProtectedCommand,
    ];
    for t in targets {
        assert!(!t.as_str().is_empty());
    }

    let rules = [
        PolicyRule::UnattendedShipCode,
        PolicyRule::UnattendedWindowsFloor,
        PolicyRule::CommandApproval,
        PolicyRule::InteractiveApproval,
        PolicyRule::YoloUnattendedRefused,
        PolicyRule::YoloAdminRequired,
        PolicyRule::YoloPrivateDmRequired,
        PolicyRule::YoloAdminPrivateDm,
        PolicyRule::YoloDisableAlwaysAllowed,
    ];
    for r in rules {
        assert!(r.as_str().starts_with("v1_1b:"));
    }

    let reasons = [
        DecisionReason::InteractiveApprovalRequired,
        DecisionReason::YoloBypass,
        DecisionReason::UserApproved,
        DecisionReason::UserDenied,
        DecisionReason::AuditSinkUnavailable,
        DecisionReason::UnattendedOriginRefused,
        DecisionReason::AdminPrivilegesRequired,
        DecisionReason::SharedChatRefused,
        DecisionReason::AdminEnabledYolo,
        DecisionReason::SessionYoloDisabled,
    ];
    for r in reasons {
        assert!(!r.as_str().is_empty());
    }
}

#[test]
fn opaque_ids_validation_and_serde_cover_valid_and_invalid_paths() {
    assert!(validate_audit_token("").is_err());
    assert!(validate_audit_token(&"a".repeat(65)).is_err());
    assert!(validate_audit_token("https://evil.example").is_err());
    assert!(validate_audit_token("UPPER_CASE").is_err());
    assert!(validate_audit_token("cli:sha256:0123456789abcdef").is_ok());

    assert!(ProfileId::try_new("").is_err());
    assert!(ProfileId::try_new(&"a".repeat(33)).is_err());
    assert!(ProfileId::try_new("Bad Profile!").is_err());
    assert_eq!(ProfileId::try_new("work_1-a").unwrap().as_str(), "work_1-a");
    assert_eq!(ProfileId::opaque("default").as_str(), "default");
    assert!(ProfileId::opaque("team/prod")
        .as_str()
        .starts_with("profile:sha256:"));
    assert!(serde_json::from_str::<ProfileId>("\"INVALID!\"").is_err());

    let gen_id = RequestId::generate(RequestScope::Req);
    assert!(gen_id.as_str().starts_with("req:"));
    let json_uuid = serde_json::to_string(&gen_id).unwrap();
    let roundtrip: RequestId = serde_json::from_str(&json_uuid).unwrap();
    assert_eq!(roundtrip, gen_id);
    assert!(serde_json::from_str::<RequestId>("\"bad:not-a-uuid\"").is_err());
    assert!(serde_json::from_str::<RequestId>("\"nocolon\"").is_err());
}

#[test]
fn execution_authority_invariants_and_decision_getters() {
    let principal = PrincipalId::opaque(PrincipalKind::Cli, "alice");
    let profile = ProfileId::opaque("work");

    assert!(ExecutionAuthority::try_new(
        ExecutionOrigin::Cli,
        principal.clone(),
        profile.clone(),
        ExecutionAttendance::Unattended,
        ApprovalPolicy::Yolo,
        NetworkPolicy::Full,
    )
    .is_err());

    assert!(ExecutionAuthority::try_new(
        ExecutionOrigin::Cli,
        principal.clone(),
        profile.clone(),
        ExecutionAttendance::Interactive,
        ApprovalPolicy::CronRecoverableApprove,
        NetworkPolicy::Full,
    )
    .is_err());

    let clamped = ExecutionAuthority::new(
        ExecutionOrigin::Cli,
        principal.clone(),
        profile.clone(),
        ExecutionAttendance::Interactive,
        ApprovalPolicy::CronRecoverableApprove,
        NetworkPolicy::Full,
    );
    assert_eq!(clamped.approval_policy(), ApprovalPolicy::Strict);

    let cron_auth = ExecutionAuthority::try_new(
        ExecutionOrigin::Cron,
        PrincipalId::opaque(PrincipalKind::Cron, "job-1"),
        profile.clone(),
        ExecutionAttendance::Unattended,
        ApprovalPolicy::CronRecoverableApprove,
        NetworkPolicy::Restricted,
    )
    .unwrap();
    let child = cron_auth.narrow_for_child(
        ExecutionOrigin::Subagent,
        ExecutionAttendance::Unattended,
        ApprovalPolicy::CronRecoverableApprove,
        NetworkPolicy::Full,
    );
    assert_eq!(child.approval_policy(), ApprovalPolicy::Strict);

    let req_id = RequestId::opaque(RequestScope::Cmd, "k1");
    let decision = AuthorityDecision::from_authority(
        &cron_auth,
        req_id.clone(),
        ActionKind::CommandExec,
        TargetDescriptor::ProtectedCommand,
        DecisionOutcome::Denied,
        PolicyRule::CommandApproval,
        PolicyRevision::V1,
        DecisionReason::InteractiveApprovalRequired,
    );
    assert_eq!(decision.request_id(), &req_id);
    assert_eq!(decision.origin(), ExecutionOrigin::Cron);
    assert_eq!(decision.profile_id(), &profile);
    assert_eq!(decision.attendance(), ExecutionAttendance::Unattended);
    assert_eq!(
        decision.target_descriptor(),
        TargetDescriptor::ProtectedCommand
    );
    assert_eq!(decision.policy_revision(), PolicyRevision::V1);
    assert_eq!(
        decision.reason(),
        DecisionReason::InteractiveApprovalRequired
    );
}
