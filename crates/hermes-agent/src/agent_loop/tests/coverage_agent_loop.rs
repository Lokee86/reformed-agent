mod coverage_agent_loop {
    use super::*;
    use hermes_core::{FunctionCall, FunctionCallDelta, StreamDelta, ToolCallDelta};
    use std::collections::VecDeque;

    pub(super) fn make_tc(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            function: FunctionCall {
                name: name.to_string(),
                arguments: args.to_string(),
            },
            extra_content: None,
        }
    }

    pub(super) fn make_schema(name: &str) -> ToolSchema {
        ToolSchema::new(name, name, JsonSchema::new("object"))
    }

    pub(super) fn poisoned_mutex<T: Send + 'static>(value: T) -> Arc<Mutex<T>> {
        let arc = Arc::new(Mutex::new(value));
        let cloned = arc.clone();
        let _ = std::thread::spawn(move || {
            let _guard = cloned.lock().unwrap();
            panic!("intentional poison");
        })
        .join();
        arc
    }

    pub(super) fn with_trace<F: FnOnce() -> R, R>(f: F) -> R {
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .finish();
        let _guard = tracing::subscriber::set_default(sub);
        f()
    }

    pub(super) fn base_cfg(home: &Path) -> AgentConfig {
        AgentConfig {
            hermes_home: Some(home.to_string_lossy().into_owned()),
            skip_memory: true,
            skip_context_files: true,
            max_turns: 4,
            ..AgentConfig::default()
        }
    }

    pub(super) struct QueueProvider {
        responses: Mutex<VecDeque<Result<LlmResponse, AgentError>>>,
        streams: Mutex<VecDeque<BoxStream<'static, Result<StreamChunk, AgentError>>>>,
    }

    impl QueueProvider {
        pub(super) fn from_responses(items: Vec<Result<LlmResponse, AgentError>>) -> Arc<Self> {
            let mut streams = VecDeque::new();
            for item in &items {
                let chunks = match item {
                    Ok(resp) => {
                        let tool_calls = resp.message.tool_calls.as_ref().map(|calls| {
                            calls
                                .iter()
                                .enumerate()
                                .map(|(i, tc)| ToolCallDelta {
                                    index: i as u32,
                                    id: Some(tc.id.clone()),
                                    function: Some(FunctionCallDelta {
                                        name: Some(tc.function.name.clone()),
                                        arguments: Some(tc.function.arguments.clone()),
                                    }),
                                })
                                .collect()
                        });
                        vec![Ok(StreamChunk {
                            delta: Some(StreamDelta {
                                content: resp.message.content.clone(),
                                tool_calls,
                                extra: None,
                            }),
                            finish_reason: resp.finish_reason.clone(),
                            usage: resp.usage.clone(),
                        })]
                    }
                    Err(e) => vec![Err(AgentError::LlmApi(e.to_string()))],
                };
                streams.push_back(futures::stream::iter(chunks).boxed());
            }
            Arc::new(Self {
                responses: Mutex::new(items.into()),
                streams: Mutex::new(streams),
            })
        }

        pub(super) fn from_streams(items: Vec<Vec<Result<StreamChunk, AgentError>>>) -> Arc<Self> {
            Self::from_boxed_streams(items.into_iter().map(|chunks| futures::stream::iter(chunks).boxed()).collect())
        }

        pub(super) fn from_boxed_streams(streams: VecDeque<BoxStream<'static, Result<StreamChunk, AgentError>>>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(VecDeque::new()),
                streams: Mutex::new(streams),
            })
        }

        pub(super) fn remaining_responses(&self) -> usize {
            self.responses.lock().unwrap().len()
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for QueueProvider {
        async fn chat_completion(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&Value>,
        ) -> Result<LlmResponse, AgentError> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("QueueProvider queue exhausted unexpectedly")
        }

        fn chat_completion_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&Value>,
        ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
            self.streams
                .lock()
                .unwrap()
                .pop_front()
                .expect("QueueProvider queue exhausted unexpectedly")
        }
    }

    pub(super) fn resp(
        content: Option<&str>,
        tool_calls: Option<Vec<ToolCall>>,
        finish: Option<&str>,
    ) -> LlmResponse {
        LlmResponse {
            message: match tool_calls {
                Some(calls) => {
                    Message::assistant_with_tool_calls(content.map(str::to_string), calls)
                }
                None => Message {
                    role: MessageRole::Assistant,
                    content: content.map(str::to_string),
                    ..Message::assistant("")
                },
            },
            usage: None,
            model: "test-model".into(),
            finish_reason: finish.map(str::to_string),
        }
    }

    pub(super) struct PrefetchMemoryPlugin;
    impl crate::memory_manager::MemoryProviderPlugin for PrefetchMemoryPlugin {
        fn name(&self) -> &str {
            "cov-prefetch"
        }

        fn prefetch(&self, _query: &str, _session_id: &str) -> String {
            "prefetched-memory-note".to_string()
        }

        fn system_prompt_block(&self) -> String {
            "memory-system-block".to_string()
        }
    }

    #[test]
    fn tool_registry_debug_and_dummy_provider_methods() {
        let mut reg = ToolRegistry::new();
        reg.register("echo", make_schema("echo"), Arc::new(|_| Ok("ok".into())));
        let dbg = format!("{:?}", reg.get("echo").unwrap());
        assert!(dbg.contains("<function>"));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dummy = DummyProvider;
        let out = rt
            .block_on(dummy.chat_completion(&[], &[], None, None, None, None))
            .unwrap();
        assert_eq!(out.model, "dummy");
        let _ = dummy.chat_completion_stream(&[], &[], None, None, None, None);
    }

    #[test]
    fn tool_prune_one_hour_keep_alive_arm_and_cancel() {
        let home = tempfile::tempdir().unwrap();
        let mut cfg = base_cfg(home.path());
        cfg.model = "anthropic:claude-sonnet-4-20250514".into();
        cfg.session_id = Some("cov-keep-alive-1h".into());
        cfg.prompt_caching.cache_ttl = hermes_config::PromptCacheTtl::OneHour;
        cfg.prompt_caching.keep_alive.max_pings = 1;
        let agent = AgentLoop::new(cfg, Arc::new(ToolRegistry::new()), Arc::new(DummyProvider));
        agent.arm_cache_keep_alive();
        agent.cancel_cache_keep_alive();
    }

    #[test]
    fn config_and_runtime_state_edge_branches() {
        let _lock = env_test_lock();
        assert_eq!(CompactionGovernanceMode::parse("unknown"), None);
        assert_eq!(CompactionGovernanceMode::Off.as_str(), "off");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{Read, Write};
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });
        {
            let _url =
                EnvVarGuard::set("CONTEXTLATTICE_ORCHESTRATOR_URL", &format!("http://{addr}"));
            let _key = EnvVarGuard::set("CONTEXTLATTICE_API_KEY", "secret-token");
            assert!(write_contextlattice_checkpoint("t", "f", "c").is_ok());
        }
        let _ = server.join();

        {
            let _g = EnvVarGuard::set("HERMES_DISABLE_TOOL_ENFORCEMENT_PROMPT", "true");
            assert!(!should_inject_tool_enforcement_for_model("gpt-4o"));
        }
        {
            let _g = EnvVarGuard::set("HERMES_MAX_TURNS_UNLIMITED", "on");
            assert!(unlimited_turns_enabled());
        }

        let long_err = format!("401 {}", "x".repeat(250));
        let diag = maybe_nous_401_diagnostic("nous", &long_err, None).unwrap();
        assert!(diag.contains("..."));

        {
            let _g = EnvVarGuard::set("HERMES_TOOL_PAYLOAD_FALLBACK_MODEL", "custom/model");
            assert_eq!(
                preferred_tool_payload_fallback_model("nous", "openai/gpt-4").as_deref(),
                Some("custom/model")
            );
        }
        {
            let _g = EnvVarGuard::set("HERMES_TOOL_PAYLOAD_FALLBACK_MODEL", "   ");
            assert_eq!(
                preferred_tool_payload_fallback_model("nous", "openai/gpt-4").as_deref(),
                Some("nousresearch/hermes-4-70b")
            );
        }
        assert_eq!(rand_u64_range(7, 7), 7);
        ReplayRecorder {
            path: Some(PathBuf::from("unused.jsonl")),
            state: None,
        }
        .record("evt", json!({}));
        assert_eq!(truncate_hook_preview("short", 64), "short");
        let mut num = json!(42);
        redact_json_value(&mut num);
        assert_eq!(num, json!(42));
        {
            let _g = EnvVarGuard::set("HERMES_TOOL_LOOP_GUARD_ENABLED", "off");
            assert!(!governor_tool_loop_guard_enabled());
        }
        assert!(!should_trip_tool_loop_guard_with_config(
            5, 0, 0, true, 4, 1
        ));
    }
}
