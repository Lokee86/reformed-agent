use super::*;

#[test]
fn parses_llama_server_supported_levels_and_rejects_negated_or_unsupported_entries() {
    let err = r#"reasoning_effort "medium" is not supported by the chat template, supported levels: low, high, xhigh"#;
    assert_eq!(
        parse_rejection_supported_efforts(err),
        vec!["low", "high", "xhigh"]
    );
    assert!(parse_rejection_supported_efforts("unsupported levels: low, high").is_empty());
    assert_eq!(
        parse_rejection_supported_efforts("Supported Level: minimal, high, high."),
        vec!["minimal", "high"]
    );
    // Complete comma-entry match: "not high" must never advertise "high".
    let negated = "supported levels: low, not high";
    assert_eq!(parse_rejection_supported_efforts(negated), vec!["low"]);
    let mut budget = ReasoningRejectionBudget::new();
    assert!(budget.try_begin_send());
    assert_eq!(
        budget.on_effort_rejected("xhigh", negated, &["high"], true),
        ReasoningRecoveryAction::GiveUp
    );
    assert_eq!(budget.sends(), 1);
}

#[test]
fn parses_vllm_quoted_supported_array_including_nested_escaped_quotes() {
    let vllm =
        r#"{"error":{"message":"invalid effort","supported":["none","low","high","low-latency"]}}"#;
    assert_eq!(
        parse_rejection_supported_efforts(vllm),
        vec!["none", "low", "high"]
    );
    let escaped = r#"nested: \"supported\": [\"minimal\", \"xhigh\"]"#;
    assert_eq!(
        parse_rejection_supported_efforts(escaped),
        vec!["minimal", "xhigh"]
    );
    assert_eq!(
        parse_rejection_supported_efforts("{'supported': ['low', 'max']}"),
        vec!["low", "max"]
    );
    assert_eq!(
        parse_rejection_supported_efforts(r#"{\"supported\":[\"low\",\"a\\\"b\"]}"#),
        vec!["low"]
    );
    assert_eq!(
        parse_rejection_supported_efforts(r#"{"supported":["low","a\"b"]}"#),
        vec!["low"]
    );
    assert_eq!(
        parse_rejection_supported_efforts(r#"{\"supported\":[\"a\\\\\",\"low\"]}"#),
        vec!["low"]
    );
    assert_eq!(
        parse_rejection_supported_efforts(r#"{"supported":["a\\","low"]}"#),
        vec!["low"]
    );
    assert_eq!(
        parse_rejection_supported_efforts(r#"{"supported":["a]b","low"]}"#),
        vec!["low"]
    );
    assert_eq!(
        parse_rejection_supported_efforts(r#"{\"supported\":[\"a]b\",\"low\"]}"#),
        vec!["low"]
    );
}

#[test]
fn rejects_malformed_embedded_or_negated_quoted_supported_arrays() {
    let embedded_escaped = r#"{\"supported\":[\"a\\\", 'high'] please\"]}"#;
    let embedded_plain = r#"{"supported":["a\", 'high'] please"]}"#;
    for rejected in [
        "values not supported: ['max', 'high']",
        r#"{"supported": []}"#,
        r#"{"supported": ["low",]}"#,
        r#"\"supported\": [\"low]"#,
        r#"\"supported\": [\"low"]"#,
        r#"\"supported\": [\"low\\"]"#,
        r#"{"supported": ["low""#,
        r#"{"supported": ["low]}"#,
        r#"{"supported": ["a]", "low"}"#,
        r#"{"supported": ["a],"#,
        r#"{"supported": ["low" "high"]}"#,
        r#""supported" = ["low"]"#,
        r#"{"supported_levels": ["low"]}"#,
        r#"{"supported": "low"}"#,
        r#"{"supported": ["not high"]}"#,
        r#"{"supported": ["not, 'high', please"]}"#,
        r#"{"supported": ["a\", \"high"]}"#,
        embedded_escaped,
        embedded_plain,
        r#"{"supported": [high]}"#,
        "supported: [\"low\"]",
        "supported levels are low, high",
    ] {
        assert!(parse_rejection_supported_efforts(rejected).is_empty());
    }
    for msg in [r#"{"supported":["not, 'high', please"]}"#, embedded_escaped] {
        let mut budget = ReasoningRejectionBudget::new();
        assert!(budget.try_begin_send());
        assert_eq!(
            budget.on_effort_rejected("xhigh", msg, &["high"], true),
            ReasoningRecoveryAction::GiveUp
        );
        assert_eq!(budget.sends(), 1);
    }
}

#[test]
fn unclosed_repeated_supported_arrays_fail_fast_in_linear_time() {
    let small = r#""supported":["#.repeat(2_000);
    let large = r#""supported":["#.repeat(4_000);
    assert!(parse_rejection_supported_efforts(&small).is_empty());
    assert!(parse_rejection_supported_efforts(&large).is_empty());
}

#[test]
fn classifies_unrelated_and_boundary_mismatch_rejections() {
    for (req, msg) in [
        (None, r#"{"message":"invalid reasoning_effort"}"#),
        (Some("high"), "500 internal server error"),
        (
            Some("high"),
            "invalid temperature=2.5 (request echoed reasoning_effort=high)",
        ),
        (
            Some("none"),
            r#"{"error":{"message":"invalid verbosity","supported":["low","high"]}}"#,
        ),
        (Some("none"), "invalid reasoning_effort_limit"),
        (Some("high"), "invalid reasoning_effort_limit"),
        (Some("high"), "invalid reasoning.budget"),
        (Some("high"), "invalid foo.reasoning"),
        (Some("high"), "invalid max_reasoning_effort"),
        (Some("high"), "non_invalid reasoning_effort"),
        (Some("high"), "reasoning_effort is invalidation"),
        (Some("high"), "reasoning_effort unsupported_flag"),
    ] {
        assert_eq!(
            classify_reasoning_rejection(req, msg),
            ReasoningRejectionKind::Unrelated
        );
    }
}

#[test]
fn classifies_cross_line_and_label_unrelated_rejections() {
    for msg in [
        "request fields: reasoning_effort\nverbosity is not supported; supported levels: low, high",
        "request fields: reasoning_effort verbosity is not supported; supported levels: low, high",
        "request fields: reasoning_effort\nunsupported verbosity; supported levels: low, high",
        "request fields: reasoning_effort\nunsupported\nverbosity; supported levels: low, high",
        "request fields: reasoning_effort=medium\nnot supported: verbosity; supported levels: low, high",
        "request fields: reasoning_effort=medium unsupported verbosity=verbose; supported levels: low, high",
        "request fields: reasoning_effort=medium\ndoes not support verbosity; supported levels: low, high",
        "request fields: reasoning_effort=medium\ndoes not support reasoning.budget; supported levels: low, high",
        "request fields: reasoning_effort=medium\ndoes not support thinking.budget; supported levels: low, high",
    ] {
        assert_eq!(
            classify_reasoning_rejection(Some("medium"), msg),
            ReasoningRejectionKind::Unrelated
        );
    }
}

#[test]
fn classifies_explicit_effort_and_disable_rejections() {
    for msg in [
        r#"{"error":{"message":"invalid reasoning_effort","supported":["low","high"]}}"#,
        r#"{"message":"invalid \"reasoning_effort\""}"#,
        "reasoning_effort unsupported",
        "reasoning_effort: unsupported",
        "reasoning_effort unsupported for this model",
        r#"reasoning_effort "medium" is not supported"#,
        "reasoning_effort medium is not supported",
    ] {
        assert_eq!(
            classify_reasoning_rejection(Some("xhigh"), msg),
            ReasoningRejectionKind::Effort
        );
    }
    for msg in [
        r#"{"error":{"message":"invalid reasoning_effort","supported":["low"]}}"#,
        "reasoning cannot be disabled",
        "cannot disable reasoning.",
    ] {
        assert_eq!(
            classify_reasoning_rejection(Some("none"), msg),
            ReasoningRejectionKind::Disable
        );
    }
}

#[test]
fn assignment_and_newline_effort_rejections_classify_and_clamp_to_low() {
    for msg in [
        "reasoning_effort=medium is not supported; supported levels: low, high",
        "reasoning_effort\nis not supported; supported levels: low, high",
        "reasoning_effort=medium\nis not supported; supported levels: low, high",
        "reasoning_effort unsupported at this endpoint; supported levels: low, high",
        "reasoning_effort unsupported because model fixed; supported levels: low, high",
        "reasoning_effort unsupported\nUse one of the supported levels: low, high",
        "reasoning_effort\ndoes not support medium; supported levels: low, high",
        "reasoning_effort\ndoes not support reasoning.effort; supported levels: low, high",
        "reasoning_effort\ndoes not support medium. Supported levels: low, high",
    ] {
        assert_eq!(
            classify_reasoning_rejection(Some("medium"), msg),
            ReasoningRejectionKind::Effort
        );
        let mut budget = ReasoningRejectionBudget::new();
        assert!(budget.try_begin_send());
        assert_eq!(
            budget.on_effort_rejected("medium", msg, &["low", "medium", "high"], true),
            ReasoningRecoveryAction::RetryEffort("low")
        );
    }
}

#[test]
fn clamps_to_nearest_wire_permitted_level_with_lower_tie_break() {
    let permitted = &["low", "medium", "high"];
    assert_eq!(
        clamp_effort_to_supported("medium", &["low", "high"], permitted),
        Some("low")
    );
    assert_eq!(
        clamp_effort_to_supported("medium", &["high", "low"], permitted),
        Some("low")
    );
    assert_eq!(
        clamp_effort_to_supported("xhigh", &["low", "high"], permitted),
        Some("high")
    );
    assert_eq!(
        clamp_effort_to_supported("xhigh", &["high", "max"], permitted),
        Some("high")
    );
    assert_eq!(
        clamp_effort_to_supported("high", &["high", "low"], permitted),
        None
    );
    assert_eq!(
        clamp_effort_to_supported("ultra", &["high"], permitted),
        None
    );
    assert_eq!(
        clamp_effort_to_supported("high", &["unknown", "max"], permitted),
        None
    );
}

#[test]
fn budget_gives_up_with_zero_retries_on_malformed_or_unchanged() {
    let permitted = &["low", "medium", "high"];

    let mut b_bad = ReasoningRejectionBudget::default();
    assert!(b_bad.try_begin_send());
    assert_eq!(
        b_bad.on_effort_rejected("xhigh", "bad request 400", permitted, true),
        ReasoningRecoveryAction::GiveUp
    );
    assert_eq!(b_bad.sends(), 1);

    let mut b_same = ReasoningRejectionBudget::new();
    assert!(b_same.try_begin_send());
    assert_eq!(
        b_same.on_effort_rejected("high", r#"{"supported":["high"]}"#, permitted, true),
        ReasoningRecoveryAction::GiveUp
    );
    assert_eq!(b_same.sends(), 1);
}

#[test]
fn budget_caps_retries_at_three_sends_and_handles_disable_rejection() {
    let permitted = &["low", "medium", "high"];
    let vllm_err = r#"{"supported":["low","high"]}"#;

    let mut b_opt = ReasoningRejectionBudget::new();
    assert!(b_opt.try_begin_send());
    assert_eq!(
        b_opt.on_effort_rejected("xhigh", vllm_err, permitted, true),
        ReasoningRecoveryAction::RetryEffort("high")
    );
    assert!(b_opt.try_begin_send());
    assert_eq!(
        b_opt.on_effort_rejected("high", vllm_err, permitted, true),
        ReasoningRecoveryAction::OmitReasoning
    );
    assert!(b_opt.try_begin_send());
    assert!(!b_opt.try_begin_send());
    assert_eq!(
        b_opt.on_effort_rejected("high", vllm_err, permitted, true),
        ReasoningRecoveryAction::GiveUp
    );
    assert_eq!(b_opt.sends(), 3);

    let mut b_req = ReasoningRejectionBudget::new();
    assert!(b_req.try_begin_send());
    assert_eq!(
        b_req.on_effort_rejected("xhigh", vllm_err, permitted, false),
        ReasoningRecoveryAction::RetryEffort("high")
    );
    assert!(b_req.try_begin_send());
    assert_eq!(
        b_req.on_effort_rejected("high", vllm_err, permitted, false),
        ReasoningRecoveryAction::GiveUp
    );
    assert_eq!(b_req.sends(), 2);

    let mut b_dis = ReasoningRejectionBudget::new();
    assert!(b_dis.try_begin_send());
    assert_eq!(
        b_dis.on_disable_rejected(),
        ReasoningRecoveryAction::OmitDisable
    );
    assert!(b_dis.try_begin_send());
    assert_eq!(b_dis.on_disable_rejected(), ReasoningRecoveryAction::GiveUp);
}
