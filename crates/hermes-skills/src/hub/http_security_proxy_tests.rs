use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::http::{https_client_builder, loopback_client_builder, HubHttpClients};
use super::http_security_tests::{read_request_and_auth, sample_skill, HUB_TEST_KEY};
use super::*;

const PROXY_CHILD_ENV: &str = "HERMES_SKILLS_HUB_PROXY_TEST_CHILD";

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

#[tokio::test(start_paused = true)]
async fn stalled_dns_respects_monotonic_deadline_without_leaking_host() {
    let budget = Duration::from_millis(120);
    let calls = Arc::new(AtomicUsize::new(0));
    let resolver = Arc::new(StalledResolver {
        calls: Arc::clone(&calls),
    });
    let stalled = HubHttpClients::from_builders(
        https_client_builder(Duration::from_secs(5))
            .no_proxy()
            .dns_resolver(resolver),
        loopback_client_builder(Duration::from_secs(5)),
    );
    let dns_client = SkillsHubClient::with_test_overrides(
        "https://stalled.invalid/api/v1",
        "",
        stalled,
        Some(budget),
    );
    let started = tokio::time::Instant::now();
    let err = dns_client
        .search_skills("q", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Search request failed: request timed out"));
    assert!(!err.contains("stalled.invalid"));
    assert!(calls.load(Ordering::SeqCst) >= 1);
    // Allow for rounding to the next timer tick on the paused clock.
    assert!((budget..=budget + Duration::from_millis(2)).contains(&started.elapsed()));
}

fn spawn_slow_chunk_and_pin_server(
    listener: TcpListener,
    sent: Arc<AtomicUsize>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(8), async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut r1 = BufReader::new(socket);
            let _ = read_request_and_auth(&mut r1).await;
            r1.get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            // Send the first chunk immediately. Only the whole body should exceed the deadline.
            for chunk in b"{\"skills\":[]}".chunks(2) {
                let frame = [
                    format!("{:x}\r\n", chunk.len()).into_bytes(),
                    chunk.to_vec(),
                    b"\r\n".to_vec(),
                ]
                .concat();
                if r1.get_mut().write_all(&frame).await.is_err() {
                    break;
                }
                sent.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let _ = r1.get_mut().write_all(b"0\r\n\r\n").await;
            let (socket2, _) = listener.accept().await.unwrap();
            let mut r2 = BufReader::new(socket2);
            let _ = read_request_and_auth(&mut r2).await;
            r2.get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"skills\":[]}",
                )
                .await
                .unwrap();
        })
        .await
        .unwrap();
    })
}

#[tokio::test]
async fn slow_chunked_body_and_localhost_pinning_obey_contract() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let server = spawn_slow_chunk_and_pin_server(listener, Arc::clone(&sent));

    let calls = Arc::new(AtomicUsize::new(0));
    let counting = Arc::new(CountingResolver {
        calls: Arc::clone(&calls),
    });
    let pinned = HubHttpClients::from_builders(
        https_client_builder(Duration::from_secs(5)),
        loopback_client_builder(Duration::from_secs(5)).dns_resolver(Arc::clone(&counting)),
    );
    let slow = SkillsHubClient::with_test_overrides(
        format!("http://{addr}/api/v1"),
        "",
        pinned.clone(),
        Some(Duration::from_secs(1)),
    );
    let slow_err = slow.search_skills("q", None).await.unwrap_err().to_string();
    assert!(slow_err.contains("Search request failed: request timed out"));
    assert!(
        sent.load(Ordering::SeqCst) > 0,
        "deadline expired before the first body chunk"
    );

    let local = SkillsHubClient::with_test_overrides(
        format!("http://localhost:{}/api/v1", addr.port()),
        "",
        pinned,
        Some(Duration::from_secs(2)),
    );
    assert!(local.search_skills("q", None).await.unwrap().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let _ = counting.resolve("probe.invalid".parse().unwrap()).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.await.unwrap();
}

fn spawn_proxy_child_target(listener: TcpListener) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(8), async {
            for reply in [
                "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"skills\":[]}",
                "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"skills\":[]}",
                "HTTP/1.1 201 Created\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"id\":\"ok-1\"}",
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let _ = read_request_and_auth(&mut reader).await;
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                drop(socket);
            }
        })
        .await
        .unwrap();
    })
}

fn spawn_proxy_trap(proxy: TcpListener, hits: Arc<AtomicUsize>) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(12), async {
            let (socket, _) = proxy.accept().await.unwrap();
            hits.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(socket);
            let (line, _) = read_request_and_auth(&mut reader).await;
            reader
                .get_mut()
                .write_all(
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

async fn run_proxy_child_assertions() {
    let proxy_addr = std::env::var(PROXY_CHILD_ENV).unwrap();
    let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let target_task = spawn_proxy_child_target(target);
    let port = target_addr.port();

    for base in [
        format!("http://{target_addr}/api/v1"),
        format!("http://localhost:{port}/api/v1"),
    ] {
        let client = SkillsHubClient::with_base_url(base, "");
        assert!(client.search_skills("q", None).await.unwrap().is_empty());
    }
    let up =
        SkillsHubClient::with_base_url(format!("http://localhost:{port}/api/v1"), HUB_TEST_KEY);
    assert_eq!(up.upload_skill(&sample_skill()).await.unwrap(), "ok-1");

    for loopback_https in [
        format!("https://{target_addr}/api/v1"),
        format!("https://localhost:{port}/api/v1"),
    ] {
        let client = SkillsHubClient::with_base_url(loopback_https, "");
        let err = client
            .search_skills("q", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Search request failed:"));
    }

    let remote = SkillsHubClient::with_base_url("https://hub.invalid/api/v1", "");
    let err = remote
        .search_skills("q", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Search request failed:"));
    assert!(!err.contains("hub.invalid") && !err.contains(&proxy_addr));
    target_task.await.unwrap();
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
    let proxy_url = format!("http://{proxy_addr}");

    let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
    let mut cmd = tokio::process::Command::new(exe);
    cmd.env_clear()
        .env(PROXY_CHILD_ENV, proxy_addr.to_string())
        .env("HTTP_PROXY", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("NO_PROXY", "")
        .envs(Some("SystemRoot").zip(std::env::var_os("SystemRoot")))
        .envs(Some("LLVM_PROFILE_FILE").zip(std::env::var_os("LLVM_PROFILE_FILE")))
        .kill_on_drop(true)
        .args([
            "--exact",
            "hub::http_security_proxy_tests::isolated_subprocess_verifies_loopback_no_proxy_and_non_loopback_https_proxy",
            "--color",
            "never",
        ]);
    let output = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let ok = output.status.success() && stdout.contains("1 passed; 0 failed");
    assert!(ok, "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        proxy_task.await.unwrap(),
        "CONNECT hub.invalid:443 HTTP/1.1"
    );
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
}
