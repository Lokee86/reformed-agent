#[test]
fn acp_mcp_servers_param_that_is_not_an_array_is_ignored() {
    let params = json!({"mcp_servers": {"name": "files", "command": "/bin/mcp"}});
    assert!(acp_mcp_servers_from_params(params.as_object()).is_empty());
    assert!(acp_mcp_servers_from_params(None).is_empty());

    let non_object = json!({"mcpServers": [42]});
    assert!(acp_mcp_servers_from_params(non_object.as_object()).is_empty());
}

#[test]
fn acp_mcp_servers_with_blank_name_command_or_url_are_dropped() {
    let params = json!({
        "mcpServers": [
            {"name": "  ", "command": "/bin/mcp", "args": []},
            {"name": "files", "command": "  ", "args": []},
            {"type": "http", "name": "remote", "url": " "}
        ]
    });
    let servers = acp_mcp_servers_from_params(params.as_object());
    assert_eq!(servers.len(), 3);
    for server in &servers {
        assert!(acp_mcp_server_to_hermes_config(server).is_none());
    }
}

#[test]
fn acp_sse_mcp_server_keeps_keepalive_and_non_auth_headers() {
    let params = json!({
        "mcpServers": [{
            "type": "sse",
            "name": "events",
            "url": " https://example.test/sse ",
            "keepalive_interval": 30,
            "headers": [
                {"name": "X-Api-Key", "value": "k"},
                {"name": " ", "value": "ignored"},
                {"name": "authorization", "value": "Bearer "}
            ]
        }]
    });
    let servers = acp_mcp_servers_from_params(params.as_object());
    let (name, config) = acp_mcp_server_to_hermes_config(&servers[0]).expect("sse config");
    assert_eq!(name, "events");
    assert_eq!(config.url.as_deref(), Some("https://example.test/sse"));
    assert_eq!(config.keepalive_interval, Some(30));
    assert_eq!(config.headers.len(), 1);
    assert_eq!(
        config.headers.get("X-Api-Key").map(String::as_str),
        Some("k")
    );
    assert!(config.auth_provider.is_none());
}

#[test]
fn acp_enabled_toolsets_default_and_skip_blank_server_names() {
    let expanded = expand_acp_enabled_toolsets(
        vec!["  ".to_string()],
        vec![" ".to_string(), "srv".to_string(), "srv".to_string()],
    );
    assert_eq!(
        expanded,
        vec!["hermes-acp".to_string(), "mcp-srv".to_string()]
    );
}

#[test]
fn param_value_as_string_any_renders_non_string_values_as_json() {
    let params = json!({"limit": 5, "flag": true, "name": "x"});
    let params = params.as_object().expect("object");
    assert_eq!(
        param_value_as_string_any(params, &["missing", "limit"]).as_deref(),
        Some("5")
    );
    assert_eq!(
        param_value_as_string(params, "flag").as_deref(),
        Some("true")
    );
    assert_eq!(param_value_as_string(params, "name").as_deref(), Some("x"));
    assert!(param_value_as_string_any(params, &["missing"]).is_none());
}

#[test]
fn content_value_to_text_rejects_blank_parts_and_other_types() {
    assert_eq!(content_value_to_text(&json!("hi")).as_deref(), Some("hi"));
    assert_eq!(
        content_value_to_text(&json!([{"text": "a"}, {"image": "x"}, {"text": "b"}])).as_deref(),
        Some("a\nb")
    );
    assert!(content_value_to_text(&json!([{"text": "  "}])).is_none());
    assert!(content_value_to_text(&json!({"text": "a"})).is_none());

    let history = vec![
        json!({"role": "user", "content": "first"}),
        json!({"role": "user", "content": 7}),
    ];
    assert_eq!(latest_user_prompt_text(&history).as_deref(), Some("first"));
}

#[test]
fn history_tool_call_arguments_handle_null_objects_and_raw_text() {
    assert!(history_tool_call_arguments(&json!({"arguments": null})).is_none());
    assert!(history_tool_call_arguments(&json!({"name": "t"})).is_none());
    assert_eq!(
        history_tool_call_arguments(&json!({"function": {"arguments": {"a": 1}}})),
        Some(json!({"a": 1}))
    );
    assert_eq!(
        history_tool_call_arguments(&json!({"arguments": "{\"b\":2}"})),
        Some(json!({"b": 2}))
    );
    assert_eq!(
        history_tool_call_arguments(&json!({"arguments": "not json"})),
        Some(json!("not json"))
    );
}

#[test]
fn session_title_from_history_skips_non_text_content() {
    let history = vec![
        json!({"role": "assistant", "content": "ignored"}),
        json!({"role": "user", "content": {"kind": "image"}}),
        json!({"role": "user", "content": [{"text": "second"}, {"text": "prompt"}]}),
    ];
    assert_eq!(
        session_title_from_history(&history).as_deref(),
        Some("second prompt")
    );
    assert!(session_title_from_history(&[json!({"role": "user", "content": 3})]).is_none());
}

#[test]
fn prompt_executor_default_steer_declines_guidance() {
    let session = SessionManager::new().create_session("/tmp");
    assert_eq!(
        EchoPromptExecutor.steer_prompt(&session, "go left"),
        Ok(false)
    );
}

#[test]
fn path_from_file_uri_handles_root_file_uri() {
    assert_eq!(path_from_file_uri("file:///"), Some(PathBuf::from("/")));
}

#[tokio::test]
async fn handler_helper_edge_cases_cover_missing_sessions_replay_compaction_and_slash_commands() {
    let handler = make_handler();
    let state = handler.session_manager.create_session(".");

    // Invalid-only MCP server list exits before attempting connections.
    handler
        .register_session_mcp_servers(
            &state,
            vec![McpServerConfig::Stdio {
                name: "  ".into(),
                command: "".into(),
                args: Vec::new(),
                env: Vec::new(),
            }],
        )
        .await;

    // Missing session updates are silent no-ops.
    handler.emit_usage_update("missing-session");
    handler.emit_session_info_update("missing-session");
    assert!(handler.event_sink.is_empty());

    // Replay skips blank tool_call ids and falls back to message["name"].
    let mut replay_state = state.clone();
    replay_state.history = vec![
        json!({
            "role": "assistant",
            "tool_calls": [{"id": "  ", "name": "ignored"}]
        }),
        json!({
            "role": "tool",
            "tool_call_id": "  ",
            "content": "ignored"
        }),
        json!({
            "role": "tool",
            "tool_call_id": "orphan-1",
            "name": "read_file",
            "content": "ok"
        }),
    ];
    handler.replay_session_history(&replay_state);
    let events = handler.event_sink.drain_all();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].tool_name.as_deref(), Some("read_file"));

    // Compaction caps summary_lines at 10 entries when more than 10 older messages exist.
    let history: Vec<Value> = (0..18)
        .map(|idx| json!({"role": "user", "content": format!("msg {idx}")}))
        .collect();
    handler
        .session_manager
        .set_history(&state.session_id, history);
    let compacted = handler
        .compact_session_history(&state.session_id)
        .expect("compaction summary");
    assert!(compacted.contains("Context compacted: 18 -> 7"));

    // Slash commands: /reset, /queue edge cases, and unknown command.
    assert_eq!(
        handler
            .handle_slash_command("/reset", &state.session_id)
            .as_deref(),
        Some("Conversation history cleared.")
    );
    assert_eq!(
        handler
            .handle_slash_command("/queue", &state.session_id)
            .as_deref(),
        Some("Usage: /queue <prompt>")
    );
    assert_eq!(
        handler
            .handle_slash_command("/queue next turn", "missing-session")
            .as_deref(),
        Some("Session not found: missing-session")
    );
    assert!(handler
        .handle_slash_command("/unknown", &state.session_id)
        .is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn register_session_mcp_servers_logs_success_when_all_servers_connect() {
    let handler = make_handler();
    let state = handler.session_manager.create_session(".");
    let script = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      v=$(printf '%s' "$line" | sed -n 's/.*"protocolVersion":"\([^"]*\)".*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"stub","version":"1"}}}\n' "$id" "$v" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
  esac
done
"#;
    handler
        .register_session_mcp_servers(
            &state,
            vec![McpServerConfig::Stdio {
                name: "stub".into(),
                command: "env".into(),
                args: vec!["sh".into(), "-c".into(), script.into()],
                env: Vec::new(),
            }],
        )
        .await;
    assert!(handler
        .tool_registry()
        .list_tools()
        .iter()
        .any(|tool| tool.name.contains("echo")));
}

#[tokio::test]
async fn request_dispatch_accepts_alternate_parameter_names() {
    let handler = make_handler();
    let session_id = create_session(&handler).await;

    let model_resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(10)),
            method: "session/set_model".into(),
            params: Some(json!({"sessionId": session_id, "model": "gpt-4.1"})),
        })
        .await;
    assert!(model_resp.error.is_none());

    let mode_resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(11)),
            method: "session/set_mode".into(),
            params: Some(json!({"sessionId": session_id, "mode": "plan"})),
        })
        .await;
    assert!(mode_resp.error.is_none());

    let opt_resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(12)),
            method: "session/set_config_option".into(),
            params: Some(json!({
                "sessionId": session_id,
                "option": "reasoning",
                "optionValue": "high"
            })),
        })
        .await;
    assert!(opt_resp.error.is_none());

    let name_resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(13)),
            method: "session/set_config_option".into(),
            params: Some(json!({
                "sessionId": session_id,
                "name": "verbosity",
                "option_value": "low"
            })),
        })
        .await;
    assert!(name_resp.error.is_none());

    let send_resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(14)),
            method: "message.send".into(),
            params: Some(json!({
                "conversation_id": session_id,
                "content": "hello via content"
            })),
        })
        .await;
    assert!(send_resp.error.is_none());

    let tool_resp = handler
        .handle_request(AcpRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(15)),
            method: "tools.execute".into(),
            params: Some(json!({"tool": "read", "arguments": {"path": "README.md"}})),
        })
        .await;
    assert_eq!(tool_resp.result.unwrap()["tool"], "read");
}
