use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use jsonwebtoken::AlgorithmFamily;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::http::{
    fetch_jwks_with_limits, https_client_builder, loopback_client_builder, read_bounded_body,
    remaining_budget, send_under_deadline, ChronosHttpClients, JWKS_MAX_BYTES,
};
use super::http_security::CALLBACK;
use super::http_security_edge::{consume_request_headers, provider_with_clients, sample_jwks_json};
use super::*;

const PROXY_CHILD_ENV: &str = "HERMES_CHRONOS_PROXY_TEST_CHILD";
const PROXY_FIXTURE_TOKEN: &str = "chronos-proxy-fixture-token";

struct StalledResolver {
    calls: Arc<AtomicUsize>,
}

impl Resolve for StalledResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::pending())
    }
}

struct CountingResolver {
    calls: Arc<AtomicUsize>,
}

impl Resolve for CountingResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let addrs: Addrs = Box::new(std::iter::empty());
            Ok(addrs)
        })
    }
}

fn spawn_transport_fixture_server(
    listener: TcpListener,
    done_rx: oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = consume_request_headers(&mut s1).await;
            s1.write_all(b"NOTHTTP\r\n\r\n").await.unwrap();
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = consume_request_headers(&mut s2).await;
            let _ = done_rx.await;
            let (mut s3, _) = listener.accept().await.unwrap();
            let _ = consume_request_headers(&mut s3).await;
            s3.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
        })
        .await
        .unwrap();
    })
}

async fn assert_expired_deadlines_fail(addr: std::net::SocketAddr) {
    let expired = Instant::now();
    assert!(remaining_budget(expired, "Chronos list failed").is_err());
    let raw = loopback_client_builder(Duration::from_secs(1))
        .build()
        .unwrap();
    let req = raw.get(format!("http://{addr}/ok"));
    assert!(send_under_deadline(req, expired, "Chronos list failed")
        .await
        .is_err());
    let resp = raw.get(format!("http://{addr}/ok")).send().await.unwrap();
    assert!(
        read_bounded_body(resp, 64, Instant::now(), "Chronos list failed")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn refused_port_classifies_as_connection_failed() {
    let dead = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let dead_addr = dead.local_addr().unwrap();
    drop(dead);
    let err = decoding_key_for_token(&Some("k1".into()), &format!("http://{dead_addr}/jwks"))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "Scheduler error: Chronos JWKS fetch failed: connection failed"
    );
}

#[tokio::test]
async fn transport_errors_and_client_timeouts_classify_cleanly() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let server = spawn_transport_fixture_server(listener, done_rx);

    let clients = ChronosHttpClients::new(Duration::from_secs(2)).unwrap();
    let provider = provider_with_clients(format!("http://{addr}"), clients, Duration::from_secs(2));
    assert_eq!(
        provider.list_armed().await.unwrap_err().to_string(),
        "Scheduler error: Chronos list failed: transport error"
    );

    let short = ChronosHttpClients::from_builders(
        https_client_builder(Duration::from_secs(1)),
        loopback_client_builder(Duration::from_secs(1)).timeout(Duration::from_millis(40)),
    );
    let timed = fetch_jwks_with_limits(
        &format!("http://{addr}/jwks"),
        &short,
        Duration::from_secs(5),
        JWKS_MAX_BYTES,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        timed,
        "Scheduler error: Chronos JWKS fetch failed: request timed out"
    );
    let _ = done_tx.send(());

    assert_expired_deadlines_fail(addr).await;
    server.await.unwrap();
}

#[tokio::test]
async fn stalled_dns_respects_monotonic_deadline_without_leaking_host() {
    let calls = Arc::new(AtomicUsize::new(0));
    let resolver = Arc::new(StalledResolver {
        calls: Arc::clone(&calls),
    });
    let stalled = ChronosHttpClients::from_builders(
        https_client_builder(Duration::from_secs(5))
            .no_proxy()
            .dns_resolver(resolver),
        loopback_client_builder(Duration::from_secs(5)),
    );
    let jwks_err = fetch_jwks_with_limits(
        "https://stalled.invalid/jwks",
        &stalled,
        Duration::from_millis(120),
        JWKS_MAX_BYTES,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        jwks_err,
        "Scheduler error: Chronos JWKS fetch failed: request timed out"
    );
    assert!(!jwks_err.contains("stalled.invalid"));
    assert!(calls.load(Ordering::SeqCst) >= 1);

    let provider = provider_with_clients(
        "https://stalled.invalid".into(),
        stalled.unwrap(),
        Duration::from_millis(120),
    );
    assert_eq!(
        provider.list_armed().await.unwrap_err().to_string(),
        "Scheduler error: Chronos list failed: request timed out"
    );
    assert!(calls.load(Ordering::SeqCst) >= 2);
}

fn spawn_slow_chunk_and_pin_server(listener: TcpListener) -> tokio::task::JoinHandle<()> {
    let jwks = sample_jwks_json();
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = consume_request_headers(&mut s1).await;
            let hdr = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            s1.write_all(hdr.as_bytes()).await.unwrap();
            for chunk in jwks.as_bytes().chunks(24) {
                tokio::time::sleep(Duration::from_millis(45)).await;
                let frame = [
                    format!("{:x}\r\n", chunk.len()).into_bytes(),
                    chunk.to_vec(),
                    b"\r\n".to_vec(),
                ]
                .concat();
                let _ = s1.write_all(&frame).await;
            }
            let _ = s1.write_all(b"0\r\n\r\n").await;
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = consume_request_headers(&mut s2).await;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{jwks}",
                jwks.len()
            );
            s2.write_all(reply.as_bytes()).await.unwrap();
        })
        .await
        .unwrap();
    })
}

#[tokio::test]
async fn slow_chunked_body_and_localhost_pinning_obey_contract() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = spawn_slow_chunk_and_pin_server(listener);

    let calls = Arc::new(AtomicUsize::new(0));
    let counting = Arc::new(CountingResolver {
        calls: Arc::clone(&calls),
    });
    let clients = ChronosHttpClients::from_builders(
        https_client_builder(Duration::from_secs(2)),
        loopback_client_builder(Duration::from_secs(2)).dns_resolver(Arc::clone(&counting)),
    );
    let slow_err = fetch_jwks_with_limits(
        &format!("http://{addr}/slow"),
        &clients,
        Duration::from_millis(140),
        JWKS_MAX_BYTES,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        slow_err,
        "Scheduler error: Chronos JWKS fetch failed: request timed out"
    );

    let set = fetch_jwks_with_limits(
        &format!("http://localhost:{}/jwks", addr.port()),
        &clients,
        Duration::from_secs(2),
        JWKS_MAX_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(set.keys.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let _ = counting.resolve("probe.invalid".parse().unwrap()).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.await.unwrap();
}

fn spawn_proxy_child_target(listener: TcpListener) -> tokio::task::JoinHandle<()> {
    let jwks = sample_jwks_json();
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(6), async {
            for reply in [
                "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"armed\":[]}"
                    .to_string(),
                "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"armed\":[]}"
                    .to_string(),
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{jwks}",
                    jwks.len()
                ),
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{jwks}",
                    jwks.len()
                ),
            ] {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = consume_request_headers(&mut s).await;
                s.write_all(reply.as_bytes()).await.unwrap();
            }
            for _ in 0..2 {
                let (s, _) = listener.accept().await.unwrap();
                drop(s);
            }
        })
        .await
        .unwrap();
    })
}

fn spawn_proxy_trap(proxy: TcpListener, hits: Arc<AtomicUsize>) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(12), async {
            let (mut s, _) = proxy.accept().await.unwrap();
            hits.fetch_add(1, Ordering::SeqCst);
            let line = consume_request_headers(&mut s).await;
            s.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            line
        })
        .await
        .unwrap()
    })
}

async fn assert_loopback_bypasses_proxy(target_addr: std::net::SocketAddr) {
    let port = target_addr.port();
    for portal in [
        format!("http://{target_addr}"),
        format!("http://localhost:{port}"),
    ] {
        let provider = ChronosNasCronProvider::new(ChronosConfig {
            provider: "chronos".into(),
            portal_url: portal,
            callback_url: CALLBACK.into(),
            request_timeout_seconds: 2,
            ..ChronosConfig::default()
        });
        assert!(provider.list_armed().await.unwrap().is_empty());
    }
    for jwks_url in [
        format!("http://{target_addr}/jwks"),
        format!("http://localhost:{port}/jwks"),
    ] {
        let key = decoding_key_for_token(&Some("k1".into()), &jwks_url)
            .await
            .unwrap();
        assert_eq!(key.family(), AlgorithmFamily::Ed);
    }
    for loopback_https in [
        format!("https://{target_addr}/jwks"),
        format!("https://localhost:{port}/jwks"),
    ] {
        let err = decoding_key_for_token(&Some("k1".into()), &loopback_https)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Chronos JWKS fetch failed:"));
    }
}

async fn run_proxy_child_assertions() {
    let proxy_addr = std::env::var(PROXY_CHILD_ENV).unwrap();
    let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let target_task = spawn_proxy_child_target(target);

    assert_loopback_bypasses_proxy(target_addr).await;

    let err = decoding_key_for_token(&Some("k1".into()), "https://portal.invalid/jwks")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Chronos JWKS fetch failed:"));
    assert!(!err.contains("portal.invalid"));
    assert!(!err.contains(&proxy_addr));
    target_task.await.unwrap();
}

fn build_proxy_child_command(
    home: &std::path::Path,
    proxy_addr: std::net::SocketAddr,
) -> tokio::process::Command {
    let managed = home.join("managed");
    std::fs::create_dir(&managed).unwrap();
    std::fs::write(
        home.join("auth.json"),
        json!({"providers": {"nous": {"access_token": PROXY_FIXTURE_TOKEN}}}).to_string(),
    )
    .unwrap();
    let proxy_url = format!("http://{proxy_addr}");
    let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
    let mut cmd = tokio::process::Command::new(exe);
    cmd.env_clear()
        .env(PROXY_CHILD_ENV, proxy_addr.to_string())
        .env("HTTP_PROXY", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("NO_PROXY", "")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("HERMES_HOME", home)
        .env("HERMES_MANAGED_DIR", managed)
        .envs(Some("SystemRoot").zip(std::env::var_os("SystemRoot")))
        .envs(Some("LLVM_PROFILE_FILE").zip(std::env::var_os("LLVM_PROFILE_FILE")))
        .kill_on_drop(true)
        .args([
            "--exact",
            "chronos::http_security_transport::isolated_subprocess_verifies_loopback_no_proxy_and_non_loopback_https_proxy",
            "--color",
            "never",
        ]);
    cmd
}

#[tokio::test]
async fn isolated_subprocess_verifies_loopback_no_proxy_and_non_loopback_https_proxy() {
    if std::env::var_os(PROXY_CHILD_ENV).is_some() {
        run_proxy_child_assertions().await;
        return;
    }
    let proxy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_task = spawn_proxy_trap(proxy, Arc::clone(&proxy_hits));

    let home = tempfile::tempdir().unwrap();
    let mut cmd = build_proxy_child_command(home.path(), proxy_addr);
    let output = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let ok = output.status.success() && stdout.contains("1 passed; 0 failed");
    assert!(ok, "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        proxy_task.await.unwrap(),
        "CONNECT portal.invalid:443 HTTP/1.1"
    );
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
}
