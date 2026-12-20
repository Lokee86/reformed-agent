use std::net::{IpAddr, SocketAddr};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware;
use axum::routing::get;
use axum::Router;
use tower::ServiceExt;

use super::*;
use crate::dashboard_oidc::{DashboardAuthConfig, DashboardAuthMode};

const ALLOWED_IPS_ENV_CASE: &str = "HERMES_SECURITY_ALLOWED_IPS_TEST_CASE";
const ALLOWED_IPS_MARKER: &str = "security_allowed_ips_env_ok";

fn request_with_peer(path: &str, peer: Option<SocketAddr>) -> Request<Body> {
    let mut builder = Request::builder().method(Method::GET).uri(path);
    if let Some(addr) = peer {
        builder = builder.extension(ConnectInfo(addr));
    }
    builder.body(Body::empty()).expect("build test request")
}

fn security_with_allowlist(allowed_ips: Option<Vec<IpAddr>>, rate_limit: u32) -> HttpSecurity {
    HttpSecurity {
        api_key: None,
        metrics_require_auth: false,
        rate_limit_per_minute: rate_limit,
        allowed_ips,
        dashboard_auth: DashboardAuthConfig {
            mode: DashboardAuthMode::None,
            oidc: None,
            config_error: None,
        },
    }
}

fn guarded_router(security: HttpSecurity, rate: RateLimiter) -> Router {
    let security = Arc::new(security);
    let rate = Arc::new(rate);
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/metrics", get(|| async { "metrics" }))
        .route("/v1/rpc", get(|| async { "rpc" }))
        .layer(middleware::from_fn(
            move |req: Request<Body>, next: Next| {
                request_guard(Arc::clone(&security), Arc::clone(&rate), req, next)
            },
        ))
}

#[derive(Clone, Default)]
struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogBuf {
    fn lines(&self) -> Vec<String> {
        let bytes = self.0.lock().expect("log buffer").clone();
        let text = String::from_utf8(bytes).expect("utf-8 logs");
        text.lines().map(str::to_string).collect()
    }
}

fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
    let logs = LogBuf::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .without_time()
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

fn peer_key(peer: &str) -> String {
    let addr: SocketAddr = peer.parse().expect("parse peer socket");
    client_key(&request_with_peer("/v1/rpc", Some(addr)))
}

#[test]
fn client_key_uses_ipv4_or_ipv6_slash_64_without_the_port() {
    assert_eq!(peer_key("203.0.113.5:50001"), "203.0.113.5");
    assert_eq!(peer_key("203.0.113.5:50002"), "203.0.113.5");
    assert_eq!(peer_key("[::ffff:203.0.113.5]:50003"), "203.0.113.5");
    assert_eq!(peer_key("[2001:db8::1]:44321"), "2001:db8::/64");
    assert_eq!(
        peer_key("[2001:db8::ffff:ffff:ffff:ffff]:1"),
        "2001:db8::/64"
    );
    assert_eq!(peer_key("[2001:db8:0:1::1]:1"), "2001:db8:0:1::/64");
    assert_eq!(client_key(&request_with_peer("/v1/rpc", None)), "unknown");
}

async fn status_from(app: &Router, peer: &str) -> StatusCode {
    let addr: SocketAddr = peer.parse().expect("parse peer socket");
    app.clone()
        .oneshot(request_with_peer("/v1/rpc", Some(addr)))
        .await
        .expect("guarded response")
        .status()
}

#[tokio::test]
async fn one_budget_per_ipv4_address_and_per_ipv6_slash_64() {
    let app = guarded_router(security_with_allowlist(None, 1), RateLimiter::new(1));

    assert_eq!(status_from(&app, "203.0.113.5:51001").await, StatusCode::OK);
    assert_eq!(
        status_from(&app, "203.0.113.5:51002").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        status_from(&app, "[::ffff:203.0.113.5]:51003").await,
        StatusCode::TOO_MANY_REQUESTS
    );

    assert_eq!(status_from(&app, "[2001:db8::1]:1").await, StatusCode::OK);
    assert_eq!(
        status_from(&app, "[2001:db8::2]:1").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        status_from(&app, "[2001:db8:0:1::1]:1").await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn limiter_window_ends_exactly_sixty_seconds_after_a_request() {
    let limiter = RateLimiter::with_max_keys(1, 4);
    let base = Instant::now();
    assert!(
        limiter
            .allow_with_clock("ip-a".to_string(), || {
                assert!(
                    limiter.inner.try_lock().is_err(),
                    "sample time under the lock"
                );
                base
            })
            .await
    );
    assert!(
        !limiter
            .allow_at("ip-a".to_string(), base + Duration::from_secs(59))
            .await
    );
    assert!(
        limiter
            .allow_at("ip-a".to_string(), base + Duration::from_secs(60))
            .await
    );
}

#[tokio::test]
async fn full_limiter_admits_unseen_clients_untracked_and_keeps_tracked_limits() {
    let disabled = RateLimiter::with_max_keys(0, 1);
    assert!(disabled.allow("any-client".to_string()).await);

    let limiter = RateLimiter::with_max_keys(2, 2);
    let base = Instant::now();
    let active = base + Duration::from_secs(30);
    let window_end = base + Duration::from_secs(60);

    assert!(limiter.allow_at("ip-a".to_string(), base).await);
    assert!(limiter.allow_at("ip-a".to_string(), base).await);
    assert!(!limiter.allow_at("ip-a".to_string(), base).await);
    assert!(limiter.allow_at("ip-b".to_string(), active).await);

    for i in 0..1_000 {
        assert!(limiter.allow_at(format!("new-{i}"), active).await);
    }
    assert!(!limiter.allow_at("ip-a".to_string(), active).await);
    assert!(limiter.allow_at("ip-b".to_string(), active).await);
    assert!(!limiter.allow_at("ip-b".to_string(), active).await);
    {
        let state = limiter.inner.lock().await;
        assert_eq!(state.next_expiry, Some(window_end));
        assert_eq!(state.buckets.len(), 2);
        assert!(state.buckets.contains_key("ip-a"));
        assert!(state.buckets.contains_key("ip-b"));
    }

    assert!(limiter.allow_at("ip-c".to_string(), window_end).await);
    let state = limiter.inner.lock().await;
    assert_eq!(state.buckets.len(), 2);
    assert!(!state.buckets.contains_key("ip-a"));
    assert!(state.buckets.contains_key("ip-b"));
    assert!(state.buckets.contains_key("ip-c"));
}

#[tokio::test]
async fn limiter_table_never_exceeds_its_cap() {
    let limiter = RateLimiter::with_max_keys(3, 8);
    let now = Instant::now();
    for i in 0..1_000u32 {
        assert!(limiter.allow_at(format!("2001:db8:{i:x}::/64"), now).await);
        assert!(limiter.inner.lock().await.buckets.len() <= 8);
    }
    assert_eq!(limiter.inner.lock().await.buckets.len(), 8);

    let zero = RateLimiter::with_max_keys(5, 0);
    assert!(zero.allow("203.0.113.9".to_string()).await);
    assert!(zero.inner.lock().await.buckets.is_empty());
}

#[tokio::test]
async fn full_limiter_warns_once_per_window_with_counts_only() {
    let (logs, _guard) = capture_logs();
    let limiter = RateLimiter::with_max_keys(5, 1);
    let base = Instant::now();
    let at = |secs| base + Duration::from_secs(secs);

    assert!(limiter.allow_at("198.51.100.7".to_string(), at(0)).await);
    assert!(limiter.allow_at("203.0.113.50".to_string(), at(0)).await);
    assert!(limiter.allow_at("203.0.113.51".to_string(), at(1)).await);
    assert!(limiter.allow_at("198.51.100.7".to_string(), at(59)).await);
    assert!(
        limiter
            .allow_at("2001:db8:77::/64".to_string(), at(59))
            .await
    );
    assert!(limiter.allow_at("203.0.113.52".to_string(), at(60)).await);

    let warnings: Vec<String> = logs
        .lines()
        .into_iter()
        .filter(|l| l.contains("rate limiter full"))
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings.iter().all(|l| l.contains("WARN")));
    assert!(warnings[0].contains("tracked=1 cap=1 untracked=1"));
    assert!(warnings[1].contains("tracked=1 cap=1 untracked=3"));
    for line in logs.lines() {
        assert!(
            !line.contains("198.51") && !line.contains("203.0") && !line.contains("2001:db8"),
            "log line leaks a client address: {line}"
        );
    }
}

#[test]
fn allowlist_matches_ipv4_mapped_and_plain_spellings_of_one_address() {
    let check = |entries: &str, peer: &str| {
        let security = security_with_allowlist(Some(parse_allowed_ips(entries)), 0);
        let addr: SocketAddr = peer.parse().expect("parse peer socket");
        ip_allowed(&security, &request_with_peer("/v1/rpc", Some(addr)))
    };
    assert!(check("127.0.0.1", "[::ffff:127.0.0.1]:1"));
    assert!(check("::ffff:127.0.0.1", "127.0.0.1:1"));
    assert!(check("::ffff:127.0.0.1", "[::ffff:127.0.0.1]:1"));
    assert!(check("10.0.0.9, ::1", "[::1]:1"));

    assert!(!check("127.0.0.1", "[::ffff:127.0.0.2]:1"));
    assert!(!check("::ffff:127.0.0.1", "127.0.0.2:1"));
    assert!(!check("::127.0.0.1", "127.0.0.1:1"));
    assert!(!check("127.0.0.1", "[::127.0.0.1]:1"));
    assert!(!check("2001:db8::1", "[2001:db8::2]:1"));
}

#[test]
fn invalid_allowlist_entries_are_warned_by_position_without_their_text() {
    let (logs, _guard) = capture_logs();
    let loopback: IpAddr = "127.0.0.1".parse().expect("parse loopback");
    assert_eq!(
        parse_allowed_ips_env_value(Some("127.0.0.1, 10.0.0.0/8,, fe80::1%eth0 ,")),
        Some(vec![loopback])
    );
    let entry_warnings: Vec<String> = logs
        .lines()
        .into_iter()
        .filter(|l| l.contains("not a single IP"))
        .collect();
    assert_eq!(entry_warnings.len(), 2, "{entry_warnings:?}");
    assert!(entry_warnings[0].contains("position=2"));
    assert!(entry_warnings[1].contains("position=4"));
    assert!(entry_warnings.iter().all(|l| l.contains("WARN")));
    assert!(!logs.lines().iter().any(|l| l.contains("failing closed")));

    assert_eq!(
        parse_allowed_ips_env_value(Some("10.0.0.0/8")),
        Some(Vec::new())
    );
    assert!(logs.lines().iter().any(|l| l.contains("failing closed")));
    for line in logs.lines() {
        assert!(
            !line.contains("10.0") && !line.contains("127.0") && !line.contains("fe80"),
            "log line leaks an allowlist entry: {line}"
        );
    }
}

#[test]
fn policy_admin_checks_require_exact_constant_time_match() {
    let cfg = PolicyGuardConfig {
        admin_key: Some(Arc::from("policy-admin-fixture")),
        require_admin: true,
        allowed_actors: Vec::new(),
        export_require_admin: true,
    };
    let header_name = HeaderName::from_static("x-hermes-policy-admin");

    let mut valid = HeaderMap::new();
    valid.insert(
        header_name.clone(),
        HeaderValue::from_static(" policy-admin-fixture "),
    );
    assert_eq!(cfg.check_mutation_admin(&valid), Ok(()));
    assert_eq!(cfg.check_export_admin(&valid), Ok(()));

    for bad in [
        "policy-admin-fixturx",
        "policy-admin-fixtur",
        "policy-admin-fixture-extra",
        "   ",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            header_name.clone(),
            HeaderValue::from_str(bad).expect("valid header value"),
        );
        assert!(
            cfg.check_mutation_admin(&headers).is_err(),
            "mutation must reject {bad:?}"
        );
        assert!(
            cfg.check_export_admin(&headers).is_err(),
            "export must reject {bad:?}"
        );
    }
    let empty = HeaderMap::new();
    assert!(cfg.check_mutation_admin(&empty).is_err());
    assert!(cfg.check_export_admin(&empty).is_err());
}

#[test]
fn allowed_ips_parser_fails_closed_on_non_empty_invalid_input() {
    assert_eq!(parse_allowed_ips_env_value(None), None);
    assert_eq!(parse_allowed_ips_env_value(Some("")), None);
    assert_eq!(parse_allowed_ips_env_value(Some("  \t\n  ")), None);
    assert_eq!(
        parse_allowed_ips_env_value(Some("10.0.0.0/8")),
        Some(Vec::new())
    );
    assert_eq!(
        parse_allowed_ips_env_value(Some("127.0.0.999")),
        Some(Vec::new())
    );

    let loopback: IpAddr = "127.0.0.1".parse().expect("parse loopback");
    assert_eq!(
        parse_allowed_ips_env_value(Some("127.0.0.1, 10.0.0.0/8")),
        Some(vec![loopback])
    );
}

#[tokio::test]
async fn empty_allowlist_denies_non_health_routes_with_403() {
    let security = security_with_allowlist(parse_allowed_ips_env_value(Some("10.0.0.0/8")), 0);
    let peer: SocketAddr = "127.0.0.1:41234".parse().expect("parse peer");
    assert!(!ip_allowed(
        &security,
        &request_with_peer("/v1/rpc", Some(peer))
    ));
    assert!(!ip_allowed(&security, &request_with_peer("/v1/rpc", None)));

    let app = guarded_router(security, RateLimiter::new(0));
    let rpc = app
        .clone()
        .oneshot(request_with_peer("/v1/rpc", Some(peer)))
        .await
        .expect("rpc response");
    assert_eq!(rpc.status(), StatusCode::FORBIDDEN);

    let metrics = app
        .clone()
        .oneshot(request_with_peer("/metrics", Some(peer)))
        .await
        .expect("metrics response");
    assert_eq!(metrics.status(), StatusCode::FORBIDDEN);

    let health = app
        .oneshot(request_with_peer("/health", Some(peer)))
        .await
        .expect("health response");
    assert_eq!(health.status(), StatusCode::OK);
}

#[test]
fn allowed_ips_from_env_fails_closed_in_isolated_subprocess() {
    if let Ok(case) = std::env::var(ALLOWED_IPS_ENV_CASE) {
        match case.as_str() {
            "unset" | "whitespace" => assert_eq!(parse_allowed_ips_from_env(), None),
            "invalid" | "non_unicode" => assert_eq!(parse_allowed_ips_from_env(), Some(Vec::new())),
            other => panic!("unexpected env test case: {other}"),
        }
        println!("{ALLOWED_IPS_MARKER}");
        return;
    }

    let exe = std::env::current_exe().expect("resolve current test binary");
    let (_, module) = module_path!().split_once("::").expect("split module path");
    let filter = format!("{module}::allowed_ips_from_env_fails_closed_in_isolated_subprocess");
    for (case, value) in [
        ("unset", None),
        ("whitespace", Some("   ")),
        ("invalid", Some("10.0.0.0/8")),
        #[cfg(unix)]
        ("non_unicode", None),
    ] {
        let mut cmd = Command::new(&exe);
        cmd.env_remove("HERMES_HTTP_ALLOWED_IPS")
            .env(ALLOWED_IPS_ENV_CASE, case)
            .args(["--exact", &filter, "--nocapture"]);
        if let Some(raw) = value {
            cmd.env("HERMES_HTTP_ALLOWED_IPS", raw);
        }
        #[cfg(unix)]
        if case == "non_unicode" {
            use std::os::unix::ffi::OsStrExt;
            cmd.env(
                "HERMES_HTTP_ALLOWED_IPS",
                std::ffi::OsStr::from_bytes(b"127.0.0.1,\xff"),
            );
        }
        let output = cmd.output().expect("spawn isolated env child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains(ALLOWED_IPS_MARKER),
            "case {case} failed:\n{stdout}\n{stderr}"
        );
    }
}
