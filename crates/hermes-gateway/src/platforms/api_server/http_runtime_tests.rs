use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) async fn read_http_request(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut chunk = [0_u8; 8192];
    while buf.len() <= API_MAX_BODY_BYTES {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

fn test_runtime_with_auth(dir: &Path, auth_token: Option<&str>) -> ApiServerRuntime {
    ApiServerRuntime {
        mailbox: Arc::new(RwLock::new(ResponseMailbox::default())),
        response_store: Arc::new(RwLock::new(ResponseStore::default())),
        run_cancels: Arc::new(RwLock::new(RunCancelRegistry::default())),
        run_store: Arc::new(RwLock::new(RunStore::default())),
        cron_scheduler: Arc::new(hermes_cron::cron_scheduler_for_data_dir(dir.to_path_buf())),
        inbound_tx: Arc::new(RwLock::new(None)),
        auth_token: auth_token.map(str::to_owned),
    }
}

async fn bind_loopback() -> (tokio::net::TcpListener, SocketAddr) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    (listener, addr)
}

async fn send_raw_to_handle_connection(runtime: ApiServerRuntime, payload: &[u8]) -> String {
    let timeout = Duration::from_secs(5);
    let (listener, addr) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (stream, peer) = tokio::time::timeout(timeout, listener.accept())
            .await
            .expect("accept timeout")
            .expect("accept stream");
        handle_connection(stream, peer, runtime)
            .await
            .expect("handle_connection");
    });
    let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
    client.write_all(payload).await.expect("write payload");
    client.shutdown().await.expect("shutdown write half");
    let mut resp = Vec::new();
    tokio::time::timeout(timeout, client.read_to_end(&mut resp))
        .await
        .expect("read timeout")
        .expect("read response");
    server.await.expect("server join");
    String::from_utf8_lossy(&resp).into_owned()
}

async fn spawn_read_or_reject_server(
    limits: HttpReadLimits,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<Option<ParsedHttpRequest>>,
) {
    let (listener, addr) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (mut reader, mut writer) = stream.into_split();
        read_or_reject_request(&mut reader, &mut writer, limits)
            .await
            .expect("read_or_reject_request")
    });
    (addr, server)
}

async fn run_timeout_rejection(limits: HttpReadLimits, partial: &'static [u8]) -> String {
    let (addr, server) = spawn_read_or_reject_server(limits).await;
    let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
    client.write_all(partial).await.expect("write partial");
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut out))
        .await
        .expect("timeout reading 408")
        .expect("read 408");
    let outcome = server.await.expect("server join");
    assert!(outcome.is_none(), "expected request to be rejected");
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_json_response_body(raw: &str) -> serde_json::Value {
    let (_, body) = raw
        .split_once("\r\n\r\n")
        .expect("HTTP response should contain header separator");
    serde_json::from_str(body).expect("JSON error payload")
}

#[test]
fn default_http_read_limits_enforce_expected_bounds() {
    assert_eq!(DEFAULT_HTTP_READ_LIMITS.max_header_bytes, 16 * 1024);
    assert_eq!(DEFAULT_HTTP_READ_LIMITS.max_body_bytes, 2 * 1024 * 1024);
    assert_eq!(
        DEFAULT_HTTP_READ_LIMITS.header_timeout,
        Duration::from_secs(10)
    );
    assert_eq!(
        DEFAULT_HTTP_READ_LIMITS.body_timeout,
        Duration::from_secs(30)
    );
    assert_eq!(HTTP_REQUEST_TIMEOUT.code, 408);
    assert_eq!(HTTP_PAYLOAD_TOO_LARGE.code, 413);
    assert_eq!(HTTP_REQUEST_HEADER_FIELDS_TOO_LARGE.code, 431);
}

#[tokio::test]
async fn header_read_timeout_returns_408_cleanly() {
    let limits = HttpReadLimits {
        max_header_bytes: 1024,
        max_body_bytes: 1024,
        header_timeout: Duration::from_millis(60),
        body_timeout: Duration::from_secs(2),
    };
    let resp = run_timeout_rejection(limits, b"GET /health HTTP/1.1\r\nHost: local").await;
    assert!(
        resp.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
        "{resp}"
    );
    let body = parse_json_response_body(&resp);
    assert_eq!(body["error"]["code"], "408");
    assert_eq!(body["error"]["type"], "timeout_error");
    assert_eq!(body["error"]["message"], "Request header timeout");
}

#[tokio::test]
async fn body_read_timeout_returns_408_cleanly() {
    let limits = HttpReadLimits {
        max_header_bytes: 1024,
        max_body_bytes: 1024,
        header_timeout: Duration::from_secs(2),
        body_timeout: Duration::from_millis(60),
    };
    let resp = run_timeout_rejection(
        limits,
        b"POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 64\r\n\r\n{\"in",
    )
    .await;
    assert!(
        resp.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
        "{resp}"
    );
    let body = parse_json_response_body(&resp);
    assert_eq!(body["error"]["code"], "408");
    assert_eq!(body["error"]["message"], "Request body timeout");
}

#[tokio::test]
async fn oversized_headers_return_431_and_exact_16kib_cap_succeeds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = test_runtime_with_auth(dir.path(), None);

    let prefix = "GET /health HTTP/1.1\r\nHost: localhost\r\nX-Pad: ";
    let exact_pad = "a".repeat(API_MAX_HEADER_BYTES - prefix.len());
    let exact_req = format!("{prefix}{exact_pad}\r\n\r\n");
    let ok_resp = send_raw_to_handle_connection(runtime.clone(), exact_req.as_bytes()).await;
    assert!(ok_resp.starts_with("HTTP/1.1 200 OK\r\n"), "{ok_resp}");

    let over_pad = "a".repeat(API_MAX_HEADER_BYTES - prefix.len() + 1);
    let over_req = format!("{prefix}{over_pad}\r\n\r\n");
    let over_resp = send_raw_to_handle_connection(runtime.clone(), over_req.as_bytes()).await;
    assert!(
        over_resp.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"),
        "{over_resp}"
    );
    assert_eq!(parse_json_response_body(&over_resp)["error"]["code"], "431");

    let unterminated = format!("{prefix}{}", "b".repeat(API_MAX_HEADER_BYTES + 32));
    let stream_resp = send_raw_to_handle_connection(runtime, unterminated.as_bytes()).await;
    assert!(
        stream_resp.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"),
        "{stream_resp}"
    );
}

#[tokio::test]
async fn oversized_body_returns_413_instead_of_truncating() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = test_runtime_with_auth(dir.path(), None);
    let over_len = API_MAX_BODY_BYTES + 1;
    let req =
        format!("POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: {over_len}\r\n\r\n");
    let resp = send_raw_to_handle_connection(runtime, req.as_bytes()).await;
    assert!(
        resp.starts_with("HTTP/1.1 413 Payload Too Large\r\n"),
        "{resp}"
    );
    assert_eq!(parse_json_response_body(&resp)["error"]["code"], "413");
}

#[tokio::test]
async fn body_at_exact_limit_is_accepted_and_chunked_reads_complete() {
    let limits = HttpReadLimits {
        max_header_bytes: 1024,
        max_body_bytes: 32,
        header_timeout: Duration::from_secs(2),
        body_timeout: Duration::from_secs(2),
    };
    let (addr, server) = spawn_read_or_reject_server(limits).await;
    let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
    client
        .write_all(b"POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 32\r\n\r\n")
        .await
        .expect("write head");
    client
        .write_all(b"0123456789abcdef")
        .await
        .expect("write first body chunk");
    tokio::time::sleep(Duration::from_millis(10)).await;
    client
        .write_all(b"fedcba9876543210")
        .await
        .expect("write second body chunk");
    client.shutdown().await.expect("shutdown");

    let req = server
        .await
        .expect("join")
        .expect("32-byte body at limit should be accepted");
    assert_eq!(req.body, b"0123456789abcdeffedcba9876543210");
}

#[tokio::test]
async fn strict_header_parsing_rejects_smuggling_and_duplicate_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = test_runtime_with_auth(dir.path(), Some("fixture-api-bearer-value"));

    let bad_requests: &[(&str, &[u8])] = &[
        ("bare-lf", b"GET /health HTTP/1.1\nHost: localhost\r\n\r\n"),
        (
            "duplicate-content-length",
            b"POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
        ),
        (
            "invalid-content-length",
            b"POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: +2\r\n\r\n{}",
        ),
        (
            "transfer-encoding",
            b"POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        ),
        (
            "duplicate-authorization",
            b"GET /health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer fixture-api-bearer-value\r\nAuthorization: Bearer other\r\n\r\n",
        ),
        (
            "body-without-content-length",
            b"POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer fixture-api-bearer-value\r\n\r\n{\"input\":\"smuggled\"}",
        ),
        (
            "truncated-body",
            b"POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nshort",
        ),
        (
            "trailing-bytes-cannot-complete-a-json-body",
            b"POST /v1/runs HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer fixture-api-bearer-value\r\nContent-Length: 1\r\n\r\n{\"input\":\"smuggled\"}",
        ),
    ];

    for (label, raw) in bad_requests {
        let resp = send_raw_to_handle_connection(runtime.clone(), raw).await;
        assert!(
            resp.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{label}: expected 400, got {resp}"
        );
    }

    let valid_auth = b"GET /health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer fixture-api-bearer-value\r\n\r\n";
    let ok = send_raw_to_handle_connection(runtime, valid_auth).await;
    assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "{ok}");
}

#[tokio::test]
async fn request_framing_is_independent_of_the_tcp_read_boundary() {
    // Force each possible split between the bytes already read with the head
    // and the remaining body. TCP is free to combine successive writes.
    let bytes = b"{}EXTRA";
    for buffered in 0..=bytes.len() {
        let (listener, addr) = bind_loopback().await;
        let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (socket, _) = listener.accept().await.expect("accept");
        let (mut reader, _writer) = socket.into_split();
        client
            .write_all(&bytes[buffered..])
            .await
            .expect("write tail");
        client.shutdown().await.expect("finish request");
        let mut buf = b"head".to_vec();
        buf.extend_from_slice(&bytes[..buffered]);
        let rejected = read_http_body(&mut reader, &mut buf, 4, 2, Duration::from_secs(2))
            .await
            .expect("read body");
        assert!(
            rejected.is_none(),
            "rejected with {buffered} buffered bytes"
        );
        assert_eq!(
            buf, b"head{}",
            "read past the declared length at {buffered}"
        );
    }
}

#[tokio::test]
async fn request_framing_never_treats_unframed_bytes_as_a_body() {
    let request = b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n";
    for cap in [request.len() - 4, API_MAX_HEADER_BYTES] {
        let limits = HttpReadLimits {
            max_header_bytes: cap,
            ..DEFAULT_HTTP_READ_LIMITS
        };
        let (addr, server) = spawn_read_or_reject_server(limits).await;
        let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let data = [request.as_slice(), b"GET /other HTTP/1.1\r\n\r\n"].concat();
        client.write_all(&data).await.expect("write requests");
        let first = server.await.expect("join").expect("read the first request");
        assert_eq!(first.raw_path, "/health");
        assert!(first.body.is_empty(), "another request entered the body");
    }
}

#[tokio::test]
async fn one_byte_drip_header_finds_boundary_and_caps_buffer_at_limit() {
    let limits = HttpReadLimits {
        max_header_bytes: 64,
        max_body_bytes: 64,
        header_timeout: Duration::from_secs(2),
        body_timeout: Duration::from_secs(2),
    };
    let (addr, server) = spawn_read_or_reject_server(limits).await;
    let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let raw = b"GET /health HTTP/1.1\r\nHost: localhost\r\nX-Drip: ok\r\n\r\n";
    for byte in raw {
        client.write_all(&[*byte]).await.expect("write byte");
    }
    client.shutdown().await.expect("shutdown");
    let req = server
        .await
        .expect("join")
        .expect("1-byte drip within cap should parse");
    assert_eq!(req.method, "GET");
    assert_eq!(req.raw_path, "/health");
}
