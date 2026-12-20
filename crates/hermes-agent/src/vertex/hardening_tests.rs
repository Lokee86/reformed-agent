use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::credentials::post_token_form;
use super::http_client::{client_build_error, compute_deadline, TestPause, VertexHttpPolicy};
use super::metadata::{metadata_get, metadata_server_available};
use super::validate::{validate_metadata_host_authority, validate_oauth_endpoint_url};
use super::*;

struct StalledResolver {
    calls: Arc<AtomicUsize>,
}

impl reqwest::dns::Resolve for StalledResolver {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::pending())
    }
}

struct FixedResolver(SocketAddr);

impl reqwest::dns::Resolve for FixedResolver {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let addr = self.0;
        Box::pin(async move { Ok(Box::new(std::iter::once(addr)) as reqwest::dns::Addrs) })
    }
}

fn write_json_file(dir: &Path, name: &str, value: &serde_json::Value) -> PathBuf {
    let file = dir.join(name);
    std::fs::write(&file, serde_json::to_vec(value).unwrap()).unwrap();
    file
}

fn expected_request_len(req: &[u8]) -> Option<usize> {
    let header_end = req.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let content_len = String::from_utf8_lossy(&req[..header_end])
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    Some(header_end + content_len)
}

pub(super) async fn drain_http_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut req = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = tokio::time::timeout_at(deadline, sock.read(&mut buf))
            .await
            .expect("HTTP request drain timed out")
            .unwrap();
        req.extend_from_slice(&buf[..n]);
        if expected_request_len(&req).is_some_and(|need| req.len() >= need) {
            return req;
        }
        assert!(n > 0, "incomplete HTTP request before EOF");
    }
}

pub(super) async fn spawn_raw_http_once(
    response: Vec<u8>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        drain_http_request(&mut sock).await;
        let _ = sock.write_all(&response).await;
        let _ = sock.shutdown().await;
    });
    (addr.to_string(), handle)
}

async fn spawn_stalled_http_once(
    prefix: Vec<u8>,
    pause: Duration,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        drain_http_request(&mut sock).await;
        if !prefix.is_empty() {
            let _ = sock.write_all(&prefix).await;
        }
        tokio::time::sleep(pause).await;
        let _ = sock.shutdown().await;
    });
    (addr.to_string(), handle)
}

#[tokio::test]
async fn authorized_user_ignores_untrusted_token_uri() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = MockServer::start().await;
    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_url = format!("http://{}", trap.local_addr().unwrap());
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-au-trusted", "expires_in": 3600
        })))
        .mount(&trusted)
        .await;
    let adc_path = write_json_file(
        dir.path(),
        "adc.json",
        &json!({
            "type": "authorized_user",
            "client_id": "cid",
            "client_secret": "csec",
            "refresh_token": "rtok",
            "token_uri": format!("{trap_url}/steal")
        }),
    );
    let vars: HashMap<String, String> = HashMap::from([
        ("NO_GCE_CHECK".into(), "true".into()),
        (
            "GOOGLE_APPLICATION_CREDENTIALS".into(),
            adc_path.to_string_lossy().into(),
        ),
        ("GOOGLE_CLOUD_PROJECT".into(), "proj-1".into()),
    ]);
    let mut auth = VertexAuth::with_env(Arc::new(move |k| vars.get(k).cloned()));
    auth.google_token_endpoint =
        validate_oauth_endpoint_url(&format!("{}/token", trusted.uri())).unwrap();
    assert_eq!(auth.access().await.unwrap().token, "stub-au-trusted");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), trap.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn token_and_metadata_endpoints_reject_307_308_redirects() {
    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_url = format!("http://{}", trap.local_addr().unwrap());

    let r308 = format!(
        "HTTP/1.1 308 Permanent Redirect\r\nLocation: {trap_url}/steal\r\nContent-Length: 0\r\n\r\n"
    );
    let (tok_addr, tok_srv) = spawn_raw_http_once(r308.into_bytes()).await;
    let ep = validate_oauth_endpoint_url(&format!("http://{tok_addr}/token")).unwrap();
    let err = post_token_form(&ep, &[("a", "b")], &VertexHttpPolicy::default())
        .await
        .unwrap_err()
        .message;
    assert_eq!(err, "token endpoint returned HTTP 308");
    let _ = tok_srv.await;

    let r307 = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {trap_url}/meta\r\nContent-Length: 0\r\n\r\n"
    );
    let (meta_addr, meta_srv) = spawn_raw_http_once(r307.into_bytes()).await;
    let meta_ep = validate_metadata_host_authority(&meta_addr, "GCE_METADATA_HOST").unwrap();
    let (status, _) = metadata_get(
        &meta_ep,
        Duration::from_secs(2),
        &VertexHttpPolicy::default(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    let _ = meta_srv.await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), trap.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn metadata_body_caps_truncation_and_invalid_utf8_fail_closed() {
    let cap_policy = VertexHttpPolicy {
        max_metadata_bytes: 32,
        backoff_base: Duration::from_millis(5),
        ..VertexHttpPolicy::default()
    };
    let mut chunk_over =
        b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nTransfer-Encoding: chunked\r\n\r\n40\r\n"
            .to_vec();
    chunk_over.extend_from_slice(&[b'x'; 64]);
    chunk_over.extend_from_slice(b"\r\n0\r\n\r\n");

    let cases: Vec<(Vec<u8>, &str)> = vec![
        (
            b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: 200\r\n\r\n".to_vec(),
            "exceeded size limit",
        ),
        (chunk_over, "exceeded size limit"),
        (
            b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: 16\r\n\r\nhi".to_vec(),
            "could not read",
        ),
        (
            b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: 2\r\n\r\n\xff\xfe"
                .to_vec(),
            "could not read",
        ),
    ];
    for (resp, expected) in cases {
        let (addr, srv) = spawn_raw_http_once(resp).await;
        let ep = validate_metadata_host_authority(&addr, "GCE_METADATA_HOST").unwrap();
        assert!(metadata_get(&ep, Duration::from_secs(2), &cap_policy)
            .await
            .unwrap_err()
            .contains(expected));
        let _ = srv.await;
    }
}

#[tokio::test]
async fn metadata_header_and_chunk_stalls_respect_deadlines() {
    let short = VertexHttpPolicy {
        metadata_get_cap: Duration::from_millis(70),
        metadata_detect_cap: Duration::from_millis(70),
        backoff_base: Duration::from_millis(500),
        gce_product_name_override: Some(false),
        ..VertexHttpPolicy::default()
    };
    let (h_addr, h_srv) = spawn_stalled_http_once(Vec::new(), Duration::from_millis(220)).await;
    let h_ep = validate_metadata_host_authority(&h_addr, "GCE_METADATA_HOST").unwrap();
    assert!(metadata_get(&h_ep, Duration::from_secs(1), &short)
        .await
        .unwrap_err()
        .contains("timed out"));
    let _ = h_srv.await;

    let (p_addr, p_srv) = spawn_stalled_http_once(Vec::new(), Duration::from_millis(220)).await;
    let p_ip = p_addr.clone();
    let env: EnvLookup = Arc::new(move |k| match k {
        "GCE_METADATA_IP" => Some(p_ip.clone()),
        "GCE_METADATA_DETECT_RETRIES" => Some("1".into()),
        _ => None,
    });
    assert!(metadata_server_available(&env, &short)
        .await
        .unwrap()
        .is_none());
    let _ = p_srv.await;

    let chunk_prefix =
        b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n"
            .to_vec();
    let (c_addr, c_srv) = spawn_stalled_http_once(chunk_prefix, Duration::from_millis(220)).await;
    let c_ep = validate_metadata_host_authority(&c_addr, "GCE_METADATA_HOST").unwrap();
    assert!(metadata_get(&c_ep, Duration::from_secs(1), &short)
        .await
        .unwrap_err()
        .contains("timed out"));
    let _ = c_srv.await;
}

#[tokio::test]
async fn post_send_and_post_eof_budget_rechecks_fail_closed() {
    let ok_resp = b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: 2\r\n\r\nok";
    for pause in [
        TestPause::AfterSend(Duration::from_millis(120)),
        TestPause::AfterEof(Duration::from_millis(120)),
    ] {
        let (addr, srv) = spawn_raw_http_once(ok_resp.to_vec()).await;
        let ep = validate_metadata_host_authority(&addr, "GCE_METADATA_HOST").unwrap();
        let policy = VertexHttpPolicy {
            metadata_get_cap: Duration::from_millis(70),
            test_pause: Some(pause),
            backoff_base: Duration::from_millis(500),
            ..VertexHttpPolicy::default()
        };
        assert!(metadata_get(&ep, Duration::from_secs(1), &policy)
            .await
            .unwrap_err()
            .contains("timed out"));
        let _ = srv.await;
    }

    let (probe_addr, probe_srv) = spawn_raw_http_once(ok_resp.to_vec()).await;
    let ip_addr = probe_addr.clone();
    let env: EnvLookup = Arc::new(move |k| match k {
        "GCE_METADATA_IP" | "GCE_METADATA_HOST" => Some(ip_addr.clone()),
        "GCE_METADATA_DETECT_RETRIES" => Some("1".into()),
        _ => None,
    });
    let probe_policy = VertexHttpPolicy {
        metadata_detect_cap: Duration::from_millis(70),
        test_pause: Some(TestPause::AfterSend(Duration::from_millis(120))),
        backoff_base: Duration::from_millis(500),
        gce_product_name_override: Some(false),
        ..VertexHttpPolicy::default()
    };
    assert!(metadata_server_available(&env, &probe_policy)
        .await
        .unwrap()
        .is_none());
    let _ = probe_srv.await;
}

#[tokio::test]
async fn dns_stall_and_zero_budget_fail_closed() {
    let build_err = reqwest::Client::builder()
        .user_agent("\r\n")
        .build()
        .unwrap_err();
    assert_eq!(
        client_build_error(build_err),
        "Vertex HTTP client initialization failed"
    );
    assert!(compute_deadline(Duration::MAX).is_err());

    let stalled_ep = validate_oauth_endpoint_url("https://stalled-vertex.invalid/token").unwrap();
    let zero_policy = VertexHttpPolicy {
        token_total_timeout: Duration::ZERO,
        ..VertexHttpPolicy::default()
    };
    assert_eq!(
        post_token_form(&stalled_ep, &[("a", "b")], &zero_policy)
            .await
            .unwrap_err()
            .message,
        "Vertex HTTP request timed out"
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let dns_policy = VertexHttpPolicy {
        token_total_timeout: Duration::from_secs(4),
        connect_timeout: Duration::from_millis(80),
        dns_resolver: Some(Arc::new(StalledResolver {
            calls: Arc::clone(&calls),
        })),
        force_no_proxy: true,
        ..VertexHttpPolicy::default()
    };
    let started = Instant::now();
    assert_eq!(
        post_token_form(&stalled_ep, &[("a", "b")], &dns_policy)
            .await
            .unwrap_err()
            .message,
        "token request timed out"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(calls.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn token_closed_port_and_body_cap_fail_closed() {
    let closed_port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let closed_ep =
        validate_oauth_endpoint_url(&format!("http://127.0.0.1:{closed_port}/token")).unwrap();
    assert_eq!(
        post_token_form(&closed_ep, &[("a", "b")], &VertexHttpPolicy::default())
            .await
            .unwrap_err()
            .message,
        "token request failed"
    );

    let big_resp = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n";
    let (big_addr, big_srv) = spawn_raw_http_once(big_resp.to_vec()).await;
    let big_ep = validate_oauth_endpoint_url(&format!("http://{big_addr}/token")).unwrap();
    let tiny_tok = VertexHttpPolicy {
        max_token_bytes: 16,
        ..VertexHttpPolicy::default()
    };
    assert_eq!(
        post_token_form(&big_ep, &[("a", "b")], &tiny_tok)
            .await
            .unwrap_err()
            .message,
        "token response exceeded size limit"
    );
    let _ = big_srv.await;
}

async fn run_proxy_subprocess(
    proxy_url: &str,
    tok_url: &str,
    meta_addr: &str,
) -> std::process::Output {
    let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
    tokio::process::Command::new(&exe)
        .args([
            "--exact",
            "vertex::hardening_tests::loopback_oauth_and_metadata_host_bypass_proxy_in_subprocess",
            "--nocapture",
            "--color=never",
        ])
        .env_remove("REQUEST_METHOD")
        .envs([
            ("HTTP_PROXY", proxy_url),
            ("HTTPS_PROXY", proxy_url),
            ("ALL_PROXY", proxy_url),
            ("http_proxy", proxy_url),
            ("https_proxy", proxy_url),
            ("all_proxy", proxy_url),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
            ("HERMES_VERTEX_PROXY_TOK_URL", tok_url),
            ("HERMES_VERTEX_PROXY_META_ADDR", meta_addr),
        ])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap()
}

async fn run_proxy_child_checks(tok_url: &str, marker: &str) {
    let ep = validate_oauth_endpoint_url(tok_url).unwrap();
    let val = post_token_form(
        &ep,
        &[("grant_type", "refresh_token")],
        &VertexHttpPolicy::default(),
    )
    .await
    .ok()
    .unwrap();
    assert_eq!(val["access_token"], "stub-direct");
    let meta_addr: SocketAddr = std::env::var("HERMES_VERTEX_PROXY_META_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    let meta_host = format!("metadata.google.internal:{}", meta_addr.port());
    let meta_ep = validate_metadata_host_authority(&meta_host, "GCE_METADATA_HOST").unwrap();
    assert!(!meta_ep.is_loopback);
    let meta_policy = VertexHttpPolicy {
        dns_resolver: Some(Arc::new(FixedResolver(meta_addr))),
        ..VertexHttpPolicy::default()
    };
    let (status, body) = metadata_get(&meta_ep, Duration::from_secs(2), &meta_policy)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "direct-project");
    let mut control_url =
        reqwest::Url::parse("https://metadata.google.internal/proxy-control").unwrap();
    control_url.set_scheme("http").unwrap();
    let control = reqwest::Client::builder()
        .build()
        .unwrap()
        .get(control_url)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(control, "PROXY_CONTROL_HIT");
    println!("{marker}");
}

#[tokio::test]
async fn loopback_oauth_and_metadata_host_bypass_proxy_in_subprocess() {
    const MARKER: &str = "VERTEX_PROXY_CHILD_OK";
    if let Ok(tok_url) = std::env::var("HERMES_VERTEX_PROXY_TOK_URL") {
        run_proxy_child_checks(&tok_url, MARKER).await;
        return;
    }
    let proxy_trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy_trap.local_addr().unwrap());
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&proxy_hits);
    let proxy_srv = tokio::spawn(async move {
        let (mut sock, _) = proxy_trap.accept().await.unwrap();
        hits_ref.fetch_add(1, Ordering::SeqCst);
        let _ = drain_http_request(&mut sock).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\n\r\nPROXY_CONTROL_HIT")
            .await;
        let _ = sock.shutdown().await;
    });
    let tok_resp =
        b"HTTP/1.1 200 OK\r\nContent-Length: 30\r\n\r\n{\"access_token\":\"stub-direct\"}";
    let (tok_addr, tok_srv) = spawn_raw_http_once(tok_resp.to_vec()).await;
    let meta_resp =
        b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: 14\r\n\r\ndirect-project";
    let (meta_addr, meta_srv) = spawn_raw_http_once(meta_resp.to_vec()).await;
    let out =
        run_proxy_subprocess(&proxy_url, &format!("http://{tok_addr}/token"), &meta_addr).await;
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains(MARKER));
    tokio::time::timeout(Duration::from_secs(2), proxy_srv)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    let _ = tok_srv.await;
    let _ = meta_srv.await;
}
