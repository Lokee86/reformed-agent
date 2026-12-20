use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Answers one request with `raw` and closes the connection.
async fn serve(raw: Vec<u8>) -> reqwest::Response {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local addr");
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept test client");
        let mut request = vec![0u8; 65536];
        let _ = socket.read(&mut request).await;
        socket.write_all(&raw).await.expect("write raw response");
    });
    reqwest::get(format!("http://{addr}/"))
        .await
        .expect("fetch test response")
}

/// Answers one request with HTTP chunked transfer encoding sent in separate parts.
async fn serve_chunked(status_line: &str, parts: Vec<Vec<u8>>) -> reqwest::Response {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local addr");
    let header = format!(
        "HTTP/1.1 {status_line}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
    );
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept test client");
        let mut request = vec![0u8; 65536];
        let _ = socket.read(&mut request).await;
        let _ = socket.write_all(header.as_bytes()).await;
        for part in parts {
            let prefix = format!("{:x}\r\n", part.len());
            if socket.write_all(prefix.as_bytes()).await.is_err()
                || socket.write_all(&part).await.is_err()
                || socket.write_all(b"\r\n").await.is_err()
                || socket.flush().await.is_err()
            {
                return;
            }
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
    });
    reqwest::get(format!("http://{addr}/"))
        .await
        .expect("fetch chunked response")
}

#[test]
fn constants_and_defaults_match_documented_caps() {
    assert_eq!(DEFAULT_MAX_EVENT_BYTES, 4 * 1024 * 1024);
    assert_eq!(MAX_ERROR_BODY_BYTES, 64 * 1024);
    assert_eq!(
        SseBuffer::default().max_event_bytes,
        DEFAULT_MAX_EVENT_BYTES
    );
}

#[test]
fn extract_sse_data_supports_optional_single_leading_space() {
    assert_eq!(extract_sse_data("data: hello"), Some("hello"));
    assert_eq!(extract_sse_data("data:hello"), Some("hello"));
    assert_eq!(extract_sse_data("data:  two"), Some(" two"));
    assert_eq!(extract_sse_data("data:"), Some(""));
    assert_eq!(extract_sse_data("data: "), Some(""));
    assert_eq!(extract_sse_data("event: delta"), None);
    assert_eq!(extract_sse_data(": keep-alive"), None);
    assert_eq!(extract_sse_data("data"), None);
    assert_eq!(extract_sse_data(""), None);
}

#[test]
fn a_character_split_across_chunks_stays_intact() {
    let event = "data: {\"content\":\"\u{00e9}\u{1f600}\"}\n\n".as_bytes();
    let e_at = event
        .iter()
        .position(|b| *b == 0xc3)
        .expect("find 2-byte char");
    let emoji_at = event
        .iter()
        .position(|b| *b == 0xf0)
        .expect("find 4-byte emoji");
    let mut buffer = SseBuffer::default();
    buffer.push(&event[..e_at + 1]).expect("push part 1");
    assert_eq!(buffer.next_event(), None);
    buffer
        .push(&event[e_at + 1..emoji_at + 2])
        .expect("push part 2");
    assert_eq!(buffer.next_event(), None);
    buffer.push(&event[emoji_at + 2..]).expect("push part 3");
    assert_eq!(
        buffer.next_event().as_deref(),
        Some("data: {\"content\":\"\u{00e9}\u{1f600}\"}")
    );
    assert_eq!(buffer.next_event(), None);
}

#[test]
fn events_split_at_blank_lines_and_the_rest_is_kept() {
    let mut buffer = SseBuffer::default();
    buffer
        .push(b"data: 1\n\nevent: x\ndata: 2\n")
        .expect("push initial chunk");
    assert_eq!(buffer.next_event().as_deref(), Some("data: 1"));
    assert_eq!(buffer.next_event(), None);
    buffer.push(b"\ndata: 3").expect("push continuation");
    assert_eq!(buffer.next_event().as_deref(), Some("event: x\ndata: 2"));
    assert_eq!(buffer.next_event(), None);
    assert_eq!(buffer.rest(), "data: 3");
}

#[test]
fn crlf_cr_and_mixed_boundaries_normalize_to_lf() {
    let mut crlf = SseBuffer::default();
    crlf.push(b"event: a\r\ndata: 1\r\n\r\ndata:2\r\n\r\n")
        .expect("push crlf events");
    assert_eq!(crlf.next_event().as_deref(), Some("event: a\ndata: 1"));
    assert_eq!(crlf.next_event().as_deref(), Some("data:2"));
    assert_eq!(crlf.next_event(), None);

    let mut cr = SseBuffer::default();
    cr.push(b"event: b\rdata: 3\r\rdata:4\r\r")
        .expect("push cr events");
    assert_eq!(cr.next_event().as_deref(), Some("event: b\ndata: 3"));
    assert_eq!(cr.next_event().as_deref(), Some("data:4"));
    assert_eq!(cr.next_event(), None);

    let mut mixed = SseBuffer::default();
    mixed
        .push(b"data: 1\r\n\ndata: 2\n\r\ndata: 3\n\r")
        .expect("push mixed line endings");
    assert_eq!(mixed.next_event().as_deref(), Some("data: 1"));
    assert_eq!(mixed.next_event().as_deref(), Some("data: 2"));
    assert_eq!(mixed.next_event().as_deref(), Some("data: 3"));
    assert_eq!(mixed.next_event(), None);
}

#[test]
fn crlf_and_cr_boundaries_split_across_chunks() {
    let mut split_cr_then_empty = SseBuffer::default();
    split_cr_then_empty.push(b"data: 1\r").expect("push cr");
    assert_eq!(split_cr_then_empty.next_event(), None);
    split_cr_then_empty.push(b"").expect("push empty chunk");
    assert_eq!(split_cr_then_empty.next_event(), None);
    split_cr_then_empty.push(b"\n\r\n").expect("push lf crlf");
    assert_eq!(split_cr_then_empty.next_event().as_deref(), Some("data: 1"));
    assert_eq!(split_cr_then_empty.rest(), "");

    let mut split_lf_alone = SseBuffer::default();
    split_lf_alone.push(b"data: 1\r").expect("push cr");
    split_lf_alone.push(b"\n").expect("push matching lf");
    assert_eq!(split_lf_alone.next_event(), None);
    split_lf_alone
        .push(b"\ndata: 2\r\n\r\n")
        .expect("push second newline");
    assert_eq!(split_lf_alone.next_event().as_deref(), Some("data: 1"));
    assert_eq!(split_lf_alone.next_event().as_deref(), Some("data: 2"));

    let mut split_before_final_lf = SseBuffer::default();
    split_before_final_lf
        .push(b"data: 1\r\n\r")
        .expect("push crlf cr");
    assert_eq!(
        split_before_final_lf.next_event().as_deref(),
        Some("data: 1")
    );
    split_before_final_lf
        .push(b"\ndata: 2\r\n\r\n")
        .expect("push trailing lf and next event");
    assert_eq!(
        split_before_final_lf.next_event().as_deref(),
        Some("data: 2")
    );
    assert_eq!(split_before_final_lf.rest(), "");
}

#[test]
fn bare_cr_and_byte_by_byte_streaming_preserve_events() {
    let mut cr_split = SseBuffer::default();
    cr_split.push(b"data: 1\r").expect("push first cr");
    assert_eq!(cr_split.next_event(), None);
    cr_split
        .push(b"\rdata: 2\r")
        .expect("push second cr and next event");
    assert_eq!(cr_split.next_event().as_deref(), Some("data: 1"));
    cr_split
        .push(b"data: 3\r\r")
        .expect("push bare cr continuation");
    assert_eq!(cr_split.next_event().as_deref(), Some("data: 2\ndata: 3"));

    // Inline bare CR followed by trailing bytes in the same chunk must not arm
    // skip_next_lf for a subsequent chunk starting with LF.
    let mut inline_cr = SseBuffer::default();
    inline_cr
        .push(b"data: 1\rdata: 2")
        .expect("push inline cr event");
    assert_eq!(inline_cr.next_event(), None);
    inline_cr.push(b"\n\n").expect("push lf boundary");
    assert_eq!(inline_cr.next_event().as_deref(), Some("data: 1\ndata: 2"));
    assert_eq!(inline_cr.rest(), "");

    let wire = b"event: a\r\ndata: 1\r\n\r\ndata:2\r\rdata: 3\n\n";
    let mut single_byte = SseBuffer::default();
    let mut got = Vec::new();
    for byte in wire {
        single_byte.push(&[*byte]).expect("push one byte");
        while let Some(event) = single_byte.next_event() {
            got.push(event);
        }
    }
    assert_eq!(got, vec!["event: a\ndata: 1", "data:2", "data: 3"]);
    assert_eq!(single_byte.rest(), "");
}

#[test]
fn max_event_bytes_enforces_exact_cap_and_resets_per_event() {
    let mut exact = SseBuffer::new(7);
    exact
        .push(b"data: 1\n\ndata: 2\r\n\r\n")
        .expect("two events at exact limit succeed");
    assert_eq!(exact.next_event().as_deref(), Some("data: 1"));
    assert_eq!(exact.next_event().as_deref(), Some("data: 2"));

    let mut multiline_ok = SseBuffer::new(7);
    multiline_ok
        .push(b"aaa\nbbb\n\n")
        .expect("7-byte multiline event fits");
    assert_eq!(multiline_ok.next_event().as_deref(), Some("aaa\nbbb"));

    let mut multiline_over = SseBuffer::new(6);
    let err = multiline_over
        .push(b"aaa\nbbb\n\n")
        .expect_err("internal newline counts toward event cap");
    assert!(
        err.to_string()
            .contains("SSE event exceeded maximum size of 6 bytes"),
        "{err}"
    );

    let mut across_chunks = SseBuffer::new(8);
    across_chunks.push(b"12345").expect("first 5 bytes fit");
    let err = across_chunks
        .push(b"6789")
        .expect_err("9th byte must exceed 8-byte cap");
    assert!(
        err.to_string()
            .contains("SSE event exceeded maximum size of 8 bytes"),
        "{err}"
    );
    assert_eq!(across_chunks.rest(), "12345");
}

#[test]
fn max_event_bytes_allows_batched_small_events_and_leading_blank_lines() {
    let mut batched = SseBuffer::new(10);
    batched
        .push(b"\n\ndata: 1\n\ndata: 2\n\ndata: 3\n\n")
        .expect("chunk larger than cap succeeds when each event fits");
    assert_eq!(batched.next_event().as_deref(), Some(""));
    assert_eq!(batched.next_event().as_deref(), Some("data: 1"));
    assert_eq!(batched.next_event().as_deref(), Some("data: 2"));
    assert_eq!(batched.next_event().as_deref(), Some("data: 3"));
    assert_eq!(batched.next_event(), None);

    let mut zero_cap = SseBuffer::new(0);
    zero_cap.push(b"\n\n").expect("empty event fits 0-byte cap");
    assert_eq!(zero_cap.next_event().as_deref(), Some(""));
    assert!(zero_cap.push(b"a").is_err());

    // A 3-line event where any 2 consecutive lines fit (7 <= 10) must still
    // exceed max_event_bytes = 10 and pass at exact length 11.
    let mut three_line_over = SseBuffer::new(10);
    let err = three_line_over
        .push(b"aaa\nbbb\nccc\n\n")
        .expect_err("3-line 11-byte event must exceed 10-byte cap");
    assert!(
        err.to_string()
            .contains("SSE event exceeded maximum size of 10 bytes"),
        "{err}"
    );
    let mut three_line_exact = SseBuffer::new(11);
    three_line_exact
        .push(b"aaa\nbbb\nccc\n\n")
        .expect("3-line 11-byte event fits exact cap");
    assert_eq!(
        three_line_exact.next_event().as_deref(),
        Some("aaa\nbbb\nccc")
    );
}

#[tokio::test]
async fn events_come_in_order_and_the_rest_is_kept() {
    let response = serve(
        b"HTTP/1.1 200 OK\r\ncontent-length: 25\r\n\r\ndata: 1\n\ndata: 2\n\ndata: 3".to_vec(),
    )
    .await;
    let mut events = SseEvents::open(response).await.expect("open SSE stream");
    assert_eq!(
        events.next().await.expect("event 1").expect("ok 1"),
        "data: 1"
    );
    assert_eq!(
        events.next().await.expect("event 2").expect("ok 2"),
        "data: 2"
    );
    assert!(events.next().await.is_none());
    assert_eq!(events.rest(), "data: 3");
}

#[tokio::test]
async fn crlf_stream_events_arrive_and_oversized_event_fails_cleanly() {
    let body = b"data:1\r\n\r\ndata: 2\r\n\r\ndata:3";
    let raw = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
    let mut payload = raw.into_bytes();
    payload.extend_from_slice(body);
    let response = serve(payload).await;
    let mut events = SseEvents::open(response).await.expect("open crlf stream");
    assert_eq!(
        events.next().await.expect("event 1").expect("ok 1"),
        "data:1"
    );
    assert_eq!(
        events.next().await.expect("event 2").expect("ok 2"),
        "data: 2"
    );
    assert!(events.next().await.is_none());
    assert_eq!(events.rest(), "data:3");

    let huge = serve(
        b"HTTP/1.1 200 OK\r\ncontent-length: 32\r\n\r\n0123456789abcdef0123456789abcdef".to_vec(),
    )
    .await;
    let mut capped = SseEvents::open_with_limits(huge, 16, 64)
        .await
        .expect("open capped stream");
    let err = capped
        .next()
        .await
        .expect("oversized result")
        .expect_err("oversized event must fail");
    assert!(
        err.to_string()
            .contains("SSE event exceeded maximum size of 16 bytes"),
        "{err}"
    );
}

#[tokio::test]
async fn an_error_status_is_reported_with_its_body() {
    let response =
        serve(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 4\r\n\r\nbusy".to_vec()).await;
    let error = SseEvents::open(response)
        .await
        .err()
        .expect("a 503 response opened as an event stream");
    assert_eq!(
        error.to_string(),
        AgentError::LlmApi("API error 503 Service Unavailable: busy".into()).to_string()
    );
}

#[tokio::test]
async fn error_body_bounds_exact_single_chunk_and_multi_chunk_caps() {
    let exact =
        serve(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 8\r\n\r\n12345678".to_vec()).await;
    let exact_err = SseEvents::open_with_limits(exact, 64, 8)
        .await
        .err()
        .expect("502 error");
    assert_eq!(
        exact_err.to_string(),
        AgentError::LlmApi("API error 502 Bad Gateway: 12345678".into()).to_string()
    );

    let single =
        serve(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 9\r\n\r\n123456789".to_vec()).await;
    let single_err = SseEvents::open_with_limits(single, 64, 8)
        .await
        .err()
        .expect("502 oversized error");
    assert_eq!(
        single_err.to_string(),
        AgentError::LlmApi("API error 502 Bad Gateway: 12345678...[truncated]".into()).to_string()
    );

    let multi = serve_chunked("502 Bad Gateway", vec![b"12345678".to_vec(), b"9".to_vec()]).await;
    let multi_err = SseEvents::open_with_limits(multi, 64, 8)
        .await
        .err()
        .expect("502 multi-chunk error");
    assert_eq!(
        multi_err.to_string(),
        AgentError::LlmApi("API error 502 Bad Gateway: 12345678...[truncated]".into()).to_string()
    );
}

#[tokio::test]
async fn error_body_default_cap_truncates_at_64_kib() {
    let oversized_len = MAX_ERROR_BODY_BYTES + 1024;
    let mut default_raw =
        format!("HTTP/1.1 500 Internal Server Error\r\ncontent-length: {oversized_len}\r\n\r\n")
            .into_bytes();
    default_raw.resize(default_raw.len() + oversized_len, b'x');
    let default_resp = serve(default_raw).await;
    let default_err = SseEvents::open(default_resp)
        .await
        .err()
        .expect("500 default cap error")
        .to_string();
    let expected = format!(
        "LLM API error: API error 500 Internal Server Error: {}...[truncated]",
        "x".repeat(MAX_ERROR_BODY_BYTES)
    );
    assert_eq!(default_err, expected);
}

#[tokio::test]
async fn truncated_error_bodies_report_no_body_or_partial_truncation() {
    let empty_cut =
        serve(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 100\r\n\r\n".to_vec()).await;
    let empty_err = SseEvents::open(empty_cut)
        .await
        .err()
        .expect("500 empty cut error");
    assert_eq!(
        empty_err.to_string(),
        AgentError::LlmApi("API error 500 Internal Server Error: <no body>".into()).to_string()
    );

    let partial_cut =
        serve(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 100\r\n\r\npartial".to_vec())
            .await;
    let partial_err = SseEvents::open(partial_cut)
        .await
        .err()
        .expect("500 partial cut error");
    assert_eq!(
        partial_err.to_string(),
        AgentError::LlmApi("API error 500 Internal Server Error: partial...[truncated]".into())
            .to_string()
    );
}

#[tokio::test]
async fn oversized_stalled_error_body_stops_reading_promptly() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local addr");
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept test client");
        let mut request = vec![0u8; 65536];
        let _ = socket.read(&mut request).await;
        let head = concat!(
            "HTTP/1.1 502 Bad Gateway\r\n",
            "transfer-encoding: chunked\r\n\r\n",
            "9\r\n123456789\r\n",
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.flush().await;
        // Hold the connection open with no terminating chunk until released.
        let _ = release_rx.await;
    });

    let response = reqwest::get(format!("http://{addr}/"))
        .await
        .expect("fetch stalled error response");
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        SseEvents::open_with_limits(response, 64, 8),
    )
    .await
    .expect("open_with_limits must return promptly once error body cap is reached")
    .err()
    .expect("502 must return error");
    assert_eq!(
        err.to_string(),
        AgentError::LlmApi("API error 502 Bad Gateway: 12345678...[truncated]".into()).to_string()
    );
    let _ = release_tx.send(());
}

#[tokio::test]
async fn a_body_cut_off_mid_chunk_is_a_stream_read_error() {
    let response = serve(
        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n9\r\ndata: 1\n\n\r\n20\r\ndata"
            .to_vec(),
    )
    .await;
    let mut events = SseEvents::open(response)
        .await
        .expect("open chunked stream");
    assert_eq!(
        events.next().await.expect("event 1").expect("ok 1"),
        "data: 1"
    );
    let error = events
        .next()
        .await
        .expect("stream error")
        .expect_err("truncated chunk must error");
    assert!(error.to_string().contains("Stream read error"), "{error}");
}
