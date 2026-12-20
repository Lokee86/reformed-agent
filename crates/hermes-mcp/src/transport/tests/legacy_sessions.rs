#[tokio::test]
async fn client_uses_the_negotiated_version_for_subsequent_http_requests() {
    use crate::client::{McpClient, McpServerConfig};
    use tokio::io::AsyncWriteExt;

    for version in ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"] {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", server.local_addr().unwrap());
        let stub = tokio::spawn(async move {
            for method in ["", "initialize", "notifications/initialized", "tools/list"] {
                let (mut stream, _) = server.accept().await.unwrap();
                let (head, body) = read_request(&mut stream).await;
                let (status, reply) = if method.is_empty() {
                    assert!(head.starts_with("get /mcp "));
                    ("405 Method Not Allowed", String::new())
                } else {
                    let request: Value = serde_json::from_str(&body).expect("JSON request");
                    assert_eq!(request["method"], method);
                    let headers: Vec<_> = head
                        .lines()
                        .filter_map(|line| line.strip_prefix("mcp-protocol-version:"))
                        .map(str::trim)
                        .collect();
                    match method {
                        "initialize" => {
                            assert_eq!(request["params"]["protocolVersion"], "2025-11-25");
                            assert!(headers.is_empty(), "no version was negotiated yet");
                            (
                                "200 OK",
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": request["id"],
                                    "result": {
                                        "protocolVersion": version,
                                        "capabilities": {"tools": {}},
                                        "serverInfo": {"name": "loopback-stub"}
                                    }
                                })
                                .to_string(),
                            )
                        }
                        "notifications/initialized" => {
                            assert_eq!(headers, [version]);
                            ("202 Accepted", String::new())
                        }
                        _ => {
                            assert_eq!(headers, [version]);
                            (
                                "200 OK",
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": request["id"],
                                    "result": {"tools": []}
                                })
                                .to_string(),
                            )
                        }
                    }
                };
                let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let config: McpServerConfig = serde_json::from_value(serde_json::json!({
            "url": url,
            "headers": {"Mcp-Protocol-Version": "ignored-override"}
        }))
        .unwrap();
        let result = McpClient::new(config).connect().await;
        tokio::time::timeout(Duration::from_secs(5), stub)
            .await
            .expect("server did not receive the complete handshake")
            .expect("server rejected the client's handshake");
        result.expect("connect to loopback server");
    }
}

/// An older HTTP+SSE server as the 2024-11-05 specification describes
/// it: the GET stream's first event names the message endpoint, each
/// POST is answered `202 Accepted`, and its reply comes as a `message`
/// event on the held stream.
#[tokio::test]
async fn an_older_server_replying_on_its_held_stream_is_read() {
    let (mut transport, stub) =
        older_server("text/event-stream", ENDPOINT, OlderStream::Replies).await;
    let exchange = async {
        transport
            .send(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
            .await
            .expect("initialize sent");
        let first = transport.receive().await.expect("initialize answered");
        transport
            .send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await
            .expect("notification sent");
        transport
            .send(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .await
            .expect("tools/list sent");
        let second = transport.receive().await.expect("tools/list answered");
        (first, second)
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .expect("the exchange waited");
    assert!(transport.legacy_sse);
    assert_eq!(first["id"], 1);
    assert_eq!(first["result"]["posted"], 1);
    assert_eq!(second["id"], 2);
    assert_eq!(second["result"]["posted"], 3);
    stub.abort();
}

/// How the older server stub writes its held event stream.
#[derive(Clone, Copy, PartialEq)]
enum OlderStream {
    /// Names its endpoint, then sends each reply as an event.
    Replies,
    /// Names its endpoint, then holds each reply until the next and
    /// writes the 2 events at once.
    RepliesInPairs,
    /// Sends a comment every 20 ms and never names its endpoint.
    PingsBeforeEndpoint,
    /// Names its endpoint, then sends a comment every 20 ms and no reply.
    PingsInsteadOfReplies,
    /// Names its endpoint, then writes one event 40 bytes at a time and
    /// never ends it.
    UnendingEvent,
}

/// An older HTTP+SSE server on `server` whose stream has `content_type`
/// and names `endpoint`, answering each POST there `202 Accepted`.
fn spawn_older_server(
    server: tokio::net::TcpListener,
    content_type: &'static str,
    endpoint: &'static str,
    kind: OlderStream,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::AsyncWriteExt;
    tokio::spawn(async move {
        let (replies, to_stream) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let mut to_stream = Some(to_stream);
        let mut posted = 0;
        loop {
            let (mut stream, _) = server.accept().await.expect("accept");
            let (head, body) = read_request(&mut stream).await;
            if head.starts_with("get /mcp/sse ") {
                let mut to_stream = to_stream.take().expect("one event stream");
                tokio::spawn(async move {
                    let mut opening =
                        format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n\r\n");
                    if kind != OlderStream::PingsBeforeEndpoint {
                        opening.push_str(": a comment first\r\n\r\n");
                        opening.push_str(&format!("event: endpoint\r\ndata: {endpoint}\r\n\r\n"));
                    }
                    stream
                        .write_all(opening.as_bytes())
                        .await
                        .expect("write stream head");
                    let event = |reply: Value| format!("event: message\ndata: {reply}\n\n");
                    match kind {
                        OlderStream::Replies => {
                            while let Some(reply) = to_stream.recv().await {
                                let _ = stream.write_all(event(reply).as_bytes()).await;
                            }
                        }
                        OlderStream::RepliesInPairs => {
                            while let (Some(a), Some(b)) =
                                (to_stream.recv().await, to_stream.recv().await)
                            {
                                let both = event(a) + &event(b);
                                let _ = stream.write_all(both.as_bytes()).await;
                            }
                        }
                        OlderStream::PingsBeforeEndpoint | OlderStream::PingsInsteadOfReplies => {
                            while stream.write_all(b": ping\n\n").await.is_ok() {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        }
                        OlderStream::UnendingEvent => {
                            let _ = stream.write_all(b"data: ").await;
                            while stream.write_all(&[b'x'; 40]).await.is_ok() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }
                    }
                });
            } else if head.starts_with("post /mcp/messages?session_id=s1 ") {
                let message: Value = serde_json::from_str(&body).expect("posted json");
                posted += 1;
                if let Some(id) = message.get("id") {
                    let _ = replies.send(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"posted": posted}}));
                }
                stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 8\r\nConnection: close\r\n\r\nAccepted")
                        .await
                        .expect("write 202");
            } else {
                stream
                    .write_all(NOT_FOUND.as_bytes())
                    .await
                    .expect("write 404");
            }
        }
    })
}

/// Sends initialize, the initialized notification and tools/list, then
/// reads 2 replies.
async fn exchange_three(transport: &mut HttpSseTransport) -> Result<(Value, Value), McpError> {
    transport
        .send(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .await?;
    transport
        .send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await?;
    transport
        .send(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await?;
    Ok((transport.receive().await?, transport.receive().await?))
}

async fn older_server(
    content_type: &'static str,
    endpoint: &'static str,
    kind: OlderStream,
) -> (HttpSseTransport, tokio::task::JoinHandle<()>) {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let stub = spawn_older_server(server, content_type, endpoint, kind);
    (HttpSseTransport::new(&url, None), stub)
}

const ENDPOINT: &str = "/mcp/messages?session_id=s1";

#[tokio::test]
async fn an_older_server_whose_content_type_is_in_another_case_is_read() {
    let (mut transport, stub) = older_server(
        "Text/Event-Stream; charset=utf-8",
        ENDPOINT,
        OlderStream::Replies,
    )
    .await;
    let (first, second) =
        tokio::time::timeout(Duration::from_secs(10), exchange_three(&mut transport))
            .await
            .expect("the exchange waited")
            .expect("the exchange");
    assert_eq!(first["id"], 1);
    assert_eq!(second["id"], 2);
    stub.abort();
}

#[tokio::test]
async fn older_server_events_are_held_to_the_size_limit_one_by_one() {
    let (mut transport, stub) =
        older_server("text/event-stream", ENDPOINT, OlderStream::RepliesInPairs).await;
    // Each event is about 70 bytes; the 2 written together are not.
    transport.max_message_bytes = 100;
    let (first, second) =
        tokio::time::timeout(Duration::from_secs(10), exchange_three(&mut transport))
            .await
            .expect("the exchange waited")
            .expect("2 events under the limit, read in one chunk");
    assert_eq!(first["id"], 1);
    assert_eq!(second["id"], 2);
    stub.abort();
}

#[tokio::test]
async fn an_older_server_event_that_never_ends_is_refused_once_over_the_limit() {
    let (mut transport, stub) =
        older_server("text/event-stream", ENDPOINT, OlderStream::UnendingEvent).await;
    // Each chunk is under the limit; the event they add up to is not.
    transport.max_message_bytes = 100;
    let refused = tokio::time::timeout(Duration::from_secs(10), exchange_three(&mut transport))
        .await
        .expect("the exchange waited");
    assert!(
        matches!(refused, Err(McpError::Protocol { code: -32600, .. })),
        "{refused:?}"
    );
    stub.abort();
}

#[tokio::test]
async fn an_older_server_event_over_the_size_limit_is_refused() {
    let (mut transport, stub) =
        older_server("text/event-stream", ENDPOINT, OlderStream::Replies).await;
    transport.max_message_bytes = 60;
    let refused = tokio::time::timeout(Duration::from_secs(10), exchange_three(&mut transport))
        .await
        .expect("the exchange waited");
    assert!(refused.is_err(), "{refused:?}");
    stub.abort();
}

#[tokio::test]
async fn comments_do_not_extend_the_wait_for_an_older_server_endpoint() {
    let (mut transport, stub) = older_server(
        "text/event-stream",
        ENDPOINT,
        OlderStream::PingsBeforeEndpoint,
    )
    .await;
    transport.connect_timeout = Duration::from_millis(300);
    let sent = tokio::time::timeout(
        Duration::from_secs(5),
        transport.send(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"})),
    )
    .await;
    assert!(sent.is_ok(), "comments held the endpoint wait open");
    stub.abort();
}

#[tokio::test]
async fn comments_do_not_extend_the_wait_for_an_older_server_reply() {
    let (mut transport, stub) = older_server(
        "text/event-stream",
        ENDPOINT,
        OlderStream::PingsInsteadOfReplies,
    )
    .await;
    transport.sse_read_timeout = Duration::from_millis(300);
    transport
        .send(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .await
        .expect("initialize sent");
    let received = tokio::time::timeout(Duration::from_secs(5), transport.receive())
        .await
        .expect("comments held the reply wait open");
    assert!(received.is_err(), "{received:?}");
    stub.abort();
}

#[tokio::test]
async fn an_older_server_endpoint_on_another_origin_is_refused() {
    let (mut transport, stub) = older_server(
        "text/event-stream",
        "http://elsewhere.invalid/messages",
        OlderStream::Replies,
    )
    .await;
    let sent = tokio::time::timeout(
        Duration::from_secs(10),
        transport.send(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"})),
    )
    .await
    .expect("the send waited");
    assert!(sent.is_err(), "{sent:?}");
    stub.abort();
    let _ = stub.await;
    tokio::task::yield_now().await;
}
