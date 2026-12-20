#[test]
fn test_http_transport_new() {
    let transport = HttpTransport::new("http://localhost:8080/mcp", None);
    assert_eq!(transport.url, "http://localhost:8080/mcp");
    assert!(transport.auth_token.is_none());
    assert!(!transport.started);
}

#[test]
fn test_http_transport_with_auth() {
    let transport = HttpTransport::new(
        "http://localhost:8080/mcp",
        Some("secret-token".to_string()),
    );
    assert_eq!(transport.auth_token, Some("secret-token".to_string()));
}

#[test]
fn test_http_transport_uses_the_negotiated_protocol_header() {
    let mut transport = HttpTransport::new("http://localhost:8080/mcp", None);
    transport.set_negotiated_protocol_version("2025-06-18");
    let url = reqwest::Url::parse("http://localhost:8080/mcp/message").expect("url");
    let req = transport
        .build_request(reqwest::Method::POST, &url, None)
        .build()
        .expect("build request");
    assert_eq!(
        req.headers()
            .get("MCP-Protocol-Version")
            .and_then(|v| v.to_str().ok()),
        Some("2025-06-18")
    );
}

#[test]
fn test_http_sse_transport_omits_the_protocol_header_before_negotiation() {
    let transport = HttpSseTransport::new("http://localhost:8080/mcp", None);
    let url = reqwest::Url::parse("http://localhost:8080/mcp/message").expect("url");
    let req = transport
        .build_request(reqwest::Method::POST, &url, None)
        .build()
        .expect("build request");
    assert!(!req.headers().contains_key(MCP_PROTOCOL_VERSION_HEADER));
}

#[test]
fn http_reply_messages_reads_every_sse_event() {
    let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n: comment\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":3,\"result\":{}}\n";
    let messages = http_reply_messages(body, true).expect("sse body");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["method"], "notifications/progress");
    assert_eq!(messages[1]["id"], 3);
}

#[test]
fn http_reply_messages_reads_a_json_object_or_batch() {
    let one =
        http_reply_messages("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}", false).expect("object");
    assert_eq!(one.len(), 1);
    let batch = http_reply_messages("[{\"id\":1},{\"id\":2}]", false).expect("batch");
    assert_eq!(batch.len(), 2);
    assert!(http_reply_messages("not json", false).is_err());
}

#[test]
fn streamable_http_posts_to_the_url_with_headers_and_session() {
    let mut transport = HttpSseTransport::new("https://catalogue.example/mcp", None)
        .with_headers([("x-consumer-api-key".to_string(), "k".to_string())]);
    assert_eq!(transport.post_url(), "https://catalogue.example/mcp");
    transport.session_id = Some("s-1".to_string());
    let post_url = reqwest::Url::parse(&transport.post_url()).expect("url");
    let req = transport
        .build_request(reqwest::Method::POST, &post_url, None)
        .build()
        .expect("build request");
    let header = |name: &str| req.headers().get(name).and_then(|v| v.to_str().ok());
    assert_eq!(header("x-consumer-api-key"), Some("k"));
    assert_eq!(header("mcp-session-id"), Some("s-1"));
    assert_eq!(
        header("accept"),
        Some("application/json, text/event-stream")
    );

    transport.legacy_sse = true;
    assert_eq!(
        transport.post_url(),
        "https://catalogue.example/mcp/message"
    );
}

#[test]
fn test_endpoint_url() {
    let transport = HttpTransport::new("http://localhost:8080/mcp/", None);
    assert_eq!(
        transport.endpoint_url("/message"),
        "http://localhost:8080/mcp/message"
    );
    assert_eq!(
        transport.endpoint_url("message"),
        "http://localhost:8080/mcp/message"
    );
}

#[test]
fn test_classify_http_status_error_forbidden() {
    let e = classify_http_status_error(reqwest::StatusCode::FORBIDDEN, "no capability");
    assert!(matches!(e, McpError::Forbidden(_)));
}

#[test]
fn test_classify_http_status_error_not_configured() {
    let e = classify_http_status_error(reqwest::StatusCode::SERVICE_UNAVAILABLE, "not configured");
    assert!(matches!(e, McpError::NotConfigured(_)));
}

#[test]
fn only_a_strict_server_starts_in_the_agent_home_by_default() {
    assert_eq!(
        sandbox_cwd(McpSandboxProfile::Strict),
        Some(hermes_config::hermes_home())
    );
    assert_eq!(sandbox_cwd(McpSandboxProfile::Balanced), None);
}

#[test]
fn test_parse_sandbox_profile() {
    for (input, expected, label) in [
        ("strict", McpSandboxProfile::Strict, "strict"),
        ("relaxed", McpSandboxProfile::Relaxed, "relaxed"),
        ("something-else", McpSandboxProfile::Balanced, "balanced"),
    ] {
        let profile = parse_sandbox_profile(input);
        assert_eq!(profile, expected);
        assert_eq!(profile.as_str(), label);
    }
}

#[test]
fn test_command_allowed_by_profile() {
    let allowlist = vec!["python3".to_string()];
    assert!(command_allowed_by_profile(
        McpSandboxProfile::Balanced,
        "python3",
        &allowlist
    ));
    assert!(!command_allowed_by_profile(
        McpSandboxProfile::Balanced,
        "/bin/sh",
        &[]
    ));
    assert!(command_allowed_by_profile(
        McpSandboxProfile::Relaxed,
        "/bin/sh",
        &[]
    ));
    assert!(command_allowed_by_profile(
        McpSandboxProfile::Relaxed,
        "fixture-mcp",
        &[]
    ));
    assert!(!command_allowed_by_profile(
        McpSandboxProfile::Strict,
        "node",
        &[]
    ));
}

#[test]
fn balanced_profile_blocks_windows_and_posix_shells_by_any_spelling() {
    for command in [
        "cmd",
        "CMD.EXE",
        "powershell",
        "pwsh",
        "pwsh.exe",
        "/usr/bin/pwsh",
        "Bash.exe",
        "/bin/dash",
        "ksh",
        "tcsh",
        "csh",
        "C:/Windows/System32/cmd.exe/.",
        "..",
        "",
        "wsl",
        "wsl.exe",
        "busybox",
        "rbash",
        // A case-insensitive file system folds the long s to `s`.
        "ba\u{17f}h",
    ] {
        assert!(
            !command_allowed_by_profile(McpSandboxProfile::Balanced, command, &[]),
            "{command} should be blocked"
        );
    }
    #[cfg(windows)]
    for command in [
        "POWERS~1.EXE",
        "cmd.exe.",
        r"C:\Windows\System32\cmd.exe",
        "C:/Windows/System32/cmd.exe",
        r"C:\Windows\System32\WindowsPowerShell\v1.0\PowerShell.exe",
        // Windows drops `.` and resolves `..` after a file name.
        r"C:\Windows\System32\cmd.exe\.",
        r"C:\Windows\System32\cmd.exe\x\..",
        r"C:\Windows\System32\cmd.exe\..\cmd.exe\.",
        r"C:\Program Files\PowerShell\7\pwsh.exe\x\..",
        r"C:\Windows\System32\cmd.exe\...",
        r"C:\Windows\System32\wsl.exe",
        "C:cmd.exe",
        "C:",
        r"tools\C:",
        r"C:\Windows\System32\cmd.exe\. .",
        r"C:\Windows\System32\cmd.exe\ .",
        r"C:\Windows\System32\cmd.exe\. \..",
        r"C:\Windows\System32\cmd.exe\.. \..",
        r"C:\Windows\System32\cmd.exe\ . \..",
        r"C:\Windows\System32\cmd.exe\...\..",
    ] {
        assert!(
            !command_allowed_by_profile(McpSandboxProfile::Balanced, command, &[]),
            "{command} should be blocked"
        );
    }
    for command in ["node", "node.exe", "uvx"] {
        assert!(
            command_allowed_by_profile(McpSandboxProfile::Balanced, command, &[]),
            "{command} should be allowed"
        );
    }
    #[cfg(windows)]
    for command in [
        r"C:\Program Files\nodejs\node.exe",
        r"C:\Windows\System32\...\..\Windows\System32\node.exe",
    ] {
        assert!(
            command_allowed_by_profile(McpSandboxProfile::Balanced, command, &[]),
            "{command} should be allowed"
        );
    }
    #[cfg(not(windows))]
    {
        assert!(command_allowed_by_profile(
            McpSandboxProfile::Balanced,
            "/tmp/.../node",
            &[]
        ));
        assert!(command_allowed_by_profile(
            McpSandboxProfile::Balanced,
            "/tmp/worker~1",
            &[]
        ));
        assert!(!command_allowed_by_profile(
            McpSandboxProfile::Strict,
            r"/tmp/other\node",
            &["node".to_string()]
        ));
    }
    let allowlist = vec!["pwsh".to_string()];
    for command in [
        "pwsh",
        "pwsh.exe",
        #[cfg(windows)]
        r"C:\Program Files\PowerShell\7\pwsh.exe",
        #[cfg(not(windows))]
        "/usr/local/bin/pwsh.exe",
    ] {
        assert!(
            command_allowed_by_profile(McpSandboxProfile::Balanced, command, &allowlist),
            "{command} should be allowlisted"
        );
    }
}

#[test]
fn test_sanitize_child_env_balanced_removes_secrets() {
    let mut env = HashMap::new();
    env.insert("PATH".to_string(), "/usr/bin".to_string());
    env.insert("OPENAI_API_KEY".to_string(), "secret".to_string());
    env.insert("CUSTOM_FLAG".to_string(), "1".to_string());
    let sanitized = sanitize_child_env(&env, McpSandboxProfile::Balanced);
    assert!(sanitized.contains_key("PATH"));
    assert!(sanitized.contains_key("CUSTOM_FLAG"));
    assert!(!sanitized.contains_key("OPENAI_API_KEY"));
}

#[test]
fn test_sanitize_child_env_strict_allows_whitelist_only() {
    let mut env = HashMap::new();
    env.insert("PATH".to_string(), "/usr/bin".to_string());
    env.insert("HOME".to_string(), "/tmp".to_string());
    env.insert("CUSTOM_FLAG".to_string(), "1".to_string());
    env.insert("MCP_ENDPOINT".to_string(), "x".to_string());
    let sanitized = sanitize_child_env(&env, McpSandboxProfile::Strict);
    assert!(sanitized.contains_key("PATH"));
    assert!(sanitized.contains_key("HOME"));
    assert!(sanitized.contains_key("MCP_ENDPOINT"));
    assert!(!sanitized.contains_key("CUSTOM_FLAG"));
}

#[test]
fn relaxed_child_environment_preserves_fixture_values() {
    let env = HashMap::from([
        ("LANG".to_string(), "C".to_string()),
        ("MCP_REGION".to_string(), "fixture".to_string()),
        ("CUSTOM_FLAG".to_string(), "1".to_string()),
    ]);
    assert_eq!(sanitize_child_env(&env, McpSandboxProfile::Relaxed), env);
}

#[test]
fn test_enforce_message_size() {
    assert!(enforce_message_size(128, 256).is_ok());
    let err = enforce_message_size(257, 256).expect_err("must fail");
    assert!(matches!(err, McpError::Protocol { .. }));
}
