
    #[test]
    fn test_route_learning_decay_and_ttl() {
        let now_ms = now_unix_ms();
        let stale = RouteLearningStats {
            samples: 10,
            success_rate: 0.05,
            avg_latency_ms: 9900.0,
            consecutive_failures: 9,
            updated_at_unix_ms: now_ms - (8 * 24 * 60 * 60 * 1000),
        };
        assert!(
            AgentLoop::route_learning_effective_stats(&stale, now_ms).is_none(),
            "stale route entries must expire by ttl"
        );

        let recent = RouteLearningStats {
            samples: 10,
            success_rate: 0.20,
            avg_latency_ms: 4000.0,
            consecutive_failures: 4,
            updated_at_unix_ms: now_ms - (12 * 60 * 60 * 1000),
        };
        let adjusted = AgentLoop::route_learning_effective_stats(&recent, now_ms)
            .expect("recent entry should not expire");
        assert!(adjusted.success_rate > recent.success_rate);
        assert!(adjusted.avg_latency_ms < recent.avg_latency_ms);
        assert!(adjusted.samples <= recent.samples);
    }

    include!("tests/runtime_smart_routing.rs");
    include!("tests/tool_execution_contract.rs");

    use std::sync::atomic::AtomicU64;

    struct ReviewProvider {
        review_prompt: &'static str,
        tool: &'static str,
        messages: Mutex<Vec<Vec<Message>>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for ReviewProvider {
        async fn chat_completion(
            &self,
            messages: &[Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&serde_json::Value>,
        ) -> Result<hermes_core::LlmResponse, AgentError> {
            let in_review = messages
                .iter()
                .any(|msg| msg.content.as_deref() == Some(self.review_prompt));
            let saved = messages
                .iter()
                .any(|msg| msg.tool_call_id.as_deref() == Some("fixture-review"));
            self.messages.lock().unwrap().push(messages.to_vec());
            let arguments = if self.tool == "memory" {
                r#"{"action":"add","target":"memory","content":"Keep a copy of shift notes."}"#
            } else {
                r#"{"action":"create","name":"shift-notes","content":"Keep a copy of shift notes."}"#
            };
            let (message, finish_reason) = match (in_review, saved) {
                (false, _) => (Message::assistant("The shift notes are ready."), "stop"),
                (true, true) => (
                    Message::assistant("Saved the shift notes during the review."),
                    "stop",
                ),
                (true, false) => (
                    Message::assistant_with_tool_calls(
                        None,
                        vec![ToolCall {
                            id: "fixture-review".into(),
                            function: hermes_core::FunctionCall {
                                name: self.tool.into(),
                                arguments: arguments.into(),
                            },
                            extra_content: None,
                        }],
                    ),
                    "tool_calls",
                ),
            };
            Ok(hermes_core::LlmResponse {
                message,
                usage: None,
                model: "fixture-model".into(),
                finish_reason: Some(finish_reason.into()),
            })
        }

        fn chat_completion_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&serde_json::Value>,
        ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
            futures::stream::empty().boxed()
        }
    }

    fn register_review_fixture_tools(executions: Arc<AtomicU64>) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        for name in ["memory", "skill_manage"] {
            let executions = executions.clone();
            registry.register(
                name,
                ToolSchema::new(name, "Fixture review tool", JsonSchema::new("object")),
                Arc::new(move |args| {
                    assert_eq!(args["content"], "Keep a copy of shift notes.");
                    executions.fetch_add(1, Ordering::AcqRel);
                    let response = if name == "memory" {
                        assert_eq!(args["action"], "add");
                        assert_eq!(args["target"], "memory");
                        r#"{"success":true,"target":"memory","message":"Entry added"}"#
                    } else {
                        assert_eq!(args["action"], "create");
                        assert_eq!(args["name"], "shift-notes");
                        r#"{"success":true,"message":"Shift notes skill created."}"#
                    };
                    Ok(response.into())
                }),
            );
        }
        registry
    }

    #[tokio::test]
    async fn background_review_uses_due_prompts_and_reports_saved_changes() {
        for (memory, skills, prompt, tool, expected) in [
            (1, 0, MEMORY_REVIEW_PROMPT, "memory", "💾 Memory updated"),
            (
                0,
                1,
                SKILL_REVIEW_PROMPT,
                "skill_manage",
                "💾 Shift notes skill created.",
            ),
            (1, 1, COMBINED_REVIEW_PROMPT, "memory", "💾 Memory updated"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let provider = Arc::new(ReviewProvider {
                review_prompt: prompt,
                tool,
                messages: Mutex::new(Vec::new()),
            });
            let executions = Arc::new(AtomicU64::new(0));
            let (notify, mut reports) = tokio::sync::mpsc::unbounded_channel();
            let config = AgentConfig {
                hermes_home: Some(directory.path().to_string_lossy().into_owned()),
                max_turns: 4,
                skip_memory: true,
                memory_nudge_interval: memory,
                skill_creation_nudge_interval: skills,
                background_review_enabled: true,
                background_review_metrics_enabled: true,
                ..AgentConfig::default()
            };
            let agent = AgentLoop::new(
                config,
                Arc::new(register_review_fixture_tools(executions.clone())),
                provider.clone(),
            )
            .with_callbacks(AgentCallbacks {
                background_review_callback: Some(Arc::new(move |summary| {
                    let _ = notify.send(summary.to_string());
                })),
                ..AgentCallbacks::default()
            });
            let result = agent
                .run(vec![Message::user("Summarise the shift notes.")], None)
                .await
                .unwrap();
            assert!(result.finished_naturally);
            // The spawned review task then holds the last sender, so `recv`
            // ends when it reports or exits; no wall-clock bound is needed.
            drop(agent);
            let summary = reports
                .recv()
                .await
                .expect("background review reported a summary");
            assert_eq!(summary, expected);
            assert_eq!(executions.load(Ordering::Acquire), 1);
            let seen = provider.messages.lock().unwrap();
            assert!(!seen[0]
                .iter()
                .any(|msg| msg.content.as_deref() == Some(prompt)));
            let in_review = seen
                .iter()
                .find(|messages| {
                    messages
                        .iter()
                        .any(|msg| msg.content.as_deref() == Some(prompt))
                })
                .expect("background review received its prompt");
            assert!(in_review
                .iter()
                .any(|msg| msg.content.as_deref() == Some("The shift notes are ready.")));
            assert!(seen
                .last()
                .unwrap()
                .iter()
                .any(|msg| msg.tool_call_id.as_deref() == Some("fixture-review")));
        }
    }

    struct CounterReplyProvider;
    #[async_trait::async_trait]
    impl LlmProvider for CounterReplyProvider {
        async fn chat_completion(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&serde_json::Value>,
        ) -> Result<hermes_core::LlmResponse, AgentError> {
            Ok(hermes_core::LlmResponse {
                message: Message::assistant("done"),
                usage: None,
                model: "dummy".into(),
                finish_reason: Some("stop".into()),
            })
        }

        fn chat_completion_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&serde_json::Value>,
        ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
            futures::stream::iter([
                Ok(stream_chunk_content("done")),
                Ok(stream_chunk_finish("stop")),
            ])
            .boxed()
        }
    }

    #[tokio::test]
    async fn test_self_evolution_skill_counter_ticks_each_iteration() {
        for streaming in [false, true] {
            let mut registry = ToolRegistry::new();
            registry.register(
                "skill_manage",
                ToolSchema::new("skill_manage", "Manage skills", JsonSchema::new("object")),
                Arc::new(|_args| Ok("{\"success\":true}".to_string())),
            );

            let mut config = AgentConfig {
                skill_creation_nudge_interval: 10,
                ..AgentConfig::default()
            };
            let _home = isolate_route_learning_home(&mut config);
            let agent = AgentLoop::new(config, Arc::new(registry), Arc::new(CounterReplyProvider));
            let messages = vec![Message::user("hello")];
            let (stream_text, on_chunk) = record_stream_text();
            let result = if streaming {
                agent.run_stream(messages, None, Some(Box::new(on_chunk))).await
            } else {
                agent.run(messages, None).await
            }
            .expect("agent run should succeed");
            assert!(result.finished_naturally);
            assert_eq!(
                stream_text.lock().expect("stream text lock").as_str(),
                if streaming { "done" } else { "" }
            );

            let counters = agent.evolution_counters.lock().expect("counter lock");
            assert_eq!(counters.iters_since_skill, 1, "streaming={streaming}");
        }
    }

    #[test]
    fn test_self_evolution_parity_fixtures_v2026_4_13_memory_nudge() {
        // Fixture-style cases distilled from Python v2026.4.13:
        // - counter persists across runs
        // - resets to 0 when hitting interval threshold
        #[derive(Clone, Copy)]
        struct Case {
            runs: u32,
            expected_turns_since_memory: u32,
        }
        let cases = vec![
            Case {
                runs: 1,
                expected_turns_since_memory: 1,
            },
            Case {
                runs: 2,
                expected_turns_since_memory: 0,
            },
        ];

        for case in cases {
            let mut registry = ToolRegistry::new();
            registry.register(
                "memory",
                ToolSchema::new("memory", "Memory tool", JsonSchema::new("object")),
                Arc::new(|_args| Ok("{\"success\":true}".to_string())),
            );

            let config = AgentConfig {
                memory_nudge_interval: 2,
                ..AgentConfig::default()
            };
            let agent = AgentLoop::new(config, Arc::new(registry), Arc::new(CounterReplyProvider));
            let rt = tokio::runtime::Runtime::new().expect("runtime");
            for _ in 0..case.runs {
                let _ = rt
                    .block_on(agent.run(vec![Message::user("hello")], None))
                    .expect("agent run should succeed");
            }
            let counters = agent.evolution_counters.lock().expect("counter lock");
            assert_eq!(
                counters.turns_since_memory, case.expected_turns_since_memory,
                "fixture runs={} mismatch",
                case.runs
            );
        }
    }

    #[test]
    fn test_iters_since_skill_resets_then_reincrements_on_followup_iteration() {
        use futures::stream::BoxStream;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct TwoStepProvider {
            calls: Arc<AtomicU32>,
        }

        #[async_trait::async_trait]
        impl LlmProvider for TwoStepProvider {
            async fn chat_completion(
                &self,
                _messages: &[Message],
                _tools: &[ToolSchema],
                _max_tokens: Option<u32>,
                _temperature: Option<f64>,
                _model: Option<&str>,
                _extra_body: Option<&serde_json::Value>,
            ) -> Result<hermes_core::LlmResponse, AgentError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let msg = if n == 0 {
                    Message::assistant_with_tool_calls(
                        None,
                        vec![hermes_core::ToolCall {
                            id: "tc_skill".to_string(),
                            function: hermes_core::FunctionCall {
                                name: "skill_manage".to_string(),
                                arguments: "{}".to_string(),
                            },
                            extra_content: None,
                        }],
                    )
                } else {
                    Message::assistant("done")
                };
                Ok(hermes_core::LlmResponse {
                    message: msg,
                    usage: None,
                    model: "dummy".into(),
                    finish_reason: Some("stop".into()),
                })
            }

            fn chat_completion_stream(
                &self,
                _messages: &[Message],
                _tools: &[ToolSchema],
                _max_tokens: Option<u32>,
                _temperature: Option<f64>,
                _model: Option<&str>,
                _extra_body: Option<&serde_json::Value>,
            ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
                futures::stream::empty().boxed()
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register(
            "skill_manage",
            ToolSchema::new("skill_manage", "Manage skills", JsonSchema::new("object")),
            Arc::new(|_args| Ok("{\"success\":true}".to_string())),
        );

        let config = AgentConfig {
            skill_creation_nudge_interval: 10,
            ..AgentConfig::default()
        };
        let provider = TwoStepProvider {
            calls: Arc::new(AtomicU32::new(0)),
        };
        let agent = AgentLoop::new(config, Arc::new(registry), Arc::new(provider));
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _ = rt
            .block_on(agent.run(vec![Message::user("hello")], None))
            .expect("agent run should succeed");

        let counters = agent.evolution_counters.lock().expect("counter lock");
        // Iteration #1 increments then skill_manage resets to 0.
        // Iteration #2 (final assistant turn) increments again to 1.
        // Python follows the same cadence because `_iters_since_skill += 1`
        // happens at each loop iteration before the tool/reset branch.
        assert_eq!(counters.iters_since_skill, 1);
    }

    #[tokio::test]
    async fn unadvertised_tool_call_blocks_its_entire_batch() {
        use std::sync::atomic::{AtomicU32, Ordering};

        // The valid call comes first so the fixture catches execution before batch validation.
        const CALLS: [(&str, &str); 2] = [("tc_visible", "terminal"), ("tc_hidden", "web_search")];

        struct HiddenToolProvider {
            calls: AtomicU32,
        }

        #[async_trait::async_trait]
        impl LlmProvider for HiddenToolProvider {
            async fn chat_completion(
                &self,
                _messages: &[Message],
                _tools: &[ToolSchema],
                _max_tokens: Option<u32>,
                _temperature: Option<f64>,
                _model: Option<&str>,
                _extra_body: Option<&serde_json::Value>,
            ) -> Result<hermes_core::LlmResponse, AgentError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let message = if n == 0 {
                    Message::assistant_with_tool_calls(
                        None,
                        CALLS
                            .iter()
                            .map(|(id, name)| ToolCall {
                                id: id.to_string(),
                                function: hermes_core::FunctionCall {
                                    name: name.to_string(),
                                    arguments: "{}".to_string(),
                                },
                                extra_content: None,
                            })
                            .collect(),
                    )
                } else {
                    Message::assistant("done")
                };
                Ok(hermes_core::LlmResponse {
                    message,
                    usage: None,
                    model: "dummy".into(),
                    finish_reason: Some("stop".into()),
                })
            }

            fn chat_completion_stream(
                &self,
                _messages: &[Message],
                _tools: &[ToolSchema],
                _max_tokens: Option<u32>,
                _temperature: Option<f64>,
                _model: Option<&str>,
                _extra_body: Option<&serde_json::Value>,
            ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let chunks = (0..).zip(CALLS).flat_map(|(index, (id, name))| {
                        [
                            Ok(stream_chunk_tool_name(index, id, name)),
                            Ok(stream_chunk_tool_args(index, "{}")),
                        ]
                    });
                    futures::stream::iter(chunks.chain([Ok(stream_chunk_finish("tool_calls"))]))
                        .boxed()
                } else {
                    futures::stream::iter([
                        Ok(stream_chunk_content("done")),
                        Ok(stream_chunk_finish("stop")),
                    ])
                    .boxed()
                }
            }
        }

        let terminal_schema =
            ToolSchema::new("terminal", "Terminal tool", JsonSchema::new("object"));
        let executions = Arc::new(AtomicU32::new(0));
        let mut registry = ToolRegistry::new();
        for (name, schema) in [
            ("terminal", terminal_schema.clone()),
            (
                "web_search",
                ToolSchema::new("web_search", "Web search", JsonSchema::new("object")),
            ),
        ] {
            let executions = executions.clone();
            registry.register(
                name,
                schema,
                Arc::new(move |_args| {
                    executions.fetch_add(1, Ordering::SeqCst);
                    Ok("tool ran".to_string())
                }),
            );
        }
        let registry = Arc::new(registry);
        let mut config = AgentConfig {
            max_turns: 4,
            invalid_tool_call_max_retries: 2,
            skip_memory: true,
            skip_context_files: true,
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);

        for streaming in [false, true] {
            let provider = Arc::new(HiddenToolProvider {
                calls: AtomicU32::new(0),
            });
            let agent = AgentLoop::new(config.clone(), registry.clone(), provider);
            let input = vec![Message::user("hello")];
            let schemas = Some(vec![terminal_schema.clone()]);
            let result = if streaming {
                agent
                    .run_stream(input, schemas, Some(Box::new(|_| {})))
                    .await
            } else {
                agent.run(input, schemas).await
            };
            let result = result.expect("agent run should succeed");

            assert!(result.finished_naturally, "streaming={streaming}");
            assert_eq!(executions.load(Ordering::SeqCst), 0, "streaming={streaming}");
            let results = result
                .messages
                .iter()
                .filter(|message| message.role == MessageRole::Tool)
                .map(|message| (message.tool_call_id.as_deref(), message.content.as_deref()))
                .collect::<Vec<_>>();
            assert_eq!(
                results,
                [
                    (
                        Some("tc_visible"),
                        Some("Skipped: another tool call in this turn used an invalid name. Please retry this tool call."),
                    ),
                    (
                        Some("tc_hidden"),
                        Some("Tool 'web_search' is not enabled in this session. Available tools: terminal"),
                    ),
                ],
                "streaming={streaming}",
            );
        }

        for (_, name) in CALLS {
            let tool = registry.get(name).expect("registered fixture tool");
            assert_eq!(
                (tool.handler)(serde_json::json!({})).expect("fixture tool succeeds"),
                "tool ran"
            );
        }
        assert_eq!(executions.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn plugin_tool_middleware_runs_inside_agent_loop() {
        use futures::stream::BoxStream;
        use hermes_core::JsonSchema;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct ToolThenDoneProvider {
            calls: Arc<AtomicU32>,
        }

        #[async_trait::async_trait]
        impl LlmProvider for ToolThenDoneProvider {
            async fn chat_completion(
                &self,
                _messages: &[Message],
                _tools: &[ToolSchema],
                _max_tokens: Option<u32>,
                _temperature: Option<f64>,
                _model: Option<&str>,
                _extra_body: Option<&serde_json::Value>,
            ) -> Result<hermes_core::LlmResponse, AgentError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let message = if n == 0 {
                    Message::assistant_with_tool_calls(
                        None,
                        vec![ToolCall {
                            id: "tc_echo".to_string(),
                            function: hermes_core::FunctionCall {
                                name: "echo".to_string(),
                                arguments: r#"{"value":"original"}"#.to_string(),
                            },
                            extra_content: None,
                        }],
                    )
                } else {
                    Message::assistant("done")
                };
                Ok(hermes_core::LlmResponse {
                    message,
                    usage: None,
                    model: "dummy".into(),
                    finish_reason: Some("stop".into()),
                })
            }

            fn chat_completion_stream(
                &self,
                _messages: &[Message],
                _tools: &[ToolSchema],
                _max_tokens: Option<u32>,
                _temperature: Option<f64>,
                _model: Option<&str>,
                _extra_body: Option<&serde_json::Value>,
            ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
                futures::stream::empty().boxed()
            }
        }

        struct MiddlewarePlugin;

        #[async_trait::async_trait]
        impl crate::plugins::Plugin for MiddlewarePlugin {
            fn meta(&self) -> crate::plugins::PluginMeta {
                crate::plugins::PluginMeta {
                    name: "middleware_test".to_string(),
                    version: "0.1.0".to_string(),
                    description: "Middleware test".to_string(),
                    author: None,
                }
            }

            async fn initialize(&self) -> Result<(), AgentError> {
                Ok(())
            }

            async fn shutdown(&self) -> Result<(), AgentError> {
                Ok(())
            }

            fn register(&self, ctx: &mut crate::plugins::PluginContext) {
                ctx.on_tool_request(Arc::new(|request| {
                    let mut args = request.args.clone();
                    args["value"] = Value::String("rewritten".to_string());
                    Some(crate::plugins::ToolRequestMiddlewareUpdate::new(args))
                }));
                ctx.on_tool_execution(Arc::new(|_request, next_call| {
                    let mut result = next_call(None);
                    result.content = format!("wrapped: {}", result.content);
                    result
                }));
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register(
            "echo",
            ToolSchema::new("echo", "Echo tool", JsonSchema::new("object")),
            Arc::new(|args| Ok(args["value"].as_str().unwrap_or_default().to_string())),
        );
        let mut plugin_manager = PluginManager::new();
        plugin_manager.register(Arc::new(MiddlewarePlugin));
        let agent = AgentLoop::new(
            AgentConfig {
                max_turns: 4,
                ..AgentConfig::default()
            },
            Arc::new(registry),
            Arc::new(ToolThenDoneProvider {
                calls: Arc::new(AtomicU32::new(0)),
            }),
        )
        .with_plugins(Arc::new(std::sync::Mutex::new(plugin_manager)));
        let rt = tokio::runtime::Runtime::new().expect("runtime");

        let result = rt
            .block_on(agent.run(vec![Message::user("use echo")], None))
            .expect("agent run should succeed");
        let transcript = result
            .messages
            .iter()
            .filter_map(|msg| msg.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(result.finished_naturally);
        assert!(transcript.contains("wrapped: rewritten"), "{transcript}");
    }

    #[test]
    fn test_smart_model_routing_copilot_acp_missing_cli_falls_back() {
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "copilot-acp".to_string(),
            RuntimeProviderConfig {
                api_key: None,
                api_key_env: None,
                api_key_env_source: None,
                base_url: Some("acp://copilot".to_string()),
                request_timeout_seconds: None,
                api_mode: None,
                command: Some("definitely-not-installed-copilot-cli".to_string()),
                args: vec!["--acp".to_string(), "--stdio".to_string()],
                oauth_token_url: None,
                oauth_client_id: None,
            },
        );

        let mut config = AgentConfig {
            model: "openai:gpt-4o".to_string(),
            runtime_providers,
            smart_model_routing: SmartModelRoutingConfig {
                enabled: true,
                max_simple_chars: 160,
                max_simple_words: 28,
                cheap_model: Some(CheapModelRouteConfig {
                    provider: Some("copilot-acp".to_string()),
                    model: Some("gpt-4o-mini".to_string()),
                    base_url: Some("acp://copilot".to_string()),
                    api_key_env: None,
                }),
            },
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let selected = agent.resolve_smart_runtime_route(&[Message::user("帮我总结这段话")]);
        assert!(
            selected.is_none(),
            "missing ACP CLI should fail cheap-route and fall back"
        );
    }

    #[test]
    fn test_smart_model_routing_copilot_acp_tcp_mode_skips_cli_check() {
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "copilot-acp".to_string(),
            RuntimeProviderConfig {
                api_key: None,
                api_key_env: None,
                api_key_env_source: None,
                base_url: Some("acp+tcp://127.0.0.1:8765".to_string()),
                request_timeout_seconds: None,
                api_mode: None,
                command: Some("definitely-not-installed-copilot-cli".to_string()),
                args: vec!["--acp".to_string(), "--stdio".to_string()],
                oauth_token_url: None,
                oauth_client_id: None,
            },
        );

        let mut config = AgentConfig {
            model: "openai:gpt-4o".to_string(),
            runtime_providers,
            smart_model_routing: SmartModelRoutingConfig {
                enabled: true,
                max_simple_chars: 160,
                max_simple_words: 28,
                cheap_model: Some(CheapModelRouteConfig {
                    provider: Some("copilot-acp".to_string()),
                    model: Some("gpt-4o-mini".to_string()),
                    base_url: Some("acp+tcp://127.0.0.1:8765".to_string()),
                    api_key_env: None,
                }),
            },
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let selected = agent.resolve_smart_runtime_route(&[Message::user("帮我总结这段话")]);
        assert_eq!(
            selected.as_ref().and_then(|r| r.provider.as_deref()),
            Some("copilot-acp")
        );
    }

    #[test]
    fn test_smart_model_routing_skips_complex_turn() {
        let mut config = AgentConfig {
            model: "openai:gpt-4o".to_string(),
            smart_model_routing: SmartModelRoutingConfig {
                enabled: true,
                max_simple_chars: 160,
                max_simple_words: 28,
                cheap_model: Some(CheapModelRouteConfig {
                    provider: Some("openai".to_string()),
                    model: Some("gpt-4o-mini".to_string()),
                    base_url: None,
                    api_key_env: None,
                }),
            },
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let messages = vec![Message::user("请帮我 debug 这段 traceback 并修复错误")];
        let selected = agent.resolve_smart_runtime_route(&messages);
        assert!(selected.is_none());
    }

    #[test]
    fn test_deduplicate_tool_calls() {
        let calls = vec![
            ToolCall {
                id: "1".into(),
                function: hermes_core::FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.txt"}"#.into(),
                },
                extra_content: None,
            },
            ToolCall {
                id: "2".into(),
                function: hermes_core::FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.txt"}"#.into(),
                },
                extra_content: None,
            },
            ToolCall {
                id: "3".into(),
                function: hermes_core::FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{"path":"b.txt"}"#.into(),
                },
                extra_content: None,
            },
        ];
        let deduped = AgentLoop::deduplicate_tool_calls(&calls);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].id, "1");
        assert_eq!(deduped[1].id, "3");
    }

    #[test]
    fn test_memory_write_event_from_tool_call_add() {
        let tc = ToolCall {
            id: "c1".into(),
            function: hermes_core::FunctionCall {
                name: "memory".into(),
                arguments:
                    r#"{"action":"add","target":"user","content":"Prefers concise answers"}"#.into(),
            },
            extra_content: None,
        };
        let event = AgentLoop::memory_write_event_from_tool_call(&tc).unwrap();
        assert_eq!(event.0, "add");
        assert_eq!(event.1, "user");
        assert_eq!(event.2, "Prefers concise answers");
    }

    #[test]
    fn test_memory_write_event_from_tool_call_remove_uses_old_text() {
        let tc = ToolCall {
            id: "c2".into(),
            function: hermes_core::FunctionCall {
                name: "memory".into(),
                arguments: r#"{"action":"remove","target":"memory","old_text":"obsolete fact"}"#
                    .into(),
            },
            extra_content: None,
        };
        let event = AgentLoop::memory_write_event_from_tool_call(&tc).unwrap();
        assert_eq!(event.0, "remove");
        assert_eq!(event.1, "memory");
        assert_eq!(event.2, "obsolete fact");
    }

    #[test]
    fn memory_tool_result_succeeded_fails_closed_on_unclear_shapes() {
        assert!(AgentLoop::memory_tool_result_succeeded(
            r#"{"success":true,"message":"Entry added."}"#
        ));
        for content in [
            r#"{"success":false,"message":"failed"}"#,
            r#"{"success":true,"staged":true}"#,
            r#"{"message":"Entry added."}"#,
            "not json",
            "[]",
        ] {
            assert!(
                !AgentLoop::memory_tool_result_succeeded(content),
                "{content} should not be mirrored"
            );
        }
    }

    #[test]
    fn memory_callbacks_only_receive_committed_writes_and_successful_delegations() {
        #[derive(Default)]
        struct EventRecorder(Mutex<Vec<Value>>);

        impl crate::memory_manager::MemoryProviderPlugin for EventRecorder {
            fn name(&self) -> &str {
                "fixture-recorder"
            }

            fn on_memory_write(&self, action: &str, target: &str, content: &str) {
                self.0
                    .lock()
                    .unwrap()
                    .push(serde_json::json!([action, target, content]));
            }

            fn on_delegation(&self, task: &str, child_id: &str) {
                self.0
                    .lock()
                    .unwrap()
                    .push(serde_json::json!([task, child_id]));
            }
        }

        let home = tempfile::tempdir().unwrap();
        let recorder = Arc::new(EventRecorder::default());
        let mut manager = MemoryManager::new();
        manager.add_provider(recorder.clone());
        let model = Arc::new(RecordingProvider::default());
        let mut agent = AgentLoop::new(
            AgentConfig {
                hermes_home: Some(home.path().to_string_lossy().into_owned()),
                code_index_enabled: false,
                ..AgentConfig::default()
            },
            Default::default(),
            model.clone(),
        )
        .with_memory(Arc::new(Mutex::new(manager)));
        let calls = [
            (
                "write",
                "memory",
                r#"{"action":" Replace ","target":" ","content":" local fixture "}"#,
            ),
            (
                "staged",
                "memory",
                r#"{"action":"add","content":"staged fixture"}"#,
            ),
            (
                "failed-write",
                "memory",
                r#"{"action":"add","content":"failed fixture"}"#,
            ),
            ("list", "memory", r#"{"action":"list"}"#),
            (
                "delegate",
                "delegate_task",
                r#"{"task":" Summarise fixture notes "}"#,
            ),
            (
                "no-child-id",
                "delegate_task",
                r#"{"task":"Index fixture notes"}"#,
            ),
            (
                "failed-delegate",
                "delegate_task",
                r#"{"task":"Copy fixture notes"}"#,
            ),
            ("blank-task", "delegate_task", r#"{"task":" "}"#),
        ]
        .map(|(id, name, arguments)| ToolCall {
            id: id.into(),
            function: hermes_core::FunctionCall {
                name: name.into(),
                arguments: arguments.into(),
            },
            extra_content: None,
        });
        let committed = r#"{"success":true}"#;
        let results = [
            ToolResult::ok("write", committed),
            ToolResult::ok("staged", r#"{"success":true,"staged":true}"#),
            ToolResult::err("failed-write", committed),
            ToolResult::ok("list", committed),
            ToolResult::ok("delegate", r#"{"sub_agent_id":" fixture-child "}"#),
            ToolResult::ok("no-child-id", "no structured child identifier"),
            ToolResult::err("failed-delegate", r#"{"sub_agent_id":"failed-child"}"#),
            ToolResult::ok("blank-task", r#"{"sub_agent_id":"blank-task-child"}"#),
            ToolResult::ok("unmatched", committed),
        ];
        agent.notify_memory_writes(&calls, &results);
        agent.notify_delegations(&calls, &results);
        let expected = [
            serde_json::json!(["replace", "memory", "local fixture"]),
            serde_json::json!(["Summarise fixture notes", "fixture-child"]),
            serde_json::json!(["Index fixture notes", ""]),
        ];
        assert_eq!(recorder.0.lock().unwrap().as_slice(), expected);

        agent.config.skip_memory = true;
        agent.notify_memory_writes(&calls, &results);
        agent.notify_delegations(&calls, &results);
        assert_eq!(recorder.0.lock().unwrap().as_slice(), expected);
        assert!(model.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn test_hydrate_session_search_args_injects_current_session_id() {
        let home = tempfile::tempdir().unwrap();
        let config = AgentConfig {
            session_id: Some(" sess-auto-1 ".into()),
            hermes_home: Some(home.path().to_string_lossy().into_owned()),
            ..AgentConfig::default()
        };
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let mut tc = ToolCall {
            id: "s1".into(),
            function: hermes_core::FunctionCall {
                name: "session_search".into(),
                arguments: r#"{"query":"previous issue","limit":3}"#.into(),
            },
            extra_content: None,
        };
        agent.hydrate_session_search_args(&mut tc);
        let args: Value = serde_json::from_str(&tc.function.arguments).unwrap();
        assert_eq!(
            args.get("current_session_id").and_then(|v| v.as_str()),
            Some("sess-auto-1")
        );
        assert_eq!(args["query"], "previous issue");
        assert_eq!(args["limit"], 3);

        tc.function.arguments = r#"["previous issue"]"#.into();
        let original = tc.clone();
        agent.hydrate_session_search_args(&mut tc);
        assert_eq!(tc, original);

        tc.function.arguments = r#"{"query":"previous issue"}"#.into();
        let original = tc.clone();
        let no_session = AgentLoop::new(
            AgentConfig {
                session_id: Some("   ".into()),
                hermes_home: Some(home.path().to_string_lossy().into_owned()),
                ..AgentConfig::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        no_session.hydrate_session_search_args(&mut tc);
        assert_eq!(tc, original);
    }

    #[test]
    fn test_hydrate_session_search_args_keeps_existing_current_session_id() {
        let config = AgentConfig {
            session_id: Some("sess-outer".into()),
            ..AgentConfig::default()
        };
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let mut tc = ToolCall {
            id: "s2".into(),
            function: hermes_core::FunctionCall {
                name: "session_search".into(),
                arguments: r#"{"query":"abc","current_session_id":"sess-explicit"}"#.into(),
            },
            extra_content: None,
        };
        agent.hydrate_session_search_args(&mut tc);
        let args: Value = serde_json::from_str(&tc.function.arguments).unwrap();
        assert_eq!(
            args.get("current_session_id").and_then(|v| v.as_str()),
            Some("sess-explicit")
        );
    }

    #[test]
    fn test_budget_warning() {
        let config = AgentConfig {
            max_turns: 10,
            ..AgentConfig::default()
        };
        let registry = Arc::new(ToolRegistry::new());
        let agent = AgentLoop::new(config, registry, Arc::new(DummyProvider));

        let max = agent.config.max_turns;
        assert!(budget_pressure_text(6, max, 0.7, 0.9, true).is_none());
        assert!(budget_pressure_text(7, max, 0.7, 0.9, true).is_some());
        let w = budget_pressure_text(9, max, 0.7, 0.9, true).unwrap();
        assert!(w.contains("BUDGET WARNING"), "{w}");
        let w10 = budget_pressure_text(10, max, 0.7, 0.9, true).unwrap();
        assert!(w10.contains("BUDGET WARNING"), "{w10}");
        let _ = agent;
    }

    #[test]
    fn test_tool_registry_new() {
        let registry = ToolRegistry::new();
        assert!(registry.names().is_empty());
    }

    #[test]
    fn test_merge_usage() {
        let a = UsageStats {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            estimated_cost: Some(0.01),
            cache_read_tokens: 30,
            cache_write_tokens: 0,
        };
        let b = UsageStats {
            prompt_tokens: 200,
            completion_tokens: 100,
            total_tokens: 300,
            estimated_cost: Some(0.02),
            cache_read_tokens: 60,
            cache_write_tokens: 40,
        };
        let merged = merge_usage(Some(a), &b);
        assert_eq!(merged.prompt_tokens, 300);
        assert_eq!(merged.completion_tokens, 150);
        assert_eq!(merged.total_tokens, 450);
        assert_eq!(merged.estimated_cost, Some(0.03));
        assert_eq!(merged.cache_read_tokens, 90);
        assert_eq!(merged.cache_write_tokens, 40);
    }

    #[test]
    fn test_merge_usage_none() {
        let b = UsageStats {
            prompt_tokens: 200,
            completion_tokens: 100,
            total_tokens: 300,
            estimated_cost: None,
            ..Default::default()
        };
        let merged = merge_usage(None, &b);
        assert_eq!(merged.prompt_tokens, 200);
    }

    #[test]
    fn test_estimate_usage_cost_prefers_reported_estimate() {
        let cfg = AgentConfig::default();
        let u = UsageStats {
            prompt_tokens: 1000,
            completion_tokens: 1000,
            total_tokens: 2000,
            estimated_cost: Some(0.42),
            ..Default::default()
        };
        let cost = estimate_usage_cost_usd(&u, "openai:gpt-4o", &cfg).unwrap();
        assert!((cost - 0.42).abs() < 1e-9);
    }

    #[test]
    fn test_estimate_usage_cost_uses_model_fallback_table() {
        let cfg = AgentConfig::default();
        let u = UsageStats {
            prompt_tokens: 1_000_000,
            completion_tokens: 1_000_000,
            total_tokens: 2_000_000,
            estimated_cost: None,
            ..Default::default()
        };
        let cost = estimate_usage_cost_usd(&u, "openai:gpt-4o-mini", &cfg).unwrap();
        assert!((cost - 0.75).abs() < 1e-9);
    }

    #[test]
    fn test_estimate_usage_cost_prices_cached_prompt_tokens() {
        let cfg = AgentConfig::default();
        let u = UsageStats {
            prompt_tokens: 1_000_000,
            completion_tokens: 0,
            total_tokens: 1_000_000,
            estimated_cost: None,
            cache_read_tokens: 400_000,
            cache_write_tokens: 200_000,
        };
        // 400,000 uncached at $3, 400,000 reads at $0.30 and 200,000 writes at $3.75 per million.
        let cost = estimate_usage_cost_usd(&u, "anthropic:claude-sonnet-4-6", &cfg).unwrap();
        assert!((cost - 2.07).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn test_custom_base_rate_preserves_known_cache_discount() {
        // At a custom input rate twice list price, prompt and cache charges both double.
        let cfg = AgentConfig {
            prompt_cost_per_million_usd: Some(16.0),
            completion_cost_per_million_usd: Some(40.0),
            ..AgentConfig::default()
        };
        let u = UsageStats {
            prompt_tokens: 100_000,
            completion_tokens: 0,
            total_tokens: 100_000,
            estimated_cost: None,
            cache_read_tokens: 90_000,
            cache_write_tokens: 0,
        };
        let cost = estimate_usage_cost_usd(&u, "claude-fable-5-2", &cfg).unwrap();
        assert!((cost - 0.196).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn test_custom_cache_rates_for_an_unlisted_anthropic_model() {
        let cfg = AgentConfig {
            prompt_cost_per_million_usd: Some(4.0),
            completion_cost_per_million_usd: Some(20.0),
            ..AgentConfig::default()
        };
        let usage = UsageStats {
            prompt_tokens: 100_000,
            cache_read_tokens: 10_000,
            cache_write_tokens: 20_000,
            ..UsageStats::default()
        };
        let cost = estimate_usage_cost_usd(&usage, "claude-custom-endpoint", &cfg).unwrap();
        assert!((cost - 0.384).abs() < 1e-9, "{cost}");
    }

    include!("tests/anthropic_per_request_pricing.rs");
    include!("tests/session_spend_cap.rs");
    include!("tests/runtime_provider_resolution.rs");

    include!("tests/governor_finalizer.rs");
