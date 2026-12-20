use std::collections::BTreeSet;

use super::*;

#[test]
fn permission_mode_ordering_parse_and_clamp() {
    assert_eq!(PermissionMode::default(), PermissionMode::Supervised);
    assert!(PermissionMode::Supervised < PermissionMode::AutoAcceptEdits);
    assert!(PermissionMode::AutoAcceptEdits < PermissionMode::Auto);
    assert!(PermissionMode::Auto < PermissionMode::FullAccess);

    for mode in PermissionMode::ALL {
        assert_eq!(PermissionMode::parse(mode.as_str()), Some(mode));
        assert_eq!(mode.to_string(), mode.as_str());
        assert_eq!(mode.as_str().parse::<PermissionMode>(), Ok(mode));
        let json = serde_json::to_string(&mode).expect("serialize mode");
        let roundtrip: PermissionMode = serde_json::from_str(&json).expect("deserialize mode");
        assert_eq!(roundtrip, mode);
    }

    assert_eq!(
        PermissionMode::parse("  AUTO-ACCEPT-EDITS "),
        Some(PermissionMode::AutoAcceptEdits)
    );
    assert_eq!(
        PermissionMode::parse("full-access"),
        Some(PermissionMode::FullAccess)
    );
    assert_eq!(PermissionMode::parse("root"), None);
    assert!("invalid".parse::<PermissionMode>().is_err());

    assert_eq!(
        PermissionMode::FullAccess.clamp(PermissionMode::AutoAcceptEdits),
        PermissionMode::AutoAcceptEdits
    );
    assert_eq!(
        PermissionMode::Supervised.clamp(PermissionMode::Auto),
        PermissionMode::Supervised
    );
    assert!(PermissionMode::Auto.is_within(PermissionMode::Auto));
    assert!(!PermissionMode::FullAccess.is_within(PermissionMode::Auto));
}

#[test]
fn baseline_matrix_matches_specification_and_is_monotonic() {
    use ActionClass::*;
    use ExecutionDecision::*;
    use PermissionMode::*;

    assert_eq!(Supervised.baseline_decision(ReadOnly), Allow);
    assert_eq!(
        Supervised.baseline_decision(ConfinedWorkspaceEdit),
        RequireApproval
    );
    assert_eq!(
        AutoAcceptEdits.baseline_decision(ConfinedWorkspaceEdit),
        Allow
    );
    assert_eq!(
        AutoAcceptEdits.baseline_decision(ClassifiedSafeCommand),
        RequireApproval
    );
    assert_eq!(Auto.baseline_decision(ClassifiedSafeCommand), Allow);
    assert_eq!(
        Auto.baseline_decision(UnclassifiedShellCommand),
        RequireApproval
    );
    assert_eq!(
        FullAccess.baseline_decision(UnclassifiedShellCommand),
        Allow
    );
    assert_eq!(FullAccess.baseline_decision(ExternalMutation), Allow);
    assert_eq!(Auto.baseline_decision(GitHookExecution), RequireApproval);
    assert_eq!(FullAccess.baseline_decision(GitHookExecution), Allow);

    for mode in PermissionMode::ALL {
        assert_eq!(mode.baseline_decision(HardlineViolation), Deny);
        assert_eq!(mode.baseline_decision(Unknown), RequireApproval);
    }

    for action in ActionClass::ALL {
        for pair in PermissionMode::ALL.windows(2) {
            let lo = pair[0].baseline_decision(action);
            let hi = pair[1].baseline_decision(action);
            assert!(hi <= lo);
        }
    }

    assert_eq!(Allow.combine(RequireApproval), RequireApproval);
    assert_eq!(RequireApproval.combine(Deny), Deny);
    assert_eq!(Deny.combine(Allow), Deny);
    assert_eq!(ActionClass::default(), Unknown);
}

#[test]
fn envelope_narrow_intersect_and_execution_authority_composition() {
    let base = PermissionEnvelope::from_mode(PermissionMode::FullAccess);
    assert!(base.allow_git_hooks_without_prompt());
    assert_eq!(base.generation(), 0);
    assert_eq!(base.narrow(&AuthorityConstraint::default()), base);

    let narrowed = base.narrow(&AuthorityConstraint {
        max_mode: PermissionMode::Auto,
        deny_actions: BTreeSet::from([ActionClass::ExternalMutation]),
        require_approval_for: BTreeSet::from([ActionClass::ClassifiedSafeCommand]),
        require_git_hook_approval: true,
        bump_generation: false,
    });
    assert!(narrowed.is_subset_of(&base));
    assert_eq!(narrowed.effective_mode(), PermissionMode::Auto);
    assert!(!narrowed.allow_git_hooks_without_prompt());
    assert_eq!(narrowed.generation(), 1);
    assert_eq!(
        narrowed.evaluate(ActionClass::ExternalMutation),
        ExecutionDecision::Deny
    );
    assert_eq!(
        narrowed.evaluate(ActionClass::ClassifiedSafeCommand),
        ExecutionDecision::RequireApproval
    );
    assert_eq!(
        narrowed.evaluate(ActionClass::GitHookExecution),
        ExecutionDecision::RequireApproval
    );

    // Attempting to widen cannot restore mode or remove denials.
    let widened = narrowed.narrow(&AuthorityConstraint {
        max_mode: PermissionMode::FullAccess,
        bump_generation: true,
        ..AuthorityConstraint::default()
    });
    assert_eq!(widened.effective_mode(), PermissionMode::Auto);
    assert_eq!(widened.generation(), 2);
    assert!(widened.is_subset_of(&narrowed));

    // Symmetric intersection is commutative, idempotent, and subset of both.
    let other = PermissionEnvelope::from_mode(PermissionMode::AutoAcceptEdits).narrow(
        &AuthorityConstraint {
            max_mode: PermissionMode::AutoAcceptEdits,
            require_approval_for: BTreeSet::from([ActionClass::ConfinedWorkspaceEdit]),
            ..AuthorityConstraint::default()
        },
    );
    let ab = narrowed.intersect(&other);
    let ba = other.intersect(&narrowed);
    assert_eq!(ab, ba);
    assert!(ab.is_subset_of(&narrowed));
    assert!(ab.is_subset_of(&other));
    assert_eq!(ab.intersect(&ab), ab);
    assert_eq!(base.intersect(&base), base);

    // FullAccess still honors explicit hook approval, mandatory approvals, and denials.
    let guarded = base.narrow(&AuthorityConstraint {
        max_mode: PermissionMode::FullAccess,
        deny_actions: BTreeSet::from([ActionClass::Unknown]),
        require_approval_for: BTreeSet::from([ActionClass::UnclassifiedShellCommand]),
        require_git_hook_approval: true,
        bump_generation: false,
    });
    assert_eq!(
        guarded.evaluate(ActionClass::GitHookExecution),
        ExecutionDecision::RequireApproval
    );
    assert_eq!(
        guarded.evaluate(ActionClass::UnclassifiedShellCommand),
        ExecutionDecision::RequireApproval
    );
    assert_eq!(
        guarded.evaluate(ActionClass::Unknown),
        ExecutionDecision::Deny
    );
    assert_eq!(
        guarded.evaluate(ActionClass::HardlineViolation),
        ExecutionDecision::Deny
    );

    // ExecutionAuthority integration: Unattended cannot hold FullAccess, child narrowing clamps.
    let principal = PrincipalId::opaque(PrincipalKind::Cli, "operator");
    assert!(ExecutionAuthority::try_new_with_permissions(
        ExecutionOrigin::Cron,
        principal.clone(),
        ProfileId::default_profile(),
        ExecutionAttendance::Unattended,
        ApprovalPolicy::Strict,
        NetworkPolicy::LocalOnly,
        PermissionEnvelope::from_mode(PermissionMode::FullAccess),
    )
    .is_err());

    let interactive = ExecutionAuthority::try_new_with_permissions(
        ExecutionOrigin::Cli,
        principal.clone(),
        ProfileId::default_profile(),
        ExecutionAttendance::Interactive,
        ApprovalPolicy::Strict,
        NetworkPolicy::Full,
        PermissionEnvelope::from_mode(PermissionMode::FullAccess),
    )
    .expect("interactive full_access");
    assert_eq!(
        interactive.permission_envelope().effective_mode(),
        PermissionMode::FullAccess
    );
    assert_eq!(
        interactive.evaluate_action(ActionClass::UnclassifiedShellCommand),
        ExecutionDecision::Allow
    );

    let child_unattended = interactive.narrow_for_child(
        ExecutionOrigin::Subagent,
        ExecutionAttendance::Unattended,
        ApprovalPolicy::Strict,
        NetworkPolicy::LocalOnly,
    );
    assert_eq!(
        child_unattended.permission_envelope().effective_mode(),
        PermissionMode::Auto
    );
    let child_gen = child_unattended.permission_envelope().generation();
    // Intersecting with a broader/zero-generation envelope cannot escalate or roll back generation.
    let no_escalate = child_unattended
        .intersect_permissions(&PermissionEnvelope::from_mode(PermissionMode::FullAccess));
    assert_eq!(
        no_escalate.permission_envelope().effective_mode(),
        PermissionMode::Auto
    );
    assert!(no_escalate.permission_envelope().generation() >= child_gen);
    assert!(no_escalate
        .permission_envelope()
        .is_subset_of(child_unattended.permission_envelope()));

    let child_interactive = interactive.narrow_for_child(
        ExecutionOrigin::Cli,
        ExecutionAttendance::Interactive,
        ApprovalPolicy::Strict,
        NetworkPolicy::Full,
    );
    assert_eq!(
        child_interactive.permission_envelope().effective_mode(),
        PermissionMode::FullAccess
    );

    let tighter = interactive.narrow_permissions(&AuthorityConstraint {
        max_mode: PermissionMode::Supervised,
        deny_actions: BTreeSet::from([ActionClass::ExternalMutation]),
        ..AuthorityConstraint::default()
    });
    assert_eq!(
        tighter.evaluate_action(ActionClass::ConfinedWorkspaceEdit),
        ExecutionDecision::RequireApproval
    );
    // Intersecting with unrestricted FullAccess cannot remove inherited denial or widen mode.
    let still_tight =
        tighter.intersect_permissions(&PermissionEnvelope::from_mode(PermissionMode::FullAccess));
    assert_eq!(
        still_tight.evaluate_action(ActionClass::ExternalMutation),
        ExecutionDecision::Deny
    );
    assert_eq!(
        still_tight.permission_envelope().effective_mode(),
        PermissionMode::Supervised
    );
    assert!(
        still_tight.permission_envelope().generation()
            >= tighter.permission_envelope().generation()
    );

    // Deserialization rejects inconsistent allow_git_hooks_without_prompt below FullAccess.
    let bad_env_json = serde_json::json!({
        "effective_mode": "auto",
        "allow_git_hooks_without_prompt": true
    });
    assert!(serde_json::from_value::<PermissionEnvelope>(bad_env_json).is_err());

    let valid_env_json = serde_json::json!({
        "effective_mode": "full_access",
        "allow_git_hooks_without_prompt": true,
        "generation": 3
    });
    let parsed_env: PermissionEnvelope =
        serde_json::from_value(valid_env_json).expect("valid full_access envelope");
    assert!(parsed_env.allow_git_hooks_without_prompt());
    assert_eq!(parsed_env.generation(), 3);

    // Backward-compatible deserialization without `permission_envelope` defaults to Supervised.
    let legacy_json = serde_json::json!({
        "origin": "cli",
        "principal": principal.as_str(),
        "profile_id": "default",
        "attendance": "interactive",
        "approval_policy": "strict",
        "network_policy": "full"
    });
    let deserialized: ExecutionAuthority =
        serde_json::from_value(legacy_json).expect("legacy json");
    assert_eq!(
        deserialized.permission_envelope().effective_mode(),
        PermissionMode::Supervised
    );
    assert!(deserialized
        .permission_envelope()
        .denied_actions()
        .is_empty());
    assert!(deserialized
        .permission_envelope()
        .mandatory_approvals()
        .is_empty());
    assert_eq!(
        serde_json::to_string(&AuthoritySource::MachinePolicy).expect("ser"),
        "\"machine_policy\""
    );
}
