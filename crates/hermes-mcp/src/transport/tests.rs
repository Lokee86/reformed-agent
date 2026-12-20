use super::*;

#[tokio::test]
async fn server_stdio_reports_closed_input_and_broken_output() {
    let (output, reader) = tokio::io::duplex(64);
    drop(reader);
    let mut transport = ServerStdioTransport::with_io(tokio::io::empty(), output);
    transport.start().await.unwrap();
    let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
    assert_eq!(transport.probe_modern_http(initialize).await.unwrap(), None);

    assert!(matches!(
        transport.receive().await,
        Err(McpError::ConnectionClosed)
    ));
    let response = serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {}});
    assert!(matches!(
        transport.send(response).await,
        Err(McpError::ConnectionError(message)) if message.contains("Write message failed")
    ));
    transport.close().await.unwrap();
    transport.start().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stdio_line_read_retains_partial_and_pipelined_messages() {
    let (mut writer, reader) = tokio::io::duplex(32);
    let mut reader = BufReader::new(reader);
    let mut pending = Vec::new();
    writer.write_all(b"{\"id\":").await.unwrap();
    assert!(tokio::time::timeout(
        Duration::from_millis(1),
        read_stdio_line(&mut reader, &mut pending, 8),
    )
    .await
    .is_err());
    writer.write_all(b"1}\r\n{\"id\":2}\n").await.unwrap();
    for id in [1, 2] {
        let value = read_stdio_line(&mut reader, &mut pending, 8).await.unwrap();
        assert_eq!(value["id"], id);
    }

    writer.write_all(b"1234567890123").await.unwrap();
    assert!(read_stdio_line(&mut reader, &mut pending, 8).await.is_err());
}

#[cfg(target_os = "linux")]
fn proc_stat_is_zombie(stat: &str) -> bool {
    stat.rsplit_once(") ")
        .is_some_and(|(_, rest)| rest.starts_with('Z'))
}

#[cfg(target_os = "linux")]
#[test]
fn proc_stat_reads_the_state_after_the_last_closing_parenthesis() {
    assert!(proc_stat_is_zombie("7 (worker) name) Z 1"));
    assert!(!proc_stat_is_zombie("7 (worker) Z 1) S 1"));
    assert!(!proc_stat_is_zombie("7"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_started_stdio_transport_stops_child() {
    let mut transport = StdioTransport::new("sleep", &["30".to_string()], &HashMap::new(), false);
    transport.start().await.expect("start sleep");
    let pid = transport
        .child
        .as_ref()
        .and_then(Child::id)
        .expect("child pid");
    // Gone, or a zombie awaiting reaping, once the kill lands.
    let stopped = || match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => proc_stat_is_zombie(&stat),
        Err(_) => true,
    };
    assert!(!stopped(), "MCP child {pid} stopped before transport drop");
    drop(transport);

    for _ in 0..50 {
        if stopped() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("stdio MCP child {pid} still running after its transport was dropped");
}

// The child reads part of a frame larger than any pipe buffer, then exits: the send fails
// after bytes were written, and what was written stops short of the closing newline.
#[cfg(unix)]
#[tokio::test]
async fn a_stdio_send_failing_after_a_partial_write_leaves_the_frame_unfinished() {
    let dir = tempfile::tempdir().unwrap();
    let received = dir.path().join("received");
    let args = [
        format!("of={}", received.display()),
        "bs=1000".to_string(),
        "count=70".to_string(),
    ];
    let mut transport =
        StdioTransport::new("dd", &args, &HashMap::new(), false).with_standard_framing();
    transport.start().await.unwrap();

    let frame = serde_json::json!({ "pad": "x".repeat(200_000) });
    assert!(transport.send(frame).await.is_err());

    let bytes = std::fs::read(&received).unwrap();
    assert!(!bytes.is_empty());
    assert!(!bytes.contains(&b'\n'));
}

#[test]
fn test_stdio_transport_new() {
    let env = HashMap::new();
    let transport = StdioTransport::new("echo", &[], &env, false);
    assert_eq!(transport.command, "echo");
    assert!(transport.args.is_empty());
    assert!(!transport.suppress_interactive_oauth);
    assert!(!transport.started);
}

#[test]
fn stdio_transport_marks_background_discovery_noninteractive() {
    let mut env = HashMap::new();
    env.insert("PATH".to_string(), "/bin".to_string());
    let manual = StdioTransport::new("echo", &[], &env, false);
    let background = StdioTransport::new("echo", &[], &env, true);

    assert!(!manual
        .effective_child_env(McpSandboxProfile::Balanced)
        .contains_key("HERMES_MCP_SUPPRESS_INTERACTIVE_OAUTH"));

    let child_env = background.effective_child_env(McpSandboxProfile::Balanced);
    assert_eq!(
        child_env
            .get("HERMES_MCP_BACKGROUND_DISCOVERY")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        child_env
            .get("HERMES_MCP_SUPPRESS_INTERACTIVE_OAUTH")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        child_env.get("MCP_NONINTERACTIVE").map(String::as_str),
        Some("1")
    );
}

fn path_entries(env: &HashMap<String, String>) -> Vec<&String> {
    env.iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value)
        .collect()
}

#[test]
fn stdio_child_inherits_path_and_no_other_hermes_variable() {
    let transport = StdioTransport::new("echo", &[], &HashMap::new(), false);
    let env = transport.effective_child_env(McpSandboxProfile::Balanced);

    let parent_path = std::env::var("PATH").expect("the test runs with a PATH");
    assert_eq!(path_entries(&env), vec![&parent_path]);
    let foreign: Vec<_> = env.keys().filter(|k| !is_inherited_env_key(k)).collect();
    assert!(
        foreign.is_empty(),
        "variables outside the inherited set: {foreign:?}"
    );
}

#[test]
fn stdio_child_inherits_no_sensitive_name() {
    assert!(is_inherited_env_key("XDG_CONFIG_HOME"));
    assert!(!is_inherited_env_key("XDG_SESSION_COOKIE"));
    assert!(!is_inherited_env_key("XDG_SESSION_ID"));
}

#[test]
fn stdio_child_configured_path_replaces_the_inherited_one() {
    let mut configured = HashMap::new();
    configured.insert("PATH".to_string(), "/configured/bin".to_string());
    let transport = StdioTransport::new("echo", &[], &configured, false);
    let env = transport.effective_child_env(McpSandboxProfile::Balanced);

    assert_eq!(path_entries(&env), vec!["/configured/bin"]);
}

/// Folders for the program lookup tests: `a` holds `probe.js`, `b` holds
/// `probe.bat` and `probe.cmd`, and `near`, under the working directory,
/// holds `probe.cmd`.
#[cfg(windows)]
fn lookup_dirs() -> [tempfile::TempDir; 3] {
    let dirs = [
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir_in(".").unwrap(),
    ];
    std::fs::write(dirs[0].path().join("probe.js"), "").unwrap();
    std::fs::write(dirs[1].path().join("probe.bat"), "").unwrap();
    std::fs::write(dirs[1].path().join("probe.cmd"), "").unwrap();
    std::fs::write(dirs[2].path().join("probe.cmd"), "").unwrap();
    dirs
}

#[cfg(windows)]
fn find_probe(path: String, pathext: &str) -> std::io::Result<PathBuf> {
    let env = HashMap::from([
        ("Path".to_string(), path),
        ("PATHEXT".to_string(), pathext.to_string()),
    ]);
    program_for("probe", &env)
}

/// The returned name takes PATHEXT's case; Windows paths ignore case.
#[cfg(windows)]
fn assert_same_path(found: PathBuf, expected: PathBuf) {
    assert!(
        found
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.to_string_lossy()),
        "found {found:?}, expected {expected:?}"
    );
}

/// A bare name resolves only to a file `Command` can start, in the
/// server's own `PATHEXT` order rather than the parent's.
#[cfg(windows)]
#[test]
fn program_lookup_follows_the_servers_pathext_and_skips_scripts() {
    let [a, b, _near] = lookup_dirs();
    let path = format!("{};{}", a.path().display(), b.path().display());

    // `.js` is in Windows' default PATHEXT but `Command` cannot start it.
    let found = find_probe(path.clone(), ".JS;.BAT;.CMD").unwrap();
    assert_same_path(found, b.path().join("probe.bat"));
    let found = find_probe(path, ".CMD;.BAT").unwrap();
    assert_same_path(found, b.path().join("probe.cmd"));
}

#[cfg(windows)]
#[test]
fn program_lookup_treats_an_empty_pathext_as_unset() {
    let [_a, b, _near] = lookup_dirs();

    let found = find_probe(b.path().display().to_string(), "").unwrap();
    assert_same_path(found, b.path().join("probe.bat"));
}

/// A relative entry would run a file planted in the working directory.
#[cfg(windows)]
#[test]
fn program_lookup_skips_relative_path_entries() {
    let [_a, b, near] = lookup_dirs();
    let near_name = near.path().file_name().unwrap().to_string_lossy();

    let found = find_probe(format!("{near_name};{}", b.path().display()), ".CMD").unwrap();
    assert_same_path(found, b.path().join("probe.cmd"));
}

/// A bare name found nowhere the lookup allows is refused, rather than
/// handed to `Command`, whose own search takes any `.exe` on the parent's
/// `PATH` or beside Hermes.
#[cfg(windows)]
#[test]
fn program_lookup_refuses_a_name_it_cannot_find() {
    let [_a, b, near] = lookup_dirs();
    std::fs::write(near.path().join("probe.exe"), "").unwrap();
    std::fs::write(b.path().join("probe.exe"), "").unwrap();
    let near_name = near
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // Only a relative entry holds the program.
    let found = find_probe(near_name, ".EXE");
    assert_eq!(
        found.map_err(|e| e.kind()),
        Err(std::io::ErrorKind::NotFound)
    );
    // The server's PATHEXT does not admit the `.exe` that is there.
    let found = find_probe(b.path().display().to_string(), ".COM");
    assert_eq!(
        found.map_err(|e| e.kind()),
        Err(std::io::ErrorKind::NotFound)
    );
}

/// `npx` is `npx.cmd` on Windows, which Rust's `Command` does not find by
/// its bare name; the script also reports the `SystemRoot` it was given.
#[cfg(windows)]
#[tokio::test]
async fn stdio_transport_starts_a_cmd_script_named_without_its_extension() {
    let bin = tempfile::tempdir().unwrap();
    let marker = bin.path().join("started.txt");
    std::fs::write(
        bin.path().join("hermes-mcp-probe.cmd"),
        format!("@echo %SystemRoot%> \"{}\"\r\n", marker.display()),
    )
    .unwrap();
    // Node installs an extensionless shell script beside `npx.cmd`.
    std::fs::write(bin.path().join("hermes-mcp-probe"), "#!/bin/sh\n").unwrap();
    let mut configured = HashMap::new();
    configured.insert("PATH".to_string(), bin.path().display().to_string());
    let mut transport = StdioTransport::new("hermes-mcp-probe", &[], &configured, false);

    transport.start().await.expect("start the .cmd server");
    let mut written = None;
    // `>` creates the file before `echo` writes to it, so an empty read
    // means the script has not finished yet.
    for _ in 0..100 {
        written = std::fs::read_to_string(&marker)
            .ok()
            .filter(|text| !text.is_empty());
        if written.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    transport.close().await.unwrap();

    let written = written.expect("the .cmd server ran");
    assert!(
        !written.trim().is_empty() && !written.contains('%'),
        "the server had no SystemRoot: {written:?}"
    );
}

include!("tests/protocol_and_policy.rs");

include!("tests/modern_http.rs");

fn json_reply(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

mod http_transport_contract;

// Each stub closes the connection after one reply, so it says so: a
// client that pooled it would otherwise send the next request into a
// closed socket.
const NOT_FOUND: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

include!("tests/streaming_replies.rs");

include!("tests/legacy_sessions.rs");

#[test]
fn max_message_bytes_default_per_sandbox_profile() {
    assert_eq!(
        mcp_max_message_bytes(McpSandboxProfile::Strict),
        DEFAULT_MCP_MAX_MESSAGE_BYTES_STRICT
    );
    assert_eq!(
        mcp_max_message_bytes(McpSandboxProfile::Relaxed),
        DEFAULT_MCP_MAX_MESSAGE_BYTES_RELAXED
    );
}

#[test]
fn sandbox_cwd_stderr_fallback_and_server_stdio_default() {
    assert_eq!(
        sandbox_cwd_from(McpSandboxProfile::Balanced, Some(" /tmp/mcp-cwd ")),
        Some(PathBuf::from("/tmp/mcp-cwd"))
    );
    assert_eq!(
        sandbox_cwd_from(McpSandboxProfile::Balanced, Some("   ")),
        None
    );

    let dir = tempfile::tempdir().unwrap();
    let blocking_file = dir.path().join("not-a-dir");
    std::fs::write(&blocking_file, b"x").unwrap();
    let _ = mcp_stderr_log_at(&blocking_file.join("mcp-stderr.log"), "demo");

    let _ = ServerStdioTransport::default();
}

#[cfg(windows)]
#[test]
fn windows_program_for_accepts_explicit_startable_extension() {
    let bin = tempfile::tempdir().unwrap();
    let shim = bin.path().join("hermes-mcp-explicit.cmd");
    std::fs::write(&shim, "@echo ok\r\n").unwrap();
    let mut configured = HashMap::new();
    configured.insert("PATH".to_string(), bin.path().display().to_string());
    assert_eq!(
        program_for("hermes-mcp-explicit.cmd", &configured).unwrap(),
        shim
    );
    assert_eq!(
        program_for(shim.to_str().unwrap(), &configured).unwrap(),
        shim
    );
}

#[tokio::test]
async fn stdio_framing_skips_other_headers_and_surfaces_flush_errors() {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncWrite, AsyncWriteExt};

    struct FailFlushWriter;
    impl AsyncWrite for FailFlushWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::Error::other("flush boom")))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let mut writer = FailFlushWriter;
    writer.shutdown().await.unwrap();
    let mut server = ServerStdioTransport::with_io(std::io::Cursor::new(Vec::<u8>::new()), writer);
    let err = server
        .send(serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {}}))
        .await
        .unwrap_err();
    assert!(matches!(err, McpError::ConnectionError(m) if m.contains("Flush failed")));

    let raw = b"Content-Type: application/vscode-jsonrpc\r\nContent-Length: 2\r\n\r\n{}";
    let mut reader = BufReader::new(&raw[..]);
    let msg = read_content_length_message(&mut reader, 1024)
        .await
        .unwrap();
    assert_eq!(msg, serde_json::json!({}));
}

#[tokio::test]
async fn read_request_handles_split_tcp_packets() {
    use tokio::io::AsyncWriteExt;
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let client = tokio::spawn(async move {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(b"POST /mcp ").await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        stream
            .write_all(b"HTTP/1.1\r\nContent-Length: 4\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        stream.write_all(b"body").await.unwrap();
    });
    let (mut accepted, _) = server.accept().await.unwrap();
    let (head, body) = read_request(&mut accepted).await;
    assert!(head.starts_with("post /mcp "));
    assert_eq!(body, "body");
    client.await.unwrap();
}

#[tokio::test]
async fn http_and_sse_transports_handle_truncated_bodies_and_legacy_edge_cases() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let stub = tokio::spawn(async move {
        let responses = [
                // 1. HttpTransport 500 truncated body
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                // 2. HttpTransport 200 truncated body
                "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                // 3. HttpSseTransport POST 500 truncated body
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                // 4. HttpSseTransport POST 200 truncated body
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                // 5. HttpSseTransport POST 404 -> GET /sse closes immediately
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "",
                // 6. HttpSseTransport POST 404 -> GET /sse non-SSE JSON -> fallback POST 500 truncated
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nmcp-message-endpoint: /mcp/msg\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                // 7. switch_to_legacy with first event = message
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":42,\"result\":{}}\n\n",
                // 8. switch_to_legacy with unrecognized first event name
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: custom\ndata: ignored\n\n",
                // 9. switch_to_legacy with truncated SSE body
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
            ];
        for response in responses {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await.unwrap();
            if !response.is_empty() {
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        }
    });

    let msg = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});

    let mut http = HttpTransport::new(&url, None);
    assert!(http.send(msg.clone()).await.is_err());
    assert!(http.send(msg.clone()).await.is_err());

    let mut sse = HttpSseTransport::new(&url, None);
    assert!(sse.send(msg.clone()).await.is_err());
    assert!(sse.send(msg.clone()).await.is_err());
    assert!(HttpSseTransport::new(&url, None)
        .send(msg.clone())
        .await
        .is_err());
    assert!(HttpSseTransport::new(&url, None)
        .send(msg.clone())
        .await
        .is_err());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut legacy_msg = HttpSseTransport::new(&url, None);
    assert!(legacy_msg.switch_to_legacy(deadline).await.unwrap());
    assert_eq!(legacy_msg.receive().await.unwrap()["id"], 42);
    assert!(legacy_msg
        .next_legacy_event(deadline)
        .await
        .unwrap()
        .is_none());
    assert!(legacy_msg
        .next_legacy_event(deadline)
        .await
        .unwrap()
        .is_none());

    let mut legacy_custom = HttpSseTransport::new(&url, None);
    assert!(legacy_custom.switch_to_legacy(deadline).await.unwrap());

    let mut legacy_err = HttpSseTransport::new(&url, None);
    assert!(legacy_err.switch_to_legacy(deadline).await.is_err());

    stub.await.unwrap();
}
