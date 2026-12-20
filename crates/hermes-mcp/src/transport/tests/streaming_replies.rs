#[tokio::test]
async fn legacy_retry_failure_keeps_early_notifications_available() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let first = serde_json::json!({"jsonrpc":"2.0","method":"notifications/message","params":{"data":"first"}});
    let second = serde_json::json!({"jsonrpc":"2.0","method":"notifications/message","params":{"data":"second"}});
    let event = format!(
        "event: message\ndata: {}\n\n",
        serde_json::json!([first, second])
    );
    let opening = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{event}",
            event.len()
        );
    let stub = tokio::spawn(async move {
        for (route, response) in [
                ("post /mcp ", NOT_FOUND),
                ("get /mcp/sse ", opening.as_str()),
                (
                    "post /mcp/message ",
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 11\r\nConnection: close\r\n\r\nunavailable",
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, _) = read_request(&mut stream).await;
                assert!(head.starts_with(route), "{head}");
                stream.write_all(response.as_bytes()).await.unwrap();
            }
    });
    let mut transport = HttpSseTransport::new(&url, None);
    tokio::time::timeout(Duration::from_secs(5), async {
            let error = transport
                .send(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                McpError::NotConfigured(message) if message.contains("503") && message.ends_with("unavailable")
            ));
            assert_eq!(transport.receive().await.unwrap(), first);
            assert_eq!(transport.receive().await.unwrap(), second);
            assert!(matches!(
                transport.receive().await,
                Err(McpError::ConnectionError(message)) if message.contains("No pending response")
            ));
            stub.await.unwrap();
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn invalid_http_reply_encoding_does_not_block_the_next_reply() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let replies: [(&str, &[u8]); 3] = [
        ("text/event-stream", b"data: \xff\n\n"),
        ("application/json", b"{\"result\":\"\xff\"}"),
        (
            "application/json",
            br#"{"jsonrpc":"2.0","id":3,"result":{"tools":[]}}"#,
        ),
    ];
    let stub = tokio::spawn(async move {
        for (index, (media_type, reply)) in replies.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (head, body) = read_request(&mut stream).await;
            assert!(head.starts_with("post /mcp "), "{head}");
            let request: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(request["id"], index + 1);
            let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {media_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(reply).await.unwrap();
        }
    });
    let mut transport = HttpSseTransport::new(&url, None);
    tokio::time::timeout(Duration::from_secs(5), async {
        for id in [1, 2] {
            let error = transport
                .send(serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/list"}))
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                McpError::Protocol { code: -32700, message }
                    if message.starts_with("Invalid UTF-8 in response")
            ));
        }
        transport
            .send(serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
            .await
            .unwrap();
        assert_eq!(
            transport.receive().await.unwrap(),
            serde_json::json!({"jsonrpc":"2.0","id":3,"result":{"tools":[]}})
        );
        stub.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn buffered_legacy_messages_report_encoding_and_json_errors() {
    for (bytes, expected) in [
        (
            b"event: message\ndata: \xff\n\n".as_slice(),
            "Invalid UTF-8 in event stream",
        ),
        (
            b"event: message\ndata: {\n\n".as_slice(),
            "Invalid JSON in event stream",
        ),
    ] {
        let mut transport = HttpSseTransport::new("http://127.0.0.1:1/mcp", None);
        transport.legacy_bytes.extend_from_slice(bytes);
        assert!(matches!(
            transport.receive().await,
            Err(McpError::Protocol { code: -32700, message }) if message.starts_with(expected)
        ));
    }
}

#[tokio::test]
async fn the_first_post_goes_to_the_url_even_where_sse_would_answer() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let mut transport = HttpSseTransport::new(&url, None);
    // The server answers any GET with 200, as one serving both kinds would.
    let (started, probe) = tokio::join!(
        transport.start(),
        answer_once(
            &server,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\n\r\n"
                .to_string()
        )
    );
    started.expect("start");
    assert!(probe.starts_with("get /mcp "), "{probe}");
    let (sent, head) = tokio::join!(
        transport.send(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"})),
        answer_once(
            &server,
            json_reply(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
        )
    );
    sent.expect("streamable reply");
    assert!(head.starts_with("post /mcp "), "{head}");
    assert!(!transport.legacy_sse);
    assert_eq!(transport.receive().await.unwrap()["id"], 1);
    // Settled: a later 404 is an error, not a reason to probe /sse.
    let (sent, _) = tokio::join!(
        transport.send(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})),
        answer_once(&server, NOT_FOUND.to_string())
    );
    assert!(sent.is_err());
    let probed = tokio::time::timeout(Duration::from_millis(300), server.accept()).await;
    assert!(probed.is_err(), "a settled transport probed /sse");
}

#[tokio::test]
async fn an_unavailable_legacy_endpoint_preserves_the_first_post_error() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let mut transport = HttpSseTransport::new(&url, None);
    let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
    let script = async {
        let first = answer_once(&server, NOT_FOUND.to_string()).await;
        let probe = answer_once(
            &server,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        )
        .await;
        (first, probe)
    };
    let (sent, (first, probe)) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(transport.send(initialize), script)
    })
    .await
    .expect("the client attempts the legacy endpoint");

    assert!(first.starts_with("post /mcp "), "{first}");
    assert!(probe.starts_with("get /mcp/sse "), "{probe}");
    assert!(matches!(sent, Err(McpError::ResourceNotFound(message)) if message.contains("404")));
    assert!(!transport.legacy_sse);
}

#[tokio::test]
async fn legacy_stream_delivers_an_initial_notification_and_reports_eof() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let mut transport = HttpSseTransport::new(&url, None);
    let notification =
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
    let events = format!("event: message\ndata: {notification}\n\n");
    let script = async {
        let first = answer_once(&listener, NOT_FOUND.to_string()).await;
        let probe = answer_once(
                &listener,
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{events}",
                    events.len()
                ),
            )
            .await;
        let retry = answer_once(
            &listener,
            "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_string(),
        )
        .await;
        (first, probe, retry)
    };
    let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
    tokio::time::timeout(Duration::from_secs(10), async {
        let (sent, (first, probe, retry)) = tokio::join!(transport.send(initialize), script);
        sent.unwrap();
        assert!(first.starts_with("post /mcp "), "{first}");
        assert!(probe.starts_with("get /mcp/sse "), "{probe}");
        assert!(retry.starts_with("post /mcp/message "), "{retry}");
        assert_eq!(transport.receive().await.unwrap(), notification);
        assert!(matches!(
            transport.receive().await,
            Err(McpError::ConnectionError(message)) if message.contains("No pending response")
        ));
    })
    .await
    .expect("the legacy stream delivers a notification and closes");
}

#[tokio::test]
async fn a_legacy_post_refusal_preserves_its_status_and_body() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let mut transport = HttpSseTransport::new(&url, None);
    let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
    let body = "unsupported protocol version";
    let script = async {
        let first = answer_once(&server, NOT_FOUND.to_string()).await;
        let probe = answer_once(
                &server,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nmcp-message-endpoint: /mcp/message\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            )
            .await;
        let posted = answer_once(
                &server,
                format!(
                    "HTTP/1.1 422 Unprocessable Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            )
            .await;
        (first, probe, posted)
    };
    let (sent, (first, probe, posted)) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(transport.send(initialize), script)
    })
    .await
    .expect("the client retries the request at the legacy message endpoint");

    assert!(first.starts_with("post /mcp "), "{first}");
    assert!(probe.starts_with("get /mcp/sse "), "{probe}");
    assert!(posted.starts_with("post /mcp/message "), "{posted}");
    assert!(matches!(sent, Err(McpError::InvalidParams(message))
            if message.contains("422") && message.contains(body)));
}

#[tokio::test]
async fn an_older_server_is_found_after_a_404_and_its_endpoint_kept_in_origin() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let sse = |endpoint: &str| {
        format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nmcp-message-endpoint: {endpoint}\r\nContent-Length: 0\r\n\r\n"
            )
    };
    let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});

    let mut transport = HttpSseTransport::new(&url, None);
    let script = async {
        let first = answer_once(&server, NOT_FOUND.to_string()).await;
        let probe = answer_once(&server, sse("/mcp/message")).await;
        let posted = answer_once(
            &server,
            json_reply(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#),
        )
        .await;
        (first, probe, posted)
    };
    // Bounded: a client that fails early leaves the script waiting for
    // a connection for good.
    let (sent, (first, probe, posted)) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(transport.send(initialize.clone()), script)
    })
    .await
    .expect("the exchange with the stub waited");
    sent.expect("legacy reply");
    assert!(first.starts_with("post /mcp "), "{first}");
    assert!(probe.starts_with("get /mcp/sse "), "{probe}");
    assert!(posted.starts_with("post /mcp/message "), "{posted}");
    assert_eq!(transport.receive().await.unwrap()["id"], 1);

    // An endpoint on another origin is refused before anything is sent.
    let other_endpoint = format!("http://{}/steal", other.local_addr().unwrap());
    let mut transport = HttpSseTransport::new(&url, Some("token".to_string()));
    let script = async {
        answer_once(&server, NOT_FOUND.to_string()).await;
        answer_once(&server, sse(&other_endpoint)).await
    };
    let (sent, _) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(transport.send(initialize), script)
    })
    .await
    .expect("the exchange with the stub waited");
    let err = sent.expect_err("endpoint on another origin");
    assert!(err.to_string().contains("another origin"), "{err}");
    let reached = tokio::time::timeout(Duration::from_millis(300), other.accept()).await;
    assert!(reached.is_err(), "the other origin was contacted");
}

#[tokio::test]
async fn an_sse_reply_left_open_returns_at_its_response() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let held = tokio::spawn(async move {
        let (mut stream, _) = server.accept().await.expect("accept");
        let mut buf = vec![0; 8192];
        let _ = stream.read(&mut buf).await;
        let events = concat!(
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\n",
        );
        stream
            .write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{events}")
                    .as_bytes(),
            )
            .await
            .expect("write");
        // The stream stays open until the test finishes.
        let _ = done_rx.await;
    });
    let mut transport = HttpSseTransport::new(&url, None);
    tokio::time::timeout(
        Duration::from_secs(5),
        transport.send(serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"})),
    )
    .await
    .expect("send waited for the stream to close")
    .expect("sse reply");
    assert_eq!(
        transport.receive().await.unwrap()["method"],
        "notifications/progress"
    );
    assert_eq!(transport.receive().await.unwrap()["id"], 7);
    drop(done_tx);
    held.await.unwrap();
}

#[test]
fn an_sse_response_ends_at_its_own_event_whatever_the_line_endings() {
    let response = "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}";
    for ending in ["\n\n", "\r\n\r\n", "\r\n\n", "\r\r"] {
        let progress = format!("data: {{\"jsonrpc\":\"2.0\",\"method\":\"p\"}}{ending}");
        let head = format!("{progress}{response}{ending}");
        // What follows: half of a 2-byte character, then a large event.
        let mut body = head.clone().into_bytes();
        body.extend_from_slice(&"\u{e9}".as_bytes()[..1]);
        body.extend_from_slice(format!("data: {}", "x".repeat(4096)).as_bytes());
        let end = SseResponseFinder::default()
            .find(&body)
            .unwrap()
            .expect("response found");
        // At the blank line's end (a CRLF one ends at its CR).
        assert!(
            end <= head.len() && head.len() - end <= 1,
            "{ending:?}: {end}"
        );
        let messages =
            http_reply_messages(std::str::from_utf8(&body[..end]).unwrap(), true).unwrap();
        assert_eq!(messages.len(), 2, "{ending:?}");
        assert_eq!(messages[1]["id"], 3, "{ending:?}");

        // Arriving a byte at a time, so every split falls somewhere,
        // including between a CR and its LF: the same end.
        let mut finder = SseResponseFinder::default();
        let found = (0..=body.len()).find_map(|k| finder.find(&body[..k]).unwrap());
        assert_eq!(found, Some(end), "{ending:?}");
    }
    // Not complete yet: nothing found.
    let partial = b"data: {\"jsonrpc\":\"2.0\",\"method\":\"p\"}\n\ndata: {\"id\":";
    assert_eq!(SseResponseFinder::default().find(partial).unwrap(), None);
}

#[test]
fn sse_response_reports_invalid_text_as_a_protocol_error() {
    let response = b"data: \xff\n\n";
    assert!(matches!(
        SseResponseFinder::default().find(response),
        Err(McpError::Protocol { code: -32700, message })
            if message.contains("Invalid UTF-8 in response")
    ));
}

#[tokio::test]
async fn the_older_kind_is_tried_after_any_4xx_but_an_authentication_refusal() {
    let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\n\r\n";
    let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
    for (status, tries_older) in [
        ("400 Bad Request", true),
        ("405 Method Not Allowed", true),
        ("406 Not Acceptable", true),
        ("415 Unsupported Media Type", true),
        ("401 Unauthorized", false),
        ("403 Forbidden", false),
    ] {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", server.local_addr().unwrap());
        let refused = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
        let mut transport = HttpSseTransport::new(&url, None);
        if tries_older {
            let script = async {
                answer_once(&server, refused).await;
                let probe = answer_once(&server, sse.to_string()).await;
                let posted = answer_once(
                    &server,
                    json_reply(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#),
                )
                .await;
                (probe, posted)
            };
            let (sent, (probe, posted)) = tokio::join!(transport.send(initialize.clone()), script);
            sent.expect(status);
            assert!(probe.starts_with("get /mcp/sse "), "{status}: {probe}");
            assert!(
                posted.starts_with("post /mcp/message "),
                "{status}: {posted}"
            );
        } else {
            let (sent, _) = tokio::join!(
                transport.send(initialize.clone()),
                answer_once(&server, refused)
            );
            assert!(sent.is_err(), "{status}");
            let probed = tokio::time::timeout(Duration::from_millis(300), server.accept()).await;
            assert!(probed.is_err(), "{status} probed /sse");
        }
    }
}

#[tokio::test]
async fn an_open_sse_reply_with_a_split_character_after_its_response_is_read() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let held = tokio::spawn(async move {
        let (mut stream, _) = server.accept().await.expect("accept");
        let mut buf = vec![0; 8192];
        let _ = stream.read(&mut buf).await;
        let mut reply = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n".to_vec();
        reply.extend_from_slice(b"data: {\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{}}\r\r");
        reply.extend_from_slice(&"\u{e9}".as_bytes()[..1]);
        stream.write_all(&reply).await.expect("write");
        let _ = done_rx.await;
    });
    let mut transport = HttpSseTransport::new(&url, None);
    tokio::time::timeout(
        Duration::from_secs(5),
        transport.send(serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"})),
    )
    .await
    .expect("send waited for the stream to close")
    .expect("sse reply");
    assert_eq!(transport.receive().await.unwrap()["id"], 9);
    drop(done_tx);
    held.await.unwrap();
}

/// Reads one HTTP request, body included: its head, lower-cased, and its
/// body.
pub(crate) async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, String) {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let mut buf = vec![0; 8192];
    loop {
        let n = stream.read(&mut buf).await.expect("read request");
        bytes.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&bytes).to_string();
        if let Some(end) = text.find("\r\n\r\n") {
            let head = text[..end].to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().expect("length"));
            if n == 0 || bytes.len() >= end + 4 + length {
                return (head, text[end + 4..].to_string());
            }
        }
        assert!(n > 0, "connection closed mid-request");
    }
}
