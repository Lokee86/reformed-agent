use super::*;

fn base_budget(window: u64, cap: u64) -> HandoffBudgetInput {
    HandoffBudgetInput {
        handoff_cap: cap,
        destination_context_window: window,
        system_overhead_tokens: 1_000,
        new_prompt_tokens: 0,
        reserved_output_tokens: 1_000,
        safety_margin_tokens: 500,
    }
}

#[test]
fn token_cap_parsing_and_budget_formula_enforce_bounds_and_overflow() {
    assert_eq!(parse_handoff_token_cap(None), DEFAULT_HANDOFF_TOKEN_CAP);
    assert_eq!(
        parse_handoff_token_cap(Some("bad")),
        DEFAULT_HANDOFF_TOKEN_CAP
    );
    assert_eq!(parse_handoff_token_cap(Some("100")), MIN_HANDOFF_TOKEN_CAP);
    assert_eq!(
        parse_handoff_token_cap(Some("999999")),
        MAX_HANDOFF_TOKEN_CAP
    );
    assert_eq!(parse_handoff_token_cap(Some(" 24000 ")), 24_000);

    // min(C_handoff, W - S - P - O - M)
    let mut b = base_budget(32_000, 16_000);
    b.new_prompt_tokens = 500;
    assert_eq!(compute_history_budget(&b), Ok(16_000));

    let mut small_w = base_budget(8_000, 16_000);
    small_w.new_prompt_tokens = 500;
    assert_eq!(compute_history_budget(&small_w), Ok(5_000));

    let too_small = HandoffBudgetInput {
        handoff_cap: 16_000,
        destination_context_window: 2_000,
        system_overhead_tokens: 1_000,
        new_prompt_tokens: 600,
        reserved_output_tokens: 500,
        safety_margin_tokens: 100,
    };
    assert_eq!(
        compute_history_budget(&too_small),
        Err(HandoffError::MandatoryContentExceedsContext {
            required: 2_200,
            available: 2_000,
        })
    );

    let ovf = HandoffBudgetInput {
        handoff_cap: 16_000,
        destination_context_window: u64::MAX,
        system_overhead_tokens: u64::MAX,
        new_prompt_tokens: 1,
        reserved_output_tokens: 0,
        safety_margin_tokens: 0,
    };
    assert_eq!(
        compute_history_budget(&ovf),
        Err(HandoffError::BudgetOverflow)
    );

    assert_eq!(
        estimate_attachment_tokens(&AttachmentBudgetSpec {
            kind: AttachmentKind::Image,
            provider_tokens: None,
            supported_by_destination: true,
        }),
        Ok(FALLBACK_IMAGE_TOKENS)
    );
    assert_eq!(
        estimate_attachment_tokens(&AttachmentBudgetSpec {
            kind: AttachmentKind::Other,
            provider_tokens: None,
            supported_by_destination: true,
        }),
        Ok(FALLBACK_ATTACHMENT_TOKENS)
    );
    assert_eq!(
        estimate_attachment_tokens(&AttachmentBudgetSpec {
            kind: AttachmentKind::Image,
            provider_tokens: Some(1_200),
            supported_by_destination: true,
        }),
        Ok(1_200)
    );
    assert_eq!(
        estimate_attachment_tokens(&AttachmentBudgetSpec {
            kind: AttachmentKind::Other,
            provider_tokens: None,
            supported_by_destination: false,
        }),
        Err(HandoffError::UnsupportedAttachment {
            kind: AttachmentKind::Other
        })
    );
}

#[test]
fn build_handoff_preserves_order_marks_incomplete_sanitizes_tools_and_emits_pointer() {
    let huge_output = format!("a\x07\x00{}", "é".repeat(300));
    let req = HandoffRequest {
        session_id: "sess-abc".to_owned(),
        original_objective: "Migrate auth module safely".to_owned(),
        new_user_prompt: "Continue with the remaining tests".to_owned(),
        current_attachments: vec![AttachmentBudgetSpec {
            kind: AttachmentKind::Image,
            provider_tokens: Some(500),
            supported_by_destination: true,
        }],
        history: vec![
            HistoryEntry::UserMessage {
                text: "x".repeat(900),
            },
            HistoryEntry::ToolOutcome {
                tool_name: "terminal\x00".to_owned(),
                succeeded: false,
                summary: huge_output,
            },
            HistoryEntry::AssistantResponse {
                text: "Partial work before interrupt".to_owned(),
                incomplete: true,
            },
            HistoryEntry::AssistantResponse {
                text: "Completed step 1".to_owned(),
                incomplete: false,
            },
        ],
        // W = 3800, S+O+M = 2500, P = 549 -> remaining ~ 751 tokens -> keeps tail, omits oldest 900B entry.
        budget: base_budget(3_800, 16_000),
    };

    let plan = build_handoff(&req).expect("handoff plan");
    assert_eq!(plan.session_id, "sess-abc");
    assert_eq!(plan.original_objective, req.original_objective);
    assert_eq!(plan.new_user_prompt, req.new_user_prompt);
    assert_eq!(plan.omitted_entry_count, 2);
    assert_eq!(plan.selected_messages.len(), 2);
    assert!(plan.used_history_tokens <= plan.history_budget_tokens);
    assert_eq!(plan.selected_messages[0].role, HandoffRole::Assistant);
    assert!(plan.selected_messages[0].untrusted_historical_data);
    assert!(plan.selected_messages[0]
        .content
        .starts_with("[interrupted_partial_response — incomplete]"));
    assert_eq!(plan.selected_messages[1].content, "Completed step 1");
    let ptr = plan.retrieval_pointer.expect("retrieval pointer");
    assert_eq!(ptr.session_id, "sess-abc");
    assert_eq!(ptr.omitted_count, 2);

    // Direct tool-outcome rendering sanitizes control chars and stays strictly <= MAX_TOOL_SUMMARY_BYTES.
    let rendered_tool = render_history_entry(&req.history[1]);
    assert_eq!(rendered_tool.role, HandoffRole::Assistant);
    assert!(rendered_tool.untrusted_historical_data);
    assert!(rendered_tool
        .content
        .contains("status=error replay=forbidden"));
    assert!(rendered_tool.content.contains("...[truncated]"));
    assert!(!rendered_tool.content.contains('\x00'));
    let summary_body = rendered_tool
        .content
        .split_once('\n')
        .expect("header + summary")
        .1;
    assert!(summary_body.len() <= MAX_TOOL_SUMMARY_BYTES);

    let ok_tool = render_history_entry(&HistoryEntry::ToolOutcome {
        tool_name: "read_file".to_owned(),
        succeeded: true,
        summary: "42 lines read".to_owned(),
    });
    assert!(ok_tool.content.contains("status=ok replay=forbidden"));

    // All history fits -> no retrieval pointer.
    let generous = HandoffRequest {
        budget: base_budget(32_000, 16_000),
        ..req.clone()
    };
    let full_plan = build_handoff(&generous).expect("full plan");
    assert_eq!(full_plan.omitted_entry_count, 0);
    assert!(full_plan.retrieval_pointer.is_none());
    assert_eq!(full_plan.selected_messages.len(), 4);
    assert_eq!(full_plan.selected_messages[0].role, HandoffRole::User);
    assert!(!full_plan.selected_messages[0].untrusted_historical_data);
}

#[test]
fn build_handoff_fails_explicitly_on_invalid_or_oversized_mandatory_inputs() {
    let valid_req = HandoffRequest {
        session_id: "sess-1".to_owned(),
        original_objective: "Short goal".to_owned(),
        new_user_prompt: "Next step".to_owned(),
        current_attachments: Vec::new(),
        history: Vec::new(),
        budget: base_budget(32_000, 16_000),
    };

    assert_eq!(
        build_handoff(&HandoffRequest {
            session_id: "  ".to_owned(),
            ..valid_req.clone()
        }),
        Err(HandoffError::EmptySessionId)
    );
    assert_eq!(
        build_handoff(&HandoffRequest {
            new_user_prompt: "".to_owned(),
            ..valid_req.clone()
        }),
        Err(HandoffError::EmptyNewPrompt)
    );
    assert_eq!(
        build_handoff(&HandoffRequest {
            current_attachments: vec![AttachmentBudgetSpec {
                kind: AttachmentKind::Image,
                provider_tokens: None,
                supported_by_destination: false,
            }],
            ..valid_req.clone()
        }),
        Err(HandoffError::UnsupportedAttachment {
            kind: AttachmentKind::Image
        })
    );
    assert_eq!(
        build_handoff(&HandoffRequest {
            current_attachments: vec![AttachmentBudgetSpec {
                kind: AttachmentKind::Other,
                provider_tokens: Some(u64::MAX),
                supported_by_destination: true,
            }],
            ..valid_req.clone()
        }),
        Err(HandoffError::BudgetOverflow)
    );
    assert!(matches!(
        build_handoff(&HandoffRequest {
            original_objective: "x".repeat(2_000),
            budget: base_budget(3_000, 16_000),
            ..valid_req.clone()
        }),
        Err(HandoffError::ObjectiveExceedsHistoryBudget { .. })
    ));

    // Reproducer from ra-t3c-12-r1: objective fits alone, history cannot fit,
    // and objective + required retrieval pointer exceeds history_budget -> must error!
    let prompt = "Next step";
    let prompt_tokens = estimate_text_tokens(prompt);
    let obj_tokens = estimate_text_tokens("a");
    let tight_window = 1_000 + prompt_tokens + 1_000 + 500 + obj_tokens;
    assert!(matches!(
        build_handoff(&HandoffRequest {
            session_id: "s".to_owned(),
            original_objective: "a".to_owned(),
            new_user_prompt: prompt.to_owned(),
            history: vec![HistoryEntry::UserMessage {
                text: "too large for 17-token budget".to_owned(),
            }],
            budget: base_budget(tight_window, 16_000),
            ..valid_req.clone()
        }),
        Err(HandoffError::HistoryBudgetInsufficientForPointer { .. })
    ));

    // Exact-fit history without omission must succeed without reserving pointer overhead.
    let h1 = HistoryEntry::UserMessage {
        text: "first".to_owned(),
    };
    let h2 = HistoryEntry::AssistantResponse {
        text: "second".to_owned(),
        incomplete: false,
    };
    let exact_needed = estimate_text_tokens("goal")
        + estimate_text_tokens("first")
        + estimate_text_tokens("second");
    let exact_window = 1_000 + prompt_tokens + 1_000 + 500 + exact_needed;
    let exact_plan = build_handoff(&HandoffRequest {
        session_id: "sess-exact".to_owned(),
        original_objective: "goal".to_owned(),
        new_user_prompt: prompt.to_owned(),
        history: vec![h1, h2],
        budget: base_budget(exact_window, 16_000),
        ..valid_req
    })
    .expect("exact fit without pointer");
    assert_eq!(exact_plan.omitted_entry_count, 0);
    assert!(exact_plan.retrieval_pointer.is_none());
    assert_eq!(exact_plan.selected_messages.len(), 2);
    assert_eq!(exact_plan.used_history_tokens, exact_needed);
}
