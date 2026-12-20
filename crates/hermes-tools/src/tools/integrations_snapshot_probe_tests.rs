use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{is_loopback_memory_url, memory_panel, memory_probe_client_builder};

const MEM_PROXY_CHILD_ENV: &str = "HERMES_INTEGRATIONS_MEMORY_PROXY_CHILD";
const MEM_PROXY_CHILD_OK: &str = "INTEGRATIONS_MEMORY_PROXY_OK";

#[test]
fn is_loopback_memory_url_classifies_loopback_and_non_loopback_hosts() {
    for loopback in [
        "http://127.0.0.1:8075",
        "http://127.1.2.3:8075",
        "http://localhost:8075",
        "http://LOCALHOST.:8075",
        "http://memory.localhost:8075",
        "http://a.b.localhost.:8075",
        "http://[::1]:8075",
        "http://[::ffff:127.0.0.1]:8075",
    ] {
        assert!(
            is_loopback_memory_url(loopback),
            "expected loopback: {loopback}"
        );
    }
    for remote in [
        "https://orchestrator.example.invalid",
        "http://192.0.2.5:8075",
        "http://notlocalhost:8075",
        "http://.localhost:8075",
        "http://a..localhost:8075",
        "http://memory.localhost..:8075",
        "not-a-url",
        "data:text/plain,health",
    ] {
        assert!(
            !is_loopback_memory_url(remote),
            "expected non-loopback: {remote}"
        );
    }
    assert!(
        memory_probe_client_builder("https://orchestrator.example.invalid", 1000)
            .build()
            .is_ok()
    );
}

#[tokio::test]
async fn memory_panel_refuses_redirects_on_health_probe() {
    let trap = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&trap)
        .await;

    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/health", trap.uri())),
        )
        .expect(1)
        .mount(&origin)
        .await;

    let panel = memory_panel(&origin.uri(), 2_000, true).await;
    assert_eq!(panel["probe"], "WARN");
    assert_eq!(panel["status"], "warn");
    assert_eq!(panel["http_status"], 302);
    origin.verify().await;
    trap.verify().await;
}

#[tokio::test]
async fn memory_panel_enforces_timeout_on_stalled_health_probe() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let _hold = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.expect("accept");
        std::future::pending::<()>().await;
    });

    let panel = tokio::time::timeout(
        Duration::from_secs(3),
        memory_panel(&format!("http://{addr}"), 100, true),
    )
    .await
    .expect("probe must end through its own request timeout");
    assert_eq!(panel["probe"], "WARN");
    assert_eq!(panel["status"], "warn");
    assert!(panel.get("http_status").is_none());
    assert!(panel["error"].as_str().is_some_and(|e| !e.is_empty()));
}

async fn run_memory_proxy_child_checks() {
    let loopback_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&loopback_server)
        .await;
    let loopback_panel = memory_panel(&loopback_server.uri(), 2_000, true).await;
    assert_eq!(loopback_panel["probe"], "PASS", "{loopback_panel}");
    loopback_server.verify().await;

    let remote_panel = memory_panel("http://remote-memory.invalid", 2_000, true).await;
    assert_eq!(remote_panel["probe"], "PASS", "{remote_panel}");
    assert_eq!(remote_panel["http_status"], 200);
    println!("{MEM_PROXY_CHILD_OK}");
}

async fn spawn_remote_memory_proxy() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind proxy");
    let proxy_addr = listener.local_addr().expect("proxy addr");
    let proxy_task = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(Duration::from_secs(8), listener.accept())
            .await
            .expect("proxy accept timeout")
            .expect("proxy accept");
        let mut req = [0_u8; 1024];
        let n = sock.read(&mut req).await.expect("read proxy req");
        let head = String::from_utf8_lossy(&req[..n]);
        assert!(
            head.contains("remote-memory.invalid"),
            "loopback request must not hit proxy: {head}"
        );
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .expect("write proxy reply");
        let _ = sock.shutdown().await;
    });
    (format!("http://{proxy_addr}"), proxy_task)
}

#[tokio::test]
async fn memory_panel_bypasses_proxy_for_loopback_and_uses_proxy_for_remote() {
    if std::env::var_os(MEM_PROXY_CHILD_ENV).is_some() {
        run_memory_proxy_child_checks().await;
        return;
    }

    let (proxy_url, proxy_task) = spawn_remote_memory_proxy().await;
    // nosemgrep: rust.lang.security.current-exe.current-exe
    let exe = std::env::current_exe().expect("test binary");
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args([
        "--exact",
        "tools::integrations_snapshot::probe_tests::memory_panel_bypasses_proxy_for_loopback_and_uses_proxy_for_remote",
        "--nocapture",
        "--color=never",
    ])
    .env(MEM_PROXY_CHILD_ENV, "1")
    .env("HTTP_PROXY", &proxy_url)
    .env("http_proxy", &proxy_url)
    .env("NO_PROXY", "")
    .env("no_proxy", "")
    .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .expect("child timeout")
        .expect("child output");
    proxy_task.await.expect("proxy task");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains(MEM_PROXY_CHILD_OK),
        "child failed: {stdout}\n{stderr}"
    );
}
