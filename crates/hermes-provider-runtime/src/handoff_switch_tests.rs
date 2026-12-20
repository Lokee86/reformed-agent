use super::*;
use hermes_core::authority::{
    ApprovalPolicy, ExecutionAttendance, ExecutionOrigin, NetworkPolicy, PermissionEnvelope,
    PermissionMode, PrincipalId, PrincipalKind, ProfileId,
};

fn base_session() -> SessionInvariants {
    let authority = ExecutionAuthority::try_new_with_permissions(
        ExecutionOrigin::Cli,
        PrincipalId::opaque(PrincipalKind::Cli, "operator"),
        ProfileId::default_profile(),
        ExecutionAttendance::Interactive,
        ApprovalPolicy::Strict,
        NetworkPolicy::Full,
        PermissionEnvelope::from_mode(PermissionMode::AutoAcceptEdits),
    )
    .expect("authority");
    SessionInvariants {
        session_id: "sess-1".into(),
        session_generation: 3,
        source_provider: "anthropic".into(),
        source_base_url: None,
        active_tool_calls: 0,
        authority,
        spent_usd: 1.25,
        max_spend_usd: Some(5.0),
    }
}

fn base_dest(provider: &str, base_url: Option<&str>) -> DestinationCapabilities {
    DestinationCapabilities {
        provider: provider.into(),
        model: "test-model".into(),
        base_url: base_url.map(str::to_string),
        context_window_tokens: 32_768,
        reserved_output_tokens: 4_096,
        safety_margin_tokens: 1_024,
        supports_images: true,
        supports_other_attachments: true,
    }
}

fn base_history() -> Vec<HistoryEntry> {
    vec![HistoryEntry::UserMessage {
        text: "Summarize auth flow".into(),
    }]
}

#[test]
fn enforces_active_tools_consent_cloud_policy_retries_and_attachments() {
    let mut sess = base_session();
    let hist = base_history();
    let dest_openai = base_dest("openai", None);

    sess.active_tool_calls = 1;
    let err = prepare_provider_handoff(&ProviderHandoffInput {
        trigger: HandoffTrigger::ProviderOrModelSwitch {
            explicit_cross_provider_consent: true,
        },
        session: &sess,
        destination: &dest_openai,
        cloud_policy: CloudEscalationPolicy::Allow,
        handoff_cap_tokens: 16_384,
        system_overhead_tokens: 1_024,
        original_objective: "Ship T3C",
        new_user_prompt: "Continue",
        attachments: &[],
        history: &hist,
    })
    .expect_err("active tool must block");
    assert_eq!(
        err,
        HandoffSwitchError::ActiveToolExecutionInProgress {
            active_tool_calls: 1
        }
    );

    sess.active_tool_calls = 0;
    let err = prepare_provider_handoff(&ProviderHandoffInput {
        trigger: HandoffTrigger::ProviderOrModelSwitch {
            explicit_cross_provider_consent: false,
        },
        session: &sess,
        destination: &dest_openai,
        cloud_policy: CloudEscalationPolicy::Allow,
        handoff_cap_tokens: 16_384,
        system_overhead_tokens: 1_024,
        original_objective: "Ship T3C",
        new_user_prompt: "Continue",
        attachments: &[],
        history: &hist,
    })
    .expect_err("missing consent must fail");
    assert!(matches!(
        err,
        HandoffSwitchError::CrossProviderConsentRequired { .. }
    ));

    // Same provider name with a different endpoint or case-sensitive path requires consent.
    let same_name_other_endpoint =
        base_dest("anthropic", Some("https://proxy.example.test/TenantA"));
    assert!(matches!(
        prepare_provider_handoff(&ProviderHandoffInput {
            trigger: HandoffTrigger::ContextExhaustion { prior_attempts: 0 },
            session: &sess,
            destination: &same_name_other_endpoint,
            cloud_policy: CloudEscalationPolicy::Allow,
            handoff_cap_tokens: 16_384,
            system_overhead_tokens: 1_024,
            original_objective: "Ship T3C",
            new_user_prompt: "Continue",
            attachments: &[],
            history: &hist,
        }),
        Err(HandoffSwitchError::CrossProviderConsentRequired { .. })
    ));
    let mut sess_ep = base_session();
    sess_ep.source_base_url = Some("https://proxy.example.test/TenantA".into());
    assert!(matches!(
        prepare_provider_handoff(&ProviderHandoffInput {
            trigger: HandoffTrigger::ProviderOrModelSwitch {
                explicit_cross_provider_consent: false,
            },
            session: &sess_ep,
            destination: &base_dest("anthropic", Some("https://proxy.example.test/tenanta")),
            cloud_policy: CloudEscalationPolicy::Allow,
            handoff_cap_tokens: 16_384,
            system_overhead_tokens: 1_024,
            original_objective: "Ship T3C",
            new_user_prompt: "Continue",
            attachments: &[],
            history: &hist,
        }),
        Err(HandoffSwitchError::CrossProviderConsentRequired { .. })
    ));

    assert_eq!(
        prepare_provider_handoff(&ProviderHandoffInput {
            trigger: HandoffTrigger::ContextExhaustion { prior_attempts: 1 },
            session: &sess,
            destination: &base_dest("anthropic", Some("  ")),
            cloud_policy: CloudEscalationPolicy::Allow,
            handoff_cap_tokens: 16_384,
            system_overhead_tokens: 1_024,
            original_objective: "Ship T3C",
            new_user_prompt: "Continue",
            attachments: &[],
            history: &hist,
        }),
        Err(HandoffSwitchError::ExhaustionRetryLimitReached { prior_attempts: 1 })
    );

    assert!(matches!(
        prepare_provider_handoff(&ProviderHandoffInput {
            trigger: HandoffTrigger::ProviderOrModelSwitch {
                explicit_cross_provider_consent: true,
            },
            session: &sess,
            destination: &dest_openai,
            cloud_policy: CloudEscalationPolicy::Never,
            handoff_cap_tokens: 16_384,
            system_overhead_tokens: 1_024,
            original_objective: "Ship T3C",
            new_user_prompt: "Continue",
            attachments: &[],
            history: &hist,
        }),
        Err(HandoffSwitchError::CloudEscalationBlocked { .. })
    ));

    let mut no_img = base_dest("anthropic", None);
    no_img.supports_images = false;
    let img = [AttachmentBudgetSpec {
        kind: AttachmentKind::Image,
        provider_tokens: Some(512),
        supported_by_destination: true,
    }];
    assert!(matches!(
        prepare_provider_handoff(&ProviderHandoffInput {
            trigger: HandoffTrigger::ContextExhaustion { prior_attempts: 0 },
            session: &sess,
            destination: &no_img,
            cloud_policy: CloudEscalationPolicy::Allow,
            handoff_cap_tokens: 16_384,
            system_overhead_tokens: 1_024,
            original_objective: "Ship T3C",
            new_user_prompt: "Continue",
            attachments: &img,
            history: &hist,
        }),
        Err(HandoffSwitchError::UnsupportedAttachment { kind: "image", .. })
    ));

    let mut no_other = base_dest("anthropic", None);
    no_other.supports_other_attachments = false;
    let other = [AttachmentBudgetSpec {
        kind: AttachmentKind::Other,
        provider_tokens: Some(256),
        supported_by_destination: true,
    }];
    assert!(matches!(
        prepare_provider_handoff(&ProviderHandoffInput {
            trigger: HandoffTrigger::ContextExhaustion { prior_attempts: 0 },
            session: &sess,
            destination: &no_other,
            cloud_policy: CloudEscalationPolicy::Allow,
            handoff_cap_tokens: 16_384,
            system_overhead_tokens: 1_024,
            original_objective: "Ship T3C",
            new_user_prompt: "Continue",
            attachments: &other,
            history: &hist,
        }),
        Err(HandoffSwitchError::UnsupportedAttachment { kind: "other", .. })
    ));
}

#[test]
fn preserves_authority_endpoint_prompt_budget_and_execution_boundary() {
    let sess = base_session();
    let hist = base_history();
    let att = [AttachmentBudgetSpec {
        kind: AttachmentKind::Image,
        provider_tokens: Some(512),
        supported_by_destination: true,
    }];
    let out = prepare_provider_handoff(&ProviderHandoffInput {
        trigger: HandoffTrigger::ProviderOrModelSwitch {
            explicit_cross_provider_consent: true,
        },
        session: &sess,
        destination: &base_dest("openai", Some("HTTPS://API.Example.Test/TenantA/")),
        cloud_policy: CloudEscalationPolicy::Allow,
        handoff_cap_tokens: 16_384,
        system_overhead_tokens: 1_024,
        original_objective: "Ship T3C",
        new_user_prompt: "Continue on new model",
        attachments: &att,
        history: &hist,
    })
    .expect("consented switch succeeds");

    assert!(out.cross_provider());
    assert_eq!(out.target_provider(), "openai");
    assert_eq!(out.target_model(), "test-model");
    assert_eq!(out.session_id(), "sess-1");
    assert_eq!(
        out.trigger(),
        HandoffTrigger::ProviderOrModelSwitch {
            explicit_cross_provider_consent: true
        }
    );
    assert_eq!(
        out.target_base_url(),
        Some("https://api.example.test/TenantA/")
    );
    assert_eq!(out.authority(), &sess.authority);
    assert_eq!(out.spent_usd(), 1.25);
    assert_eq!(out.max_spend_usd(), Some(5.0));
    assert_eq!(out.session_generation(), 3);
    assert!(!out.plan().selected_messages.is_empty());

    // Same-provider exhaustion recovery on attempt 0 succeeds.
    let same = prepare_provider_handoff(&ProviderHandoffInput {
        trigger: HandoffTrigger::ContextExhaustion { prior_attempts: 0 },
        session: &sess,
        destination: &base_dest("anthropic", None),
        cloud_policy: CloudEscalationPolicy::Allow,
        handoff_cap_tokens: 16_384,
        system_overhead_tokens: 1_024,
        original_objective: "Ship T3C",
        new_user_prompt: "Continue",
        attachments: &[],
        history: &hist,
    })
    .expect("same-provider exhaustion succeeds");
    assert!(!same.cross_provider());

    // ContextExhaustion cannot bypass retry enforcement by passing None.
    let mut bypass_sess = base_session();
    let bypass_before = bypass_sess.clone();
    assert!(matches!(
        same.apply_to_session(&mut bypass_sess, None),
        Err(HandoffSwitchError::ExecutionBoundaryChanged { .. })
    ));
    assert_eq!(bypass_sess, bypass_before);

    // ContextExhaustion consumes retry slot and advances generation atomically.
    let mut exh_sess = base_session();
    let mut exh_retries = 0u8;
    same.apply_to_session(&mut exh_sess, Some(&mut exh_retries))
        .expect("exhaustion apply succeeds");
    assert_eq!(exh_retries, 1);
    assert_eq!(exh_sess.session_generation, 4);

    // Exhausted retry slot fails with zero partial mutation.
    let mut exhausted_sess = base_session();
    let exhausted_before = exhausted_sess.clone();
    let mut max_retries = 1u8;
    assert_eq!(
        same.apply_to_session(&mut exhausted_sess, Some(&mut max_retries)),
        Err(HandoffSwitchError::ExhaustionRetryLimitReached { prior_attempts: 1 })
    );
    assert_eq!(exhausted_sess, exhausted_before);
    assert_eq!(max_retries, 1);

    // ProviderOrModelSwitch commits cleanly without touching exhaustion retry counter.
    let mut live_sess = base_session();
    out.apply_to_session(&mut live_sess, None)
        .expect("switch apply succeeds");
    assert_eq!(live_sess.source_provider, "openai");
    assert_eq!(
        live_sess.source_base_url.as_deref(),
        Some("https://api.example.test/TenantA/")
    );
    assert_eq!(live_sess.session_generation, 4);
    let mut with_counter = base_session();
    let mut available = 0;
    out.apply_to_session(&mut with_counter, Some(&mut available))
        .expect("a provider switch does not spend a retry");
    assert_eq!(available, 0);
    assert_eq!(with_counter, live_sess);
    let mut switch_capped = base_session();
    let switch_capped_before = switch_capped.clone();
    let mut capped_retries = 1u8;
    assert_eq!(
        out.apply_to_session(&mut switch_capped, Some(&mut capped_retries)),
        Err(HandoffSwitchError::ExhaustionRetryLimitReached { prior_attempts: 1 })
    );
    assert_eq!(switch_capped, switch_capped_before);
    assert_eq!(capped_retries, 1);

    // Active tools, generation drift and spend drift fail atomically via apply_to_session with zero mutation.
    let mut active_sess = base_session();
    active_sess.active_tool_calls = 1;
    let active_before = active_sess.clone();
    let mut active_retries = 0u8;
    assert!(matches!(
        out.apply_to_session(&mut active_sess, Some(&mut active_retries)),
        Err(HandoffSwitchError::ActiveToolExecutionInProgress {
            active_tool_calls: 1
        })
    ));
    assert_eq!(active_sess, active_before);
    assert_eq!(active_retries, 0);

    let assert_boundary_unchanged = |mut s: SessionInvariants| {
        let before = s.clone();
        let mut retries = 0u8;
        assert!(matches!(
            out.apply_to_session(&mut s, Some(&mut retries)),
            Err(HandoffSwitchError::ExecutionBoundaryChanged { .. })
        ));
        assert_eq!(s, before);
        assert_eq!(retries, 0);
    };
    let mut drifted_gen = base_session();
    drifted_gen.session_generation = 4;
    assert_boundary_unchanged(drifted_gen);

    let mut drifted_spend = base_session();
    drifted_spend.spent_usd = 2.0;
    assert_boundary_unchanged(drifted_spend);

    // Mismatched session identity, source recipient, authority or max_spend_usd all fail with zero mutation.
    let mut wrong_id = base_session();
    wrong_id.session_id = "other-session".into();
    assert_boundary_unchanged(wrong_id);

    let mut wrong_src = base_session();
    wrong_src.source_provider = "openai".into();
    assert_boundary_unchanged(wrong_src);

    let mut wrong_src_url = base_session();
    wrong_src_url.source_base_url = Some("https://other.example.test/v1".into());
    assert_boundary_unchanged(wrong_src_url);

    let mut wrong_auth = base_session();
    wrong_auth.authority = ExecutionAuthority::try_new_with_permissions(
        ExecutionOrigin::Cli,
        PrincipalId::opaque(PrincipalKind::Cli, "other-op"),
        ProfileId::default_profile(),
        ExecutionAttendance::Interactive,
        ApprovalPolicy::Strict,
        NetworkPolicy::Full,
        PermissionEnvelope::from_mode(PermissionMode::Supervised),
    )
    .expect("other authority");
    assert_boundary_unchanged(wrong_auth);

    let mut wrong_budget = base_session();
    wrong_budget.max_spend_usd = Some(999.0);
    assert_boundary_unchanged(wrong_budget);

    // Generation overflow at u64::MAX fails closed with zero mutation (including retry counter).
    let mut max_gen_sess = base_session();
    max_gen_sess.session_generation = u64::MAX;
    let max_gen_handoff = prepare_provider_handoff(&ProviderHandoffInput {
        trigger: HandoffTrigger::ContextExhaustion { prior_attempts: 0 },
        session: &max_gen_sess,
        destination: &base_dest("anthropic", None),
        cloud_policy: CloudEscalationPolicy::Allow,
        handoff_cap_tokens: 16_384,
        system_overhead_tokens: 1_024,
        original_objective: "Ship T3C",
        new_user_prompt: "Continue",
        attachments: &[],
        history: &hist,
    })
    .expect("prepare at u64::MAX");
    let max_gen_before = max_gen_sess.clone();
    let mut overflow_retries = 0u8;
    assert!(matches!(
        max_gen_handoff.apply_to_session(&mut max_gen_sess, Some(&mut overflow_retries)),
        Err(HandoffSwitchError::ExecutionBoundaryChanged { .. })
    ));
    assert_eq!(max_gen_sess, max_gen_before);
    assert_eq!(overflow_retries, 0);

    // Structured URL validation rejects userinfo, empty userinfo, non-UTF8-boundary prefixes,
    // backslash/triple-slash prefixes, bad schemes and bare strings without panicking.
    for bad_url in [
        "https://TenantA@proxy.example.test/v1",
        "https://@proxy.example.test/v1",
        "https://\t/@proxy.example.test/v1",
        "\thttps://proxy.example.test/v1",
        "\n",
        "https:///user@proxy.example.test/v1",
        "https:///proxy.example.test/v1",
        "https:\\\\proxy.example.test/v1",
        "https:a\u{00e9}xample.test",
        "https:a",
        "ftp://proxy.example.test/v1",
        "bare-endpoint",
    ] {
        assert!(matches!(
            normalize_endpoint(Some(bad_url)),
            Err(HandoffSwitchError::CloudEscalationBlocked { .. })
        ));
    }

    // Execution-boundary revalidation catches active tools, generation drift and spend drift.
    assert!(out.validate_execution_boundary(3, 0, 1.25).is_ok());
    assert!(matches!(
        out.validate_execution_boundary(3, 1, 1.25),
        Err(HandoffSwitchError::ActiveToolExecutionInProgress {
            active_tool_calls: 1
        })
    ));
    assert!(matches!(
        out.validate_execution_boundary(4, 0, 1.25),
        Err(HandoffSwitchError::ExecutionBoundaryChanged { .. })
    ));
    assert!(matches!(
        out.validate_execution_boundary(3, 0, 2.0),
        Err(HandoffSwitchError::ExecutionBoundaryChanged { .. })
    ));

    // Large new_user_prompt is accounted for by build_handoff and overflows tight context.
    let huge_prompt = "token ".repeat(4_000);
    let tight_ctx = DestinationCapabilities {
        context_window_tokens: 6_000,
        reserved_output_tokens: 1_000,
        safety_margin_tokens: 500,
        ..base_dest("anthropic", None)
    };
    let prompt_err = prepare_provider_handoff(&ProviderHandoffInput {
        trigger: HandoffTrigger::ContextExhaustion { prior_attempts: 0 },
        session: &sess,
        destination: &tight_ctx,
        cloud_policy: CloudEscalationPolicy::Allow,
        handoff_cap_tokens: 16_384,
        system_overhead_tokens: 1_000,
        original_objective: "Ship T3C",
        new_user_prompt: &huge_prompt,
        attachments: &[],
        history: &hist,
    })
    .expect_err("large prompt must exceed destination context");
    assert!(matches!(
        prompt_err,
        HandoffSwitchError::Handoff(HandoffError::MandatoryContentExceedsContext { .. })
    ));

    let msgs = [
        HandoffSwitchError::ActiveToolExecutionInProgress {
            active_tool_calls: 2,
        }
        .to_string(),
        HandoffSwitchError::ExecutionBoundaryChanged {
            reason: "drifted".into(),
        }
        .to_string(),
        HandoffSwitchError::ExhaustionRetryLimitReached { prior_attempts: 1 }.to_string(),
        HandoffSwitchError::CrossProviderConsentRequired {
            from: "anthropic".into(),
            to: "openai".into(),
        }
        .to_string(),
        HandoffSwitchError::CloudEscalationBlocked {
            reason: "blocked".into(),
        }
        .to_string(),
        HandoffSwitchError::UnsupportedAttachment {
            provider: "anthropic".into(),
            model: "test-model".into(),
            kind: "image",
        }
        .to_string(),
        prompt_err.to_string(),
    ];
    assert!(msgs.iter().all(|m| !m.is_empty()));
}
