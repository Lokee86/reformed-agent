use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

const SERVER_TIMEOUT: Duration = Duration::from_secs(5);
const PROXY_CHILD_ENV: &str = "HERMES_HONCHO_PROVIDER_PROXY_CHILD";
const PROXY_DONE_MARKER: &str = "HONCHO_PROVIDER_PROXY_CHILD_OK";
const USERS_PATH: &str = "/v1/apps/field%20notes/users";
const RAW_204: &[u8] = b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const PROXY_VARS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

fn cfg(base_url: Option<String>, auto_sync: bool, prefetch: bool) -> HonchoConfig {
    HonchoConfig {
        api_key: "honcho-fixture".into(),
        app_id: "field notes".into(),
        base_url,
        auto_sync,
        prefetch,
    }
}

fn provider_for(base_url: impl Into<String>) -> HonchoProvider {
    HonchoProvider::new(cfg(Some(base_url.into()), true, true))
}

fn capped(url: String, timeout_ms: u64, max_resp: usize, max_err: usize) -> HonchoProvider {
    HonchoProvider::with_limits(
        cfg(Some(url), true, true),
        Duration::from_millis(timeout_ms.max(200)),
        Duration::from_millis(timeout_ms),
        max_resp,
        max_err,
    )
}

async fn bind_loopback() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

async fn accept_stream(listener: &TcpListener, timeout: Duration) -> TcpStream {
    tokio::time::timeout(timeout, listener.accept())
        .await
        .expect("listener accept timed out")
        .unwrap()
        .0
}

async fn read_request_headers(sock: &mut TcpStream) -> String {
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

async fn spawn_raw_once(
    raw: Vec<u8>,
    read_req: bool,
) -> (SocketAddr, tokio::task::JoinHandle<String>) {
    let (listener, addr) = bind_loopback().await;
    let handle = tokio::spawn(async move {
        let mut sock = accept_stream(&listener, SERVER_TIMEOUT).await;
        let req = if read_req {
            read_request_headers(&mut sock).await
        } else {
            String::new()
        };
        let _ = tokio::time::timeout(SERVER_TIMEOUT, sock.write_all(&raw)).await;
        let _ = sock.shutdown().await;
        req
    });
    (addr, handle)
}

async fn spawn_stalled_server() -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let (listener, addr) = bind_loopback().await;
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let mut sock = accept_stream(&listener, SERVER_TIMEOUT).await;
        let _ = read_request_headers(&mut sock).await;
        let _ = tokio::time::timeout(SERVER_TIMEOUT, rx).await;
    });
    (addr, tx, handle)
}

async fn spawn_proxy_trap_server(
    replies: Vec<Vec<u8>>,
) -> (
    SocketAddr,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<Vec<String>>,
) {
    let (listener, addr) = bind_loopback().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        let mut seen = Vec::new();
        for reply in replies {
            let mut sock = accept_stream(&listener, Duration::from_secs(10)).await;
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

async fn run_proxy_subprocess(proxy_url: &str) {
    // nosemgrep: rust.lang.security.current-exe.current-exe
    let exe = std::env::current_exe().expect("test binary path");
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args([
        "--exact",
        "honcho_provider::tests::honcho_bypasses_proxy_on_loopback_and_preserves_proxy_remotely",
        "--nocapture",
        "--color=never",
    ])
    .env(PROXY_CHILD_ENV, "1")
    .env("NO_PROXY", "")
    .env("no_proxy", "")
    .kill_on_drop(true);
    for key in PROXY_VARS {
        cmd.env(key, proxy_url);
    }
    let out = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .expect("proxy child timed out")
        .expect("spawn proxy child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains(PROXY_DONE_MARKER),
        "child failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
}

#[test]
fn test_honcho_config_defaults_and_provider_creation() {
    let config: HonchoConfig =
        serde_json::from_str(r#"{"api_key":"test-key","app_id":"test-app"}"#).unwrap();
    assert!(config.auto_sync && config.prefetch && config.base_url.is_none());

    let p = HonchoProvider::new(config);
    assert_eq!(
        p.require_transport("test").unwrap().1,
        DEFAULT_HONCHO_BASE_URL
    );
    assert_eq!(p.name(), "honcho");
    assert_eq!(MemoryProviderPlugin::prefetch(&p, "q", "s"), "");
    MemoryProviderPlugin::sync_turn(&p, "u", "a", "s");

    let custom = HonchoProvider::new(cfg(Some("https://custom.honcho.dev/".into()), false, false));
    assert_eq!(
        custom.require_transport("test").unwrap().1,
        "https://custom.honcho.dev"
    );
}

#[test]
fn validate_honcho_base_url_classifies_loopback_hosts() {
    for (url, expected_loopback) in [
        ("http://127.0.0.1:8080/v1", true),
        ("HTTP://127.42.0.1:8080/v1", true),
        ("http://localhost:8080/v1", true),
        ("http://LOCALHOST.:8080/v1", true),
        ("http://worker.localhost:8080/v1", true),
        ("http://a.b.localhost.:8080/v1", true),
        ("http://[::1]:8080/v1", true),
        ("http://[::ffff:127.0.0.1]:8080/v1", true),
        ("http://[::ffff:127.42.0.1]:8080/v1", true),
        ("https://api.honcho.dev/v1", false),
        ("HTTPS://192.168.1.20:8080/v1", false),
        ("http://[::2]:8080/v1", false),
        ("http://[::ffff:10.0.0.1]:8080/v1", false),
        ("http://localhost.example.com:8080/v1", false),
        ("http://notlocalhost:8080/v1", false),
        ("http://.localhost:8080/v1", false),
        ("http://localhost..:8080/v1", false),
        ("http://a..localhost:8080/v1", false),
    ] {
        let (_, is_loopback) = validate_honcho_base_url(url).unwrap();
        assert_eq!(is_loopback, expected_loopback, "loopback check for {url}");
    }
}

#[test]
fn validate_honcho_base_url_rejects_malformed_and_invalid_inputs() {
    let embedded_pair = ["http", "://", "alice", ":", "token", "@127.0.0.1:8080/v1"].concat();
    let embedded_user = ["http", "://", "alice", "@127.0.0.1:8080/v1"].concat();
    let embedded_empty = ["http", "://", "@127.0.0.1:8080/v1"].concat();
    for invalid in [
        "",
        "   ",
        "\thttp://127.0.0.1:8080/v1",
        "http://127.0.0.1:8080/a b",
        "http://127.0.0.1:8080\r\nX: 1",
        "http://127.0.0.1:8080\\evil",
        "http:127.0.0.1:8080",
        "ftp://127.0.0.1/v1",
        "file:///etc/passwd",
        "gopher://127.0.0.1:6379/_INFO",
        "http:///v1",
        "http://:8080/v1",
        "http://[",
        "http://127.0.0.1:8080/v1?token=abc",
        "http://127.0.0.1:8080/v1#frag",
        &embedded_pair,
        &embedded_user,
        &embedded_empty,
    ] {
        assert!(validate_honcho_base_url(invalid).is_err(), "{invalid:?}");
    }
}

#[test]
fn build_honcho_http_client_from_builder_reports_invalid_builder() {
    let err =
        build_honcho_http_client_from_builder(Client::builder().user_agent("\r\n")).unwrap_err();
    assert!(err.contains("Failed to build Honcho HTTP client"));
}

#[tokio::test]
async fn honcho_sync_handles_loopback_responses() {
    let server = MockServer::start().await;
    let provider = provider_for(format!("{}/v1", server.uri()));
    assert_eq!(provider.get_cached_context().await, None);

    for (session, enc, role, content, status) in [
        ("first/turn", "first%2Fturn", "user", "Fixture note", 204),
        ("rejected", "rejected", "assistant", "Fixture reply", 503),
    ] {
        let route = format!("{USERS_PATH}/member%2F7/sessions/{enc}/messages");
        let body = serde_json::json!({"role": role, "content": content});
        Mock::given(method("POST"))
            .and(path(route))
            .and(header("Authorization", "Bearer honcho-fixture"))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        provider
            .sync_turn("member/7", session, role, content)
            .await
            .unwrap();
    }
    server.verify().await;
}

#[tokio::test]
async fn honcho_prefetch_handles_loopback_responses() {
    let server = MockServer::start().await;
    let provider = provider_for(format!("{}/v1", server.uri()));
    let ctx = "Prefers concise field notes.";
    let ok_ctx = ResponseTemplate::new(200).set_body_json(serde_json::json!({"content": ctx}));
    let ok_empty = ResponseTemplate::new(200).set_body_json(serde_json::json!({}));
    let bad_json = ResponseTemplate::new(200).set_body_string("not JSON");

    for (user, enc, resp, expected) in [
        ("member/7", "member%2F7", ok_ctx, Ok(Some(ctx))),
        ("empty", "empty", ok_empty, Ok(None)),
        (
            "unavailable",
            "unavailable",
            ResponseTemplate::new(503),
            Ok(None),
        ),
        (
            "malformed",
            "malformed",
            bad_json,
            Err("Honcho parse failed"),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("{USERS_PATH}/{enc}/metamemories")))
            .and(header("Authorization", "Bearer honcho-fixture"))
            .respond_with(resp)
            .expect(1)
            .mount(&server)
            .await;
        let actual = provider.prefetch_context(user).await;
        match expected {
            Ok(val) => assert_eq!(actual.unwrap().as_deref(), val),
            Err(needle) => assert!(matches!(actual, Err(AgentError::Io(m)) if m.contains(needle))),
        }
        assert_eq!(provider.get_cached_context().await.as_deref(), Some(ctx));
    }
    server.verify().await;
}

#[tokio::test]
async fn honcho_disabled_flags_and_invalid_urls_behave_cleanly() {
    let sync_off = HonchoProvider::new(cfg(Some("http://[".into()), false, true));
    sync_off
        .sync_turn("member/7", "first/turn", "user", "note")
        .await
        .unwrap();
    let get_err = sync_off
        .prefetch_context("member/7")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        get_err.contains("Honcho prefetch failed") && get_err.contains("Invalid Honcho base URL")
    );

    let prefetch_off = HonchoProvider::new(cfg(Some("ftp://127.0.0.1/v1".into()), true, false));
    let sync_err = prefetch_off
        .sync_turn("member/7", "first/turn", "user", "note")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        sync_err.contains("Honcho sync failed") && sync_err.contains("Invalid Honcho base URL")
    );
    assert_eq!(
        prefetch_off.prefetch_context("member/7").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn honcho_blocks_redirects_without_leaking_bearer_token() {
    let origin = MockServer::start().await;
    let trap = MockServer::start().await;
    let steal = format!("{}/steal", trap.uri());
    let r307 = ResponseTemplate::new(307).insert_header("location", steal.clone());
    let r302 = ResponseTemplate::new(302).insert_header("location", steal);
    Mock::given(method("POST"))
        .and(path(format!("{USERS_PATH}/u1/sessions/s1/messages")))
        .respond_with(r307)
        .expect(1)
        .mount(&origin)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{USERS_PATH}/u1/metamemories")))
        .respond_with(r302)
        .expect(1)
        .mount(&origin)
        .await;
    Mock::given(path("/steal"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&trap)
        .await;

    let provider = provider_for(format!(
        "{}/v1",
        origin.uri().replacen("http://", "HTTP://", 1)
    ));
    let sync_err = provider
        .sync_turn("u1", "s1", "user", "secret")
        .await
        .unwrap_err()
        .to_string();
    assert!(sync_err.contains("Honcho sync redirect blocked (307"));
    let get_err = provider
        .prefetch_context("u1")
        .await
        .unwrap_err()
        .to_string();
    assert!(get_err.contains("Honcho prefetch redirect blocked (302"));
    origin.verify().await;
    trap.verify().await;
}

#[tokio::test]
async fn honcho_enforces_response_size_and_truncation_errors() {
    let chunked = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n28\r\n{}\r\n0\r\n\r\n",
        "x".repeat(40)
    );
    let over_hdr = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n".to_vec();
    let short_body =
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhi".to_vec();
    for (raw, max_resp, needle) in [
        (over_hdr, 32, "exceeded maximum size of 32 bytes"),
        (
            chunked.into_bytes(),
            32,
            "exceeded maximum size of 32 bytes",
        ),
        (short_body, 1024, "Honcho prefetch failed"),
    ] {
        let (addr, task) = spawn_raw_once(raw, true).await;
        let err = capped(format!("http://{addr}/v1"), 2000, max_resp, 15)
            .prefetch_context("u1")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "expected {needle:?} in {err:?}");
        task.await.unwrap();
    }
}

#[tokio::test]
async fn honcho_bounds_error_bodies_safely_on_utf8_boundaries() {
    let server = MockServer::start().await;
    let multi_byte = "🦀".repeat(12);
    let r500 = ResponseTemplate::new(500).set_body_string(multi_byte.clone());
    let r502 = ResponseTemplate::new(502).set_body_string(multi_byte.clone());
    Mock::given(method("POST"))
        .and(path(format!("{USERS_PATH}/u1/sessions/s1/messages")))
        .respond_with(r500)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{USERS_PATH}/u1/metamemories")))
        .respond_with(r502)
        .expect(3)
        .mount(&server)
        .await;

    let provider = capped(format!("{}/v1", server.uri()), 2000, 64, 15);
    provider.sync_turn("u1", "s1", "user", "hi").await.unwrap();
    assert_eq!(provider.prefetch_context("u1").await.unwrap(), None);

    let client =
        build_honcho_http_client(true, Duration::from_secs(2), Duration::from_secs(2)).unwrap();
    let url = format!("{}{USERS_PATH}/u1/metamemories", server.uri());
    let truncated = read_bounded_error_body(client.get(&url).send().await.unwrap(), 15).await;
    assert!(
        truncated.ends_with("...[truncated]") && truncated.contains('🦀'),
        "{truncated}"
    );
    let full = read_bounded_error_body(client.get(&url).send().await.unwrap(), 64).await;
    assert_eq!(full, multi_byte);
    server.verify().await;
}

#[tokio::test]
async fn honcho_enforces_request_timeouts() {
    let (sync_addr, sync_rel, sync_task) = spawn_stalled_server().await;
    let sync_err = capped(format!("http://{sync_addr}/v1"), 80, 1024, 128)
        .sync_turn("u1", "s1", "user", "hi")
        .await
        .unwrap_err()
        .to_string();
    assert!(sync_err.contains("Honcho sync failed"), "{sync_err}");
    let _ = sync_rel.send(());
    sync_task.await.unwrap();

    let (get_addr, get_rel, get_task) = spawn_stalled_server().await;
    let get_err = capped(format!("http://{get_addr}/v1"), 80, 1024, 128)
        .prefetch_context("u1")
        .await
        .unwrap_err()
        .to_string();
    assert!(get_err.contains("Honcho prefetch failed"), "{get_err}");
    let _ = get_rel.send(());
    get_task.await.unwrap();
}

async fn run_honcho_proxy_child_assertions() {
    let (addr1, task1) = spawn_raw_once(RAW_204.to_vec(), true).await;
    provider_for(format!("http://{addr1}/v1"))
        .sync_turn("u1", "s1", "user", "hi")
        .await
        .unwrap();
    task1.await.unwrap();

    let local_ok = b"HTTP/1.1 200 OK\r\nContent-Length: 30\r\nConnection: close\r\n\r\n{\"content\":\"direct-localhost\"}".to_vec();
    let (addr2, task2) = spawn_raw_once(local_ok, true).await;
    let local = provider_for(format!("http://localhost:{}/v1", addr2.port()));
    assert_eq!(
        local.prefetch_context("u1").await.unwrap().as_deref(),
        Some("direct-localhost")
    );
    task2.await.unwrap();

    let (addr3, task3) = spawn_raw_once(b"NOT-TLS\r\n".to_vec(), false).await;
    assert!(provider_for(format!("https://{addr3}/v1"))
        .prefetch_context("u1")
        .await
        .is_err());
    task3.await.unwrap();

    let remote = provider_for("http://honcho-proxy-check.invalid/v1");
    remote.sync_turn("u1", "s1", "user", "hi").await.unwrap();
    assert_eq!(
        remote.prefetch_context("u1").await.unwrap().as_deref(),
        Some("via-proxy")
    );
    println!("{PROXY_DONE_MARKER}");
}

#[tokio::test]
async fn honcho_bypasses_proxy_on_loopback_and_preserves_proxy_remotely() {
    if std::env::var_os(PROXY_CHILD_ENV).is_some() {
        run_honcho_proxy_child_assertions().await;
        return;
    }
    let get_ok = b"HTTP/1.1 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{\"content\":\"via-proxy\"}".to_vec();
    let (proxy_addr, hits, proxy_task) =
        spawn_proxy_trap_server(vec![RAW_204.to_vec(), get_ok]).await;
    run_proxy_subprocess(&format!("http://{proxy_addr}")).await;
    let seen = proxy_task.await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(seen[0].starts_with(&format!(
        "POST http://honcho-proxy-check.invalid{USERS_PATH}/u1/sessions/s1/messages "
    )));
    assert!(seen[1].starts_with(&format!(
        "GET http://honcho-proxy-check.invalid{USERS_PATH}/u1/metamemories "
    )));
}
