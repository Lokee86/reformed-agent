use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::{read_bounded_body, read_scoped_stream, ModernHttp};
use crate::transport::HttpSseTransport;
use crate::McpError;

const SSE_OK_CLOSE: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
const SSE_OK_OPEN: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";

async fn bind_loopback_fixture() -> (TcpListener, String, reqwest::Client) {
    let server = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let url = format!("http://{}/mcp", server.local_addr().expect("addr"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build loopback test client");
    (server, url, client)
}

async fn accept_and_discard_request(listener: &TcpListener) -> tokio::net::TcpStream {
    let (mut stream, _) = listener.accept().await.expect("accept test connection");
    let mut buf = [0u8; 2048];
    let _ = stream.read(&mut buf).await.expect("read test request");
    stream
}

#[tokio::test]
async fn read_bounded_body_rejects_oversized_content_length_upfront() {
    let (server, url, client) = bind_loopback_fixture().await;
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

    let stub = tokio::spawn(async move {
        let mut s1 = accept_and_discard_request(&server).await;
        s1.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 999999\r\n\r\n",
        )
        .await
        .expect("write oversized header");
        let _ = release_rx.await;
    });

    let mut resp_cl = client.get(&url).send().await.expect("receive headers");
    let err = tokio::time::timeout(Duration::from_secs(2), read_bounded_body(&mut resp_cl, 200))
        .await
        .expect("must reject immediately from Content-Length")
        .expect_err("oversized Content-Length must fail");
    assert!(matches!(err, McpError::Protocol { code: -32600, .. }));
    drop(resp_cl);
    let _ = release_tx.send(());
    stub.await.expect("stub task");
}

#[tokio::test]
async fn read_bounded_body_reads_valid_body_and_rejects_oversized_stream() {
    let (server, url, client) = bind_loopback_fixture().await;
    let big = "x".repeat(250);
    let exact = "y".repeat(200);
    let replies = [
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{\"ok\":123}".to_string(),
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{big}"),
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\nConnection: close\r\n\r\n{exact}"),
    ];

    let stub = tokio::spawn(async move {
        for reply in replies {
            let mut stream = accept_and_discard_request(&server).await;
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write body reply");
        }
    });

    let mut resp_ok = client.get(&url).send().await.expect("send ok request");
    let ok = read_bounded_body(&mut resp_ok, 200)
        .await
        .expect("body within limit succeeds");
    assert_eq!(ok, b"{\"ok\":123}");

    let mut resp_over = client.get(&url).send().await.expect("send over request");
    let over = read_bounded_body(&mut resp_over, 200)
        .await
        .expect_err("streamed body exceeding limit must fail");
    assert!(matches!(over, McpError::Protocol { code: -32600, .. }));

    let mut resp_exact = client.get(&url).send().await.expect("send exact request");
    let exact_body = read_bounded_body(&mut resp_exact, 200)
        .await
        .expect("Content-Length equal to the limit is accepted");
    assert_eq!(exact_body.len(), 200);
    stub.await.expect("stub task");
}

#[tokio::test]
async fn read_scoped_stream_drains_non_matching_events_and_enforces_cumulative_cap() {
    let (server, url, client) = bind_loopback_fixture().await;
    let limit = 200usize;
    let note = format!(
        "data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"p\":\"{}\"}}}}\n\n",
        "a".repeat(35)
    );
    assert!(note.len() < limit && note.len() * 4 > limit);
    let reply = "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"resultType\":\"complete\"}}\n\n";
    let ok_stream = format!(": keepalive\n\n{}{}{}{}{}", note, note, note, note, reply);
    assert!(ok_stream.len() > limit && ok_stream.len() <= limit * 4);
    let too_many_notes = note.repeat(9);
    assert!(too_many_notes.len() > limit * 4);
    // A padding comment sizes the whole stream to exactly the cap, then one byte over.
    let events = format!("{}{reply}", note.repeat(6));
    let stream_of = |total: usize| format!(":{}\n\n{events}", "k".repeat(total - events.len() - 3));
    let (at_cap, over_cap) = (stream_of(limit * 4), stream_of(limit * 4 + 1));
    assert_eq!((at_cap.len(), over_cap.len()), (limit * 4, limit * 4 + 1));
    assert!(over_cap.len() - events.len() <= limit);

    let stub = tokio::spawn(async move {
        for body in [ok_stream, too_many_notes, at_cap, over_cap] {
            let mut stream = accept_and_discard_request(&server).await;
            stream.write_all(SSE_OK_CLOSE).await.expect("write headers");
            stream.write_all(body.as_bytes()).await.expect("write body");
        }
    });

    for expected in [
        "drained non-matching events",
        "a stream of exactly 4x limit",
    ] {
        let mut resp = client.get(&url).send().await.expect("send ok request");
        let parsed = read_scoped_stream(&mut resp, &json!(7), limit)
            .await
            .expect(expected);
        assert_eq!(parsed["id"], json!(7));

        let mut resp_over = client.get(&url).send().await.expect("send over request");
        let over_err = read_scoped_stream(&mut resp_over, &json!(7), limit)
            .await
            .expect_err("cumulative stream bytes exceeding 4x limit must fail");
        assert!(matches!(over_err, McpError::Protocol { code: -32600, .. }));
    }
    stub.await.expect("stub task");
}

#[tokio::test]
async fn exchange_request_timeout_stops_a_slow_drip_stream() {
    let (server, url, _) = bind_loopback_fixture().await;
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

    let stub = tokio::spawn(async move {
        let mut s1 = accept_and_discard_request(&server).await;
        s1.write_all(SSE_OK_OPEN).await.expect("write headers");
        let drip = b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n";
        for _ in 0..100 {
            if s1.write_all(drip).await.is_err() {
                break;
            }
            tokio::select! {
                _ = &mut stop_rx => break,
                _ = tokio::time::sleep(Duration::from_millis(45)) => {}
            }
        }
    });

    let mut transport = HttpSseTransport::new(&url, None);
    transport.sse_read_timeout = Duration::from_millis(150);
    let mut modern = ModernHttp::new(&transport).expect("modern transport");
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "ping",
        "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-01-01"}}
    });
    let err = tokio::time::timeout(Duration::from_secs(2), modern.exchange(&req, false))
        .await
        .expect("the request timeout must stop a slow-drip stream")
        .expect_err("slow drip must time out");
    assert!(matches!(err, McpError::Protocol { code: -32700, .. }));
    let _ = stop_tx.send(());
    stub.await.expect("stub task");
}

#[tokio::test]
async fn read_scoped_stream_handles_edge_errors() {
    let (server, url, client) = bind_loopback_fixture().await;
    let with_head = |body: &[u8]| [SSE_OK_CLOSE, body].concat();
    let replies = [
        with_head(
            b"data: {\"jsonrpc\":\"2.0\",\"id\":5,\"result\":{\"resultType\":\"complete\"}}\n\n",
        ),
        with_head(format!("data: {}", "z".repeat(250)).as_bytes()),
        with_head(b": only comment\n\n"),
        with_head(b"data: \xff\n\n"),
        with_head(b"data: {not-json}\n\n"),
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\nnot-hex\r\n".to_vec(),
    ];

    let stub = tokio::spawn(async move {
        for raw in replies {
            let mut stream = accept_and_discard_request(&server).await;
            let _ = stream.write_all(&raw).await;
        }
    });

    let mut resp_ok = client.get(&url).send().await.expect("send reply case");
    let ok = read_scoped_stream(&mut resp_ok, &json!(5), 200)
        .await
        .expect("a matching reply is returned");
    assert_eq!(ok["id"], json!(5));

    for expected_code in [-32600_i64, -32700, -32700, -32700, -32700] {
        let mut resp = client.get(&url).send().await.expect("send error case");
        let err = read_scoped_stream(&mut resp, &json!(5), 200)
            .await
            .expect_err("malformed stream must fail");
        assert!(
            matches!(err, McpError::Protocol { code, .. } if code == expected_code),
            "expected code {expected_code}, got {err:?}"
        );
    }
    stub.await.expect("stub task");
}
