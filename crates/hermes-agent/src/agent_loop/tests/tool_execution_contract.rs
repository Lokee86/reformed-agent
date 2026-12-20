#[test]
fn agent_turn_continues_past_acknowledgements_and_pairs_textual_tool_results() {
    const TOOL_REPLY: &str = "The fixture note is ready.";

    #[derive(Default)]
    struct TextReplyProvider {
        requests: Mutex<Vec<(bool, Vec<Message>)>>,
    }

    impl TextReplyProvider {
        fn next_reply(&self, streaming: bool, messages: &[Message]) -> &'static str {
            let mut requests = self.requests.lock().unwrap();
            requests.push((streaming, messages.to_vec()));
            match requests.len() {
                1 => "I'll inspect the project note.",
                2 => "I will read the fixture note.",
                3 => concat!(
                    "The first note is ready.\n",
                    r#"<tool_call name="fixture_echo"><argument name="text">seed inventory</argument></tool_call>"#,
                ),
                4 => concat!(
                    "The fixture note is ready.\n",
                    r#"<tool_call name="fixture_echo"><argument name="text">seed recount</argument></tool_call>"#,
                ),
                5 => "<thinking>Finish without adding another visible reply.</thinking>",
                n => panic!("unexpected fixture request {n}"),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for TextReplyProvider {
        async fn chat_completion(
            &self,
            messages: &[Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&Value>,
        ) -> Result<hermes_core::LlmResponse, AgentError> {
            Ok(hermes_core::LlmResponse {
                message: Message::assistant(self.next_reply(false, messages)),
                usage: None,
                model: "fixture-model".into(),
                finish_reason: Some("stop".into()),
            })
        }

        fn chat_completion_stream(
            &self,
            messages: &[Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&Value>,
        ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
            futures::stream::iter([
                Ok(stream_chunk_content(self.next_reply(true, messages))),
                Ok(stream_chunk_finish("stop")),
            ])
            .boxed()
        }
    }

    let _env = env_test_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let schema = ToolSchema::new(
        "fixture_echo",
        "Echo a local note",
        JsonSchema::new("object"),
    );
    let mut registry = ToolRegistry::new();
    let long_note = "seed recount ".repeat(300);
    let recount = long_note.clone();
    registry.register(
        "fixture_echo",
        schema.clone(),
        Arc::new(move |args| {
            let text = args["text"].as_str().unwrap();
            if text == "seed recount" {
                Ok(recount.clone())
            } else {
                Ok(text.to_string())
            }
        }),
    );
    let registry = Arc::new(registry);
    let context_budget = ContextManager::default_budget().max_context_chars();
    for streaming in [false, true] {
        let mut config = AgentConfig {
            max_turns: 6,
            isolated: true,
            skip_memory: true,
            skip_context_files: true,
            budget_pressure_enabled: false,
            stored_system_prompt: Some("Local fixture session".into()),
            ..Default::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        let provider = Arc::new(TextReplyProvider::default());
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let recorded = warnings.clone();
        let agent = AgentLoop::new(config, registry.clone(), provider.clone()).with_callbacks(
            AgentCallbacks {
                status_callback: Some(Arc::new(move |kind, message| {
                    if kind == "lifecycle" && message.starts_with("Context pressure ") {
                        recorded.lock().unwrap().push(message.to_string());
                    }
                })),
                ..Default::default()
            },
        );
        let input = vec![
            Message::assistant("x".repeat(context_budget * 3 / 4)),
            Message::user("Read the project note using fixture_echo."),
        ];
        let schemas = Some(vec![schema.clone()]);
        let result = if streaming {
            runtime.block_on(agent.run_stream(input, schemas, Some(Box::new(|_| {}))))
        } else {
            runtime.block_on(agent.run(input, schemas))
        }
        .unwrap();

        assert!(result.finished_naturally, "streaming={streaming}");
        assert!(result.tool_errors.is_empty(), "streaming={streaming}");
        assert!(
            result.compressed_transcripts.is_empty(),
            "streaming={streaming}"
        );
        let warnings = warnings.lock().unwrap();
        // The recount crosses the higher tier with less than a five-point rise.
        // Only a tier upgrade can produce both warnings at that distance.
        let [first_warning, second_warning] = warnings.as_slice() else {
            panic!("expected 2 pressure warnings with streaming={streaming}: {warnings:?}");
        };
        let percent = |warning: &str| {
            warning
                .strip_prefix("Context pressure ")
                .and_then(|text| text.split_once("% of compaction threshold"))
                .and_then(|(value, _)| value.parse::<u32>().ok())
                .expect("reported context pressure percentage")
        };
        let lower = percent(first_warning);
        let higher = percent(second_warning);
        assert!(
            (85..95).contains(&lower) && (95..100).contains(&higher) && higher - lower < 5,
            "streaming={streaming}: {warnings:?}"
        );
        let requests = provider.requests.lock().unwrap();
        let [_, (_, first_retry), (_, second_retry), (_, after_first_tool), (_, after_second_tool)] =
            requests.as_slice()
        else {
            panic!("expected 5 fixture requests with streaming={streaming}");
        };
        assert!(requests
            .iter()
            .all(|(called_streaming, _)| *called_streaming == streaming));
        for request in [first_retry, second_retry] {
            let last = request.last().unwrap();
            assert_eq!(last.role, MessageRole::User);
            assert_eq!(last.content.as_deref(), Some(CODEX_CONTINUE_USER_MESSAGE));
        }
        let calls: Vec<_> = result
            .messages
            .iter()
            .filter_map(|message| message.tool_calls.as_ref())
            .flatten()
            .collect();
        let [first_call, second_call] = calls.as_slice() else {
            panic!("expected two persisted tool calls with streaming={streaming}");
        };
        for (call, request, expected) in [
            (first_call, after_first_tool, "seed inventory"),
            (second_call, after_second_tool, long_note.as_str()),
        ] {
            let last = request.last().unwrap();
            assert_eq!(last.role, MessageRole::Tool);
            assert_eq!(last.content.as_deref(), Some(expected));
            assert_eq!(call.function.name, "fixture_echo");
            assert_eq!(last.tool_call_id.as_deref(), Some(call.id.as_str()));
        }
        let final_reply = result.messages.last().unwrap();
        assert_eq!(final_reply.role, MessageRole::Assistant);
        assert_eq!(final_reply.content.as_deref(), Some(TOOL_REPLY));
    }
}

#[test]
fn terminal_delegate_passes_depth_and_remaining_budget_to_the_handler() {
    let mut registry = ToolRegistry::new();
    registry.register(
        "delegate_task",
        ToolSchema::new(
            "delegate_task",
            "Record delegation arguments",
            JsonSchema::new("object"),
        ),
        Arc::new(|args| Ok(args.to_string())),
    );
    let arguments = serde_json::json!({"task": "Summarise the railway timetable"});
    let delegated = AgentLoop::execute_tool_call_terminal(
        &registry,
        "delegate",
        "delegate_task",
        arguments.clone(),
        2,
        1,
        Some(0.25),
    );
    assert_eq!(delegated.tool_call_id, "delegate");
    assert!(!delegated.is_error);
    assert_eq!(
        serde_json::from_str::<Value>(&delegated.content).unwrap(),
        serde_json::json!({
            "task": "Summarise the railway timetable",
            "child_depth": 2,
            "max_depth": 2,
            "parent_budget_remaining_usd": 0.25,
        })
    );

    let refused = AgentLoop::execute_tool_call_terminal(
        &registry,
        "at-limit",
        "delegate_task",
        arguments,
        2,
        2,
        None,
    );
    assert_eq!(refused.tool_call_id, "at-limit");
    assert!(refused.is_error);
    assert_eq!(refused.content, "Delegation depth limit reached (2/2).");
}

#[test]
fn tool_dispatch_accounts_for_errors_and_keeps_valid_results() {
    let _env = env_test_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(
        "fixture_echo",
        ToolSchema::new(
            "fixture_echo",
            "Return the given text",
            JsonSchema::new("object"),
        ),
        Arc::new(|args| Ok(args["text"].as_str().unwrap().to_string())),
    );
    registry.register(
        "terminal",
        ToolSchema::new(
            "terminal",
            "Runs a local command",
            JsonSchema::new("object"),
        ),
        Arc::new(|_| panic!("the ContextLattice command must be redirected before execution")),
    );
    let mut config = AgentConfig {
        isolated: true,
        skip_memory: true,
        skip_context_files: true,
        ..Default::default()
    };
    let home = isolate_route_learning_home(&mut config);
    let agent = AgentLoop::new(config, Arc::new(registry), Arc::new(DummyProvider));
    let orchestrator = Arc::new(
        crate::sub_agent_orchestrator::SubAgentOrchestrator::from_parent(
            &agent,
            home.path().to_path_buf(),
        ),
    );
    let agent = agent.with_sub_agent_orchestrator(orchestrator);
    let call = |id: &str, name: &str, arguments: &str| ToolCall {
        id: id.into(),
        function: hermes_core::FunctionCall {
            name: name.into(),
            arguments: arguments.into(),
        },
        extra_content: None,
    };
    let rejected = [
        (
            call("malformed", "fixture_echo", "{"),
            "Invalid JSON params for tool 'fixture_echo'",
        ),
        (
            call("missing", "missing_fixture", "{}"),
            "Unknown tool 'missing_fixture'",
        ),
        (
            call("bad-delegate", "delegate_task", "{"),
            "Invalid JSON params for tool 'delegate_task'",
        ),
        (
            call("blank-delegate", "delegate_task", r#"{"task":"  "}"#),
            "delegate_task requires non-empty 'task' string.",
        ),
        (
            call(
                "context",
                "terminal",
                r#"{"command":"contextlattice status"}"#,
            ),
            "ContextLattice integration requests must use",
        ),
    ];
    let mut calls: Vec<_> = rejected.iter().map(|(call, _)| call.clone()).collect();
    calls.push(call(
        "valid",
        "fixture_echo",
        r#"{"text":"Northbound timetable"}"#,
    ));
    for concurrency in [1, calls.len()] {
        let mut errors = Vec::new();
        let results = runtime.block_on(agent.execute_tool_calls(
            &calls,
            3,
            concurrency,
            &[],
            true,
            None,
            None,
            usize::MAX,
            &mut errors,
        ));

        assert_eq!(results.len(), calls.len());
        assert_eq!(errors.len(), rejected.len());
        for (call, expected) in &rejected {
            let result = results
                .iter()
                .find(|result| result.tool_call_id == call.id)
                .unwrap();
            assert!(
                result.is_error && result.content.contains(*expected),
                "{result:?}"
            );
            assert!(errors.iter().any(|error| error.turn == 3
                && error.tool_name == call.function.name
                && error.error == result.content));
        }
        let valid = results
            .iter()
            .find(|result| result.tool_call_id == "valid")
            .unwrap();
        assert!(!valid.is_error);
        assert_eq!(valid.content, "Northbound timetable");
    }

    let limit = agent.resolve_max_delegate_depth();
    let agent = agent.with_delegate_depth(limit);
    let mut errors = Vec::new();
    let results = runtime.block_on(agent.execute_tool_calls(
        &[call(
            "depth",
            "delegate_task",
            r#"{"task":"Summarise the timetable"}"#,
        )],
        4,
        1,
        &[],
        false,
        None,
        None,
        usize::MAX,
        &mut errors,
    ));
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_call_id, "depth");
    assert!(results[0].is_error);
    assert_eq!(
        results[0].content,
        format!("Delegation depth limit reached ({limit}/{limit}).")
    );
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].tool_name, "delegate_task");
    assert_eq!(errors[0].turn, 4);
    assert_eq!(errors[0].error, results[0].content);
}

/// The kanban tools refuse every call below the top level, so a delegated
/// child is not offered them, inherited from its parent or not.
#[test]
fn a_delegated_child_is_not_offered_the_kanban_tools() {
    let mut registry = ToolRegistry::new();
    for name in ["kanban_show", "read_file"] {
        registry.register(
            name,
            ToolSchema::new(name, "Test tool", JsonSchema::new("object")),
            Arc::new(|_args| Ok(String::new())),
        );
    }
    let mut config = AgentConfig::default();
    let _home = isolate_route_learning_home(&mut config);
    let parent = AgentLoop::new(config, Arc::new(registry), Arc::new(CounterReplyProvider));
    let offered = |agent: &AgentLoop, tools: Option<Vec<ToolSchema>>| {
        let mut names: Vec<String> = agent
            .tool_schemas_for_turn(tools)
            .into_iter()
            .map(|schema| schema.name)
            .collect();
        names.sort();
        names
    };
    let inherited = parent.tool_registry.schemas();
    assert_eq!(offered(&parent, None), ["kanban_show", "read_file"]);

    let child = parent.with_delegate_depth(1);
    assert_eq!(offered(&child, None), ["read_file"]);
    assert_eq!(offered(&child, Some(inherited)), ["read_file"]);
}
