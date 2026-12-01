use super::*;

#[test]
fn counts_only_chat_completions_of_known_sessions() {
    assert_eq!(
        chat_session("POST /s1/v1/chat/completions HTTP/1.1", 2),
        Some(1)
    );
    assert_eq!(
        chat_session("POST /s0/v1/chat/completions?x=1 HTTP/1.1", 2),
        Some(0)
    );
    for head in [
        "GET /s0/v1/chat/completions HTTP/1.1",
        "POST /s0/v1/responses HTTP/1.1",
        "POST /s2/v1/chat/completions HTTP/1.1",
        "POST /version/v1/chat/completions HTTP/1.1",
        "POST /api/show HTTP/1.1",
        "",
    ] {
        assert_eq!(chat_session(head, 2), None, "{head}");
    }
}

#[tokio::test]
async fn reads_a_request_by_content_length_or_chunks() {
    let request = &b"POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}extra"[..];
    assert_eq!(read_request(request).await.unwrap().1, b"{}");
    let chunked = &b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2;x=y\r\n{}\r\n1\r\n \r\n0\r\nTrailer: z\r\n\r\n"[..];
    let (head, body) = read_request(chunked).await.unwrap();
    assert!(head.starts_with("POST"));
    assert_eq!(body, b"{} ");
    for truncated in [
        &b"POST / HTTP/1.1\r\ncontent-length: 9\r\n\r\n{}"[..],
        &b"POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n2\r\n{}"[..],
    ] {
        let error = read_request(truncated).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
    let bad = &b"POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n"[..];
    let error = read_request(bad).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(header("GET / HTTP/1.1\r\nHost: x", "content-length"), None);
}

#[test]
fn replies_with_a_completion_or_a_stream() {
    let (kind, body) = reply(br#"{"stream":false}"#);
    let completion: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (kind, &completion["choices"][0]["message"]["content"]),
        ("application/json", &json!(REPLY))
    );
    let (kind, stream) = reply(br#"{"stream": true}"#);
    assert_eq!(kind, "text/event-stream");
    let first: Value = serde_json::from_str(
        stream
            .lines()
            .next()
            .unwrap()
            .strip_prefix("data: ")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], REPLY);
    assert!(stream.ends_with("data: [DONE]\n\n"));
}
