use std::collections::HashSet;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tracing_subscriber::layer::SubscriberExt;

use super::http_client::OidcHttpPolicy;
use super::http_tests::make_oidc_config;
use super::jwt_tests::invalid_utf8_os;
use super::*;

struct FieldVisitor(String);

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

#[derive(Clone, Default)]
struct CaptureLayer(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureLayer {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut v = FieldVisitor(format!("span:{}", attrs.metadata().name()));
        attrs.record(&mut v);
        self.0.lock().unwrap().push(v.0);
    }

    fn on_record(
        &self,
        _id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut v = FieldVisitor("record:".to_string());
        values.record(&mut v);
        self.0.lock().unwrap().push(v.0);
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut v = FieldVisitor(format!("event:{}", event.metadata().name()));
        event.record(&mut v);
        self.0.lock().unwrap().push(v.0);
    }
}

async fn spawn_localhost_discovery() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    let iss_clone = issuer.clone();
    let router = axum::Router::new().route(
        "/.well-known/openid-configuration",
        axum::routing::get(move || {
            let iss = iss_clone.clone();
            async move {
                axum::Json(json!({
                    "issuer": iss,
                    "authorization_endpoint": format!("{iss}/authorize"),
                    "token_endpoint": format!("{iss}/token"),
                    "jwks_uri": format!("{iss}/jwks"),
                }))
            }
        }),
    );
    let srv = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (issuer, srv)
}

async fn run_proxy_child(
    test_name: &str,
    proxy_url: &str,
    issuer: &str,
    https_target: &str,
) -> std::process::Output {
    let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
    let (_, module) = module_path!().split_once("::").unwrap();
    tokio::process::Command::new(&exe)
        .args([
            "--exact",
            &format!("{module}::{test_name}"),
            "--nocapture",
            "--color=never",
        ])
        .envs([
            ("HTTP_PROXY", proxy_url),
            ("HTTPS_PROXY", proxy_url),
            ("ALL_PROXY", proxy_url),
            ("http_proxy", proxy_url),
            ("https_proxy", proxy_url),
            ("all_proxy", proxy_url),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
            ("HERMES_HTTP_OIDC_PROXY_TEST_ISSUER", issuer),
            ("HERMES_HTTP_OIDC_PROXY_TEST_HTTPS", https_target),
        ])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap()
}

async fn spawn_non_tls_listener() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        hits_ref.fetch_add(1, Ordering::SeqCst);
        let _ = sock.write_all(b"NOT-TLS\r\n").await;
        let _ = sock.shutdown().await;
    });
    (url, hits, handle)
}

#[tokio::test]
async fn loopback_http_and_https_and_localhost_bypass_proxy_in_subprocess() {
    const MARKER: &str = "OIDC_PROXY_CHILD_OK";
    if let Ok(issuer) = std::env::var("HERMES_HTTP_OIDC_PROXY_TEST_ISSUER") {
        assert_eq!(
            discover_oidc_metadata(&issuer).await.unwrap().issuer,
            issuer
        );
        let https_local = std::env::var("HERMES_HTTP_OIDC_PROXY_TEST_HTTPS").unwrap();
        assert_eq!(
            discover_oidc_metadata(&https_local).await.unwrap_err(),
            "OIDC discovery request failed"
        );
        println!("{MARKER}");
        return;
    }

    let proxy_trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy_trap.local_addr().unwrap());
    let (https_url, https_hits, https_srv) = spawn_non_tls_listener().await;
    let (localhost_issuer, idp_srv) = spawn_localhost_discovery().await;
    let out = run_proxy_child(
        "loopback_http_and_https_and_localhost_bypass_proxy_in_subprocess",
        &proxy_url,
        &localhost_issuer,
        &https_url,
    )
    .await;
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains(MARKER));
    assert_eq!(https_hits.load(Ordering::SeqCst), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), proxy_trap.accept())
            .await
            .is_err()
    );
    idp_srv.abort();
    let _ = idp_srv.await;
    let _ = https_srv.await;
}

fn make_partner_token_and_jwks(issuer: &str) -> (String, Value) {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .unwrap();
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref()).unwrap();
    let point = pair.public_key().as_ref();
    let jwks = json!({"keys": [{
        "kty": "EC", "kid": "k1", "crv": "P-256",
        "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
        "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
    }]});
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("k1".into());
    let now = jiff::Timestamp::now().as_second();
    let id_token = encode(
        &header,
        &json!({
            "iss": issuer, "sub": "user-cross", "aud": "dash-client",
            "nonce": "nonce-1", "iat": now, "exp": now + 300,
        }),
        &EncodingKey::from_ec_der(pkcs8.as_ref()),
    )
    .unwrap();
    (id_token, jwks)
}

async fn spawn_partner_token_jwks(issuer: &str) -> (String, String, tokio::task::JoinHandle<()>) {
    let (id_token, jwks_val) = make_partner_token_and_jwks(issuer);
    let tok_for_route = id_token.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new()
        .route(
            "/token",
            axum::routing::post(move || {
                let tok = tok_for_route.clone();
                async move {
                    axum::Json(json!({
                        "id_token": tok,
                        "access_token": "partner-access-secret-canary"
                    }))
                }
            }),
        )
        .route(
            "/jwks",
            axum::routing::get(move || {
                let j = jwks_val.clone();
                async move { axum::Json(j) }
            }),
        );
    let srv = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (origin, id_token, srv)
}

async fn spawn_cross_origin_discovery(evil_url: String) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let iss_ref = issuer.clone();
    let router = axum::Router::new().route(
        "/.well-known/openid-configuration",
        axum::routing::get(move || {
            let (iss, evil) = (iss_ref.clone(), evil_url.clone());
            async move {
                axum::Json(json!({
                    "issuer": iss,
                    "authorization_endpoint": format!("{iss}/authorize"),
                    "token_endpoint": format!("{evil}/token"),
                    "jwks_uri": format!("{evil}/jwks"),
                }))
            }
        }),
    );
    let srv = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (issuer, srv)
}

#[tokio::test]
async fn unapproved_cross_origin_blocks_with_zero_target_hits() {
    let evil_trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let evil_url = format!("http://{}", evil_trap.local_addr().unwrap());
    let (disc_issuer, disc_srv) = spawn_cross_origin_discovery(evil_url).await;
    let cfg = make_oidc_config(disc_issuer, HashSet::new());
    let login = LoginCookie {
        state: "state-canary".into(),
        nonce: "nonce-1".into(),
        code_verifier: "verifier-secret-canary".into(),
        return_to: "/\\evil.example".into(),
        exp: jiff::Timestamp::now().as_second() + 300,
    };
    let policy = OidcHttpPolicy::default();
    let login_resp =
        oidc_login_with_policy(&cfg, &OidcLoginParams { return_to: None }, &policy).await;
    assert_eq!(login_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let resp = complete_oidc_callback(&cfg, &login, "auth-code-canary", &policy).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let mut bad_override = cfg;
    bad_override.authorization_endpoint = Some("https://issuer.example/a".into());
    let partial_resp =
        oidc_login_with_policy(&bad_override, &OidcLoginParams { return_to: None }, &policy).await;
    assert_eq!(partial_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), evil_trap.accept())
            .await
            .is_err()
    );
    disc_srv.abort();
    let _ = disc_srv.await;
}

async fn run_partner_callback_with_global_tracing() {
    let captured = CaptureLayer::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let issuer = "http://127.0.0.1:8787".to_string();
    let (partner_origin, id_token, partner_srv) = spawn_partner_token_jwks(&issuer).await;
    let mut cfg = make_oidc_config(issuer.clone(), HashSet::from([partner_origin.clone()]));
    cfg.authorization_endpoint = Some(format!("{issuer}/authorize"));
    cfg.token_endpoint = Some(format!("{partner_origin}/token"));
    cfg.jwks_uri = Some(format!("{partner_origin}/jwks"));
    let login = LoginCookie {
        state: "state-canary".into(),
        nonce: "nonce-1".into(),
        code_verifier: "verifier-secret-canary".into(),
        return_to: "/\\evil.example".into(),
        exp: jiff::Timestamp::now().as_second() + 300,
    };
    let span = tracing::info_span!("oidc_control_span", control_field = tracing::field::Empty);
    span.record("control_field", "oidc-record-control");
    span.in_scope(|| tracing::info!("oidc-capture-control"));
    let ok_resp =
        complete_oidc_callback(&cfg, &login, "auth-code-canary", &OidcHttpPolicy::default()).await;
    assert_eq!(ok_resp.status(), StatusCode::FOUND);
    assert_eq!(ok_resp.headers()[axum::http::header::LOCATION], "/");
    let logs = captured.0.lock().unwrap().join("\n");
    assert!(logs.contains("oidc-capture-control"), "{logs}");
    assert!(logs.contains("oidc-record-control"), "{logs}");
    assert!(logs.contains("span:post_form_bounded_json"), "{logs}");
    for canary in [
        "oidc-client-secret-canary",
        "verifier-secret-canary",
        "auth-code-canary",
        "state-canary",
        "partner-access-secret-canary",
        id_token.as_str(),
    ] {
        assert!(!logs.contains(canary));
    }
    partner_srv.abort();
    let _ = partner_srv.await;
    let bad_gw = complete_oidc_callback(&cfg, &login, "code-1", &OidcHttpPolicy::default()).await;
    assert_eq!(bad_gw.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn approved_cross_origin_partner_completes_callback_and_tracing_stays_clean() {
    const MARKER: &str = "OIDC_TRACE_CHILD_OK";
    if std::env::var_os("HERMES_HTTP_OIDC_TRACE_CHILD").is_some() {
        run_partner_callback_with_global_tracing().await;
        println!("{MARKER}");
        return;
    }
    let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
    let (_, module) = module_path!().split_once("::").unwrap();
    let test_name = format!(
        "{module}::approved_cross_origin_partner_completes_callback_and_tracing_stays_clean"
    );
    let out = tokio::process::Command::new(&exe)
        .args(["--exact", &test_name, "--nocapture", "--color=never"])
        .env("HERMES_HTTP_OIDC_TRACE_CHILD", "1")
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains(MARKER));
}

fn run_origins_env_child(
    case: &str,
    origins: &str,
    extra: Option<(&str, &OsStr)>,
) -> std::process::Output {
    let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
    let (_, module) = module_path!().split_once("::").unwrap();
    let test_name =
        format!("{module}::allowed_endpoint_origins_env_parses_and_rejects_invalid_entries");
    let mut cmd = std::process::Command::new(&exe);
    for key in [
        "HERMES_DASHBOARD_OIDC_AUTHORIZATION_ENDPOINT",
        "HERMES_DASHBOARD_OIDC_TOKEN_ENDPOINT",
        "HERMES_DASHBOARD_OIDC_JWKS_URI",
        "HERMES_DASHBOARD_OIDC_REDIRECT_URI",
        "HERMES_DASHBOARD_OIDC_ALLOWED_EMAILS",
        "HERMES_DASHBOARD_OIDC_ALLOWED_DOMAINS",
        "HERMES_DASHBOARD_SESSION_TTL_SECONDS",
    ] {
        cmd.env_remove(key);
    }
    if let Some((k, v)) = extra {
        cmd.env(k, v);
    }
    cmd.args(["--exact", &test_name, "--nocapture", "--color=never"])
        .envs([
            ("HERMES_DASHBOARD_OIDC_ISSUER", "https://issuer.example"),
            ("HERMES_DASHBOARD_OIDC_CLIENT_ID", "dash"),
            ("HERMES_DASHBOARD_SESSION_SECRET", "0123456789abcdef"),
            ("HERMES_DASHBOARD_OIDC_ALLOWED_ENDPOINT_ORIGINS", origins),
            ("HERMES_HTTP_OIDC_ORIGINS_ENV_CASE", case),
        ])
        .output()
        .unwrap()
}

fn check_origins_env_child(case: &str) {
    match case {
        "valid" => assert!(DashboardOidcConfig::from_env()
            .unwrap()
            .allowed_endpoint_origins
            .contains("https://partner.example")),
        "bad_emails" => assert_eq!(
            DashboardOidcConfig::from_env().unwrap_err(),
            "HERMES_DASHBOARD_OIDC_ALLOWED_EMAILS must contain at least one entry when set"
        ),
        "bad_domains" => assert_eq!(
            DashboardOidcConfig::from_env().unwrap_err(),
            "HERMES_DASHBOARD_OIDC_ALLOWED_DOMAINS must contain at least one entry when set"
        ),
        "bad_ttl_int" => assert_eq!(
            DashboardOidcConfig::from_env().unwrap_err(),
            "HERMES_DASHBOARD_SESSION_TTL_SECONDS must be a positive integer"
        ),
        "bad_ttl_range" => assert!(DashboardOidcConfig::from_env()
            .unwrap_err()
            .contains("HERMES_DASHBOARD_SESSION_TTL_SECONDS must be between 1 and")),
        "bad_ttl_utf8" => assert_eq!(
            DashboardOidcConfig::from_env().unwrap_err(),
            "HERMES_DASHBOARD_SESSION_TTL_SECONDS must be valid UTF-8"
        ),
        _ => assert_eq!(
            DashboardOidcConfig::from_env().unwrap_err(),
            "OIDC allowed_endpoint_origin URL is invalid"
        ),
    }
}

fn assert_origins_env_case(case: &str, origins: &str, extra: Option<(&str, &OsStr)>) {
    let out = run_origins_env_child(case, origins, extra);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("OIDC_ORIGINS_CHILD_OK"));
}

#[test]
fn allowed_endpoint_origins_env_parses_and_rejects_invalid_entries() {
    if let Ok(case) = std::env::var("HERMES_HTTP_OIDC_ORIGINS_ENV_CASE") {
        check_origins_env_child(&case);
        println!("OIDC_ORIGINS_CHILD_OK");
        return;
    }
    let ok = "https://partner.example";
    let ttl = "HERMES_DASHBOARD_SESSION_TTL_SECONDS";
    assert_origins_env_case(
        "valid",
        "https://partner.example,https://cdn.example/",
        None,
    );
    assert_origins_env_case("padded", " https://partner.example ", None);
    assert_origins_env_case(
        "bad_emails",
        ok,
        Some(("HERMES_DASHBOARD_OIDC_ALLOWED_EMAILS", OsStr::new(" , "))),
    );
    assert_origins_env_case(
        "bad_domains",
        ok,
        Some(("HERMES_DASHBOARD_OIDC_ALLOWED_DOMAINS", OsStr::new(" , "))),
    );
    for (case, val) in [
        ("bad_ttl_range", "9223372036854775807"),
        ("bad_ttl_range", "-1"),
        ("bad_ttl_range", "0"),
        ("bad_ttl_int", "abc"),
        ("bad_ttl_int", ""),
    ] {
        assert_origins_env_case(case, ok, Some((ttl, OsStr::new(val))));
    }
    let bad_utf8 = invalid_utf8_os();
    assert_origins_env_case("bad_ttl_utf8", ok, Some((ttl, bad_utf8.as_os_str())));
}
