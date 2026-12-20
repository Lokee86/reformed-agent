//! Rust-native dashboard OpenID Connect auth.
//!
//! This is intentionally scoped to dashboard/API-server auth and keeps machine
//! access via `HERMES_HTTP_API_KEY` working as a bearer-token bypass in the
//! request guard.

mod config;
mod cookies;
mod http_client;
mod jwt;
mod validate;

use std::collections::HashSet;
use std::fmt;

use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use jsonwebtoken::jwk::JwkSet;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::time::Instant;
use uuid::Uuid;

use self::config::oidc_public_status;
#[cfg(test)]
use self::config::DEFAULT_SESSION_TTL_SECONDS;
use self::cookies::{
    clear_cookie_with_security, cookie_value, json_response, redirect_with_cookie, sign_cookie,
    verify_signed_json,
};
use self::http_client::{
    compute_deadline, get_bounded_json, post_form_bounded_json, OidcHttpPolicy,
};
use self::jwt::claim_allowed;
use self::validate::{
    discovery_url_for_issuer, sanitize_return_to, validate_authorization_query,
    validate_callback_param, validate_endpoint_url, validate_issuer_url, validate_override_triple,
    validate_provider_metadata, ValidatedEndpoint, ValidatedMetadata,
};

pub use self::config::{
    Audience, DashboardAuthConfig, DashboardAuthMode, DashboardIdTokenClaims, DashboardOidcConfig,
    DashboardSessionClaims, OidcProviderMetadata, OidcTokenResponse,
};
#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
pub(crate) use self::cookies::sign_json;
pub use self::cookies::verify_session_from_headers;
pub use self::jwt::verify_id_token_with_jwks;

const SESSION_COOKIE: &str = "hermes_dashboard_session";
const LOGIN_COOKIE: &str = "hermes_dashboard_oidc_login";

#[derive(Clone, Deserialize, Serialize)]
struct LoginCookie {
    state: String,
    nonce: String,
    code_verifier: String,
    return_to: String,
    exp: i64,
}

#[derive(Debug, Deserialize)]
pub struct OidcLoginParams {
    #[serde(default)]
    return_to: Option<String>,
}

#[derive(Deserialize)]
pub struct OidcCallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    #[allow(dead_code)]
    error_description: Option<String>,
}

impl fmt::Debug for OidcCallbackParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcCallbackParams")
            .field("code", &self.code.as_ref().map(|_| "<redacted>"))
            .field("state", &self.state.as_ref().map(|_| "<redacted>"))
            .field("error_present", &self.error.is_some())
            .field(
                "error_description_present",
                &self.error_description.is_some(),
            )
            .finish()
    }
}

pub fn oidc_exempt_path(path: &str) -> bool {
    path == "/auth/status"
        || path == "/auth/logout"
        || path == "/auth/oidc/login"
        || path == "/auth/oidc/callback"
}

#[tracing::instrument(skip_all)]
pub async fn auth_status(headers: HeaderMap) -> Response {
    let auth = DashboardAuthConfig::from_env();
    let mut authenticated = false;
    let mut identity = Value::Null;
    if let Some(ref oidc) = auth.oidc {
        if let Ok(session) = verify_session_from_headers(&headers, oidc) {
            authenticated = true;
            identity = json!({
                "sub": session.sub,
                "email": session.email,
                "name": session.name,
                "issuer": session.iss,
                "expires_at_unix": session.exp,
            });
        }
    }
    json_response(
        StatusCode::OK,
        json!({
            "status": "ok",
            "mode": auth.mode.as_str(),
            "configured": auth.config_error.is_none(),
            "config_error": auth.config_error,
            "authenticated": authenticated,
            "identity": identity,
            "oidc": auth.oidc.as_ref().map(oidc_public_status),
        }),
    )
}

pub async fn auth_logout() -> Response {
    let secure = DashboardAuthConfig::from_env()
        .oidc
        .is_some_and(|oidc| oidc.cookie_secure);
    let mut response = json_response(StatusCode::OK, json!({"status": "ok", "logged_out": true}));
    clear_cookie_with_security(&mut response, SESSION_COOKIE, secure);
    clear_cookie_with_security(&mut response, LOGIN_COOKIE, secure);
    response
}

#[tracing::instrument(skip_all)]
pub async fn oidc_login(Query(params): Query<OidcLoginParams>) -> Response {
    let auth = DashboardAuthConfig::from_env();
    let Some(oidc) = auth.oidc else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": auth.config_error.unwrap_or_else(|| "dashboard OIDC is not configured".to_string())}),
        );
    };
    oidc_login_with_policy(&oidc, &params, &OidcHttpPolicy::default()).await
}

async fn prepare_login_redirect(
    oidc: &DashboardOidcConfig,
    params: &OidcLoginParams,
    policy: &OidcHttpPolicy,
) -> Result<(String, String), String> {
    let deadline = compute_deadline(policy.total_timeout)?;
    let metadata = resolve_metadata(oidc, policy, deadline).await?;
    let pkce = hermes_auth::generate_pkce_pair();
    let state = Uuid::new_v4().to_string();
    let nonce = Uuid::new_v4().to_string();
    let login = LoginCookie {
        state: state.clone(),
        nonce: nonce.clone(),
        code_verifier: pkce.verifier,
        return_to: sanitize_return_to(params.return_to.as_deref()),
        exp: jiff::Timestamp::now().as_second() + 10 * 60,
    };
    let login_cookie = sign_cookie(
        LOGIN_COOKIE,
        &login,
        oidc.session_secret(),
        10 * 60,
        oidc.cookie_secure,
    );
    let auth_url = build_authorization_url(
        oidc,
        &metadata.authorization,
        &state,
        &nonce,
        &pkce.challenge,
    )
    .expect("authorization endpoint query validated");
    Ok((auth_url, login_cookie))
}

async fn oidc_login_with_policy(
    oidc: &DashboardOidcConfig,
    params: &OidcLoginParams,
    policy: &OidcHttpPolicy,
) -> Response {
    match prepare_login_redirect(oidc, params, policy).await {
        Ok((auth_url, login_cookie)) => redirect_with_cookie(&auth_url, &login_cookie),
        Err(err) => json_response(StatusCode::SERVICE_UNAVAILABLE, json!({"error": err})),
    }
}

fn validate_callback_login(
    headers: &HeaderMap,
    oidc: &DashboardOidcConfig,
    state: &str,
) -> Result<LoginCookie, String> {
    let raw_login = cookie_value(headers, LOGIN_COOKIE)
        .ok_or_else(|| "missing OIDC login cookie".to_string())?;
    let login: LoginCookie = verify_signed_json(raw_login, oidc.session_secret())?;
    if login.exp <= jiff::Timestamp::now().as_second() {
        return Err("OIDC login cookie expired".to_string());
    }
    if !bool::from(login.state.as_bytes().ct_eq(state.as_bytes())) {
        return Err("OIDC state mismatch".to_string());
    }
    Ok(login)
}

#[tracing::instrument(skip_all)]
pub async fn oidc_callback(
    Query(params): Query<OidcCallbackParams>,
    headers: HeaderMap,
) -> Response {
    let auth = DashboardAuthConfig::from_env();
    let secure = auth.oidc.as_ref().is_some_and(|oidc| oidc.cookie_secure);
    let fail = |status, err: &str| callback_error_response(status, err, secure);
    if params.error.is_some() {
        return fail(
            StatusCode::UNAUTHORIZED,
            "OIDC provider rejected authorization",
        );
    }
    let code = match validate_callback_param(params.code.as_deref(), "code") {
        Ok(code) => code,
        Err(err) => return fail(StatusCode::BAD_REQUEST, &err),
    };
    let state = match validate_callback_param(params.state.as_deref(), "state") {
        Ok(state) => state,
        Err(err) => return fail(StatusCode::BAD_REQUEST, &err),
    };
    let Some(oidc) = auth.oidc else {
        let err = auth
            .config_error
            .unwrap_or_else(|| "dashboard OIDC is not configured".to_string());
        return fail(StatusCode::SERVICE_UNAVAILABLE, &err);
    };
    let login = match validate_callback_login(&headers, &oidc, state) {
        Ok(login) => login,
        Err(err) => return fail(StatusCode::UNAUTHORIZED, &err),
    };
    complete_oidc_callback(&oidc, &login, code, &OidcHttpPolicy::default()).await
}

fn callback_error_response(status: StatusCode, error: &str, cookie_secure: bool) -> Response {
    let mut response = json_response(status, json!({"error": error}));
    clear_cookie_with_security(&mut response, LOGIN_COOKIE, cookie_secure);
    response
}

fn build_session_redirect(
    oidc: &DashboardOidcConfig,
    claims: DashboardIdTokenClaims,
    return_to: &str,
) -> Response {
    let Some(exp) = (oidc.session_ttl_seconds > 0)
        .then(|| {
            jiff::Timestamp::now()
                .as_second()
                .checked_add(oidc.session_ttl_seconds)
        })
        .flatten()
    else {
        return callback_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "OIDC session TTL is invalid",
            oidc.cookie_secure,
        );
    };
    let session = DashboardSessionClaims {
        sub: claims.sub,
        email: claims.email,
        name: claims.name,
        iss: claims.iss,
        exp,
    };
    let session_cookie = sign_cookie(
        SESSION_COOKIE,
        &session,
        oidc.session_secret(),
        oidc.session_ttl_seconds,
        oidc.cookie_secure,
    );
    let safe_return = sanitize_return_to(Some(return_to));
    let mut response = redirect_with_cookie(&safe_return, &session_cookie);
    clear_cookie_with_security(&mut response, LOGIN_COOKIE, oidc.cookie_secure);
    response
}

async fn run_callback_exchange(
    oidc: &DashboardOidcConfig,
    login: &LoginCookie,
    code: &str,
    policy: &OidcHttpPolicy,
) -> Result<DashboardIdTokenClaims, (StatusCode, String)> {
    let deadline =
        compute_deadline(policy.total_timeout).map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e))?;
    let metadata = resolve_metadata(oidc, policy, deadline)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e))?;
    let token = exchange_code(
        oidc,
        &metadata.token,
        code,
        &login.code_verifier,
        policy,
        deadline,
    )
    .await
    .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    verify_id_token(
        &token.id_token,
        oidc,
        &metadata.jwks,
        Some(&login.nonce),
        policy,
        deadline,
    )
    .await
    .map_err(|e| (StatusCode::UNAUTHORIZED, e))
}

async fn complete_oidc_callback(
    oidc: &DashboardOidcConfig,
    login: &LoginCookie,
    code: &str,
    policy: &OidcHttpPolicy,
) -> Response {
    let claims = match run_callback_exchange(oidc, login, code, policy).await {
        Ok(claims) => claims,
        Err((status, err)) => return callback_error_response(status, &err, oidc.cookie_secure),
    };
    if !claim_allowed(&claims, oidc) {
        return callback_error_response(
            StatusCode::FORBIDDEN,
            "OIDC identity is not allowlisted",
            oidc.cookie_secure,
        );
    }
    build_session_redirect(oidc, claims, &login.return_to)
}

#[tracing::instrument(skip_all)]
pub async fn discover_oidc_metadata(issuer: &str) -> Result<OidcProviderMetadata, String> {
    let policy = OidcHttpPolicy::default();
    let deadline = compute_deadline(policy.total_timeout)?;
    let (metadata, _) =
        discover_oidc_metadata_with_policy(issuer, &HashSet::new(), &policy, deadline).await?;
    Ok(metadata)
}

async fn discover_oidc_metadata_with_policy(
    issuer: &str,
    allowed_origins: &HashSet<String>,
    policy: &OidcHttpPolicy,
    deadline: Instant,
) -> Result<(OidcProviderMetadata, ValidatedMetadata), String> {
    let discovery_url = discovery_url_for_issuer(issuer)?;
    let metadata: OidcProviderMetadata = get_bounded_json(
        &discovery_url,
        "discovery",
        policy.max_discovery_bytes,
        policy,
        deadline,
    )
    .await?;
    let validated = validate_provider_metadata(&metadata, issuer, allowed_origins)?;
    Ok((metadata, validated))
}

async fn resolve_metadata(
    config: &DashboardOidcConfig,
    policy: &OidcHttpPolicy,
    deadline: Instant,
) -> Result<ValidatedMetadata, String> {
    let issuer = validate_issuer_url(&config.issuer)?;
    validate_endpoint_url(&config.redirect_uri, "redirect_uri")?;
    if let Some(validated) = validate_override_triple(
        &issuer,
        &config.allowed_endpoint_origins,
        config.authorization_endpoint.as_deref(),
        config.token_endpoint.as_deref(),
        config.jwks_uri.as_deref(),
    )? {
        return Ok(validated);
    }
    let (_, validated) = discover_oidc_metadata_with_policy(
        &config.issuer,
        &config.allowed_endpoint_origins,
        policy,
        deadline,
    )
    .await?;
    Ok(validated)
}

fn build_authorization_url(
    config: &DashboardOidcConfig,
    endpoint: &ValidatedEndpoint,
    state: &str,
    nonce: &str,
    code_challenge: &str,
) -> Result<String, String> {
    validate_authorization_query(&endpoint.url)?;
    let mut url = endpoint.url.clone();
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &config.client_id)
        .append_pair("redirect_uri", &config.redirect_uri)
        .append_pair("scope", &config.scopes.join(" "))
        .append_pair("state", state)
        .append_pair("nonce", nonce)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url.to_string())
}

async fn exchange_code(
    config: &DashboardOidcConfig,
    token_endpoint: &ValidatedEndpoint,
    code: &str,
    code_verifier: &str,
    policy: &OidcHttpPolicy,
    deadline: Instant,
) -> Result<OidcTokenResponse, String> {
    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("client_id", config.client_id.clone()),
        ("code", code.to_string()),
        ("redirect_uri", config.redirect_uri.clone()),
        ("code_verifier", code_verifier.to_string()),
    ];
    if let Some(secret) = config.client_secret.as_deref() {
        form.push(("client_secret", secret.to_string()));
    }
    post_form_bounded_json(
        token_endpoint,
        &form,
        "token exchange",
        policy.max_token_bytes,
        policy,
        deadline,
    )
    .await
}

async fn verify_id_token(
    token: &str,
    config: &DashboardOidcConfig,
    jwks_endpoint: &ValidatedEndpoint,
    expected_nonce: Option<&str>,
    policy: &OidcHttpPolicy,
    deadline: Instant,
) -> Result<DashboardIdTokenClaims, String> {
    let jwks: JwkSet = get_bounded_json(
        jwks_endpoint,
        "JWKS",
        policy.max_jwks_bytes,
        policy,
        deadline,
    )
    .await?;
    verify_id_token_with_jwks(token, &jwks, config, expected_nonce)
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "dashboard_oidc_coverage_gen.rs"]
mod coverage_gen;

#[cfg(test)]
#[path = "dashboard_oidc/http_tests.rs"]
mod http_tests;

#[cfg(test)]
#[path = "dashboard_oidc/http_deadline_tests.rs"]
mod http_deadline_tests;

#[cfg(test)]
#[path = "dashboard_oidc/http_policy_tests.rs"]
mod http_policy_tests;

#[cfg(test)]
#[path = "dashboard_oidc/jwt_tests.rs"]
mod jwt_tests;

#[cfg(test)]
#[path = "dashboard_oidc/validate_tests.rs"]
mod validate_tests;

#[cfg(test)]
#[path = "dashboard_oidc/oidc_security_tests.rs"]
mod oidc_security_tests;
