    #[test]
    fn test_runtime_provider_command_args_override_primary_acp_metadata() {
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "openai".to_string(),
            RuntimeProviderConfig {
                api_key: Some("sk-test-key".to_string()),
                api_key_env: None,
                api_key_env_source: None,
                base_url: Some("https://api.openai.com/v1".to_string()),
                request_timeout_seconds: Some(45.0),
                api_mode: None,
                command: Some("copilot-language-server".to_string()),
                args: vec![
                    "--stdio".to_string(),
                    "--model".to_string(),
                    "gpt-4o-mini".to_string(),
                ],
                oauth_token_url: None,
                oauth_client_id: None,
            },
        );
        runtime_providers.insert(
            "openai-codex".to_string(),
            RuntimeProviderConfig {
                request_timeout_seconds: Some(75.0),
                ..RuntimeProviderConfig::default()
            },
        );

        let config = AgentConfig {
            model: "openai:gpt-4o".to_string(),
            provider: Some("openai".to_string()),
            runtime_providers,
            acp_command: Some("global-acp".to_string()),
            acp_args: vec!["--global".to_string()],
            ..AgentConfig::default()
        };
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let primary = agent.primary_runtime_snapshot();
        assert_eq!(
            agent.resolve_runtime_request_timeout_seconds("openai"),
            Some(45.0)
        );
        assert_eq!(
            agent.resolve_runtime_request_timeout_seconds("codex"),
            Some(75.0)
        );
        assert_eq!(primary.command.as_deref(), Some("copilot-language-server"));
        assert_eq!(
            primary.args,
            vec![
                "--stdio".to_string(),
                "--model".to_string(),
                "gpt-4o-mini".to_string()
            ]
        );
    }

    #[test]
    fn test_copilot_acp_uses_defaults_when_process_metadata_is_blank() {
        if run_isolated_agent_test(
            "agent_loop::tests::test_copilot_acp_uses_defaults_when_process_metadata_is_blank",
        ) {
            return;
        }

        let agent = AgentLoop::new(
            AgentConfig {
                acp_command: Some("  ".into()),
                acp_args: vec!["\t".into()],
                skip_memory: true,
                skip_context_files: true,
                code_index_enabled: false,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );

        assert_eq!(
            agent.resolve_runtime_base_url("copilot-acp", None).as_deref(),
            Some("acp://copilot")
        );
        let (command, args) = agent.resolve_runtime_command_args(Some("copilot-acp"));
        assert_eq!(command.as_deref(), Some("copilot"));
        assert_eq!(args, ["--acp", "--stdio"]);
    }

    #[test]
    fn test_runtime_wire_model_remaps_openai_dynamic_only() {
        assert_eq!(
            AgentLoop::runtime_wire_model_for_provider("openai", "dynamic"),
            OPENAI_CODEX_DYNAMIC_WIRE_MODEL
        );
        assert_eq!(
            AgentLoop::runtime_wire_model_for_provider("codex", "openai:dynamic"),
            OPENAI_CODEX_DYNAMIC_WIRE_MODEL
        );
        assert_eq!(
            AgentLoop::runtime_wire_model_for_provider("openai-codex", "codex:dynamic"),
            OPENAI_CODEX_DYNAMIC_WIRE_MODEL
        );
        assert_eq!(
            AgentLoop::runtime_wire_model_for_provider("openrouter", "dynamic"),
            "dynamic"
        );
        assert_eq!(
            AgentLoop::runtime_wire_model_for_provider("openai", "gpt-5.5"),
            "gpt-5.5"
        );
    }

    #[test]
    fn test_smart_model_routing_codex_provider_alias_builds_runtime() {
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "codex".to_string(),
            RuntimeProviderConfig {
                api_key: Some("sk-test-key".to_string()),
                api_key_env: None,
                api_key_env_source: None,
                base_url: Some("https://api.openai.com/v1".to_string()),
                request_timeout_seconds: None,
                api_mode: None,
                command: None,
                args: Vec::new(),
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
                    provider: Some("codex".to_string()),
                    model: Some("gpt-5-mini".to_string()),
                    base_url: Some("https://api.openai.com/v1".to_string()),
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
        let messages = vec![Message::user("总结一下这个需求")];
        let selected = agent.resolve_smart_runtime_route(&messages);
        assert_eq!(
            selected.as_ref().map(|r| r.model.as_str()),
            Some("gpt-5-mini")
        );
        assert_eq!(
            selected.as_ref().and_then(|r| r.provider.as_deref()),
            Some("codex")
        );
        assert_eq!(
            selected.as_ref().and_then(|r| r.api_mode.as_ref()),
            Some(&ApiMode::CodexResponses)
        );
    }

    #[test]
    fn test_smart_model_routing_qwen_oauth_alias_builds_runtime() {
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "qwen-oauth".to_string(),
            RuntimeProviderConfig {
                api_key: Some("sk-qwen-oauth".to_string()),
                api_key_env: None,
                api_key_env_source: None,
                base_url: Some("https://dashscope.aliyuncs.com/compatible-mode/v1".to_string()),
                request_timeout_seconds: None,
                api_mode: None,
                command: None,
                args: Vec::new(),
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
                    provider: Some("qwen-oauth".to_string()),
                    model: Some("qwen3-coder-plus".to_string()),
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
        let selected = agent.resolve_smart_runtime_route(&[Message::user("给我一段简短总结")]);
        assert_eq!(
            selected.as_ref().and_then(|r| r.provider.as_deref()),
            Some("qwen-oauth")
        );
    }

    #[test]
    fn test_runtime_provider_stepfun_build_supported() {
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "stepfun".to_string(),
            RuntimeProviderConfig {
                api_key: Some("stepfun-test-key".to_string()),
                api_key_env: None,
                api_key_env_source: None,
                base_url: None,
                request_timeout_seconds: None,
                api_mode: None,
                command: None,
                args: Vec::new(),
                oauth_token_url: None,
                oauth_client_id: None,
            },
        );

        let config = AgentConfig {
            model: "openai:gpt-4o".to_string(),
            runtime_providers,
            ..AgentConfig::default()
        };
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );

        let built =
            agent.build_runtime_provider("stepfun", "step-3.5-flash", None, None, None, None, None);
        assert!(built.is_ok(), "stepfun runtime provider should build");
    }

    #[test]
    fn test_smart_model_routing_openai_codex_reads_auth_store_token() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let home = std::env::temp_dir().join(format!("hermes-auth-fixture-{}", nonce));
        let auth_dir = home.join("auth");
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");
        std::fs::write(
            auth_dir.join("tokens.json"),
            r#"{
  "openai-codex": {
    "provider": "openai-codex",
    "access_token": "codex-oauth-token",
    "token_type": "bearer",
    "refresh_token": null,
    "scope": null,
    "expires_at": "2099-01-01T00:00:00Z"
  }
}"#,
        )
        .expect("write token store");

        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "openai-codex".to_string(),
            RuntimeProviderConfig {
                api_key: None,
                api_key_env: None,
                api_key_env_source: None,
                base_url: None,
                request_timeout_seconds: None,
                api_mode: None,
                command: None,
                args: Vec::new(),
                oauth_token_url: None,
                oauth_client_id: None,
            },
        );

        let config = AgentConfig {
            model: "openai:gpt-4o".to_string(),
            hermes_home: Some(home.to_string_lossy().to_string()),
            runtime_providers,
            smart_model_routing: SmartModelRoutingConfig {
                enabled: true,
                max_simple_chars: 160,
                max_simple_words: 28,
                cheap_model: Some(CheapModelRouteConfig {
                    provider: Some("openai-codex".to_string()),
                    model: Some("gpt-5-codex".to_string()),
                    base_url: None,
                    api_key_env: None,
                }),
            },
            ..AgentConfig::default()
        };
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let selected = agent.resolve_smart_runtime_route(&[Message::user("帮我总结这段话")]);
        assert_eq!(
            selected.as_ref().and_then(|r| r.provider.as_deref()),
            Some("openai-codex")
        );
        // Best effort cleanup.
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn test_openai_runtime_reads_openai_oauth_token_store_entry() {
        use std::time::{SystemTime, UNIX_EPOCH};

        // The OAuth token is the last source, so no OpenAI key may be set.
        let _env_lock = env_test_lock();
        let _hermes_openai_key = EnvVarGuard::remove("HERMES_OPENAI_API_KEY");
        let _openai_key = EnvVarGuard::remove("OPENAI_API_KEY");

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let home = std::env::temp_dir().join(format!("hermes-openai-auth-fixture-{}", nonce));
        let auth_dir = home.join("auth");
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");
        std::fs::write(
            auth_dir.join("tokens.json"),
            r#"{
  "openai": {
    "provider": "openai",
    "access_token": "openai-oauth-token",
    "token_type": "bearer",
    "refresh_token": null,
    "scope": null,
    "expires_at": "2099-01-01T00:00:00Z"
  }
}"#,
        )
        .expect("write token store");

        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "openai".to_string(),
            RuntimeProviderConfig {
                api_key: None,
                api_key_env: None,
                api_key_env_source: None,
                base_url: None,
                request_timeout_seconds: None,
                api_mode: None,
                command: None,
                args: Vec::new(),
                oauth_token_url: None,
                oauth_client_id: None,
            },
        );

        let config = AgentConfig {
            model: "openai:gpt-4o".to_string(),
            hermes_home: Some(home.to_string_lossy().to_string()),
            runtime_providers,
            ..AgentConfig::default()
        };
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let resolved = agent.resolve_runtime_api_key("openai", None, None);
        assert_eq!(resolved.as_deref(), Some("openai-oauth-token"));
        let _ = std::fs::remove_dir_all(home);
    }

    /// Primary runtime for the reliability route tests. A reply of "primary"
    /// means the turn fell back to it instead of using the route.
    struct ReliabilityRoutePrimary;

    #[async_trait::async_trait]
    impl LlmProvider for ReliabilityRoutePrimary {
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
                message: Message::assistant("primary"),
                usage: None,
                model: "primary".into(),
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
        ) -> futures::stream::BoxStream<'static, Result<StreamChunk, AgentError>> {
            futures::stream::empty().boxed()
        }
    }

    #[test]
    fn test_reliability_route_keeps_provider_base_url_from_env() {
        use std::io::{Read, Write};

        let _env_lock = env_test_lock();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
        let base_url = format!("http://{}/v1", listener.local_addr().expect("fixture address"));
        let _base_url_env = EnvVarGuard::set("DEEPSEEK_BASE_URL", &base_url);
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                if let Some(header_end) = text.find("\r\n\r\n") {
                    let body_len = text[..header_end]
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + body_len {
                        break;
                    }
                }
            }
            let body = r#"{"id":"fixture","object":"chat.completion","created":1,"model":"deepseek-chat","choices":[{"index":0,"message":{"role":"assistant","content":"loopback"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(reply.as_bytes());
            let _ = request_tx.send(String::from_utf8_lossy(&request).to_string());
        });

        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "deepseek".to_string(),
            RuntimeProviderConfig {
                api_key: Some("deepseek-fixture-key".to_string()),
                request_timeout_seconds: Some(5.0),
                ..RuntimeProviderConfig::default()
            },
        );
        let mut config = AgentConfig {
            model: "deepseek:deepseek-reasoner".to_string(),
            provider: Some("deepseek".to_string()),
            runtime_providers,
            retry: RetryConfig {
                max_retries: 0,
                fallback_model: Some("deepseek:deepseek-chat".to_string()),
                ..RetryConfig::default()
            },
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );

        // The same two steps the run loops take once the governor degrades.
        let model = agent
            .resolve_reliability_degrade_model(agent.config.model.as_str(), None)
            .expect("the configured fallback model is the degrade target");
        let route = agent.turn_route_reliability_guard(model);
        let mut ctx = ContextManager::new(100_000);
        ctx.add_message(Message::user("hello"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let response = runtime.block_on(agent.call_llm_with_retry(&ctx, &[], Some(&route), None));

        let request = request_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the reliability route must address the DEEPSEEK_BASE_URL endpoint");
        assert!(
            request.starts_with("POST /v1/chat/completions "),
            "unexpected request line: {request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer deepseek-fixture-key"),
            "the route must send the provider's own credential: {request}"
        );
        let response = response.expect("routed reply");
        assert_eq!(response.message.content.as_deref(), Some("loopback"));
    }

    #[tokio::test]
    async fn runtime_providers_send_the_selected_model_to_the_routed_endpoint() {
        use serde_json::json;
        use wiremock::matchers::{body_partial_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let mut config = AgentConfig {
            skip_memory: true,
            skip_context_files: true,
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );

        for (provider, model) in [
            ("qwen-oauth", "qwen-fixture"),
            ("kimi-coding", "kimi-fixture"),
            ("minimax", "minimax-fixture"),
            ("nous-api", "nous-fixture"),
            ("stepfun", "stepfun-fixture"),
        ] {
            let base_url = format!("{}/{provider}", server.uri());
            Mock::given(method("POST"))
                .and(path(format!("/{provider}/chat/completions")))
                .and(header("authorization", "Bearer fixture-only"))
                .and(body_partial_json(json!({"model": model})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "model": model,
                    "choices": [{"message": {"role": "assistant", "content": "Routed reply"}, "finish_reason": "stop"}]
                })))
                .expect(1)
                .mount(&server)
                .await;

            let routed = agent
                .build_runtime_provider(
                    provider,
                    model,
                    Some(&base_url),
                    None,
                    Some("fixture-only"),
                    None,
                    None,
                )
                .unwrap();
            let response = tokio::time::timeout(
                Duration::from_secs(5),
                routed.chat_completion(
                    &[Message::user("Summarise the field notes")],
                    &[],
                    None,
                    None,
                    None,
                    None,
                ),
            )
            .await
            .unwrap_or_else(|err| panic!("{provider} request timed out: {err}"))
            .unwrap_or_else(|err| panic!("{provider} request failed: {err}"));
            assert_eq!(response.message.content.as_deref(), Some("Routed reply"));
            assert_eq!(response.model, model);
        }
    }

    #[tokio::test]
    async fn runtime_bedrock_alias_uses_the_routed_converse_endpoint() {
        use serde_json::json;
        use wiremock::matchers::{body_partial_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const CHILD: &str = "REFORMED_RUNTIME_BEDROCK_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let test = concat!(
                module_path!(),
                "::runtime_bedrock_alias_uses_the_routed_converse_endpoint"
            )
            .split_once("::")
            .unwrap()
            .1;
            let log_path = home.path().join("fixture-output");
            let log = std::fs::File::create(&log_path).unwrap();
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .env_clear()
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, home.path())))
                .env("HERMES_HOME", home.path())
                .env("HERMES_MANAGED_DIR", home.path().join("managed"))
                // An invalid region keeps a lost route override from reaching AWS.
                .env("AWS_REGION", "fixture invalid region")
                .env("AWS_BEARER_TOKEN_BEDROCK", "fixture-only")
                .envs(Some("SystemRoot").zip(std::env::var_os("SystemRoot")))
                .envs(Some("LLVM_PROFILE_FILE").zip(std::env::var_os("LLVM_PROFILE_FILE")))
                .current_dir(home.path())
                .kill_on_drop(true)
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .args(["--exact", test]);
            let mut child = command.spawn().unwrap();
            let Ok(status) = tokio::time::timeout(Duration::from_secs(20), child.wait()).await else {
                child.kill().await.expect("terminate timed-out fixture");
                panic!("isolated Bedrock route test timed out");
            };
            let output = std::fs::read(&log_path).unwrap();
            let output = String::from_utf8_lossy(&output);
            assert!(
                status.unwrap().success() && output.contains("1 passed; 0 failed"),
                "{output}"
            );
            return;
        }

        let model = "fixture-text-model";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/model/{model}/converse")))
            .and(header("authorization", "Bearer fixture-only"))
            .and(body_partial_json(json!({
                "messages": [{"role": "user", "content": [{"text": "Summarise the field notes"}]}],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "output": {"message": {"role": "assistant", "content": [{"text": "Routed reply"}]}},
                "stopReason": "end_turn",
                "usage": {"inputTokens": 4, "outputTokens": 2},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = AgentConfig {
            skip_memory: true,
            skip_context_files: true,
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );
        let routed = agent
            .build_runtime_provider(
                "aws-bedrock",
                model,
                Some(&server.uri()),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            routed.chat_completion(
                &[Message::user("Summarise the field notes")],
                &[],
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("routed Bedrock request timed out")
        .unwrap();
        assert_eq!(response.model, model);
        assert_eq!(response.message.content.as_deref(), Some("Routed reply"));
    }

    #[test]
    fn test_degrade_guards_do_not_leave_custom_provider() {
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "custom".to_string(),
            RuntimeProviderConfig {
                api_key: Some("custom-fixture-key".to_string()),
                base_url: Some("http://127.0.0.1:9/v1".to_string()),
                ..RuntimeProviderConfig::default()
            },
        );
        let custom = AgentLoop::new(
            AgentConfig {
                model: "custom:local-model".to_string(),
                provider: Some("custom".to_string()),
                runtime_providers,
                ..AgentConfig::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );
        assert_eq!(
            custom.resolve_reliability_degrade_model("custom:local-model", None),
            None,
            "without a configured fallback the reliability guard must stay on the custom endpoint"
        );
        assert_eq!(
            custom.resolve_cost_degrade_model(),
            None,
            "without a configured fallback the cost guard must stay on the custom endpoint"
        );

        let openai = AgentLoop::new(
            AgentConfig {
                model: "openai:gpt-4o".to_string(),
                provider: Some("openai".to_string()),
                ..AgentConfig::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );
        assert_eq!(
            openai
                .resolve_reliability_degrade_model("openai:gpt-4o", None)
                .as_deref(),
            Some("openai:gpt-4o-mini")
        );
        assert_eq!(
            openai.resolve_cost_degrade_model().as_deref(),
            Some("openai:gpt-4o-mini")
        );
    }

    #[test]
    fn reliability_degrade_respects_the_routed_provider_and_model() {
        const OVERRIDE: &str = "HERMES_TOOL_PAYLOAD_FALLBACK_MODEL";
        const ACTIVE_MODEL: &str = "nous:openai/gpt-5.5";
        let _lock = env_test_lock();
        let _default = EnvVarGuard::remove(OVERRIDE);
        let mut config = AgentConfig {
            model: ACTIVE_MODEL.into(),
            provider: Some("nous".into()),
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        let agent = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(DummyProvider),
        );
        let mut route = agent.turn_route_reliability_guard(ACTIVE_MODEL.into());
        route.provider = Some(" nous-api ".into());
        assert_eq!(
            agent
                .resolve_reliability_degrade_model(ACTIVE_MODEL, Some(&route))
                .as_deref(),
            Some("nous-api:nousresearch/hermes-4-70b")
        );

        for (override_model, expected) in [
            (
                "nous-api:nousresearch/hermes-4-32b",
                Some("nous-api:nousresearch/hermes-4-32b"),
            ),
            (ACTIVE_MODEL, None),
        ] {
            let _fallback = EnvVarGuard::set(OVERRIDE, override_model);
            assert_eq!(
                agent
                    .resolve_reliability_degrade_model(ACTIVE_MODEL, Some(&route))
                    .as_deref(),
                expected
            );
        }
    }

    #[test]
    fn fallback_order_preserves_first_spelling_and_skips_active_model() {
        let mut config = AgentConfig {
            model: "fixture:primary".into(),
            provider: Some("fixture".into()),
            ..AgentConfig::default()
        };
        let _home = isolate_route_learning_home(&mut config);
        config.retry.fallback_models = vec![
            " ".into(),
            " Fixture:Primary ".into(),
            " fixture:Nearby ".into(),
            "FIXTURE:NEARBY".into(),
        ];
        config.retry.fallback_model = Some(" fixture:backup ".into());

        for (degrade_model, expected) in [
            (" fixture:cheap ", "fixture:cheap"),
            (" ", "fixture:backup"),
        ] {
            let mut config = config.clone();
            config.cost_guard_degrade_model = Some(degrade_model.into());
            let agent = AgentLoop::new(
                config,
                Arc::new(ToolRegistry::new()),
                Arc::new(DummyProvider),
            );
            assert_eq!(
                agent.resolve_retry_failover_chain("fixture:primary"),
                ["fixture:Nearby", "fixture:backup"]
            );
            assert_eq!(
                agent.resolve_reliability_degrade_model("fixture:primary", None),
                Some("fixture:backup".into())
            );
            assert_eq!(agent.resolve_cost_degrade_model().as_deref(), Some(expected));
        }
    }

    #[test]
    fn test_primary_credential_pool_stays_with_the_primary_provider() {
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "deepseek".to_string(),
            RuntimeProviderConfig {
                api_key: Some("deepseek-fixture-key".to_string()),
                ..RuntimeProviderConfig::default()
            },
        );
        let mut config = AgentConfig {
            model: "openai:gpt-4o".to_string(),
            provider: Some("openai".to_string()),
            runtime_providers,
            smart_model_routing: SmartModelRoutingConfig {
                enabled: true,
                max_simple_chars: 160,
                max_simple_words: 28,
                cheap_model: Some(CheapModelRouteConfig {
                    provider: Some("deepseek".to_string()),
                    model: Some("deepseek-chat".to_string()),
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
            Arc::new(ReliabilityRoutePrimary),
        )
        .with_primary_credential_pool(Arc::new(CredentialPool::single("primary-pool-key")));

        let same_provider = agent.turn_route_reliability_guard("openai:gpt-4o-mini".to_string());
        assert!(
            agent.credential_pool_for_route(&same_provider).is_some(),
            "a route on the primary's provider keeps the primary pool"
        );
        let guard = agent.turn_route_reliability_guard("deepseek:deepseek-chat".to_string());
        assert!(
            agent.credential_pool_for_route(&guard).is_none(),
            "a guard route to another provider must not carry the primary's keys"
        );
        let cheap = agent
            .resolve_smart_runtime_route(&[Message::user("hi")])
            .expect("cheap route");
        assert_eq!(cheap.provider.as_deref(), Some("deepseek"));
        assert!(
            agent.credential_pool_for_route(&cheap).is_none(),
            "a cheap route to another provider must not carry the primary's keys"
        );
    }

    /// Writes an unexpired OAuth store entry for `provider` under `home`.
    fn write_oauth_store_entry(home: &std::path::Path, provider: &str, token: &str) {
        let auth_dir = home.join("auth");
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");
        let store = serde_json::json!({
            provider: {
                "provider": provider,
                "access_token": token,
                "token_type": "bearer",
                "refresh_token": null,
                "scope": null,
                "expires_at": "2099-01-01T00:00:00Z"
            }
        });
        std::fs::write(auth_dir.join("tokens.json"), store.to_string()).expect("write token store");
    }

    #[test]
    fn test_route_prefers_configured_key_over_stored_oauth_token() {
        let home = tempfile::tempdir().expect("tempdir");
        write_oauth_store_entry(home.path(), "openai", "stored-chatgpt-oauth-token");
        let mut runtime_providers = HashMap::new();
        runtime_providers.insert(
            "openai".to_string(),
            RuntimeProviderConfig {
                api_key: Some("configured-openai-key".to_string()),
                base_url: Some("http://127.0.0.1:9/v1".to_string()),
                ..RuntimeProviderConfig::default()
            },
        );
        let agent = AgentLoop::new(
            AgentConfig {
                model: "openai:gpt-4o".to_string(),
                hermes_home: Some(home.path().to_string_lossy().to_string()),
                runtime_providers,
                ..AgentConfig::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );
        // The primary builder uses the configured key first, so a route to
        // the same provider (and its custom base URL) must too.
        assert_eq!(
            agent.resolve_runtime_api_key("openai", None, None).as_deref(),
            Some("configured-openai-key")
        );
    }

    #[test]
    fn test_route_prefers_provider_env_key_over_stored_oauth_token() {
        let _env_lock = env_test_lock();
        let _qwen_key = EnvVarGuard::set("HERMES_QWEN_OAUTH_API_KEY", "qwen-env-key");
        let home = tempfile::tempdir().expect("tempdir");
        write_oauth_store_entry(home.path(), "qwen-oauth", "stored-qwen-oauth-token");
        let agent = AgentLoop::new(
            AgentConfig {
                hermes_home: Some(home.path().to_string_lossy().to_string()),
                ..AgentConfig::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );
        assert_eq!(
            agent.resolve_runtime_api_key("qwen-oauth", None, None).as_deref(),
            Some("qwen-env-key")
        );
    }

    fn write_oauth_store_entries(home: &std::path::Path, entries: &[(&str, &str)]) {
        let auth_dir = home.join("auth");
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");
        let mut store = serde_json::Map::new();
        for (provider, token) in entries {
            store.insert(
                (*provider).to_string(),
                serde_json::json!({
                    "provider": provider,
                    "access_token": token,
                    "token_type": "bearer",
                    "expires_at": "2099-01-01T00:00:00Z"
                }),
            );
        }
        std::fs::write(
            auth_dir.join("tokens.json"),
            serde_json::Value::Object(store).to_string(),
        )
        .expect("write token store");
    }

    #[test]
    fn test_oauth_store_lookup_resolves_qwen_and_gemini_aliases_and_rejects_non_oauth() {
        let home = tempfile::tempdir().expect("tempdir");
        write_oauth_store_entries(
            home.path(),
            &[
                ("qwen-oauth", "stored-qwen-oauth-token"),
                ("google-gemini-cli", "stored-gemini-cli-token"),
                ("nous", "stored-nous-oauth-token"),
            ],
        );
        let agent = AgentLoop::new(
            AgentConfig {
                hermes_home: Some(home.path().to_string_lossy().to_string()),
                ..AgentConfig::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );
        for (provider, expected) in [
            ("qwen-oauth", Some("stored-qwen-oauth-token")),
            ("qwen-cli", Some("stored-qwen-oauth-token")),
            (" Qwen-Portal ", Some("stored-qwen-oauth-token")),
            ("google-gemini-cli", Some("stored-gemini-cli-token")),
            (" Gemini-CLI ", Some("stored-gemini-cli-token")),
            ("\tGEMINI-OAUTH\n", Some("stored-gemini-cli-token")),
            ("nous", Some("stored-nous-oauth-token")),
            (" NOUS ", Some("stored-nous-oauth-token")),
            ("qwen", None),
            ("gemini", None),
            ("nous-api", None),
            ("unknown", None),
        ] {
            assert_eq!(
                agent.resolve_oauth_store_api_key(provider).as_deref(),
                expected,
                "{provider}"
            );
        }
    }

    #[test]
    fn test_qwen_oauth_aliases_resolve_dashscope_url_and_qwen_dispatch() {
        let _env_lock = env_test_lock();
        let _clear_qwen_url = EnvVarGuard::remove("HERMES_QWEN_BASE_URL");
        let _clear_qwen_key = EnvVarGuard::remove("HERMES_QWEN_OAUTH_API_KEY");
        let _clear_dashscope_key = EnvVarGuard::remove("DASHSCOPE_API_KEY");
        let home = tempfile::tempdir().expect("tempdir");
        write_oauth_store_entries(home.path(), &[("qwen-oauth", "stored-qwen-token")]);
        let agent = AgentLoop::new(
            AgentConfig {
                hermes_home: Some(home.path().to_string_lossy().to_string()),
                ..AgentConfig::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );
        for alias in ["qwen-oauth", "qwen-cli", "qwen-portal", " Qwen-Portal "] {
            assert_eq!(
                agent.resolve_runtime_base_url(alias, None).as_deref(),
                Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
                "{alias}"
            );
            assert_eq!(
                AgentLoop::runtime_provider_dispatch_target(alias),
                "qwen-oauth"
            );
            assert!(
                agent
                    .build_runtime_provider(alias, "qwen3-coder-plus", None, None, None, None, None)
                    .is_ok(),
                "{alias}"
            );
        }
    }

    #[test]
    fn test_claude_and_codex_aliases_dispatch_to_oauth_aware_providers() {
        let _env_lock = env_test_lock();
        let _clear_anth_key = EnvVarGuard::remove("ANTHROPIC_API_KEY");
        let _clear_codex_key = EnvVarGuard::remove("HERMES_OPENAI_CODEX_API_KEY");
        let home = tempfile::tempdir().expect("tempdir");
        write_oauth_store_entries(
            home.path(),
            &[
                ("anthropic", "stored-anthropic-token"),
                ("openai-codex", "stored-codex-token"),
            ],
        );
        let agent = AgentLoop::new(
            AgentConfig {
                hermes_home: Some(home.path().to_string_lossy().to_string()),
                ..AgentConfig::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ReliabilityRoutePrimary),
        );
        for (alias, expected_target, model, expected_tok) in [
            ("claude", "anthropic", "claude-sonnet-4-6", "stored-anthropic-token"),
            ("claude-code", "anthropic", "claude-sonnet-4-6", "stored-anthropic-token"),
            (" CODEX ", "openai-codex", "gpt-5.3-codex", "stored-codex-token"),
        ] {
            assert_eq!(
                AgentLoop::runtime_provider_dispatch_target(alias),
                expected_target
            );
            let built = agent
                .build_runtime_provider(alias, model, None, None, None, None, None)
                .expect("build oauth alias provider");
            assert!(built.credential_from_oauth_store(), "{alias}");
            assert_eq!(built.active_credential().as_deref(), Some(expected_tok));
        }
    }

    #[test]
    fn test_oauth_refresh_config_resolves_unambiguous_alias_and_canonical_precedence() {
        let _env_lock = env_test_lock();
        let _clear_url = EnvVarGuard::remove("HERMES_QWEN_OAUTH_TOKEN_URL");
        let _clear_client = EnvVarGuard::remove("HERMES_QWEN_OAUTH_CLIENT_ID");
        let make_cfg = |url: &str, client: &str| RuntimeProviderConfig {
            oauth_token_url: Some(url.to_string()),
            oauth_client_id: Some(client.to_string()),
            ..RuntimeProviderConfig::default()
        };
        let make_agent = |runtime_providers| {
            AgentLoop::new(
                AgentConfig {
                    runtime_providers,
                    ..AgentConfig::default()
                },
                Arc::new(ToolRegistry::new()),
                Arc::new(ReliabilityRoutePrimary),
            )
        };

        let alias_only = make_agent(HashMap::from([
            ("qwen-cli".to_string(), make_cfg("https://cli.example/tok", "cli-id")),
            ("qwen".to_string(), make_cfg("https://api.example/tok", "api-id")),
        ]));
        assert_eq!(
            alias_only.oauth_refresher().oauth_refresh_config("qwen-oauth"),
            Some(("https://cli.example/tok".to_string(), "cli-id".to_string()))
        );

        let canonical_wins = make_agent(HashMap::from([
            ("qwen-oauth".to_string(), make_cfg("https://canon.example/tok", "canon-id")),
            ("qwen-cli".to_string(), make_cfg("https://cli.example/tok", "cli-id")),
        ]));
        assert_eq!(
            canonical_wins.oauth_refresher().oauth_refresh_config("qwen-oauth"),
            Some(("https://canon.example/tok".to_string(), "canon-id".to_string()))
        );

        let ambiguous = make_agent(HashMap::from([
            ("qwen-cli".to_string(), make_cfg("https://cli.example/tok", "cli-id")),
            ("qwen-portal".to_string(), make_cfg("https://portal.example/tok", "portal-id")),
        ]));
        assert_eq!(ambiguous.oauth_refresher().oauth_refresh_config("qwen-oauth"), None);
    }

    #[test]
    fn test_runtime_provider_vertex_aliases_build_without_static_key() {
        let agent = AgentLoop::new(
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(crate::vertex::VertexProvider::new(
                "google/gemini-3-flash-preview",
            )),
        );
        for provider in [
            "vertex",
            "google-vertex",
            "vertex-ai",
            "gcp-vertex",
            "vertexai",
        ] {
            let built = agent.build_runtime_provider(
                provider,
                "google/gemini-3-flash-preview",
                None,
                None,
                None,
                None,
                None,
            );
            assert!(built.is_ok(), "{provider} runtime provider should build");
        }
    }
