//! Refusal-path tests for tokenless loopback peer checks: the explained 403,
//! ordering before any request read, half-closed clients and the live lookup.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::peer_owner::{verify_loopback_peer_owner, PeerOwnerError};
use super::peer_owner_tests::{addr, peer_test_runtime, roundtrip_with_verifier, HEALTH_REQUEST};
use super::{handle_api_accept_result, serve_accepted_connection_with};

fn refusal_message(response: &str) -> String {
    let body = response.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    let json: serde_json::Value = serde_json::from_str(body).expect("parse refusal JSON body");
    assert_eq!(json["error"]["type"], "auth_error");
    json["error"]["message"]
        .as_str()
        .expect("refusal message string")
        .to_string()
}

#[tokio::test]
async fn refusal_names_remedy_without_leaking_uid_path_or_address() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let runtime = peer_test_runtime(dir.path(), None);
    let mismatch = Err(PeerOwnerError::UidMismatch {
        expected: 4242,
        observed: 5151,
    });
    let (response, _) = roundtrip_with_verifier(runtime, HEALTH_REQUEST, None, mismatch).await;
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
        "got: {response}"
    );
    let message = refusal_message(&response);
    assert!(
        message.contains("API_SERVER_KEY") && message.contains("user"),
        "refusal must name the same-user rule and the remedy: {message}"
    );
    assert!(
        !message
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '/' | ':' | '[')),
        "refusal must not carry a UID, path or address: {message}"
    );
    for leaked in ["4242", "5151", "127.0.0.1", "/proc"] {
        assert!(!response.contains(leaked), "response leaks {leaked}");
    }
}

#[tokio::test]
async fn refusal_is_sent_before_any_request_byte_arrives() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let runtime = peer_test_runtime(dir.path(), None);
    let refused = Err(PeerOwnerError::PeerUidUnavailable);
    let (response, called) = roundtrip_with_verifier(runtime, b"", None, refused).await;
    assert!(called, "tokenless server must run the peer check");
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
        "refusal must not wait for request bytes: {response}"
    );
}

#[tokio::test]
async fn non_linux_loopback_does_not_require_a_procfs_socket_row() {
    let local = addr("127.0.0.1:9");
    let peer = addr("127.0.0.1:1");
    let result = super::peer_owner::allow_without_procfs(local, peer).await;
    let dir = tempfile::tempdir().expect("create tempdir");
    let runtime = peer_test_runtime(dir.path(), None);
    let (response, called) = roundtrip_with_verifier(runtime, HEALTH_REQUEST, None, result).await;
    assert!(called);
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
}

#[tokio::test]
async fn live_lookup_refuses_peer_without_a_socket_row() {
    let result = verify_loopback_peer_owner(addr("127.0.0.1:9"), addr("127.0.0.1:1")).await;
    if cfg!(target_os = "linux") {
        assert_eq!(result, Err(PeerOwnerError::PeerUidUnavailable));
        // The second call uses the cached server UID and still refuses.
        let again = verify_loopback_peer_owner(addr("127.0.0.1:9"), addr("127.0.0.1:1")).await;
        assert_eq!(again, Err(PeerOwnerError::PeerUidUnavailable));
    } else {
        assert_eq!(
            result,
            Ok(()),
            "other platforms keep the unchecked behaviour"
        );
    }
}

#[tokio::test]
async fn live_half_closed_client_from_same_user_is_served() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let runtime = peer_test_runtime(dir.path(), None);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let target = listener.local_addr().expect("listener addr");
    let mut client = TcpStream::connect(target).await.expect("connect");
    let accepted = listener.accept().await;
    client
        .write_all(HEALTH_REQUEST)
        .await
        .expect("write request");
    client.shutdown().await.expect("half-close client");
    // Let the FIN land so the client row has left ESTABLISHED before the lookup.
    tokio::time::sleep(Duration::from_millis(50)).await;
    handle_api_accept_result(accepted, &runtime);

    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut response))
        .await
        .expect("half-closed roundtrip timed out")
        .expect("read response");
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 200 OK\r\n"),
        "half-closed same-user client must be served: {response}"
    );
}

#[tokio::test]
async fn refused_client_still_sending_a_body_reads_the_403() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let runtime = peer_test_runtime(dir.path(), None);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let target = listener.local_addr().expect("listener addr");
    let server = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.expect("accept");
        serve_accepted_connection_with(stream, peer, runtime, |_, _| async {
            Err(PeerOwnerError::PeerUidUnavailable)
        })
        .await
        .expect("serve refused peer");
    });

    let body_len = 1 << 20;
    let mut client = TcpStream::connect(target).await.expect("connect");
    let head = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {body_len}\r\n\r\n"
    );
    let _ = client.write_all(head.as_bytes()).await;
    let _ = client.write_all(&vec![b'x'; body_len]).await;
    server.await.expect("join server");

    let mut response = Vec::new();
    let mut chunk = [0_u8; 4096];
    while let Ok(Ok(read)) =
        tokio::time::timeout(Duration::from_secs(5), client.read(&mut chunk)).await
    {
        if read == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..read]);
    }
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
        "client must see the 403 rather than only a reset: {response}"
    );
}
