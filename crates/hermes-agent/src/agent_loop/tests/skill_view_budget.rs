fn skill_view_call(id: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        function: hermes_core::FunctionCall {
            name: "skill_view".into(),
            arguments: arguments.into(),
        },
        extra_content: None,
    }
}

#[test]
fn agent_turn_keeps_a_skill_whole_but_cuts_its_file_reads() {
    let body = "k".repeat(5_000);
    let returned = body.clone();
    let mut registry = ToolRegistry::new();
    registry.register(
        "skill_view",
        ToolSchema::new("skill_view", "View a skill", JsonSchema::new("object")),
        Arc::new(move |_args| Ok(returned.clone())),
    );
    let mut config = AgentConfig {
        max_turns: 3,
        skip_memory: true,
        skip_context_files: true,
        budget_pressure_enabled: false,
        budget: hermes_core::BudgetConfig {
            max_result_size_chars: 1_000,
            ..hermes_core::BudgetConfig::default()
        },
        ..AgentConfig::default()
    };
    let _home = isolate_route_learning_home(&mut config);
    // Asks for the skill and one of its files in one turn, then stops.
    let provider = Arc::new(PromptRecorder::default());
    *provider.first_calls.lock().expect("calls lock") = Some(vec![
        skill_view_call("view_skill", r#"{"name":"big"}"#),
        skill_view_call("view_file", r#"{"name":"big","file_path":"ref.md"}"#),
    ]);
    let agent = AgentLoop::new(config, Arc::new(registry), provider.clone());
    block_on(agent.run(vec![Message::user("use the big skill")], None)).expect("run");

    let seen = provider.seen.lock().expect("seen lock");
    let sent = |id: &str| {
        seen[1]
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .and_then(|m| m.content.clone())
            .unwrap_or_else(|| panic!("result {id} was not sent"))
    };
    assert_eq!(sent("view_skill"), body);
    assert_eq!(
        sent("view_file"),
        crate::budget::truncate_result(&body, 1_000)
    );
}

#[test]
fn skill_view_pruning_preserves_only_complete_successful_results() {
    let home = tempfile::tempdir().expect("temporary archive root");
    let mut ctx = ContextManager::new(1_000_000);
    ctx.set_tool_result_archive(home.path().join(tool_result_prune::PRUNED_SUBDIR));
    let calls =
        ["ok", "over", "failed", "reported", ""].map(|id| skill_view_call(id, r#"{"name":"big"}"#));
    let body = "s".repeat(tool_result_prune::MIN_RESULT_CHARS + 500);
    let mut results = [
        ToolResult::ok("ok", &body),
        ToolResult::ok(
            "over",
            "x".repeat(hermes_skills::MAX_SKILL_CONTENT_CHARS + 1),
        ),
        ToolResult::err("failed", &body),
        ToolResult::err("reported", format!("Error: {body}")),
        ToolResult::ok("", &body),
    ];
    let budget = BudgetConfig {
        max_result_size_chars: 10_000,
        max_aggregate_chars: 100_000,
    };
    budget::enforce_budget_for_calls(&mut results, &calls, &budget, None);
    let mut step = Message::assistant("");
    step.tool_calls = Some(calls.to_vec());
    ctx.add_message(step);
    for result in results {
        ctx.add_message(AgentLoop::tool_result_message_from_execution(
            &result, &calls,
        ));
    }
    let expected = format!("Error: {body}");
    for message in &ctx.get_messages()[3..5] {
        assert_eq!(
            message.content.as_deref(),
            Some(expected.as_str()),
            "mark failures once"
        );
    }
    for _ in 0..tool_result_prune::PROTECT_LAST_N {
        ctx.add_message(Message::user("next turn"));
    }
    let outcome = ctx.prune_tool_results("skill-prune", 1);
    assert_eq!(
        outcome.pruned, 4,
        "only the complete skill should be protected"
    );
    assert_eq!(
        ctx.get_messages()[1].content.as_deref(),
        Some(body.as_str())
    );
    for message in &ctx.get_messages()[2..6] {
        let text = message.content.as_deref().expect("archived result");
        assert!(
            tool_result_prune::has_archive_pointer(text),
            "{:?}",
            message.tool_call_id
        );
    }
}

#[test]
fn skill_view_file_errors_and_unrelated_errors_keep_their_text() {
    let mut other = skill_view_call("failed", r#"{"name":"s"}"#);
    other.function.name = "read_file".into();
    let file = skill_view_call("failed", r#"{"name":"s","file_path":"ref.md"}"#);
    for call in [other, file] {
        let result = ToolResult::err("failed", "unavailable");
        let message = AgentLoop::tool_result_message_from_execution(&result, &[call]);
        assert_eq!(message.content.as_deref(), Some("unavailable"));
    }
}
