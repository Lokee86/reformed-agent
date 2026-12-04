use super::*;

#[tokio::test]
async fn model_commands_select_persist_and_explain_models_offline() {
    if !crate::isolated_test_profile::enter(
        "commands::coverage_gen_commands_command_dispatch_model_model_capabilities::model_commands_select_persist_and_explain_models_offline",
    ) {
        return;
    }

    let home = hermes_config::hermes_home();
    let config_path = home.join("config.yaml");
    std::fs::write(
        &config_path,
        "model:
  default: studio-text
  provider: coverage-local
llm_providers:
  coverage-local:
    base_url: http://127.0.0.1:1/v1
    discover_models: false
    models: [studio-text, wattle-long]
    model_context_windows: {studio-text: 4096, wattle-long: 262144}
",
    )
    .expect("write isolated model catalogue");
    default_client().seed_cache(serde_json::json!({}));
    let cli = <crate::cli::Cli as clap::Parser>::try_parse_from(["hermes"]).expect("CLI arguments");
    let mut app = App::new(cli).await.expect("isolated model app");
    let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(crate::tui::StreamHandle::from(events)));

    assert_eq!(app.current_model, "coverage-local:studio-text");
    let before = std::fs::read(&config_path).expect("initial config");
    let rejected = handle_slash_command(
        &mut app,
        "/model",
        &["studio-text", "--min-context", "200000"],
    )
    .await;
    assert!(matches!(
        rejected,
        Err(AgentError::Config(message)) if message.contains("does not satisfy required capabilities")
    ));
    let why_not = handle_slash_command(
        &mut app,
        "/model",
        &["why-not", "studio-text", "--min-context", "200000"],
    )
    .await;
    assert!(matches!(why_not, Err(AgentError::Config(message))
        if message.contains("requirements: FAILED")
            && message.contains("alternatives: coverage-local:wattle-long")));
    assert_eq!(app.current_model, "coverage-local:studio-text");
    assert_eq!(
        std::fs::read(&config_path).expect("unchanged config"),
        before
    );

    let cases: &[(&[&str], &str)] = &[
        (&["backend", "show"], "Usage: /model backend show"),
        (&["harness", "coverage-local"], "Model/provider harness"),
        (&["refresh", "coverage-local"], "Model catalog refreshed"),
        (
            &["--provider", "coverage-local", "--min-context", "900000"],
            "No models for provider 'coverage-local' satisfy required capabilities",
        ),
        (
            &[
                "--provider",
                "coverage-local",
                "unused:wattle-long",
                "--min-context",
                "200000",
            ],
            "Capability constraints satisfied: context>=200000.",
        ),
        (
            &["explain", "--min-context", "200000"],
            "requirements: satisfied",
        ),
        (
            &["failover", "set", "coverage-local:studio-text"],
            "Failover chain set: coverage-local:studio-text",
        ),
        (&["failover", "clear"], "Cleared retry failover chain."),
    ];
    for (args, expected) in cases {
        let result = handle_slash_command(&mut app, "/model", args)
            .await
            .expect("model command");
        assert!(matches!(result, CommandResult::Handled));
        let output = app
            .ui_messages
            .last()
            .and_then(|row| row.message.content.as_deref())
            .expect("model command output");
        assert!(output.contains(expected), "{args:?}: {output}");
    }

    assert_eq!(app.current_model, "coverage-local:wattle-long");
    assert_eq!(std::env::var_os("HERMES_FALLBACK_MODEL"), None);
    assert_eq!(std::env::var_os("HERMES_FALLBACK_MODELS"), None);
    let saved: serde_yaml::Value =
        serde_yaml::from_slice(&std::fs::read(config_path).expect("saved config"))
            .expect("parse saved config");
    assert_eq!(saved["model"]["provider"].as_str(), Some("coverage-local"));
    assert_eq!(saved["model"]["default"].as_str(), Some("wattle-long"));
}

fn caps(tools: bool, vision: bool, reasoning: bool, ctx: u64) -> ResolvedModelCapabilities {
    ResolvedModelCapabilities {
        supports_tools: tools,
        supports_vision: vision,
        supports_reasoning: reasoning,
        context_window: ctx,
    }
}

#[test]
fn effective_min_context_long_context_with_explicit_value() {
    let low = ModelCapabilityRequirements {
        require_long_context: true,
        min_context_window: Some(1_000),
        ..Default::default()
    };
    assert_eq!(low.effective_min_context(), Some(128_000));

    let high = ModelCapabilityRequirements {
        require_long_context: true,
        min_context_window: Some(300_000),
        ..Default::default()
    };
    assert_eq!(high.effective_min_context(), Some(300_000));
}

#[test]
fn summary_lists_all_parts_or_none() {
    assert_eq!(ModelCapabilityRequirements::default().summary(), "none");

    let all = ModelCapabilityRequirements {
        require_tools: true,
        require_vision: true,
        require_reasoning: true,
        require_long_context: true,
        min_context_window: Some(200_000),
    };
    assert_eq!(all.summary(), "tools, vision, reasoning, context>=200000");

    let only_ctx = ModelCapabilityRequirements {
        min_context_window: Some(5_000),
        ..Default::default()
    };
    assert_eq!(only_ctx.summary(), "context>=5000");
}

#[test]
fn openai_codex_oauth_false_without_config_for_other_provider() {
    assert!(!provider_is_openai_codex_oauth("anthropic", None));
}

#[test]
fn resolve_display_context_window_uses_models_dev_then_fallback() {
    assert_eq!(
        resolve_display_context_window("zzz-prov", "unknown-model", None, Some(5_000)),
        5_000
    );
    let expected = get_model_context_length("zzz-prov:unknown-model");
    assert_eq!(
        resolve_display_context_window(" zzz-prov ", " unknown-model ", None, Some(0)),
        expected
    );
    assert_eq!(
        resolve_display_context_window("zzz-prov", "unknown-model", None, None),
        expected
    );
}

#[test]
fn parse_args_skips_empty_tokens_and_empty_cap_entries() {
    let (positional, req, provider) =
        parse_model_command_args(&["", "  ", "--cap", "tools,,vision", "gpt-x"]).unwrap();
    assert_eq!(positional, vec!["gpt-x".to_string()]);
    assert!(req.require_tools);
    assert!(req.require_vision);
    assert!(!req.require_reasoning);
    assert!(provider.is_none());
}

#[test]
fn parse_args_rejects_empty_provider() {
    let err = parse_model_command_args(&["--provider", "   "]).unwrap_err();
    assert!(matches!(
        err,
        AgentError::Config(ref msg) if msg.contains("provider override cannot be empty")
    ));
}

#[test]
fn parse_args_min_context_missing_value() {
    let err = parse_model_command_args(&["--min-context"]).unwrap_err();
    assert!(matches!(
        err,
        AgentError::Config(ref msg) if msg.contains("requires a numeric value")
    ));
}

#[test]
fn parse_args_min_context_invalid_value() {
    let err = parse_model_command_args(&["--min_context", "abc"]).unwrap_err();
    assert!(matches!(
        err,
        AgentError::Config(ref msg) if msg.contains("Invalid --min-context value 'abc'")
    ));
}

#[test]
fn model_meets_requirements_branches() {
    let tools = ModelCapabilityRequirements {
        require_tools: true,
        ..Default::default()
    };
    assert!(!model_meets_requirements(
        caps(false, true, true, 1_000_000),
        tools
    ));

    let reasoning = ModelCapabilityRequirements {
        require_reasoning: true,
        ..Default::default()
    };
    assert!(!model_meets_requirements(
        caps(true, true, false, 1_000_000),
        reasoning
    ));

    let ctx = ModelCapabilityRequirements {
        min_context_window: Some(1_000),
        ..Default::default()
    };
    assert!(!model_meets_requirements(caps(true, true, true, 500), ctx));
    assert!(model_meets_requirements(caps(true, true, true, 2_000), ctx));
}

#[test]
fn unmet_requirements_reports_tools_and_skips_satisfied_context() {
    let req = ModelCapabilityRequirements {
        require_tools: true,
        min_context_window: Some(1_000),
        ..Default::default()
    };
    let missing = unmet_model_requirements(caps(false, false, false, 2_000), req);
    assert_eq!(missing, vec!["tools".to_string()]);

    let missing = unmet_model_requirements(caps(false, false, false, 10), req);
    assert_eq!(
        missing,
        vec!["tools".to_string(), "context>=1000 (actual=10)".to_string()]
    );
}

#[test]
fn switch_request_whitespace_only_picks_provider() {
    let providers = ["openai"];
    assert_eq!(
        parse_model_switch_request(&["  ", " "], &providers),
        ModelSwitchRequest::PickProviderThenModel
    );
}

#[test]
fn nested_model_block_detection_variants() {
    let dir = tempfile::tempdir().unwrap();

    let blank = dir.path().join("blank.yaml");
    std::fs::write(&blank, "   \n\n").unwrap();
    assert!(!config_uses_nested_model_block(&blank).unwrap());

    let seq = dir.path().join("seq.yaml");
    std::fs::write(&seq, "- a\n- b\n").unwrap();
    assert!(!config_uses_nested_model_block(&seq).unwrap());

    let flat = dir.path().join("flat.yaml");
    std::fs::write(&flat, "model: openai:gpt-4o\n").unwrap();
    assert!(!config_uses_nested_model_block(&flat).unwrap());

    let nested = dir.path().join("nested.yaml");
    std::fs::write(&nested, "model:\n  default: gpt-4o\n  provider: openai\n").unwrap();
    assert!(config_uses_nested_model_block(&nested).unwrap());
}

#[test]
fn parse_failover_chain_dedupes_and_skips_empty() {
    let chain = parse_failover_chain("openai:gpt-4o, ,openai:gpt-4o,").unwrap();
    assert_eq!(chain.len(), 1);
    assert!(chain[0].contains("gpt-4o"));

    let empty = parse_failover_chain(" , ,").unwrap();
    assert!(empty.is_empty());
}
