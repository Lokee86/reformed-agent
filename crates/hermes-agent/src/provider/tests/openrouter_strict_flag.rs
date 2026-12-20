#[test]
fn test_openrouter_request_keeps_strict_flag_so_replayed_tool_calls_are_nested() {
    let extra = serde_json::json!({"strict_api": true});
    let merged = OpenRouterProvider::merge_extra_body_for_request(Some(&extra)).expect("merged");
    assert_eq!(merged["strict_api"], true);

    let provider = GenericProvider::new("https://example.invalid/v1", "key", "m");
    let messages = vec![
        Message::user("list files"),
        Message::assistant_with_tool_calls(
            None,
            vec![ToolCall {
                id: "call_1".to_string(),
                function: FunctionCall {
                    name: "terminal".to_string(),
                    arguments: "{\"command\":\"ls\"}".to_string(),
                },
                extra_content: None,
            }],
        ),
        Message::tool_result_with_name("call_1", "terminal", "a.txt"),
    ];
    let body = provider.chat_request_body(ChatRequestParams {
        messages: &messages,
        tools: &[],
        max_tokens: None,
        temperature: None,
        effective_model: "m",
        extra_body: Some(&merged),
        stream: false,
    });
    let tc = &body["messages"][1]["tool_calls"][0];
    assert_eq!(tc["type"], "function");
    assert_eq!(tc["function"]["name"], "terminal");
    assert_eq!(tc["function"]["arguments"], "{\"command\":\"ls\"}");
    assert!(tc.get("name").is_none());
    assert!(tc.get("arguments").is_none());
    // The control flag itself must never reach the provider.
    assert!(body.get("strict_api").is_none());
}

#[test]
fn test_openrouter_request_without_strict_flag_stays_unchanged() {
    let extra = serde_json::json!({"route": "fallback"});
    let merged = OpenRouterProvider::merge_extra_body_for_request(Some(&extra)).expect("merged");
    assert!(merged.get("strict_api").is_none());
}

#[test]
fn test_openrouter_request_accepts_each_strict_flag_name() {
    for key in ["strict_api", "strict_tool_calls", "provider_strict"] {
        let extra = serde_json::json!({ key: true });
        let merged =
            OpenRouterProvider::merge_extra_body_for_request(Some(&extra)).expect("merged");
        assert_eq!(merged, serde_json::json!({"strict_api": true}), "{key}");
    }
}

fn strict_flag_replay_messages() -> Vec<Message> {
    vec![
        Message::user("list files"),
        Message::assistant_with_tool_calls(
            None,
            vec![ToolCall {
                id: "call_1".to_string(),
                function: FunctionCall {
                    name: "terminal".to_string(),
                    arguments: "{}".to_string(),
                },
                extra_content: None,
            }],
        ),
        Message::tool_result_with_name("call_1", "terminal", "a.txt"),
    ]
}

fn sends_nested_tool_call_without_strict_flags(request: &wiremock::Request) -> bool {
    let Ok(body) = request.body_json::<Value>() else {
        return false;
    };
    let tc = &body["messages"][1]["tool_calls"][0];
    tc["type"] == "function"
        && tc["function"]["name"] == "terminal"
        && tc.get("name").is_none()
        && ["strict_api", "strict_tool_calls", "provider_strict"]
            .iter()
            .all(|flag| body.get(flag).is_none())
}

#[tokio::test]
async fn openrouter_requests_replay_nested_tool_calls_under_strict_flag() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let mut provider = OpenRouterProvider::new("synthetic-openrouter-fixture");
    provider.inner = provider
        .inner
        .with_base_url(format!("{}/api/v1", server.uri()));
    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .and(sends_nested_tool_call_without_strict_flags)
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let messages = strict_flag_replay_messages();
    let strict = serde_json::json!({"strict_tool_calls": true});
    let reply = provider
        .chat_completion(&messages, &[], None, None, None, Some(&strict))
        .await
        .unwrap();
    assert_eq!(reply.message.content.as_deref(), Some("done"));
    server.verify().await;
}

#[tokio::test]
async fn openrouter_streams_replay_nested_tool_calls_under_strict_flag() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let mut provider = OpenRouterProvider::new("synthetic-openrouter-fixture");
    provider.inner = provider
        .inner
        .with_base_url(format!("{}/api/v1", server.uri()));
    Mock::given(method("POST"))
        .and(path("/api/v1/chat/completions"))
        .and(sends_nested_tool_call_without_strict_flags)
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\ndata: [DONE]\n\n",
            "text/event-stream",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let messages = strict_flag_replay_messages();
    let strict = serde_json::json!({"provider_strict": true});
    let mut stream =
        provider.chat_completion_stream(&messages, &[], None, None, None, Some(&strict));
    let mut text = String::new();
    while let Some(chunk) = stream.next().await {
        if let Some(content) = chunk.unwrap().delta.and_then(|delta| delta.content) {
            text.push_str(&content);
        }
    }
    assert_eq!(text, "done");
}
