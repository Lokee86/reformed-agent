#[tokio::test]
async fn test_rejected_session_meta_is_invalid_params_and_changes_no_session() {
    let handler = make_handler();
    let session_id = create_session(&handler).await;
    let bad_values = [
        (
            "baseUrl",
            format!("http:{}:{}@example.com/v1", "user", "pass"),
        ),
        (
            "baseUrl",
            format!(r"http:\\{}:{}@example.com/v1", "user", "pass"),
        ),
        (
            "baseUrl",
            format!("https://{}:{}@example.com/v1", "user", "pass"),
        ),
        ("home", r"\/server/share".to_string()),
        ("home", r"/\server\share".to_string()),
        ("home", "/profiles/../etc".to_string()),
        ("home", "/profiles/bad\u{1}name".to_string()),
        ("profile", "..".to_string()),
        ("profile", "work/sub".to_string()),
    ];
    for method in [
        "session/new",
        "session/load",
        "session/resume",
        "session/fork",
    ] {
        for (key, value) in &bad_values {
            let mut params = json!({"sessionId": session_id, "cwd": "/elsewhere"});
            params[*key] = json!(value);
            let resp = handler
                .handle_request(AcpRequest {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params: Some(params),
                })
                .await;
            assert!(resp.result.is_none(), "{method} {key}={value:?}");
            assert_eq!(resp.error.map(|e| e.code), Some(-32602), "{method} {key}");
        }
    }
    assert_eq!(handler.session_manager.list_sessions().len(), 1);
    let state = handler
        .session_manager
        .get_session(&session_id)
        .expect("session exists");
    assert_eq!(state.cwd, ".");
    assert_eq!(
        (state.base_url, state.home, state.profile),
        (None, None, None)
    );
    let listing = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(2)),
            method: "session/list".into(),
            params: Some(json!({})),
        })
        .await;
    assert!(!listing
        .result
        .expect("listing")
        .to_string()
        .contains("pass"));
}

#[test]
fn test_compact_summary_keeps_ten_older_lines() {
    let handler = make_handler();
    let session_id = handler
        .session_manager
        .create_session("/workspace")
        .session_id;
    let history: Vec<Value> = (0..18)
        .map(|i| json!({"role": "user", "content": format!("older message {i}")}))
        .collect();
    handler.session_manager.set_history(&session_id, history);
    handler
        .compact_session_history(&session_id)
        .expect("compaction summary");
    let history = handler
        .session_manager
        .get_session(&session_id)
        .expect("session exists")
        .history;
    let summary = history[0]["content"].as_str().expect("summary text");
    let kept: Vec<&str> = summary
        .lines()
        .filter(|line| line.starts_with("- "))
        .collect();
    assert_eq!(kept.len(), 10, "{summary}");
    assert_eq!(kept[9], "- user: older message 9");
}

#[test]
fn test_compact_preserves_system_messages_after_summary_cap() {
    let handler = make_handler();
    let state = handler.session_manager.create_session("/workspace");
    let session_id = state.session_id;
    let mut history: Vec<Value> = (0..12)
        .map(|i| json!({"role": "user", "content": format!("older message {i}")}))
        .collect();
    history.push(json!({"role": "system", "content": "CRITICAL INVARIANT"}));
    for i in 0..6 {
        history.push(json!({"role": "assistant", "content": format!("recent {i}")}));
    }
    handler.session_manager.set_history(&session_id, history);

    let msg = handler
        .compact_session_history(&session_id)
        .expect("compaction summary");
    assert!(msg.contains("Context compacted:"));
    let compacted = handler
        .session_manager
        .get_session(&session_id)
        .expect("session exists")
        .history;
    assert!(compacted.iter().any(|entry| {
        entry.get("role").and_then(Value::as_str) == Some("system")
            && entry.get("content").and_then(Value::as_str) == Some("CRITICAL INVARIANT")
    }));
}

#[test]
fn test_context_usage_percent_guards_zero_size() {
    assert_eq!(context_usage_percent(500, 0), 0.0);
    assert_eq!(context_usage_percent(50, 200), 25.0);
}
