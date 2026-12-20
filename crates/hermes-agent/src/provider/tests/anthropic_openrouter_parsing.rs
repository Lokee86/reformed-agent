#[test]
fn test_anthropic_parse_response() {
    let json = serde_json::json!({
        "content": [
            {"type": "text", "text": "Here is the answer."}
        ],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": 100,
            "output_tokens": 50
        }
    });
    let resp = AnthropicProvider::parse_response(&json).unwrap();
    assert_eq!(resp.message.content.as_deref(), Some("Here is the answer."));
    assert_eq!(resp.finish_reason.as_deref(), Some("stop"));
    assert_eq!(resp.usage.as_ref().unwrap().prompt_tokens, 100);
    assert_eq!(resp.usage.as_ref().unwrap().completion_tokens, 50);
}

#[test]
fn test_anthropic_parse_response_preserves_thinking_as_reasoning_content() {
    let json = serde_json::json!({
        "content": [
            {"type": "thinking", "thinking": "step 1"},
            {"type": "text", "text": "answer"}
        ],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": 10,
            "output_tokens": 5
        }
    });
    let resp = AnthropicProvider::parse_response(&json).unwrap();
    assert_eq!(resp.message.content.as_deref(), Some("answer"));
    assert_eq!(resp.message.reasoning_content.as_deref(), Some("step 1"));
}

#[test]
fn test_anthropic_parse_response_preserves_interleaved_content_blocks() {
    let json = serde_json::json!({
        "content": [
            {"type": "thinking", "thinking": "first", "signature": "sig-1"},
            {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.py"}},
            {"type": "redacted_thinking", "data": "ciphertext"},
            {"type": "tool_use", "id": "toolu_2", "name": "read_file", "input": {"path": "b.py"}}
        ],
        "model": "claude-opus-4-8",
        "stop_reason": "tool_use",
        "usage": {
            "input_tokens": 10,
            "output_tokens": 5
        }
    });
    let resp = AnthropicProvider::parse_response(&json).unwrap();
    let blocks = resp
        .message
        .anthropic_content_blocks
        .as_ref()
        .expect("ordered blocks");
    assert_eq!(blocks.len(), 4);
    assert_eq!(blocks[0]["signature"], "sig-1");
    assert_eq!(blocks[1]["id"], "toolu_1");
    assert_eq!(blocks[2]["type"], "redacted_thinking");
    assert_eq!(blocks[3]["id"], "toolu_2");
}

#[test]
fn test_anthropic_parse_response_with_tool_use() {
    let json = serde_json::json!({
        "content": [
            {"type": "text", "text": "Let me read that file."},
            {
                "type": "tool_use",
                "id": "toolu_123",
                "name": "read_file",
                "input": {"path": "test.txt"}
            }
        ],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "tool_use",
        "usage": {
            "input_tokens": 200,
            "output_tokens": 80
        }
    });
    let resp = AnthropicProvider::parse_response(&json).unwrap();
    assert_eq!(resp.finish_reason.as_deref(), Some("tool_calls"));
    let tc = resp.message.tool_calls.as_ref().unwrap();
    assert_eq!(tc.len(), 1);
    assert_eq!(tc[0].id, "toolu_123");
    assert_eq!(tc[0].function.name, "read_file");
}

#[test]
fn test_openrouter_parse_response_with_reasoning() {
    let json = serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "The answer is 42.",
                "reasoning_content": "Let me think step by step..."
            },
            "finish_reason": "stop"
        }],
        "model": "deepseek/deepseek-r1",
        "usage": {
            "prompt_tokens": 50,
            "completion_tokens": 30,
            "total_tokens": 80
        }
    });
    let resp = OpenRouterProvider::parse_openrouter_response(&json).unwrap();
    assert_eq!(resp.message.content.as_deref(), Some("The answer is 42."));
    assert_eq!(
        resp.message.reasoning_content.as_deref(),
        Some("Let me think step by step...")
    );
}

#[test]
fn test_openrouter_parse_response_with_reasoning_details() {
    let json = serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Final answer.",
                "reasoning_details": [
                    {"type": "text", "text": "Step 1"},
                    {"type": "text", "text": "Step 2"}
                ]
            },
            "finish_reason": "stop"
        }],
        "model": "openai/o1-preview"
    });
    let resp = OpenRouterProvider::parse_openrouter_response(&json).unwrap();
    let reasoning = resp.message.reasoning_content.as_deref().unwrap();
    assert!(reasoning.contains("Step 1"));
    assert!(reasoning.contains("Step 2"));
}

#[test]
fn test_openrouter_parse_response_null_content_preserves_reasoning() {
    let json = serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "reasoning_content": "Tool-only reasoning path"
            },
            "finish_reason": "stop"
        }],
        "model": "deepseek/deepseek-r1"
    });

    let resp = OpenRouterProvider::parse_openrouter_response(&json)
        .expect("reasoning-only OpenRouter response should parse");

    assert_eq!(resp.message.content.as_deref(), Some(""));
    assert_eq!(
        resp.message.reasoning_content.as_deref(),
        Some("Tool-only reasoning path")
    );
}

#[test]
fn test_openrouter_build_headers() {
    let provider = OpenRouterProvider::new("key")
        .with_http_referer("https://example.com")
        .with_x_title("My App");
    let headers = provider.build_headers();
    assert!(headers
        .iter()
        .any(|(k, v)| k == "HTTP-Referer" && v == "https://example.com"));
    assert!(headers.iter().any(|(k, v)| k == "X-Title" && v == "My App"));
}

#[test]
fn test_openrouter_parse_response_cache_control_from_extra_body() {
    let extra = serde_json::json!({
        "response_cache": {
            "enabled": true,
            "ttl_secs": 42,
            "clear": false
        }
    });
    let control = OpenRouterProvider::parse_response_cache_control(Some(&extra));
    assert!(control.enabled);
    assert_eq!(control.ttl_secs, 42);
    assert!(!control.clear);
}

#[test]
fn test_openrouter_merge_extra_body_strips_local_cache_fields() {
    let extra = serde_json::json!({
        "response_cache": {"enabled": true},
        "response_cache_enabled": true,
        "response_cache_ttl_secs": 30,
        "response_cache_clear": false,
        "strict_api": true,
        "strict_tool_calls": true,
        "provider_strict": true,
        "reasoning_effort": "high",
        "route": "fallback",
        "provider": {"order": ["openai"]}
    });
    let merged = OpenRouterProvider::merge_extra_body(Some(&extra)).expect("merged body");
    assert!(merged.get("response_cache").is_none());
    assert!(merged.get("response_cache_enabled").is_none());
    assert!(merged.get("response_cache_ttl_secs").is_none());
    assert!(merged.get("response_cache_clear").is_none());
    assert!(merged.get("strict_api").is_none());
    assert!(merged.get("strict_tool_calls").is_none());
    assert!(merged.get("provider_strict").is_none());
    assert!(merged.get("reasoning_effort").is_none());
    assert_eq!(merged["reasoning"]["effort"], "high");
    assert_eq!(
        merged.get("route").and_then(|v| v.as_str()),
        Some("fallback")
    );
    assert!(merged.get("provider").is_some());
}

#[tokio::test]
async fn openrouter_sends_cache_controls_and_reuses_successful_replies() {
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    assert!(server.address().ip().is_loopback());
    let mut provider = OpenRouterProvider::new("synthetic-openrouter-fixture")
        .with_http_referer("https://fixture.example.invalid")
        .with_x_title("Survey fixture");
    provider.inner = provider
        .inner
        .with_base_url(format!("{}/api/v1", server.uri()));
    provider.inner.client = Arc::new(Mutex::new(
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
    ));

    let model = "openai/gpt-4o";
    let messages = [Message::user(format!("Survey {}", uuid::Uuid::new_v4()))];
    let cache = serde_json::json!({
        "route": "fallback",
        "response_cache": {"enabled": true, "ttl_secs": 120}
    });
    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .and(header(
            "authorization",
            "Bearer synthetic-openrouter-fixture",
        ))
        .and(header("http-referer", "https://fixture.example.invalid"))
        .and(header("x-title", "Survey fixture"))
        .and(header("x-openrouter-cache", "true"))
        .and(body_partial_json(
            serde_json::json!({"model":model,"route":"fallback"}),
        ))
        .and(|request: &wiremock::Request| {
            request
                .body_json::<Value>()
                .is_ok_and(|body| body.get("response_cache").is_none())
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "model": model,
            "choices": [{
                "message": {"role":"assistant","content":"Survey complete"},
                "finish_reason":"stop"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    for _ in 0..2 {
        let completion = provider
            .chat_completion(&messages, &[], None, None, Some(model), Some(&cache))
            .await
            .unwrap();
        assert_eq!(
            completion.message.content.as_deref(),
            Some("Survey complete")
        );
        assert_eq!(completion.finish_reason.as_deref(), Some("stop"));
    }

    server.verify().await;
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .and(header("x-openrouter-cache", "true"))
        .and(header("x-openrouter-cache-clear", "true"))
        .respond_with(ResponseTemplate::new(400).set_body_string("invalid fixture request"))
        .expect(1)
        .mount(&server)
        .await;
    let clear = serde_json::json!({
        "route": "fallback",
        "response_cache": {"enabled": true, "clear": true}
    });
    let error = provider
        .chat_completion(&messages, &[], None, None, Some(model), Some(&clear))
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("400 Bad Request: invalid fixture request"));

    server.verify().await;
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .and(header("x-title", "Survey fixture"))
        .and(body_partial_json(
            serde_json::json!({"model":model,"stream":true}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Weather clear\"}}]}\n\n",
                "data: [DONE]\n\n",
            ),
            "text/event-stream",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut stream = provider.chat_completion_stream(&messages, &[], None, None, Some(model), None);
    let mut text = String::new();
    while let Some(chunk) = stream.next().await {
        if let Some(content) = chunk.unwrap().delta.and_then(|delta| delta.content) {
            text.push_str(&content);
        }
    }
    assert_eq!(text, "Weather clear");
}

#[test]
fn test_anthropic_convert_tools() {
    let tools = vec![ToolSchema::new(
        "read_file",
        "Read a file",
        hermes_core::JsonSchema::new("object"),
    )];
    let converted = AnthropicProvider::convert_tools(&tools);
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0]["name"], "read_file");
    assert_eq!(converted[0]["description"], "Read a file");
    assert!(converted[0].get("input_schema").is_some());
}

#[test]
fn test_anthropic_resolve_messages_max_tokens_prefers_positive_request() {
    let resolved = AnthropicProvider::resolve_messages_max_tokens(Some(8192), "claude-opus-4-1");
    assert_eq!(resolved, 8192);
}

#[test]
fn test_anthropic_resolve_messages_max_tokens_zero_falls_back_to_model_default() {
    let resolved = AnthropicProvider::resolve_messages_max_tokens(Some(0), "claude-opus-4-6");
    assert!(resolved > 0);
    assert_eq!(resolved, get_anthropic_max_output("claude-opus-4-6"));
}

#[test]
fn test_anthropic_resolve_messages_max_tokens_none_falls_back_to_model_default() {
    let resolved = AnthropicProvider::resolve_messages_max_tokens(None, "claude-sonnet-4-6");
    assert!(resolved > 0);
    assert_eq!(resolved, get_anthropic_max_output("claude-sonnet-4-6"));
}

#[test]
fn test_anthropic_parse_response_counts_cached_prompt_tokens() {
    let json = serde_json::json!({
        "content": [{"type": "text", "text": "ok"}],
        "model": "claude-sonnet-4-6",
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": 10,
            "cache_read_input_tokens": 1000,
            "cache_creation_input_tokens": 200,
            "output_tokens": 5
        }
    });
    let usage = AnthropicProvider::parse_response(&json)
        .unwrap()
        .usage
        .unwrap();
    assert_eq!(usage.prompt_tokens, 1210);
    assert_eq!(usage.cache_read_tokens, 1000);
    assert_eq!(usage.cache_write_tokens, 200);
    assert_eq!(usage.completion_tokens, 5);
    assert_eq!(usage.total_tokens, 1215);
}

#[tokio::test]
async fn a_refused_message_request_is_retried() {
    // A connected client occupies its local port and refuses new connections to it.
    let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socket = tokio::net::TcpStream::connect(peer.local_addr().unwrap())
        .await
        .unwrap();
    let address = socket.local_addr().unwrap();
    let provider = AnthropicProvider::new("test-credential")
        .with_base_url(format!("http://{address}"))
        .with_request_timeout_seconds(3.0);

    let error = provider
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AgentError::LlmApi(message)
            if message.starts_with("HTTP request failed after reconnect retry:")),
        "{error:?}"
    );
}

/// The last usage a stream reports when `message_start` carries 10 input
/// tokens, 1,000 read from the cache and 200 written to it, and
/// `message_delta` carries `delta_usage`.
async fn last_streamed_anthropic_usage(delta_usage: &'static str) -> UsageStats {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = vec![0u8; 65536];
        let _ = socket.read(&mut request).await;
        let body = format!(
            concat!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"usage\":",
                "{{\"input_tokens\":10,\"cache_read_input_tokens\":1000,",
                "\"cache_creation_input_tokens\":200,\"output_tokens\":1}}}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,",
                "\"delta\":{{\"type\":\"text_delta\",\"text\":\"hi\"}}}}\n\n",
                "event: message_delta\ndata: {{\"type\":\"message_delta\",",
                "\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{}}}\n\n",
                "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
            ),
            delta_usage
        );
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(body.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
    });

    let provider =
        AnthropicProvider::new("sk-ant-api03-test").with_base_url(format!("http://{addr}"));
    let mut stream =
        provider.chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None);
    let mut last_usage = None;
    while let Some(chunk) = stream.next().await {
        if let Some(usage) = chunk.unwrap().usage {
            last_usage = Some(usage);
        }
    }
    last_usage.expect("a usage chunk")
}

#[tokio::test]
async fn a_streamed_anthropic_message_ends_with_its_whole_usage() {
    let usage = last_streamed_anthropic_usage("{\"output_tokens\":7}").await;
    assert_eq!(usage.prompt_tokens, 1210);
    assert_eq!(usage.cache_read_tokens, 1000);
    assert_eq!(usage.cache_write_tokens, 200);
    assert_eq!(usage.completion_tokens, 7);
    assert_eq!(usage.total_tokens, 1217);
}

#[tokio::test]
async fn a_streamed_anthropic_message_delta_with_prompt_counts_wins() {
    // The documented cumulative shape repeats the prompt counts; where they
    // differ from `message_start`'s, the delta's are the final ones.
    let usage = last_streamed_anthropic_usage(concat!(
        "{\"input_tokens\":12,\"cache_read_input_tokens\":800,",
        "\"cache_creation_input_tokens\":0,\"output_tokens\":7}"
    ))
    .await;
    assert_eq!(usage.prompt_tokens, 812);
    assert_eq!(usage.cache_read_tokens, 800);
    assert_eq!(usage.cache_write_tokens, 0);
    assert_eq!(usage.completion_tokens, 7);
    assert_eq!(usage.total_tokens, 819);
}

#[tokio::test(start_paused = true)]
async fn anthropic_provider_covers_rate_limit_stale_refresh_messages_and_parse_edges() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Rate limiter attach, update, and wait.
    let tracker = Arc::new(RateLimitTracker::new());
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("retry-after", "1".parse().unwrap());
    let provider = AnthropicProvider::new("k").with_rate_limiter(tracker);
    provider.update_rate_limit(&headers);
    provider.check_rate_limit().await;
    // Fresh tracker with no active rate limit takes the no-wait branch.
    AnthropicProvider::new("k")
        .with_rate_limiter(Arc::new(RateLimitTracker::new()))
        .check_rate_limit()
        .await;

    // Stale client refresh on recoverable connect error.
    let closed_addr = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    *provider.client_refreshed_at.lock().unwrap() = Instant::now() - Duration::from_secs(600);
    provider
        .maybe_refresh_stale_client(&format!("http://{closed_addr}/"))
        .await;

    // URL normalization with /v1 suffix and strip_unsupported_anthropic_controls non-object.
    assert_eq!(
        AnthropicProvider::messages_url_for_base_url("https://api.anthropic.com/v1"),
        "https://api.anthropic.com/v1/messages"
    );
    let mut non_obj = serde_json::json!(42);
    AnthropicProvider::strip_unsupported_anthropic_controls(&mut non_obj, "claude-opus-4");
    assert_eq!(non_obj, serde_json::json!(42));

    // Message conversion cache_control and empty-content edge cases (lines 172, 514, 533, 575, 581, 591).
    let mut empty_user = Message::user("x");
    empty_user.content = None;
    let ephemeral = || {
        Some(hermes_core::CacheControl {
            cache_type: hermes_core::CacheType::Ephemeral,
        })
    };
    let mut ordered_asst = Message::assistant("a");
    ordered_asst.anthropic_content_blocks =
        Some(vec![serde_json::json!({"type": "text", "text": "a"})]);
    ordered_asst.cache_control = ephemeral();
    let mut cached_asst = Message::assistant("b");
    cached_asst.cache_control = ephemeral();
    let mut empty_asst = Message::assistant("");
    empty_asst.content = None;
    let mut cached_tool = Message::tool_result("call_1", "res");
    cached_tool.cache_control = ephemeral();
    let (_, converted) = AnthropicProvider::convert_messages(
        &[
            empty_user,
            ordered_asst,
            cached_asst,
            empty_asst,
            cached_tool,
        ],
        None,
    );
    assert!(converted.len() >= 4);
    let mut body_no_msgs = serde_json::json!({});
    add_anthropic_cache_breakpoints(&mut body_no_msgs, &[], None);

    // parse_response multi-text, multi-thinking, missing text/thinking, missing content, other stop_reason.
    let multi = AnthropicProvider::parse_response(&serde_json::json!({
        "content": [
            {"type": "text", "text": "line1"},
            {"type": "text", "text": "line2"},
            {"type": "text"},
            {"type": "thinking", "thinking": "t1"},
            {"type": "thinking", "thinking": "t2"},
            {"type": "thinking"}
        ],
        "model": "claude-test",
        "stop_reason": "max_tokens"
    }))
    .unwrap();
    assert_eq!(multi.message.content.as_deref(), Some("line1\nline2"));
    assert_eq!(multi.message.reasoning_content.as_deref(), Some("t1\nt2"));
    assert_eq!(multi.finish_reason.as_deref(), Some("max_tokens"));
    let empty_resp = AnthropicProvider::parse_response(&serde_json::json!({"model": "m"})).unwrap();
    assert_eq!(empty_resp.message.content.as_deref(), Some(""));

    // Truncated 500 body (line 808) and invalid JSON 200 (line 817).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        for raw in [
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\n\r\nhi",
            "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nnot-json",
        ] {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(raw.as_bytes()).await;
        }
    });
    let p = AnthropicProvider::new("k").with_base_url(format!("http://{addr}"));
    assert!(p
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .is_err());
    assert!(p
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .is_err());
    srv.await.unwrap();
}

#[tokio::test]
async fn openrouter_provider_covers_reasoning_and_http_errors() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Existing reasoning object removes reasoning_effort (lines 209-211).
    let cleaned = OpenRouterProvider::merge_extra_body(Some(&serde_json::json!({
        "reasoning": {"effort": "low"},
        "reasoning_effort": "high"
    })))
    .unwrap();
    assert!(cleaned.get("reasoning_effort").is_none());

    // Truncated 500 body (line 351) and invalid JSON 200 (line 360).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        for raw in [
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\n\r\nhi",
            "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nnot-json",
        ] {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(raw.as_bytes()).await;
        }
    });
    let mut p = OpenRouterProvider::new("k");
    p.inner.base_url = format!("http://{addr}");
    assert!(p
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .is_err());
    assert!(p
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .is_err());
    srv.await.unwrap();
}
