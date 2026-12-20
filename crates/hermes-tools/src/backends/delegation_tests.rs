use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::*;

const SERVER_TIMEOUT: Duration = Duration::from_secs(5);
const RPC_PROXY_CHILD_ENV: &str = "HERMES_RPC_DELEGATION_PROXY_CHILD";
const RPC_PROXY_DONE_MARKER: &str = "RPC_DELEGATION_PROXY_CHILD_OK";

async fn read_request_headers(sock: &mut tokio::net::TcpStream) -> String {
    let mut req = Vec::new();
    let mut chunk = [0u8; 512];
    while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 8192 {
        let Ok(Ok(n)) = tokio::time::timeout(SERVER_TIMEOUT, sock.read(&mut chunk)).await else {
            break;
        };
        if n == 0 {
            break;
        }
        req.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8_lossy(&req).into_owned()
}

pub(in crate::backends) async fn spawn_raw_http_once(
    raw_response: Vec<u8>,
) -> (SocketAddr, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(SERVER_TIMEOUT, listener.accept())
            .await
            .expect("listener accept timed out")
            .unwrap();
        let req = read_request_headers(&mut sock).await;
        let _ = tokio::time::timeout(SERVER_TIMEOUT, sock.write_all(&raw_response)).await;
        let _ = sock.shutdown().await;
        req
    });
    (addr, handle)
}

pub(in crate::backends) async fn spawn_non_tls_once() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(SERVER_TIMEOUT, listener.accept())
            .await
            .expect("non-tls accept timed out")
            .unwrap();
        let _ = tokio::time::timeout(SERVER_TIMEOUT, sock.write_all(b"NOT-TLS\r\n")).await;
        let _ = sock.shutdown().await;
    });
    (addr, handle)
}

pub(in crate::backends) async fn spawn_stalled_server(
) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(SERVER_TIMEOUT, listener.accept())
            .await
            .expect("stalled accept timed out")
            .unwrap();
        let _ = read_request_headers(&mut sock).await;
        let _ = tokio::time::timeout(SERVER_TIMEOUT, rx).await;
    });
    (addr, tx, handle)
}

pub(in crate::backends) async fn spawn_proxy_trap_server(
    expected_hits: usize,
    reply: Vec<u8>,
) -> (
    SocketAddr,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<Vec<String>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        let mut seen = Vec::new();
        for _ in 0..expected_hits {
            let (mut sock, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                .await
                .expect("proxy trap accept timed out")
                .unwrap();
            hits_ref.fetch_add(1, Ordering::SeqCst);
            seen.push(read_request_headers(&mut sock).await);
            let _ = tokio::time::timeout(SERVER_TIMEOUT, sock.write_all(&reply)).await;
            let _ = sock.shutdown().await;
        }
        let extra = tokio::time::timeout(Duration::from_millis(80), listener.accept()).await;
        assert!(extra.is_err(), "unexpected extra proxy connection");
        seen
    });
    (addr, hits, handle)
}

pub(in crate::backends) async fn run_proxy_subprocess(
    test_path: &str,
    child_env: &str,
    proxy_url: &str,
    marker: &str,
) {
    // nosemgrep: rust.lang.security.current-exe.current-exe
    let exe = std::env::current_exe().expect("test binary path");
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(["--exact", test_path, "--nocapture", "--color=never"])
        .env(child_env, "1")
        .env("HTTP_PROXY", proxy_url)
        .env("HTTPS_PROXY", proxy_url)
        .env("ALL_PROXY", proxy_url)
        .env("http_proxy", proxy_url)
        .env("https_proxy", proxy_url)
        .env("all_proxy", proxy_url)
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .expect("proxy child timed out")
        .expect("spawn proxy child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains(marker),
        "child failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
}

async fn call_rpc(backend: &RpcDelegationBackend) -> Result<String, ToolError> {
    backend
        .delegate("t", None, None, None, None, None, None, None)
        .await
}

#[tokio::test]
async fn signal_delegation_backend_allows_depths_above_legacy_cap() {
    let backend = SignalDelegationBackend::new().with_depth(98, 99);
    let out = backend
        .delegate(
            "prove uncapped depth",
            None,
            None,
            None,
            Some(99),
            Some(99),
            None,
            None,
        )
        .await
        .expect("depth at configured max should be allowed");
    let value: Value = serde_json::from_str(&out).expect("delegation envelope json");

    assert_eq!(value["child_depth"], 99);
    assert_eq!(value["max_depth"], 99);
    assert_eq!(value["status"], "pending");
    assert_eq!(value["background"], false);
}

#[tokio::test]
async fn signal_delegation_backend_rejects_only_above_configured_max_depth() {
    let backend = SignalDelegationBackend::new().with_depth(99, 99);
    let err = backend
        .delegate(
            "too deep",
            None,
            None,
            None,
            Some(100),
            Some(99),
            None,
            None,
        )
        .await
        .expect_err("child depth above configured max should be rejected");

    assert!(err
        .to_string()
        .contains("Delegation depth limit reached (100/99)"));
}

#[tokio::test]
async fn signal_delegation_backend_carries_background_dispatch_flag() {
    let out = SignalDelegationBackend::default()
        .with_parent_budget(2.5)
        .delegate(
            "run async",
            None,
            None,
            None,
            Some(1),
            Some(4),
            None,
            Some(true),
        )
        .await
        .expect("background dispatch should be allowed");
    let value: Value = serde_json::from_str(&out).expect("delegation envelope json");

    assert_eq!(value["background"], true);
    assert_eq!(value["status"], "background_pending");
    assert_eq!(value["parent_budget_remaining_usd"], 2.5);
}

#[test]
fn validate_backend_http_url_classifies_loopback_hosts() {
    for (url, expected_loopback) in [
        ("http://127.0.0.1:8080/delegate", true),
        ("HTTP://127.42.0.1:8080/delegate?v=2", true),
        ("http://localhost:8080/delegate", true),
        ("http://LOCALHOST.:8080/delegate", true),
        ("http://worker.localhost:8080/delegate", true),
        ("http://a.b.localhost.:8080/delegate", true),
        ("http://[::1]:8080/delegate", true),
        ("http://[::ffff:127.0.0.1]:8080/delegate", true),
        ("https://worker.example.com/delegate", false),
        ("HTTPS://192.168.1.20:8080/delegate", false),
        ("http://[::2]:8080/delegate", false),
        ("http://[::ffff:10.0.0.1]:8080/delegate", false),
        ("http://localhost.example.com:8080/delegate", false),
        ("http://notlocalhost:8080/delegate", false),
        ("http://.localhost:8080/delegate", false),
        ("http://localhost..:8080/delegate", false),
    ] {
        let (_, is_loopback) = validate_backend_http_url(url, "RPC delegation", true).unwrap();
        assert_eq!(is_loopback, expected_loopback, "loopback check for {url}");
    }
}

#[test]
fn validate_backend_http_url_rejects_malformed_and_unsafe_inputs() {
    let cred_url = format!(
        "{}://{}{}{}{}127.0.0.1:8080/delegate",
        "http", "user", ':', "pass", '@'
    );
    for invalid in [
        "",
        "   ",
        "http://127.0.0.1:8080/a b",
        "http://127.0.0.1:8080\r\nX: 1",
        "http://127.0.0.1:8080\\evil",
        "http:127.0.0.1:8080",
        "ftp://127.0.0.1/delegate",
        "file:///etc/passwd",
        "gopher://127.0.0.1:6379/_INFO",
        "http:///delegate",
        cred_url.as_str(),
        "http://@127.0.0.1:8080/delegate",
        "http://[::1/delegate",
        "http://127.0.0.1:8080/delegate#frag",
    ] {
        assert!(
            validate_backend_http_url(invalid, "RPC delegation", true).is_err(),
            "expected invalid URL: {invalid:?}"
        );
    }
    assert!(validate_backend_http_url("http://127.0.0.1:8123?k=v", "HA", false).is_err());
}

#[test]
fn build_backend_http_client_from_builder_reports_invalid_builder() {
    let err = build_backend_http_client_from_builder(
        Client::builder().user_agent("\r\n"),
        "RPC delegation",
    )
    .unwrap_err();
    assert!(err.contains("Failed to build RPC delegation HTTP client"));
}

#[tokio::test]
async fn rpc_delegation_backend_handles_success_and_transport_errors() {
    let body = r#"{"status":"delegated"}"#;
    let ok_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let (ok_addr, ok_task) = spawn_raw_http_once(ok_resp.into_bytes()).await;
    let out = call_rpc(&RpcDelegationBackend::new(format!(
        "http://{ok_addr}/delegate"
    )))
    .await
    .unwrap();
    assert_eq!(out, body);
    ok_task.await.unwrap();

    let trunc = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhi".to_vec();
    let (trunc_addr, trunc_task) = spawn_raw_http_once(trunc).await;
    let err = call_rpc(&RpcDelegationBackend::new(format!(
        "http://{trunc_addr}/delegate"
    )))
    .await
    .unwrap_err();
    assert!(err.to_string().contains("Failed reading RPC response"));
    trunc_task.await.unwrap();

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let err = call_rpc(&RpcDelegationBackend::new(format!(
        "http://{closed_addr}/delegate"
    )))
    .await
    .unwrap_err();
    assert!(err.to_string().contains("RPC delegation failed"));
}

#[tokio::test]
async fn rpc_delegation_blocks_redirects_and_invalid_urls() {
    let invalid_err = call_rpc(&RpcDelegationBackend::new("ftp://127.0.0.1/delegate"))
        .await
        .unwrap_err();
    assert!(invalid_err
        .to_string()
        .contains("Invalid RPC delegation URL"));

    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_addr = trap.local_addr().unwrap();
    let trap_hits = Arc::new(AtomicUsize::new(0));
    let trap_hits_ref = Arc::clone(&trap_hits);
    let trap_task = tokio::spawn(async move {
        if tokio::time::timeout(Duration::from_millis(120), trap.accept())
            .await
            .is_ok()
        {
            trap_hits_ref.fetch_add(1, Ordering::SeqCst);
        }
    });
    let redirect = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{trap_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let (redir_addr, redir_task) = spawn_raw_http_once(redirect.into_bytes()).await;
    let err = call_rpc(&RpcDelegationBackend::new(format!(
        "http://{redir_addr}/delegate"
    )))
    .await
    .unwrap_err();
    assert!(err.to_string().contains("redirect blocked (307"));
    redir_task.await.unwrap();
    trap_task.await.unwrap();
    assert_eq!(trap_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rpc_delegation_returns_bounded_errors_on_non_2xx_statuses() {
    for (raw, expected) in [
        (
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized".to_vec(),
            "RPC delegation failed (401 Unauthorized): unauthorized",
        ),
        (
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "RPC delegation failed (502 Bad Gateway)",
        ),
    ] {
        let (addr, task) = spawn_raw_http_once(raw).await;
        let err = call_rpc(&RpcDelegationBackend::new(format!("http://{addr}/delegate")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
        task.await.unwrap();
    }

    let huge = "E".repeat(128);
    let err_500 = format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        huge.len(),
        huge
    );
    let (addr, task) = spawn_raw_http_once(err_500.into_bytes()).await;
    let backend = RpcDelegationBackend::with_limits(
        format!("http://{addr}/delegate"),
        Duration::from_secs(2),
        Duration::from_secs(2),
        32,
        16,
    );
    let err = call_rpc(&backend).await.unwrap_err().to_string();
    assert!(err.contains("500 Internal Server Error") && err.contains("...[truncated]"));
    task.await.unwrap();
}

#[tokio::test]
async fn rpc_delegation_enforces_response_size_and_utf8() {
    let oversized_declared =
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n".to_vec();
    let (d_addr, d_task) = spawn_raw_http_once(oversized_declared).await;
    let err = call_rpc(&RpcDelegationBackend::with_limits(
        format!("http://{d_addr}/delegate"),
        Duration::from_secs(2),
        Duration::from_secs(2),
        32,
        16,
    ))
    .await
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("exceeded maximum size of 32 bytes"));
    d_task.await.unwrap();

    let chunked = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n28\r\n{}\r\n0\r\n\r\n",
        "x".repeat(40)
    );
    let (c_addr, c_task) = spawn_raw_http_once(chunked.into_bytes()).await;
    let err = call_rpc(&RpcDelegationBackend::with_limits(
        format!("http://{c_addr}/delegate"),
        Duration::from_secs(2),
        Duration::from_secs(2),
        32,
        16,
    ))
    .await
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("exceeded maximum size of 32 bytes"));
    c_task.await.unwrap();

    let mut invalid_utf8 =
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n".to_vec();
    invalid_utf8.extend_from_slice(&[0xff, 0xfe]);
    let (u_addr, u_task) = spawn_raw_http_once(invalid_utf8).await;
    let err = call_rpc(&RpcDelegationBackend::new(format!(
        "http://{u_addr}/delegate"
    )))
    .await
    .unwrap_err();
    assert!(err.to_string().contains("invalid UTF-8"));
    u_task.await.unwrap();
}

#[tokio::test]
async fn rpc_delegation_enforces_request_timeout() {
    let (stall_addr, release, stall_task) = spawn_stalled_server().await;
    let fast_timeout = RpcDelegationBackend::with_limits(
        format!("http://{stall_addr}/delegate"),
        Duration::from_millis(200),
        Duration::from_millis(80),
        1024,
        128,
    );
    let err = call_rpc(&fast_timeout).await.unwrap_err();
    assert!(err.to_string().contains("RPC delegation failed"));
    let _ = release.send(());
    stall_task.await.unwrap();
}

async fn run_rpc_proxy_child_assertions() {
    let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec();
    let (addr1, task1) = spawn_raw_http_once(ok.clone()).await;
    let out1 = call_rpc(&RpcDelegationBackend::new(format!(
        "http://{addr1}/delegate"
    )))
    .await
    .unwrap();
    assert_eq!(out1, "ok");
    task1.await.unwrap();

    let (addr2, task2) = spawn_raw_http_once(ok).await;
    let out2 = call_rpc(&RpcDelegationBackend::new(format!(
        "http://localhost:{}/delegate",
        addr2.port()
    )))
    .await
    .unwrap();
    assert_eq!(out2, "ok");
    task2.await.unwrap();

    let (addr3, task3) = spawn_non_tls_once().await;
    assert!(call_rpc(&RpcDelegationBackend::new(format!(
        "https://{addr3}/delegate"
    )))
    .await
    .is_err());
    task3.await.unwrap();

    let proxied = call_rpc(&RpcDelegationBackend::new(
        "http://rpc-proxy-check.invalid/delegate",
    ))
    .await
    .unwrap();
    assert_eq!(proxied, "via-proxy");
    println!("{RPC_PROXY_DONE_MARKER}");
}

#[tokio::test]
async fn rpc_delegation_bypasses_proxy_on_loopback_and_preserves_proxy_remotely() {
    if std::env::var_os(RPC_PROXY_CHILD_ENV).is_some() {
        run_rpc_proxy_child_assertions().await;
        return;
    }
    let reply =
        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nvia-proxy".to_vec();
    let (proxy_addr, hits, proxy_task) = spawn_proxy_trap_server(1, reply).await;
    run_proxy_subprocess(
        "backends::delegation::tests::rpc_delegation_bypasses_proxy_on_loopback_and_preserves_proxy_remotely",
        RPC_PROXY_CHILD_ENV,
        &format!("http://{proxy_addr}"),
        RPC_PROXY_DONE_MARKER,
    )
    .await;
    let seen = proxy_task.await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(seen[0].starts_with("POST http://rpc-proxy-check.invalid/delegate "));
}
