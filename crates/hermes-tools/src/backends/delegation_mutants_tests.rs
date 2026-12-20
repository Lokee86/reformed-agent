use std::time::Duration;

use super::tests::spawn_raw_http_once;
use super::*;

#[test]
fn rpc_delegation_default_byte_limits_match_expected_constants() {
    assert_eq!(RPC_MAX_RESPONSE_BYTES, 2_097_152);
    assert_eq!(RPC_MAX_ERROR_BODY_BYTES, 4_096);
    let backend = RpcDelegationBackend::new("http://127.0.0.1:8080/delegate");
    assert_eq!(backend.max_response_bytes, 2_097_152);
    assert_eq!(backend.max_error_bytes, 4_096);
}

#[test]
fn validate_backend_http_url_rejects_control_chars_on_non_empty_urls() {
    assert!(has_disallowed_url_chars("", ""));
    assert!(has_disallowed_url_chars("   ", ""));
    assert!(has_disallowed_url_chars(
        "\nhttp://127.0.0.1:8080/delegate",
        "http://127.0.0.1:8080/delegate",
    ));
    assert!(!has_disallowed_url_chars(
        "http://127.0.0.1:8080/delegate",
        "http://127.0.0.1:8080/delegate",
    ));

    for invalid in [
        "\nhttp://127.0.0.1:8080/delegate",
        "http://127.0.0.1:8080/delegate\r\n",
        "http://127.0.0.1:8080/de\x07legate",
    ] {
        assert!(validate_backend_http_url(invalid, "RPC delegation", true).is_err());
    }
}

#[tokio::test]
async fn rpc_delegation_accepts_declared_response_at_exact_byte_limit() {
    let exact_body = "a".repeat(32);
    let exact_declared = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        exact_body.len(),
        exact_body
    );
    let (addr, task) = spawn_raw_http_once(exact_declared.into_bytes()).await;
    let backend = RpcDelegationBackend::with_limits(
        format!("http://{addr}/delegate"),
        Duration::from_secs(2),
        Duration::from_secs(2),
        32,
        16,
    );
    let out = backend
        .delegate("t", None, None, None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(out, exact_body);
    task.await.unwrap();
}

#[tokio::test]
async fn rpc_delegation_accepts_chunked_response_at_exact_byte_limit() {
    let half = "b".repeat(16);
    let exact_chunked = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n{half}\r\n10\r\n{half}\r\n0\r\n\r\n"
    );
    let (addr, task) = spawn_raw_http_once(exact_chunked.into_bytes()).await;
    let backend = RpcDelegationBackend::with_limits(
        format!("http://{addr}/delegate"),
        Duration::from_secs(2),
        Duration::from_secs(2),
        32,
        16,
    );
    let out = backend
        .delegate("t", None, None, None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(out, format!("{half}{half}"));
    task.await.unwrap();
}

#[tokio::test]
async fn rpc_delegation_does_not_truncate_error_body_at_exact_byte_limit() {
    let exact_err = "E".repeat(16);
    let resp = format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        exact_err.len(),
        exact_err
    );
    let (addr, task) = spawn_raw_http_once(resp.into_bytes()).await;
    let backend = RpcDelegationBackend::with_limits(
        format!("http://{addr}/delegate"),
        Duration::from_secs(2),
        Duration::from_secs(2),
        32,
        16,
    );
    let err = backend
        .delegate("t", None, None, None, None, None, None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains(&format!("500 Internal Server Error): {exact_err}")));
    assert!(!err.contains("...[truncated]"));
    task.await.unwrap();
}
