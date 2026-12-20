/// Reads one HTTP request from `listener`, body included, and answers
/// `reply`; returns the request's head, lower-cased. The reply says
/// `Connection: close`, as the connection is dropped after it: a client
/// that pooled it could send its next request there and fail. The whole
/// request is read first, as dropping a connection with unread bytes
/// resets it, and the client can then fail before reading the reply.
/// Either failure leaves the next `answer_once` waiting for a connection
/// that never comes.
async fn answer_once(listener: &tokio::net::TcpListener, reply: String) -> String {
    answer_once_with_body(listener, reply).await.0
}

pub(crate) async fn answer_once_with_body(
    listener: &tokio::net::TcpListener,
    reply: String,
) -> (String, String) {
    use tokio::io::AsyncWriteExt;
    let (mut stream, _) = listener.accept().await.expect("accept");
    let request = read_request(&mut stream).await;
    let reply = reply.replacen("\r\n", "\r\nConnection: close\r\n", 1);
    stream
        .write_all(reply.as_bytes())
        .await
        .expect("write reply");
    request
}

#[tokio::test]
async fn modern_http_discovers_and_mirrors_a_nested_parameter_on_a_scoped_stream() {
    use crate::{McpClient, McpServerConfig};
    use serde_json::json;
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let mut config = McpServerConfig::http(url);
    config.modern_http = Some(true);
    let mut client = McpClient::new(config);
    let responder = async {
        let head = answer_once(
                &server,
                json_reply(r#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}"#),
            )
            .await;
        assert!(head.starts_with("post /mcp "));
        assert!(head.contains("mcp-method: server/discover\r\n"));
        assert!(head.contains("mcp-protocol-version: 2026-07-28\r\n"));
        assert!(!head.contains("mcp-session-id"));
        let head = answer_once(
                &server,
                json_reply(r#"{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"valid","inputSchema":{"type":"object","properties":{"options":{"type":"object","properties":{"region":{"type":"string","x-mcp-header":"Region"}}}}}},{"name":"invalid","inputSchema":{"type":"object","properties":{"value":{"type":"number","x-mcp-header":"Value"}}}},{"name":"null-schema","inputSchema":null}]}}"#),
            )
            .await;
        assert!(head.contains("mcp-method: tools/list\r\n"));

        let events = concat!(
                ": ready\r\n\r\n",
                "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"resultType\":\"complete\"}}\r\n\r\n",
                "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"resultType\":\"complete\",\"content\":[{\"type\":\"text\",\"text\":\"synthetic\"}]}}\r\n\r\n"
            );
        let head = answer_once(
                &server,
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{events}", events.len()),
            )
            .await;
        assert!(head.contains("mcp-method: tools/call\r\n"));
        assert!(head.contains("mcp-name: valid\r\n"));
        assert!(head.contains("mcp-param-region: local\r\n"));
    };
    let exercise = async {
        client.connect().await.unwrap();
        assert_eq!(client.cached_tools().len(), 1);
        assert_eq!(client.cached_tools()[0].name, "valid");
        let output = client
            .call_tool("valid", json!({"options": {"region": "local"}}))
            .await
            .unwrap();
        assert_eq!(output, "synthetic");
        client.disconnect().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(exercise, responder);
    })
    .await
    .expect("loopback protocol fixture timed out");
}

#[tokio::test]
async fn modern_http_keeps_version_refusals_authoritative() {
    use crate::{McpClient, McpServerConfig};
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let mut config = McpServerConfig::http(url);
    config.modern_http = Some(true);
    let mut client = McpClient::new(config);
    let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32022,"message":"synthetic private diagnostic","data":{"supported":["2025-11-25"]}}}"#;
    let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        );
    let (result, head) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(client.connect(), answer_once(&server, response))
    })
    .await
    .expect("discovery should fail promptly");
    assert!(head.contains("mcp-method: server/discover\r\n"));
    let error = result.expect_err("incompatible modern version");
    assert!(matches!(error, McpError::Protocol { code: -32022, .. }));
    assert!(!error.to_string().contains("synthetic private diagnostic"));
}

#[test]
fn modern_http_accepts_only_https_or_loopback_without_url_credentials() {
    for endpoint in [
        "http://example.invalid/mcp",
        "https://synthetic@example.invalid/mcp",
    ] {
        assert!(HttpSseTransport::new(endpoint, None)
            .with_modern_http(true)
            .is_err());
    }
    for endpoint in [
        "http://127.0.0.1:5050/mcp",
        "http://[::1]/mcp",
        "https://example.invalid/mcp",
    ] {
        assert!(HttpSseTransport::new(endpoint, None)
            .with_modern_http(true)
            .is_ok());
    }
}

#[tokio::test]
async fn redirects_stay_within_the_origin() {
    let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_url = format!("http://{}", first.local_addr().unwrap());
    let other_url = format!("http://{}", other.local_addr().unwrap());
    let redirect = |to: &str| {
        format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n")
    };
    let ok = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_string();
    let message = serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"});

    // Within the origin the redirect is followed, header and all.
    let mut transport = HttpSseTransport::new(&format!("{first_url}/mcp"), None)
        .with_headers([("x-consumer-api-key".to_string(), "k".to_string())]);
    let server = async {
        answer_once(&first, redirect(&format!("{first_url}/moved"))).await;
        answer_once(&first, ok.clone()).await
    };
    let (sent, followed) = tokio::join!(transport.send(message.clone()), server);
    sent.expect("same-origin redirect followed");
    assert!(followed.starts_with("post /moved"), "{followed}");
    assert!(followed.contains("x-consumer-api-key: k"), "{followed}");

    // To another origin it is not, so the key never leaves.
    // (Were it followed, the other origin would never answer and the
    // send would wait; the timeout turns that into a failure.)
    let (sent, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            transport.send(message),
            answer_once(&first, redirect(&format!("{other_url}/mcp")))
        )
    })
    .await
    .expect("the redirect to the other origin was followed");
    assert!(sent.is_err(), "the 307 itself is the answer");
    let reached = tokio::time::timeout(Duration::from_millis(300), other.accept()).await;
    assert!(reached.is_err(), "the other origin was contacted");

    // Nor without configured headers: the session id stays home too.
    let mut transport = HttpSseTransport::new(&format!("{first_url}/mcp"), None);
    transport.session_id = Some("s-1".to_string());
    let (sent, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            transport.send(serde_json::json!({"jsonrpc": "2.0", "method": "ping"})),
            answer_once(&first, redirect(&format!("{other_url}/mcp")))
        )
    })
    .await
    .expect("the redirect to the other origin was followed");
    assert!(sent.is_err(), "the 307 itself is the answer");
    let reached = tokio::time::timeout(Duration::from_millis(300), other.accept()).await;
    assert!(reached.is_err(), "the other origin was contacted");
}
