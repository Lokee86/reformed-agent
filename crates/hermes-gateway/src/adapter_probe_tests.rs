use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{
    build_no_redirect_probe_client, is_loopback_probe_url, AdapterProxyConfig, BasePlatformAdapter,
    DEFAULT_PROBE_CONNECT_TIMEOUT, DEFAULT_PROBE_REQUEST_TIMEOUT,
};

const PROXY_CHILD_ENV: &str = "HERMES_ADAPTER_PROBE_PROXY_CHILD";
const PROXY_CHILD_OK: &str = "ADAPTER_PROBE_PROXY_OK";

#[test]
fn is_loopback_probe_url_classifies_loopback_and_remote_hosts() {
    for loopback in [
        "http://127.0.0.1:8080/health",
        "http://127.42.0.1/health",
        "http://localhost:8080/health",
        "http://LOCALHOST./health",
        "http://sub.localhost:8080/health",
        "http://a.b.localhost./health",
        "http://[::1]:8080/health",
        "http://[::ffff:127.0.0.1]:8080/health",
    ] {
        assert!(
            is_loopback_probe_url(loopback),
            "expected loopback: {loopback}"
        );
    }
    for remote in [
        "https://example.invalid/health",
        "http://192.0.2.10/health",
        "http://notlocalhost/health",
        "http://.localhost/health",
        "http://a..localhost/health",
        "http://sub.localhost../health",
        "not-a-valid-url",
        "data:text/plain,hello",
    ] {
        assert!(
            !is_loopback_probe_url(remote),
            "expected non-loopback: {remote}"
        );
    }
    assert_eq!(DEFAULT_PROBE_CONNECT_TIMEOUT, Duration::from_secs(5));
    assert_eq!(DEFAULT_PROBE_REQUEST_TIMEOUT, Duration::from_secs(15));
    assert!(build_no_redirect_probe_client(
        "https://example.invalid/health",
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
    .is_ok());
}

#[tokio::test]
async fn build_no_redirect_client_blocks_credentialed_redirects_and_bad_proxies() {
    let trap = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&trap)
        .await;

    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .and(header("authorization", "Bearer fixture-probe-value"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/steal", trap.uri())),
        )
        .expect(1)
        .mount(&origin)
        .await;

    let adapter = BasePlatformAdapter::new("fixture-probe-value");
    let client = adapter
        .build_no_redirect_client()
        .expect("build no-redirect client");
    let resp = client
        .get(format!("{}/health", origin.uri()))
        .header("authorization", "Bearer fixture-probe-value")
        .send()
        .await
        .expect("redirect response");
    assert_eq!(resp.status().as_u16(), 302);
    origin.verify().await;
    trap.verify().await;

    let bad = BasePlatformAdapter::new("tok").with_proxy(AdapterProxyConfig {
        http_proxy: Some("http://[::1".into()),
        socks_proxy: None,
    });
    assert!(bad.build_no_redirect_client().is_err());
}

#[tokio::test]
async fn build_no_redirect_client_with_timeouts_aborts_stalled_probe() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let _hold = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.expect("accept");
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let adapter = BasePlatformAdapter::new("fixture-probe-value");
    let client = adapter
        .build_no_redirect_client_with_timeouts(Duration::from_secs(1), Duration::from_millis(80))
        .expect("build client");
    let err = client
        .get(format!("http://{addr}/health"))
        .send()
        .await
        .expect_err("stalled probe should time out");
    assert!(err.is_timeout(), "expected timeout error, got {err}");
}

async fn spawn_one_shot_http_proxy(reply: &'static [u8]) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind proxy");
    let addr = listener.local_addr().expect("proxy addr");
    let task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept proxy");
        let mut req = [0_u8; 1024];
        let _ = sock.read(&mut req).await;
        let _ = sock.write_all(reply).await;
        let _ = sock.shutdown().await;
    });
    (format!("http://{addr}"), task)
}

#[tokio::test]
async fn build_probe_client_for_url_bypasses_proxy_on_loopback() {
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ping"))
        .respond_with(ResponseTemplate::new(200).set_body_string("direct-loopback"))
        .expect(1)
        .mount(&origin)
        .await;

    let loopback_adapter = BasePlatformAdapter::new("tok").with_proxy(AdapterProxyConfig {
        http_proxy: Some("http://[::1".into()),
        socks_proxy: None,
    });
    let loopback_url = format!("{}/ping", origin.uri());
    let direct_client = loopback_adapter
        .build_probe_client_for_url(
            &loopback_url,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .expect("loopback probe client");
    let body = direct_client
        .get(&loopback_url)
        .send()
        .await
        .expect("loopback send")
        .text()
        .await
        .expect("loopback body");
    assert_eq!(body, "direct-loopback");
    origin.verify().await;
}

#[tokio::test]
async fn build_probe_client_for_url_keeps_proxy_and_blocks_redirects_remotely() {
    let (proxy_url, proxy_task) = spawn_one_shot_http_proxy(
        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    let remote_adapter = BasePlatformAdapter::new("tok").with_proxy(AdapterProxyConfig {
        http_proxy: Some(proxy_url),
        socks_proxy: None,
    });
    let remote_url = "http://remote-probe-check.invalid/health";
    let remote_client = remote_adapter
        .build_probe_client_for_url(remote_url, Duration::from_secs(2), Duration::from_secs(2))
        .expect("remote probe client");
    let resp = remote_client
        .get(remote_url)
        .send()
        .await
        .expect("proxied remote probe");
    assert_eq!(resp.status().as_u16(), 302);
    proxy_task.await.expect("proxy task");
}

async fn run_adapter_proxy_child_probe() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_string("loopback-ok"))
        .expect(1)
        .mount(&server)
        .await;
    let url = format!("{}/health", server.uri());
    let client =
        build_no_redirect_probe_client(&url, Duration::from_secs(2), Duration::from_secs(2))
            .expect("client");
    let text = client
        .get(&url)
        .send()
        .await
        .expect("send")
        .text()
        .await
        .expect("body");
    assert_eq!(text, "loopback-ok");
    server.verify().await;
    println!("{PROXY_CHILD_OK}");
}

#[tokio::test]
async fn build_no_redirect_probe_client_bypasses_ambient_proxy_for_loopback() {
    if std::env::var_os(PROXY_CHILD_ENV).is_some() {
        run_adapter_proxy_child_probe().await;
        return;
    }

    let dead = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let dead_proxy = format!(
        "http://127.0.0.1:{}",
        dead.local_addr().expect("addr").port()
    );
    drop(dead);

    // nosemgrep: rust.lang.security.current-exe.current-exe
    let exe = std::env::current_exe().expect("test binary");
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args([
        "--exact",
        "adapter::probe_tests::build_no_redirect_probe_client_bypasses_ambient_proxy_for_loopback",
        "--nocapture",
        "--color=never",
    ])
    .env(PROXY_CHILD_ENV, "1")
    .env("HTTP_PROXY", &dead_proxy)
    .env("http_proxy", &dead_proxy)
    .env("NO_PROXY", "")
    .env("no_proxy", "")
    .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .expect("child timeout")
        .expect("child output");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains(PROXY_CHILD_OK),
        "child failed: {stdout}\n{stderr}"
    );
}
