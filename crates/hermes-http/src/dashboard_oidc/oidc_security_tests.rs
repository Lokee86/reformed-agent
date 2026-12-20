use std::collections::HashSet;

use axum::extract::Query;
use axum::http::header::{CACHE_CONTROL, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde_json::{json, Value};
use tokio::net::TcpListener;

use super::cookies::{clear_cookie, clear_cookie_with_security, cookie_value, sign_json};
use super::http_client::OidcHttpPolicy;
use super::http_tests::make_oidc_config;
use super::jwt::verify_id_token_with_jwks_at;
use super::validate_tests::sample_config;
use super::*;

const LOGOUT_ENV_CASE: &str = "HERMES_HTTP_OIDC_LOGOUT_SECURE_CASE";
const LOGOUT_MARKER: &str = "oidc_logout_secure_ok";
const CLEAR_LOGIN_SECURE: &str =
    "hermes_dashboard_oidc_login=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure";
const CLEAR_LOGIN_PLAIN: &str =
    "hermes_dashboard_oidc_login=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax";
const CLEAR_SESSION_SECURE: &str =
    "hermes_dashboard_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure";

const OIDC_ENV_KEYS: &[&str] = &[
    "HERMES_DASHBOARD_AUTH_PROVIDER",
    "HERMES_DASHBOARD_AUTH_MODE",
    "HERMES_DASHBOARD_OIDC_ISSUER",
    "HERMES_DASHBOARD_OIDC_CLIENT_ID",
    "HERMES_DASHBOARD_OIDC_CLIENT_SECRET",
    "HERMES_DASHBOARD_OIDC_REDIRECT_URI",
    "HERMES_DASHBOARD_SESSION_SECRET",
    "HERMES_DASHBOARD_OIDC_SESSION_SECRET",
    "HERMES_DASHBOARD_COOKIE_SECURE",
    "HERMES_DASHBOARD_OIDC_SCOPES",
    "HERMES_DASHBOARD_OIDC_ALLOWED_EMAILS",
    "HERMES_DASHBOARD_OIDC_ALLOWED_DOMAINS",
    "HERMES_DASHBOARD_OIDC_ALLOWED_ENDPOINT_ORIGINS",
    "HERMES_DASHBOARD_SESSION_TTL_SECONDS",
    "HERMES_DASHBOARD_OIDC_AUTHORIZATION_ENDPOINT",
    "HERMES_DASHBOARD_OIDC_TOKEN_ENDPOINT",
    "HERMES_DASHBOARD_OIDC_JWKS_URI",
];

const OIDC_SECURE_ENV: &[(&str, &str)] = &[
    (LOGOUT_ENV_CASE, "secure_true"),
    ("HERMES_DASHBOARD_AUTH_MODE", "oidc"),
    ("HERMES_DASHBOARD_OIDC_ISSUER", "https://issuer.example"),
    ("HERMES_DASHBOARD_OIDC_CLIENT_ID", "dash-client"),
    (
        "HERMES_DASHBOARD_OIDC_REDIRECT_URI",
        "https://dashboard.example/auth/oidc/callback",
    ),
    (
        "HERMES_DASHBOARD_SESSION_SECRET",
        "fixture-session-secret-0123",
    ),
    (
        "HERMES_DASHBOARD_OIDC_AUTHORIZATION_ENDPOINT",
        "https://issuer.example/authorize",
    ),
    (
        "HERMES_DASHBOARD_OIDC_TOKEN_ENDPOINT",
        "https://issuer.example/token",
    ),
    (
        "HERMES_DASHBOARD_OIDC_JWKS_URI",
        "https://issuer.example/jwks",
    ),
    ("HERMES_DASHBOARD_COOKIE_SECURE", "true"),
];

fn assert_no_store(response: &Response) {
    assert_eq!(
        response.headers().get(CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-store")),
        "OIDC auth response must set Cache-Control: no-store"
    );
}

fn set_cookie_strings(response: &Response) -> Vec<String> {
    response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .map(|val| {
            assert!(val.is_sensitive(), "Set-Cookie header must be sensitive");
            val.to_str().expect("valid Set-Cookie UTF-8").to_string()
        })
        .collect()
}

fn generate_ec_p256_signer(kid: &str) -> (EncodingKey, Value) {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .expect("generate P-256 test key");
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref())
        .expect("parse generated P-256 key");
    let point = pair.public_key().as_ref();
    let jwk = json!({
        "kty": "EC",
        "kid": kid,
        "crv": "P-256",
        "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
        "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
    });
    (EncodingKey::from_ec_der(pkcs8.as_ref()), jwk)
}

fn sign_callback_id_token(issuer: &str, email: &str, nonce: &str) -> (String, Value) {
    let (signing_key, jwk) = generate_ec_p256_signer("cb-key");
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("cb-key".to_string());
    let now = jiff::Timestamp::now().as_second();
    let token = encode(
        &header,
        &json!({
            "iss": issuer,
            "sub": "callback-user",
            "aud": "dash-client",
            "email": email,
            "email_verified": true,
            "nonce": nonce,
            "iat": now,
            "exp": now + 300,
        }),
        &signing_key,
    )
    .expect("encode callback ID token");
    (token, json!({"keys": [jwk]}))
}

async fn spawn_callback_idp(
    issuer: &str,
    email: &str,
    nonce: &str,
) -> (String, tokio::task::JoinHandle<()>) {
    let (id_token, jwks) = sign_callback_id_token(issuer, email, nonce);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback IdP");
    let origin = format!(
        "http://{}",
        listener.local_addr().expect("loopback local addr")
    );
    let router = axum::Router::new()
        .route(
            "/token",
            axum::routing::post(move || {
                let tok = id_token.clone();
                async move { axum::Json(json!({"id_token": tok})) }
            }),
        )
        .route(
            "/jwks",
            axum::routing::get(move || {
                let set = jwks.clone();
                async move { axum::Json(set) }
            }),
        );
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (origin, srv)
}

fn callback_test_config(issuer: &str, origin: &str, allowed_email: &str) -> DashboardOidcConfig {
    let mut cfg = make_oidc_config(issuer.to_string(), HashSet::from([origin.to_string()]));
    cfg.cookie_secure = true;
    cfg.authorization_endpoint = Some(format!("{issuer}/authorize"));
    cfg.token_endpoint = Some(format!("{origin}/token"));
    cfg.jwks_uri = Some(format!("{origin}/jwks"));
    cfg.allowed_emails.insert(allowed_email.to_string());
    cfg
}

#[test]
fn cookie_value_reads_across_http2_multiple_cookie_headers_and_skips_non_utf8() {
    let mut headers = HeaderMap::new();
    headers.append(
        COOKIE,
        HeaderValue::from_bytes(b"bad=\xff").expect("construct non-utf8 header"),
    );
    headers.append(
        COOKIE,
        HeaderValue::from_static("bare-segment; first=alpha"),
    );
    headers.append(
        COOKIE,
        HeaderValue::from_static("second=beta; hermes_dashboard_session=session-val"),
    );

    assert_eq!(cookie_value(&headers, "first"), Some("alpha"));
    assert_eq!(cookie_value(&headers, SESSION_COOKIE), Some("session-val"));
    assert_eq!(cookie_value(&headers, LOGIN_COOKIE), None);
}

#[test]
fn session_verification_works_with_http2_split_cookie_headers() {
    let cfg = sample_config();
    let session = DashboardSessionClaims {
        sub: "h2-user".to_string(),
        email: Some("h2@example.test".to_string()),
        name: None,
        iss: cfg.issuer.clone(),
        exp: jiff::Timestamp::now().as_second() + 300,
    };
    let signed_session = sign_json(&session, cfg.session_secret());

    let mut headers = HeaderMap::new();
    headers.append(COOKIE, HeaderValue::from_static("theme=dark"));
    headers.append(
        COOKIE,
        HeaderValue::from_str(&format!("{SESSION_COOKIE}={signed_session}"))
            .expect("session cookie header"),
    );
    let verified =
        verify_session_from_headers(&headers, &cfg).expect("verify split session cookie");
    assert_eq!(verified.sub, "h2-user");
}

#[test]
fn login_state_verification_works_with_http2_split_cookie_headers() {
    let cfg = sample_config();
    let login = LoginCookie {
        state: "state-token-1234".to_string(),
        nonce: "nonce-token-1234".to_string(),
        code_verifier: "verifier".to_string(),
        return_to: "/".to_string(),
        exp: jiff::Timestamp::now().as_second() + 300,
    };
    let signed_login = sign_json(&login, cfg.session_secret());

    let mut headers = HeaderMap::new();
    headers.append(COOKIE, HeaderValue::from_static("other=1"));
    headers.append(
        COOKIE,
        HeaderValue::from_str(&format!("{LOGIN_COOKIE}={signed_login}"))
            .expect("login cookie header"),
    );

    let ok_login =
        validate_callback_login(&headers, &cfg, "state-token-1234").expect("matching state");
    assert_eq!(ok_login.nonce, "nonce-token-1234");
    assert_eq!(
        validate_callback_login(&headers, &cfg, "state-token-1235").err(),
        Some("OIDC state mismatch".to_string())
    );
    assert_eq!(
        validate_callback_login(&headers, &cfg, "short").err(),
        Some("OIDC state mismatch".to_string())
    );
}

#[test]
fn clear_cookie_with_security_emits_secure_only_when_requested() {
    let mut secure_resp = json_response(StatusCode::OK, json!({"ok": true}));
    assert_no_store(&secure_resp);
    clear_cookie_with_security(&mut secure_resp, LOGIN_COOKIE, true);
    clear_cookie_with_security(&mut secure_resp, "bad\nname", true);
    assert_eq!(set_cookie_strings(&secure_resp), vec![CLEAR_LOGIN_SECURE]);

    let mut plain_resp = json_response(StatusCode::OK, json!({"ok": true}));
    clear_cookie(&mut plain_resp, SESSION_COOKIE);
    assert_eq!(
        set_cookie_strings(&plain_resp),
        vec!["hermes_dashboard_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"]
    );
}

#[test]
fn jwt_nonce_verification_rejects_missing_same_length_and_different_length_mismatch() {
    let cfg = sample_config();
    let (signing_key, jwk) = generate_ec_p256_signer("nonce-k1");
    let jwks: JwkSet = serde_json::from_value(json!({"keys": [jwk]})).expect("parse jwks");
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("nonce-k1".to_string());
    let now = 2_000_000_000_u64;

    let with_nonce = encode(
        &header,
        &json!({
            "iss": cfg.issuer, "sub": "u-nonce", "aud": cfg.client_id,
            "iat": now, "exp": 4_102_444_800_u64, "nonce": "nonce-alpha",
        }),
        &signing_key,
    )
    .expect("sign token with nonce");
    let without_nonce = encode(
        &header,
        &json!({
            "iss": cfg.issuer, "sub": "u-nonce", "aud": cfg.client_id,
            "iat": now, "exp": 4_102_444_800_u64,
        }),
        &signing_key,
    )
    .expect("sign token without nonce");

    assert!(
        verify_id_token_with_jwks_at(&with_nonce, &jwks, &cfg, Some("nonce-alpha"), now).is_ok()
    );
    assert!(verify_id_token_with_jwks_at(&with_nonce, &jwks, &cfg, None, now).is_ok());
    for wrong in ["nonce-alphb", "short"] {
        assert_eq!(
            verify_id_token_with_jwks_at(&with_nonce, &jwks, &cfg, Some(wrong), now).err(),
            Some("OIDC token nonce mismatch".to_string())
        );
    }
    assert_eq!(
        verify_id_token_with_jwks_at(&without_nonce, &jwks, &cfg, Some("nonce-alpha"), now).err(),
        Some("OIDC token nonce mismatch".to_string())
    );
}

#[tokio::test]
async fn callback_403_and_errors_clear_secure_login_cookie_and_set_no_store() {
    let issuer = "http://127.0.0.1:8787";
    let nonce = uuid::Uuid::new_v4().to_string();
    let (origin, srv) = spawn_callback_idp(issuer, "blocked@example.test", &nonce).await;
    let mut cfg = callback_test_config(issuer, &origin, "allowed@example.test");
    let policy = OidcHttpPolicy::default();
    let login = LoginCookie {
        state: "cb-state".to_string(),
        nonce,
        code_verifier: "cb-verifier".to_string(),
        return_to: "/dashboard".to_string(),
        exp: jiff::Timestamp::now().as_second() + 300,
    };

    let forbidden = complete_oidc_callback(&cfg, &login, "code-1", &policy).await;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert_no_store(&forbidden);
    assert_eq!(set_cookie_strings(&forbidden), vec![CLEAR_LOGIN_SECURE]);

    let wrong_nonce = LoginCookie {
        nonce: "wrong-nonce".to_string(),
        ..login.clone()
    };
    let unauth = complete_oidc_callback(&cfg, &wrong_nonce, "code-1", &policy).await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert_no_store(&unauth);
    assert_eq!(set_cookie_strings(&unauth), vec![CLEAR_LOGIN_SECURE]);

    cfg.allowed_emails
        .insert("blocked@example.test".to_string());
    let ok_redirect = complete_oidc_callback(&cfg, &login, "code-1", &policy).await;
    assert_eq!(ok_redirect.status(), StatusCode::FOUND);
    assert_no_store(&ok_redirect);
    let ok_cookies = set_cookie_strings(&ok_redirect);
    assert_eq!(ok_cookies.len(), 2);
    assert_eq!(ok_cookies[1], CLEAR_LOGIN_SECURE);

    srv.abort();
    let _ = srv.await;
}

async fn assert_secure_oidc_endpoints_child() {
    let status_resp = auth_status(HeaderMap::new()).await;
    assert_no_store(&status_resp);

    let login_resp = oidc_login(Query(OidcLoginParams { return_to: None })).await;
    assert_eq!(login_resp.status(), StatusCode::FOUND);
    assert_no_store(&login_resp);

    let cb_resp = oidc_callback(
        Query(OidcCallbackParams {
            code: None,
            state: None,
            error: Some("access_denied".to_string()),
            error_description: None,
        }),
        HeaderMap::new(),
    )
    .await;
    assert_eq!(cb_resp.status(), StatusCode::UNAUTHORIZED);
    assert_no_store(&cb_resp);
    assert_eq!(set_cookie_strings(&cb_resp), vec![CLEAR_LOGIN_SECURE]);

    let no_cookie = oidc_callback(
        Query(OidcCallbackParams {
            code: Some("code-1".to_string()),
            state: Some("state-1".to_string()),
            error: None,
            error_description: None,
        }),
        HeaderMap::new(),
    )
    .await;
    assert_eq!(no_cookie.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(set_cookie_strings(&no_cookie), vec![CLEAR_LOGIN_SECURE]);

    let logout_resp = auth_logout().await;
    assert_eq!(logout_resp.status(), StatusCode::OK);
    assert_no_store(&logout_resp);
    assert_eq!(
        set_cookie_strings(&logout_resp),
        vec![CLEAR_SESSION_SECURE, CLEAR_LOGIN_SECURE]
    );
}

async fn assert_unconfigured_oidc_endpoints_child() {
    let logout = auth_logout().await;
    assert_no_store(&logout);
    assert_eq!(
        set_cookie_strings(&logout),
        vec![
            "hermes_dashboard_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax",
            CLEAR_LOGIN_PLAIN,
        ]
    );
    for (code, state, status) in [
        (None, Some("state-1"), StatusCode::BAD_REQUEST),
        (Some("code-1"), None, StatusCode::BAD_REQUEST),
        (
            Some("code-1"),
            Some("state-1"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let early = oidc_callback(
            Query(OidcCallbackParams {
                code: code.map(str::to_string),
                state: state.map(str::to_string),
                error: None,
                error_description: None,
            }),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(early.status(), status);
        assert_eq!(set_cookie_strings(&early), vec![CLEAR_LOGIN_PLAIN]);
    }
}

#[tokio::test]
async fn oidc_endpoints_set_no_store_and_logout_honors_cookie_secure_env() {
    if let Ok(case) = std::env::var(LOGOUT_ENV_CASE) {
        match case.as_str() {
            "secure_true" => assert_secure_oidc_endpoints_child().await,
            "unconfigured" => assert_unconfigured_oidc_endpoints_child().await,
            _ => panic!("unexpected OIDC test case"),
        }
        println!("{LOGOUT_MARKER}");
        return;
    }
    let exe = std::env::current_exe().expect("resolve test executable");
    let (_, module) = module_path!().split_once("::").expect("split module path");
    let test_name =
        format!("{module}::oidc_endpoints_set_no_store_and_logout_honors_cookie_secure_env");
    for env in [OIDC_SECURE_ENV, &[(LOGOUT_ENV_CASE, "unconfigured")]] {
        let mut cmd = tokio::process::Command::new(&exe);
        for key in OIDC_ENV_KEYS {
            cmd.env_remove(key);
        }
        let output = cmd
            .args(["--exact", &test_name, "--nocapture", "--color=never"])
            .envs(env.iter().copied())
            .kill_on_drop(true)
            .output()
            .await
            .expect("spawn OIDC logout subprocess");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains(LOGOUT_MARKER),
            "OIDC logout subprocess failed:\n{stdout}\n{stderr}"
        );
    }
}
