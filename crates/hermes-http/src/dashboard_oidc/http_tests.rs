use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::http_client::{client_build_error, compute_deadline, OidcHttpPolicy};
use super::validate::validate_endpoint_url;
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

pub(super) async fn drain_http_request(sock: &mut tokio::net::TcpStream) {
    let mut req = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        let n = sock.read(&mut buf).await.unwrap();
        req.extend_from_slice(&buf[..n]);
        if n == 0 || expected_request_len(&req).is_some_and(|need| req.len() >= need) {
            break;
        }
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
    (format!("http://{addr}"), handle)
}

pub(super) fn make_oidc_config(
    issuer: String,
    allowed_origins: HashSet<String>,
) -> DashboardOidcConfig {
    DashboardOidcConfig {
        issuer,
        client_id: "dash-client".to_string(),
        client_secret: Some("oidc-client-secret-canary".to_string()),
        redirect_uri: "http://127.0.0.1:8787/auth/oidc/callback".to_string(),
        scopes: vec!["openid".to_string(), "email".to_string()],
        allowed_emails: HashSet::new(),
        allowed_domains: HashSet::new(),
        allowed_endpoint_origins: allowed_origins,
        session_ttl_seconds: 300,
        authorization_endpoint: None,
        token_endpoint: None,
        jwks_uri: None,
        cookie_secure: false,
        session_secret: b"0123456789abcdef-test-secret".to_vec(),
    }
}

#[tokio::test]
async fn discovery_token_and_jwks_reject_307_308_302_redirects_with_zero_target_hits() {
    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_url = format!("http://{}", trap.local_addr().unwrap());

    let r307 = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {trap_url}/evil\r\nContent-Length: 0\r\n\r\n"
    );
    let (disc_url, disc_srv) = spawn_raw_http_once(r307.into_bytes()).await;
    assert_eq!(
        discover_oidc_metadata(&disc_url).await.unwrap_err(),
        "OIDC discovery redirect rejected (HTTP 307)"
    );
    let _ = disc_srv.await;

    let r308 = format!(
        "HTTP/1.1 308 Permanent Redirect\r\nLocation: {trap_url}/steal\r\nContent-Length: 0\r\n\r\n"
    );
    let (tok_url, tok_srv) = spawn_raw_http_once(r308.into_bytes()).await;
    let cfg = make_oidc_config(tok_url.clone(), HashSet::new());
    let policy = OidcHttpPolicy::default();
    let deadline = compute_deadline(policy.total_timeout).unwrap();
    let tok_ep = validate_endpoint_url(&format!("{tok_url}/token"), "token_endpoint").unwrap();
    assert_eq!(
        exchange_code(&cfg, &tok_ep, "code-1", "verifier-1", &policy, deadline)
            .await
            .unwrap_err(),
        "OIDC token exchange redirect rejected (HTTP 308)"
    );
    let _ = tok_srv.await;

    let r302 =
        format!("HTTP/1.1 302 Found\r\nLocation: {trap_url}/jwks\r\nContent-Length: 0\r\n\r\n");
    let (jwks_url, jwks_srv) = spawn_raw_http_once(r302.into_bytes()).await;
    let jwks_ep = validate_endpoint_url(&format!("{jwks_url}/jwks"), "jwks_uri").unwrap();
    assert_eq!(
        verify_id_token("unused", &cfg, &jwks_ep, None, &policy, deadline)
            .await
            .unwrap_err(),
        "OIDC JWKS redirect rejected (HTTP 302)"
    );
    let _ = jwks_srv.await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), trap.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn non_2xx_response_reports_numeric_status_without_body_leak() {
    let r500 =
        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 18\r\n\r\nbody-secret-canary";
    let (err_url, err_srv) = spawn_raw_http_once(r500.to_vec()).await;
    let err = discover_oidc_metadata(&err_url).await.unwrap_err();
    assert_eq!(err, "OIDC discovery rejected (HTTP 500)");
    assert!(!err.contains("body-secret-canary"));
    let _ = err_srv.await;
}

#[tokio::test]
async fn body_cap_accepts_exact_content_length_discovery() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}/", listener.local_addr().unwrap());
    let valid_json = serde_json::to_vec(&json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}auth"),
        "token_endpoint": format!("{issuer}token"),
        "jwks_uri": format!("{issuer}jwks"),
    }))
    .unwrap();
    let exact_len = valid_json.len();
    let resp = [
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {exact_len}\r\n\r\n")
            .into_bytes(),
        valid_json,
    ]
    .concat();
    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        drain_http_request(&mut sock).await;
        let _ = sock.write_all(&resp).await;
        let _ = sock.shutdown().await;
    });
    let policy = OidcHttpPolicy {
        max_discovery_bytes: exact_len,
        ..OidcHttpPolicy::default()
    };
    let deadline = compute_deadline(policy.total_timeout).unwrap();
    let (meta, _) = discover_oidc_metadata_with_policy(&issuer, &HashSet::new(), &policy, deadline)
        .await
        .unwrap();
    assert_eq!(meta.issuer, issuer);
    let _ = srv.await;
}

#[tokio::test]
async fn body_caps_reject_oversized_content_length_chunked_and_invalid_json() {
    let cap = 32;
    let mut chunk_over = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
        cap + 1
    )
    .into_bytes();
    chunk_over.extend(vec![b'x'; cap + 1]);
    chunk_over.extend_from_slice(b"\r\n0\r\n\r\n");
    let policy = OidcHttpPolicy {
        max_discovery_bytes: cap,
        ..OidcHttpPolicy::default()
    };
    let deadline = compute_deadline(policy.total_timeout).unwrap();
    for (resp, expected) in [
        (
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", cap + 1).into_bytes(),
            "OIDC discovery response exceeded size limit",
        ),
        (chunk_over, "OIDC discovery response exceeded size limit"),
        (
            b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n{bad-json-canary".to_vec(),
            "OIDC discovery response invalid",
        ),
    ] {
        let (url, srv) = spawn_raw_http_once(resp).await;
        let err = discover_oidc_metadata_with_policy(&url, &HashSet::new(), &policy, deadline)
            .await
            .unwrap_err();
        assert_eq!(err, expected);
        assert!(!err.contains("bad-json-canary"));
        let _ = srv.await;
    }
}

#[tokio::test]
async fn client_build_error_and_deadline_overflow_fail_closed() {
    let build_err = reqwest::Client::builder()
        .user_agent("\r\n")
        .build()
        .unwrap_err();
    assert_eq!(
        client_build_error(build_err),
        "OIDC HTTP client initialization failed"
    );
    assert_eq!(
        compute_deadline(Duration::MAX).unwrap_err(),
        "OIDC request deadline overflow"
    );
    let cfg = make_oidc_config("https://issuer.example".to_string(), HashSet::new());
    let overflow = OidcHttpPolicy {
        total_timeout: Duration::MAX,
        ..OidcHttpPolicy::default()
    };
    let login_resp =
        oidc_login_with_policy(&cfg, &OidcLoginParams { return_to: None }, &overflow).await;
    assert_eq!(login_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let dummy_login = LoginCookie {
        state: "s".into(),
        nonce: "n".into(),
        code_verifier: "v".into(),
        return_to: "/".into(),
        exp: i64::MAX,
    };
    let cb_resp = complete_oidc_callback(&cfg, &dummy_login, "c", &overflow).await;
    assert_eq!(cb_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn dns_stall_trips_connect_timeout_before_total_deadline() {
    let calls = Arc::new(AtomicUsize::new(0));
    let dns_policy = OidcHttpPolicy {
        total_timeout: Duration::from_secs(4),
        connect_timeout: Duration::from_millis(80),
        dns_resolver: Some(Arc::new(StalledResolver {
            calls: Arc::clone(&calls),
        })),
        force_no_proxy: true,
        ..OidcHttpPolicy::default()
    };
    let d = compute_deadline(dns_policy.total_timeout).unwrap();
    let started = Instant::now();
    assert_eq!(
        discover_oidc_metadata_with_policy(
            "https://stalled-oidc.invalid",
            &HashSet::new(),
            &dns_policy,
            d
        )
        .await
        .unwrap_err(),
        "OIDC discovery timed out"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(calls.load(Ordering::SeqCst) >= 1);
}
