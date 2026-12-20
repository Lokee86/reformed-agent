use std::collections::HashSet;

use axum::http::header::{COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::Mac;
use serde_json::{json, Value};

use super::config::{oidc_public_status, parse_bool_flag};
use super::cookies::{clear_cookie, redirect_with_cookie, sign_json, verify_signed_json};
use super::validate::{
    discovery_url_for_issuer, parse_allowed_origin, sanitize_return_to, validate_endpoint_url,
    validate_issuer_url, validate_override_triple, validate_provider_metadata,
};
use super::*;

pub(super) fn sample_config() -> DashboardOidcConfig {
    DashboardOidcConfig {
        issuer: "https://issuer.example".to_string(),
        client_id: "hermes-dashboard".to_string(),
        client_secret: Some("super-secret-client-canary".to_string()),
        redirect_uri: "http://127.0.0.1:8787/auth/oidc/callback".to_string(),
        scopes: vec!["openid".to_string(), "email".to_string()],
        allowed_emails: HashSet::new(),
        allowed_domains: HashSet::new(),
        allowed_endpoint_origins: HashSet::new(),
        session_ttl_seconds: 3600,
        authorization_endpoint: Some("https://issuer.example/authorize".to_string()),
        token_endpoint: Some("https://issuer.example/token".to_string()),
        jwks_uri: Some("https://issuer.example/jwks".to_string()),
        cookie_secure: false,
        session_secret: b"0123456789abcdef-session-canary".to_vec(),
    }
}

#[test]
fn signed_session_cookie_round_trips_and_checks_issuer() {
    let mut cfg = sample_config();
    let session = DashboardSessionClaims {
        sub: "user-1".to_string(),
        email: Some("user@example.com".to_string()),
        name: Some("User".to_string()),
        iss: cfg.issuer.clone(),
        exp: jiff::Timestamp::now().as_second() + 60,
    };
    let signed = sign_json(&session, cfg.session_secret());
    let mut headers = HeaderMap::new();
    headers.insert(
        COOKIE,
        HeaderValue::from_str(&format!("{SESSION_COOKIE}={signed}")).unwrap(),
    );
    assert_eq!(
        verify_session_from_headers(&headers, &cfg).unwrap().sub,
        "user-1"
    );
    cfg.issuer = "https://other-issuer.example".to_string();
    assert_eq!(
        verify_session_from_headers(&headers, &cfg).unwrap_err(),
        "session issuer mismatch"
    );
}

#[test]
fn signed_cookie_rejects_malformed_signature_body_and_payload() {
    let cfg = sample_config();
    let secret = cfg.session_secret();
    let signed = sign_json(&json!({"unexpected": true}), secret);
    let (body_b64, _) = signed.split_once('.').unwrap();
    assert_eq!(
        verify_signed_json::<DashboardSessionClaims>(&format!("{body_b64}.***"), secret)
            .unwrap_err(),
        "signed cookie signature is malformed"
    );
    assert_eq!(
        verify_signed_json::<DashboardSessionClaims>(&format!("{body_b64}.AAAA"), secret)
            .unwrap_err(),
        "signed cookie signature mismatch"
    );
    assert_eq!(
        verify_signed_json::<DashboardSessionClaims>(&signed, secret).unwrap_err(),
        "signed cookie payload invalid"
    );
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret).unwrap();
    mac.update(b"***");
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    assert_eq!(
        verify_signed_json::<Value>(&format!("***.{sig}"), secret).unwrap_err(),
        "signed cookie body is malformed"
    );
}

#[test]
fn authorization_url_enforces_pkce_and_rejects_param_collisions() {
    let cfg = sample_config();
    let ep = validate_endpoint_url(
        "https://issuer.example/authorize?prompt=login",
        "authorization_endpoint",
    )
    .unwrap();
    let nonce = Uuid::new_v4().simple().to_string();
    let url = build_authorization_url(&cfg, &ep, "state-1", &nonce, "challenge-1").unwrap();
    for needle in [
        "prompt=login",
        "response_type=code",
        "client_id=hermes-dashboard",
        "code_challenge=challenge-1",
        "code_challenge_method=S256",
        &format!("nonce={nonce}"),
    ] {
        assert!(url.contains(needle));
    }
    for colliding in [
        "https://issuer.example/authorize?state=evil",
        "https://issuer.example/authorize?%73tate=evil",
        "https://issuer.example/authorize?code_challenge=evil",
    ] {
        let bad_ep = validate_endpoint_url(colliding, "authorization_endpoint").unwrap();
        assert_eq!(
            build_authorization_url(&cfg, &bad_ep, "s", &nonce, "c").unwrap_err(),
            "OIDC authorization_endpoint URL contains a reserved query parameter"
        );
    }
}

#[test]
fn return_to_and_session_ttl_overflow_fail_closed() {
    assert_eq!(sanitize_return_to(Some("/dashboard")), "/dashboard");
    assert_eq!(
        sanitize_return_to(Some("/dashboard?tab=chat")),
        "/dashboard?tab=chat"
    );
    for rejected in [
        None,
        Some(""),
        Some(" /dashboard"),
        Some("/dash board"),
        Some("https://evil.example"),
        Some("//evil.example"),
        Some("/\\evil.example"),
        Some("/path\\escape"),
        Some("/\r\nX-Inject: 1"),
        Some("/\t/evil.example"),
        Some("/\0evil"),
    ] {
        assert_eq!(sanitize_return_to(rejected), "/");
    }

    let mut cfg = sample_config();
    cfg.session_ttl_seconds = i64::MAX;
    let claims = DashboardIdTokenClaims {
        iss: cfg.issuer.clone(),
        sub: "u1".into(),
        aud: Audience::One(cfg.client_id.clone()),
        exp: 4_102_444_800,
        iat: Some(1_700_000_000),
        nbf: None,
        azp: None,
        nonce: None,
        email: None,
        email_verified: None,
        name: None,
    };
    let resp = build_session_redirect(&cfg, claims, "/");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn raw_url_validation_rejects_credentials_and_malformed_authority() {
    let mut with_creds = String::from("https://alice:secret");
    with_creds.push('@');
    with_creds.push_str("issuer.example");
    let mut empty_userinfo = String::from("http://");
    empty_userinfo.push('@');
    empty_userinfo.push_str("127.0.0.1");
    for cred_url in [&with_creds, &empty_userinfo] {
        assert_eq!(
            validate_issuer_url(cred_url).unwrap_err(),
            "OIDC issuer URL must not contain credentials"
        );
    }
    let mut triple_slash_at = String::from("https:///");
    triple_slash_at.push('@');
    triple_slash_at.push_str("issuer.example:0443/a");
    for invalid in [
        "",
        " https://issuer.example",
        "https://issuer.example ",
        "https://issuer.example\r\n",
        "https://issuer.example\\path",
        "http:/localhost:8080",
        "https://",
        &triple_slash_at,
        "https://%6cocalhost",
        "https://[::1",
        "http://[::1]extra",
        "http://[::1]:0",
        "http://[::g]:8080",
        "https://issuer.example:",
        "https://issuer.example:0",
        "https://issuer.example:0443",
        "https://issuer.example:+443",
        "https://issuer.example:99999",
    ] {
        assert_eq!(
            validate_issuer_url(invalid).unwrap_err(),
            "OIDC issuer URL is invalid"
        );
    }
}

#[test]
fn raw_url_validation_rejects_non_canonical_loopback_aliases() {
    for alias in [
        "https://127.1",
        "https://127.0.0.2",
        "https://[::0:1]",
        "https://[::ffff:127.0.0.1]",
        "https://localhost.",
        "http://127.1:8080",
        "http://[::ffff:127.0.0.1]:8080",
        "http://localhost.:8080",
    ] {
        assert_eq!(
            validate_issuer_url(alias).unwrap_err(),
            "OIDC issuer URL is invalid"
        );
    }
}

#[test]
fn raw_url_validation_rejects_disallowed_components_and_schemes() {
    assert_eq!(
        validate_issuer_url("https://issuer.example?q=1").unwrap_err(),
        "OIDC issuer URL contains a disallowed component"
    );
    assert_eq!(
        validate_issuer_url("https://issuer.example#frag").unwrap_err(),
        "OIDC issuer URL contains a disallowed component"
    );
    assert_eq!(
        validate_endpoint_url("javascript:alert(1)", "authorization_endpoint").unwrap_err(),
        "OIDC authorization_endpoint URL is invalid"
    );
    assert_eq!(
        validate_endpoint_url("ftp://issuer.example/auth", "authorization_endpoint").unwrap_err(),
        "OIDC authorization_endpoint URL must use HTTPS or loopback HTTP"
    );
}

#[test]
fn loopback_and_discovery_path_and_allowed_origin_rules_hold() {
    for non_loopback_http in ["http://issuer.example", "http://0.0.0.0:8080"] {
        assert_eq!(
            validate_issuer_url(non_loopback_http).unwrap_err(),
            "OIDC issuer URL must use HTTPS outside loopback"
        );
    }
    let ipv4 = validate_issuer_url("http://127.0.0.1").unwrap();
    assert!(ipv4.is_loopback && !ipv4.is_localhost_domain && ipv4.port == 80);
    let ipv6 = validate_issuer_url("http://[::1]:8080").unwrap();
    assert!(ipv6.is_loopback && !ipv6.is_localhost_domain && ipv6.port == 8080);
    let ipv6_default = validate_issuer_url("https://[::1]").unwrap();
    assert!(ipv6_default.is_loopback && ipv6_default.port == 443);
    let https_local = validate_issuer_url("https://localhost").unwrap();
    assert!(https_local.is_loopback && https_local.is_localhost_domain && https_local.port == 443);

    let disc = discovery_url_for_issuer("https://issuer.example/tenant///").unwrap();
    assert_eq!(
        disc.url.as_str(),
        "https://issuer.example/tenant/.well-known/openid-configuration"
    );
    assert_eq!(
        parse_allowed_origin("https://cdn.example/").unwrap(),
        "https://cdn.example"
    );
    assert_eq!(
        parse_allowed_origin("https://cdn.example/sub").unwrap_err(),
        "OIDC allowed_endpoint_origin must not contain a path"
    );
}

#[test]
fn override_triple_enforces_completeness_https_and_query_rules() {
    let issuer = validate_issuer_url("https://issuer.example").unwrap();
    let empty = HashSet::new();
    assert!(validate_override_triple(&issuer, &empty, None, None, None)
        .unwrap()
        .is_none());
    let partial = validate_override_triple(
        &issuer,
        &empty,
        Some("https://issuer.example/a"),
        Some("https://issuer.example/t"),
        None,
    );
    assert!(partial.unwrap_err().contains("must specify all"));

    let allowed = HashSet::from([
        "https://auth.partner.example".to_string(),
        "http://127.0.0.1:9000".to_string(),
    ]);
    assert_eq!(
        validate_override_triple(
            &issuer,
            &allowed,
            Some("https://auth.partner.example/a"),
            Some("http://127.0.0.1:9000/t"),
            Some("https://issuer.example/j"),
        )
        .unwrap_err(),
        "OIDC token_endpoint URL must use HTTPS"
    );
    assert_eq!(
        validate_override_triple(
            &issuer,
            &empty,
            Some("https://issuer.example/a?redirect_uri=https://evil.example"),
            Some("https://issuer.example/t"),
            Some("https://issuer.example/j"),
        )
        .unwrap_err(),
        "OIDC authorization_endpoint URL contains a reserved query parameter"
    );
}

#[test]
fn override_triple_enforces_cross_origin_allowlist() {
    let issuer = validate_issuer_url("https://issuer.example").unwrap();
    let empty = HashSet::new();
    assert_eq!(
        validate_override_triple(
            &issuer,
            &empty,
            Some("https://auth.partner.example/a"),
            Some("https://issuer.example/t"),
            Some("https://issuer.example/j"),
        )
        .unwrap_err(),
        "OIDC authorization_endpoint origin is not allowed"
    );
    let allowed = HashSet::from(["https://auth.partner.example".to_string()]);
    let ok = validate_override_triple(
        &issuer,
        &allowed,
        Some("https://auth.partner.example/a"),
        Some("https://auth.partner.example/t"),
        Some("https://issuer.example/j"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(ok.token.url.as_str(), "https://auth.partner.example/t");
    assert!(format!("{ok:?}").contains("ValidatedMetadata"));
}

#[test]
fn metadata_issuer_and_auth_query_validation_fail_closed() {
    let empty = HashSet::new();
    let meta = OidcProviderMetadata {
        issuer: "https://issuer.example".to_string(),
        authorization_endpoint: "https://issuer.example/a".to_string(),
        token_endpoint: "https://issuer.example/t".to_string(),
        jwks_uri: "https://issuer.example/j".to_string(),
    };
    assert_eq!(
        validate_provider_metadata(&meta, "https://issuer.example/", &empty).unwrap_err(),
        "OIDC discovery issuer mismatch"
    );
    let bad_auth_meta = OidcProviderMetadata {
        authorization_endpoint: "https://issuer.example/a?state=evil".to_string(),
        ..meta
    };
    assert_eq!(
        validate_provider_metadata(&bad_auth_meta, "https://issuer.example", &empty).unwrap_err(),
        "OIDC authorization_endpoint URL contains a reserved query parameter"
    );
}

#[test]
fn debug_status_and_sensitive_headers_redact_secrets_queries_and_fragments() {
    assert_eq!(parse_bool_flag("yes"), Some(true));
    assert_eq!(parse_bool_flag("off"), Some(false));
    assert_eq!(parse_bool_flag("maybe"), None);

    let mut cfg = sample_config();
    cfg.redirect_uri =
        "https://app.example/cb?tok=redirect-query-canary#redirect-frag-canary".into();
    let cfg_dbg = format!("{cfg:?}");
    let status = oidc_public_status(&cfg).to_string();
    for secret in [
        "super-secret-client-canary",
        "session-canary",
        "redirect-query-canary",
        "redirect-frag-canary",
    ] {
        assert!(!cfg_dbg.contains(secret));
        assert!(!status.contains(secret));
    }

    let meta = OidcProviderMetadata {
        issuer: "https://issuer.example#iss-frag-canary".into(),
        authorization_endpoint: "https://issuer.example/a?k=auth-q-canary#auth-frag-canary".into(),
        token_endpoint: "https://issuer.example/t?k=tok-q-canary#tok-frag-canary".into(),
        jwks_uri: "https://issuer.example/j?k=jwks-q-canary#jwks-frag-canary".into(),
    };
    let meta_dbg = format!("{meta:?}");
    for needle in [
        "iss-frag-canary",
        "auth-q-canary",
        "auth-frag-canary",
        "tok-q-canary",
        "tok-frag-canary",
        "jwks-q-canary",
        "jwks-frag-canary",
    ] {
        assert!(!meta_dbg.contains(needle));
    }
}

#[test]
fn redirect_and_clear_cookies_mark_location_and_all_set_cookie_sensitive() {
    let mut resp = redirect_with_cookie(
        "https://issuer.example/a?state=loc-state-canary#loc-frag-canary",
        "hermes_dashboard_session=cookie-secret-canary; HttpOnly",
    );
    clear_cookie(&mut resp, LOGIN_COOKIE);
    assert!(resp.headers()[LOCATION].is_sensitive());
    let cookies: Vec<_> = resp.headers().get_all(SET_COOKIE).iter().collect();
    assert_eq!(cookies.len(), 2);
    assert!(cookies.iter().all(|v| v.is_sensitive()));
    let resp_dbg = format!("{resp:?}");
    assert!(!resp_dbg.contains("loc-state-canary"));
    assert!(!resp_dbg.contains("loc-frag-canary"));
    assert!(!resp_dbg.contains("cookie-secret-canary"));
}

#[test]
fn token_callback_and_endpoint_debug_redact_fields() {
    let tok_resp = OidcTokenResponse {
        id_token: "id-token-canary".into(),
        access_token: Some("access-token-canary".into()),
        token_type: Some("Bearer".into()),
        expires_in: Some(60),
        refresh_token: Some("refresh-token-canary".into()),
    };
    let tok_dbg = format!("{tok_resp:?}");
    for needle in [
        "id-token-canary",
        "access-token-canary",
        "refresh-token-canary",
    ] {
        assert!(!tok_dbg.contains(needle));
    }
    let cb = OidcCallbackParams {
        code: Some("code-canary".into()),
        state: Some("state-canary".into()),
        error: Some("err-canary".into()),
        error_description: Some("desc-canary".into()),
    };
    let cb_dbg = format!("{cb:?}");
    for needle in ["code-canary", "state-canary", "err-canary", "desc-canary"] {
        assert!(!cb_dbg.contains(needle));
    }
    let ep = validate_endpoint_url(
        "https://issuer.example/authorize?secret=ep-query-canary",
        "authorization_endpoint",
    )
    .unwrap();
    assert!(!format!("{ep:?}").contains("ep-query-canary"));
}
