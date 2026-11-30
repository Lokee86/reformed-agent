#[test]
fn test_anthropic_convert_messages() {
    let messages = vec![
        Message::system("You are helpful"),
        Message::user("Hello"),
        Message::assistant("Hi there!"),
    ];
    let (system, msgs) = AnthropicProvider::convert_messages(&messages, None);
    assert_eq!(system.as_deref(), Some("You are helpful"));
    assert_eq!(msgs.len(), 2); // user + assistant, system extracted
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");
}

#[test]
fn test_anthropic_system_uses_text_or_explicit_cache_blocks() {
    let mut messages = [
        Message::system("Anticipate rain"),
        Message::user("Check the forecast"),
    ];
    assert_eq!(
        anthropic_system_param(&messages, "Anticipate rain", false),
        serde_json::json!("Anticipate rain")
    );

    messages[0].cache_control = Some(hermes_core::CacheControl {
        cache_type: hermes_core::CacheType::Ephemeral,
    });
    assert_eq!(
        anthropic_system_param(&messages, "Anticipate rain", false),
        serde_json::json!([{
            "type": "text",
            "text": "Anticipate rain",
            "cache_control": {"type": "ephemeral"},
        }])
    );
}

#[test]
fn test_anthropic_breakpoints_reserve_budget_for_explicit_markers() {
    let messages = [
        Message::system("Use Celsius"),
        Message::user("Tomorrow's forecast"),
        Message::assistant("Showers"),
    ];
    let marker = serde_json::json!({"type": "ephemeral"});
    let mut body = serde_json::json!({
        "system": [{"type": "text", "text": "Use Celsius", "cache_control": marker}],
        "tools": [
            {"name": "weather", "cache_control": marker},
            {"name": "calendar", "cache_control": marker},
        ],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Tomorrow's forecast"}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "Showers"},
                {"type": "thinking", "thinking": "Consider the season"},
            ]},
        ]
    });

    add_anthropic_cache_breakpoints(&mut body, &messages, None);

    assert_eq!(body["system"][0]["cache_control"], marker);
    assert_eq!(body["messages"][1]["content"][0]["cache_control"], marker);
    assert!(body["messages"][1]["content"][1]
        .get("cache_control")
        .is_none());
    assert!(body["messages"][0]["content"][0]
        .get("cache_control")
        .is_none());
}

#[test]
fn test_anthropic_preserves_cache_markers_in_caller_messages() {
    let extra = serde_json::json!({
        "prompt_cache_ttl": "1h",
        "messages": [
            {"role": "user", "content": [{
                "type": "text",
                "text": "Read the forecast",
                "cache_control": {"type": "ephemeral"},
            }]},
            {"role": "assistant", "content": [{"type": "text", "text": "Showers"}]},
        ],
    });
    let messages = [
        Message::user("Read the forecast"),
        Message::assistant("Showers"),
    ];
    let mut body = serde_json::json!({"messages": extra["messages"]});

    add_anthropic_cache_breakpoints(&mut body, &messages, Some(&extra));
    apply_anthropic_cache_ttl(&mut body, Some(&extra));

    assert_eq!(body["messages"], extra["messages"]);
}

#[test]
fn test_anthropic_convert_messages_decodes_acp_multimodal_user_parts() {
    let parts = serde_json::json!([
        {"type": "text", "text": "see attachment"},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}
    ]);
    let messages = vec![Message::user(format!("{ACP_MULTIMODAL_PREFIX}{parts}"))];
    let (_, msgs) = AnthropicProvider::convert_messages(&messages, None);
    let blocks = msgs[0]["content"].as_array().expect("blocks");
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "image");
}

#[test]
fn test_anthropic_convert_messages_omits_empty_multimodal_parts() {
    let parts = serde_json::json!([
        {"type": "text", "text": ""},
        {"type": "image_url", "image_url": {"url": " "}},
        {"type": "other"}
    ]);
    let messages = [Message::user(format!("{ACP_MULTIMODAL_PREFIX}{parts}"))];
    let (_, converted) = AnthropicProvider::convert_messages(&messages, None);
    assert_eq!(
        converted,
        [serde_json::json!({"role": "user", "content": []})]
    );
}

#[test]
fn test_anthropic_convert_messages_with_tool_result() {
    let messages = vec![
        Message::system("System"),
        Message::user("Do something"),
        Message {
            role: MessageRole::Assistant,
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "tc_1".to_string(),
                function: FunctionCall {
                    name: "read_file".to_string(),
                    arguments: r#"{"path":"test.txt"}"#.to_string(),
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
            anthropic_content_blocks: None,
            cache_control: None,
        },
        Message::tool_result("tc_1", "file contents here"),
    ];
    let (system, msgs) = AnthropicProvider::convert_messages(&messages, None);
    assert_eq!(system.as_deref(), Some("System"));
    assert_eq!(msgs.len(), 3); // user, assistant with tool_use, user with tool_result
                               // Assistant message should have tool_use block
    let assistant_content = msgs[1]["content"].as_array().unwrap();
    assert_eq!(assistant_content[0]["type"], "tool_use");
    assert_eq!(assistant_content[0]["name"], "read_file");
    // Tool result should be a user message with tool_result block
    let tool_content = msgs[2]["content"].as_array().unwrap();
    assert_eq!(tool_content[0]["type"], "tool_result");
    assert_eq!(tool_content[0]["tool_use_id"], "tc_1");
}

#[test]
fn test_anthropic_convert_messages_preserves_ordered_content_blocks() {
    let ordered_blocks = vec![
        serde_json::json!({"type": "thinking", "thinking": "first", "signature": "sig-1"}),
        serde_json::json!({"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.py"}}),
        serde_json::json!({"type": "thinking", "thinking": "second", "signature": "sig-2"}),
        serde_json::json!({"type": "tool_use", "id": "toolu_2", "name": "read_file", "input": {"path": "b.py"}}),
    ];
    let messages = vec![Message {
        role: MessageRole::Assistant,
        content: None,
        tool_calls: Some(vec![
            ToolCall {
                id: "toolu_1".to_string(),
                function: FunctionCall {
                    name: "read_file".to_string(),
                    arguments: r#"{"path":"a.py"}"#.to_string(),
                },
                extra_content: None,
            },
            ToolCall {
                id: "toolu_2".to_string(),
                function: FunctionCall {
                    name: "read_file".to_string(),
                    arguments: r#"{"path":"b.py"}"#.to_string(),
                },
                extra_content: None,
            },
        ]),
        tool_call_id: None,
        name: None,
        reasoning_content: Some("first\nsecond".to_string()),
        anthropic_content_blocks: Some(ordered_blocks.clone()),
        cache_control: None,
    }];

    let (_, msgs) = AnthropicProvider::convert_messages(&messages, None);
    let content = msgs[0]["content"].as_array().unwrap();
    let order: Vec<(&str, String)> = content
        .iter()
        .map(|block| {
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            let key = block
                .get("signature")
                .or_else(|| block.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (block_type, key)
        })
        .collect();
    assert_eq!(
        order,
        vec![
            ("thinking", "sig-1".to_string()),
            ("tool_use", "toolu_1".to_string()),
            ("thinking", "sig-2".to_string()),
            ("tool_use", "toolu_2".to_string()),
        ]
    );
}

#[test]
fn test_anthropic_convert_messages_kimi_tool_replay_preserves_reasoning_content() {
    let messages = vec![Message {
        role: MessageRole::Assistant,
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: "tc_kimi".to_string(),
            function: FunctionCall {
                name: "terminal".to_string(),
                arguments: r#"{"command":"date"}"#.to_string(),
            },
            extra_content: None,
        }]),
        tool_call_id: None,
        name: None,
        reasoning_content: Some("provider scratchpad".to_string()),
        anthropic_content_blocks: None,
        cache_control: None,
    }];
    let (_, msgs) =
        AnthropicProvider::convert_messages(&messages, Some("https://api.kimi.com/coding/v1"));
    let content = msgs[0]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "provider scratchpad");
    assert_eq!(content[1]["type"], "tool_use");
}

#[test]
fn test_anthropic_convert_messages_kimi_accepts_empty_reasoning_content() {
    let messages = vec![Message {
        role: MessageRole::Assistant,
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: "tc_empty".to_string(),
            function: FunctionCall {
                name: "terminal".to_string(),
                arguments: r#"{"command":"ls"}"#.to_string(),
            },
            extra_content: None,
        }]),
        tool_call_id: None,
        name: None,
        reasoning_content: Some(String::new()),
        anthropic_content_blocks: None,
        cache_control: None,
    }];
    let (_, msgs) =
        AnthropicProvider::convert_messages(&messages, Some("https://api.moonshot.ai/v1"));
    let content = msgs[0]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "");
}

#[test]
fn test_anthropic_convert_messages_non_kimi_skips_thinking_block() {
    let messages = vec![Message {
        role: MessageRole::Assistant,
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: "tc_other".to_string(),
            function: FunctionCall {
                name: "terminal".to_string(),
                arguments: r#"{"command":"pwd"}"#.to_string(),
            },
            extra_content: None,
        }]),
        tool_call_id: None,
        name: None,
        reasoning_content: Some("scratchpad".to_string()),
        anthropic_content_blocks: None,
        cache_control: None,
    }];
    let (_, msgs) =
        AnthropicProvider::convert_messages(&messages, Some("https://api.anthropic.com"));
    let content = msgs[0]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "tool_use");
}

#[test]
fn test_anthropic_messages_url_adds_azure_api_version_query() {
    let url = AnthropicProvider::messages_url_for_base_url(
        "https://my-resource.openai.azure.com/anthropic",
    );
    assert_eq!(
        url,
        "https://my-resource.openai.azure.com/anthropic/v1/messages?api-version=2025-04-15"
    );

    let existing = AnthropicProvider::messages_url_for_base_url(
        "https://my-resource.openai.azure.com/anthropic?api-version=2024-01-01",
    );
    assert_eq!(
        existing,
        "https://my-resource.openai.azure.com/anthropic/v1/messages?api-version=2024-01-01"
    );
}

#[tokio::test]
async fn anthropic_probes_a_stale_connection_once_before_requests() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(204))
        .expect(2)
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new("fixture-only").with_base_url(server.uri());
    *provider.client.lock().unwrap() = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    *provider.client_refreshed_at.lock().unwrap() = Instant::now() - Duration::from_secs(301);

    let url = provider.messages_url();
    let body = serde_json::json!({});
    for _ in 0..2 {
        let response = provider
            .send_with_dead_connection_recovery(&url, "fixture-only", &body)
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    }
    let requests = server.received_requests().await.unwrap();
    let methods: Vec<_> = requests
        .iter()
        .map(|request| request.method.as_str())
        .collect();
    assert_eq!(methods, ["GET", "POST", "POST"]);
}

#[tokio::test]
async fn test_anthropic_invalid_endpoint_reports_request_error() {
    let provider = AnthropicProvider::new("fixture-key").with_base_url(" http://[ ");
    let url = provider.messages_url();
    assert_eq!(url, "http://[/v1/messages");
    let stale = Instant::now() - Duration::from_secs(301);
    *provider.client_refreshed_at.lock().unwrap() = stale;

    let error = provider
        .send_with_dead_connection_recovery(&url, "fixture-key", &serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(matches!(error, AgentError::LlmApi(message) if message.starts_with("HTTP request failed:")));
    assert!(*provider.client_refreshed_at.lock().unwrap() > stale);
}

#[test]
fn test_anthropic_request_uses_bearer_auth_and_azure_betas_for_foundry() {
    let provider = AnthropicProvider::new("azure-foundry-secret")
        .with_base_url("https://my-resource.openai.azure.com/anthropic");
    let url = provider.messages_url();
    let request = provider
        .build_request(
            &Client::new(),
            &url,
            "azure-foundry-secret",
            &serde_json::json!({}),
        )
        .build()
        .expect("request");
    let headers = request.headers();
    assert_eq!(
        headers.get("Authorization").and_then(|h| h.to_str().ok()),
        Some("Bearer azure-foundry-secret")
    );
    assert!(headers.get("x-api-key").is_none());
    let betas = headers
        .get("anthropic-beta")
        .and_then(|h| h.to_str().ok())
        .expect("anthropic-beta");
    assert!(betas.contains("context-1m-2025-08-07"));
    assert!(betas.contains("fine-grained-tool-streaming-2025-05-14"));
}

#[test]
fn test_anthropic_request_uses_api_key_for_native_api_key() {
    let provider = AnthropicProvider::new("sk-ant-api03-secret");
    let request = provider
        .build_request(
            &Client::new(),
            "https://api.anthropic.com/v1/messages",
            "sk-ant-api03-secret",
            &serde_json::json!({}),
        )
        .build()
        .expect("request");
    let headers = request.headers();
    assert_eq!(
        headers.get("x-api-key").and_then(|h| h.to_str().ok()),
        Some("sk-ant-api03-secret")
    );
    assert!(headers.get("Authorization").is_none());
    let betas = headers
        .get("anthropic-beta")
        .and_then(|h| h.to_str().ok())
        .expect("anthropic-beta");
    assert!(betas.contains("interleaved-thinking-2025-05-14"));
    assert!(!betas.contains("oauth-2025-04-20"));
    assert!(!betas.contains("context-1m-2025-08-07"));
}

#[test]
fn test_anthropic_request_uses_bearer_and_oauth_betas_for_native_oauth() {
    let provider = AnthropicProvider::new("sk-ant-oat01-secret");
    let request = provider
        .build_request(
            &Client::new(),
            "https://api.anthropic.com/v1/messages",
            "sk-ant-oat01-secret",
            &serde_json::json!({}),
        )
        .build()
        .expect("request");
    let headers = request.headers();
    assert_eq!(
        headers.get("Authorization").and_then(|h| h.to_str().ok()),
        Some("Bearer sk-ant-oat01-secret")
    );
    assert!(headers.get("x-api-key").is_none());
    let betas = headers
        .get("anthropic-beta")
        .and_then(|h| h.to_str().ok())
        .expect("anthropic-beta");
    assert!(betas.contains("oauth-2025-04-20"));
    assert!(betas.contains("claude-code-20250219"));
}

#[test]
fn anthropic_provider_request_timeout_survives_client_rebuilds() {
    let provider = AnthropicProvider::new("sk-ant-api03-secret").with_request_timeout_seconds(90.0);

    assert_eq!(
        provider.configured_request_timeout(),
        Some(Duration::from_secs(90))
    );

    provider.refresh_client("unit test");
    assert_eq!(
        provider.configured_request_timeout(),
        Some(Duration::from_secs(90))
    );
}

#[test]
fn test_anthropic_strips_sampling_and_unsupported_fast_controls() {
    let mut body = serde_json::json!({
        "model": "claude-opus-4-8-fast",
        "messages": [],
        "temperature": 0.7,
        "top_p": 0.9,
        "top_k": 20,
        "speed": "fast"
    });
    AnthropicProvider::strip_unsupported_anthropic_controls(&mut body, "claude-opus-4-8-fast");
    assert!(body.get("temperature").is_none());
    assert!(body.get("top_p").is_none());
    assert!(body.get("top_k").is_none());
    assert!(body.get("speed").is_none());

    let mut supported = serde_json::json!({
        "model": "claude-opus-4-6",
        "messages": [],
        "temperature": 0.7,
        "speed": "fast"
    });
    AnthropicProvider::strip_unsupported_anthropic_controls(&mut supported, "claude-opus-4-6");
    assert_eq!(supported["temperature"], serde_json::json!(0.7));
    assert_eq!(supported["speed"], serde_json::json!("fast"));
}

#[test]
fn anthropic_pooled_provider_refuses_a_replaced_credential() {
    let pooled = AnthropicProvider::new("old-token")
        .with_credential_pool(Arc::new(CredentialPool::new(vec!["pool-key".to_string()])));
    assert_eq!(pooled.active_credential(), None);
    assert!(!pooled.replace_credential("new-token"));
    assert_eq!(pooled.effective_api_key(), "pool-key");
}
