//! Optional Bearer API key, IP allowlist, and per-IP rate limiting for `hermes-http`.
//!
//! Environment:
//! - `HERMES_HTTP_API_KEY` — if set, require `Authorization: Bearer <key>` for all routes except `/health`, and `/metrics` unless `HERMES_HTTP_METRICS_REQUIRE_AUTH=1`.
//! - `HERMES_HTTP_ALLOWED_IPS` — comma-separated client IPs (e.g. `127.0.0.1,::1`). When set, only these IPs may access routes other than `/health` (metrics follow the same rule unless exempt below). Entries are single addresses: CIDR ranges and zone ids are unsupported, and each invalid entry is ignored with a warning. A value with no valid IP denies every client. An IPv4-mapped address (`::ffff:127.0.0.1`) and its IPv4 form match each other.
//! - `HERMES_HTTP_RATE_LIMIT_PER_MINUTE` — max requests per client per rolling 60s window (0 = disabled). A client is the TCP peer's IPv4 address or IPv6 /64; forwarded headers are ignored, so all clients behind a reverse proxy share one budget. When 16,384 clients are tracked, further new clients are admitted untracked until entries expire.
//! - `HERMES_HTTP_METRICS_REQUIRE_AUTH` — set to `1` to protect `/metrics` with the same Bearer rules.
//!
//! Policy admin routes (`/v1/policy/*`):
//! - `HERMES_POLICY_ADMIN_TOKEN` — preferred shared secret; mutating routes require header `X-Hermes-Policy-Admin: <same value>` (same env var for CLI `/policy`).
//! - `HERMES_HTTP_POLICY_ADMIN_KEY` — legacy alias for the same secret if `HERMES_POLICY_ADMIN_TOKEN` is unset.
//! - `HERMES_HTTP_POLICY_REQUIRE_ADMIN=1` — reject policy mutations with 503 unless an admin secret is configured (see above).
//! - `HERMES_HTTP_POLICY_ALLOWED_ACTORS` — comma-separated allowlist for JSON field `actor` on policy mutations; when non-empty, unknown actors get 403.
//! - `HERMES_HTTP_POLICY_EXPORT_REQUIRE_ADMIN=1` — require `X-Hermes-Policy-Admin` on `GET /v1/policy/export` (requires admin secret env to be set).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, Request, Response, StatusCode};
use axum::middleware::Next;
use axum::response::IntoResponse;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;

use crate::dashboard_oidc::{self, DashboardAuthConfig};

#[derive(Clone)]
pub struct HttpSecurity {
    pub api_key: Option<Arc<str>>,
    pub metrics_require_auth: bool,
    pub rate_limit_per_minute: u32,
    /// When `Some`, client IP must be in this set (not applied to `/health`); empty denies all.
    pub allowed_ips: Option<Vec<IpAddr>>,
    pub dashboard_auth: DashboardAuthConfig,
}

/// Guards policy lifecycle HTTP APIs (admin token + actor allowlist).
#[derive(Clone, Default)]
pub struct PolicyGuardConfig {
    /// When set, mutating routes require `X-Hermes-Policy-Admin` matching this value.
    pub admin_key: Option<Arc<str>>,
    /// When true and `admin_key` is missing, policy mutations return 503.
    pub require_admin: bool,
    /// When non-empty, JSON `actor` must be one of these (trimmed, exact match).
    pub allowed_actors: Vec<String>,
    /// When true, `GET /v1/policy/export` requires a valid `X-Hermes-Policy-Admin` header.
    pub export_require_admin: bool,
}

impl PolicyGuardConfig {
    pub fn from_env() -> Self {
        let admin_key = std::env::var("HERMES_POLICY_ADMIN_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("HERMES_HTTP_POLICY_ADMIN_KEY")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .map(|s| Arc::from(s.into_boxed_str()));
        let require_admin = std::env::var("HERMES_HTTP_POLICY_REQUIRE_ADMIN")
            .ok()
            .as_deref()
            == Some("1");
        let export_require_admin = std::env::var("HERMES_HTTP_POLICY_EXPORT_REQUIRE_ADMIN")
            .ok()
            .as_deref()
            == Some("1");
        let allowed_actors: Vec<String> = std::env::var("HERMES_HTTP_POLICY_ALLOWED_ACTORS")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            admin_key,
            require_admin,
            allowed_actors,
            export_require_admin,
        }
    }

    /// Validate `actor` for policy mutation bodies.
    pub fn check_actor(&self, actor: &str) -> Result<(), &'static str> {
        let actor = actor.trim();
        if actor.is_empty() {
            return Err("actor must be non-empty");
        }
        if !self.allowed_actors.is_empty() && !self.allowed_actors.iter().any(|a| a == actor) {
            return Err("actor not in HERMES_HTTP_POLICY_ALLOWED_ACTORS");
        }
        Ok(())
    }

    /// Require admin header for mutating policy routes.
    pub fn check_mutation_admin(&self, headers: &HeaderMap) -> Result<(), &'static str> {
        if self.require_admin && self.admin_key.is_none() {
            return Err("HERMES_HTTP_POLICY_REQUIRE_ADMIN is set but HERMES_POLICY_ADMIN_TOKEN (or HERMES_HTTP_POLICY_ADMIN_KEY) is empty");
        }
        let Some(ref key) = self.admin_key else {
            return Ok(());
        };
        if !policy_admin_matches(headers, key.as_ref()) {
            return Err("missing or invalid X-Hermes-Policy-Admin");
        }
        Ok(())
    }

    /// Optional admin for read-only export.
    pub fn check_export_admin(&self, headers: &HeaderMap) -> Result<(), &'static str> {
        if !self.export_require_admin {
            return Ok(());
        }
        let Some(ref key) = self.admin_key else {
            return Err("HERMES_HTTP_POLICY_EXPORT_REQUIRE_ADMIN is set but HERMES_POLICY_ADMIN_TOKEN (or HERMES_HTTP_POLICY_ADMIN_KEY) is empty");
        };
        if !policy_admin_matches(headers, key.as_ref()) {
            return Err("missing or invalid X-Hermes-Policy-Admin");
        }
        Ok(())
    }
}

fn policy_admin_matches(headers: &HeaderMap, expected: &str) -> bool {
    header_policy_admin(headers)
        .is_some_and(|got| bool::from(got.as_bytes().ct_eq(expected.as_bytes())))
}

fn header_policy_admin(headers: &HeaderMap) -> Option<&str> {
    const NAME: &str = "x-hermes-policy-admin";
    headers
        .get(NAME)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl HttpSecurity {
    pub fn from_env() -> Self {
        let api_key = std::env::var("HERMES_HTTP_API_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|s| Arc::from(s.into_boxed_str()));
        let metrics_require_auth = std::env::var("HERMES_HTTP_METRICS_REQUIRE_AUTH")
            .ok()
            .as_deref()
            == Some("1");
        let rate_limit_per_minute = std::env::var("HERMES_HTTP_RATE_LIMIT_PER_MINUTE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let allowed_ips = parse_allowed_ips_from_env();
        let dashboard_auth = DashboardAuthConfig::from_env();
        Self {
            api_key,
            metrics_require_auth,
            rate_limit_per_minute,
            allowed_ips,
            dashboard_auth,
        }
    }
}

fn parse_allowed_ips_env_value(raw: Option<&str>) -> Option<Vec<IpAddr>> {
    let raw = raw?;
    if raw.trim().is_empty() {
        return None;
    }
    for (entry, position) in raw.split(',').map(str::trim).zip(1..) {
        if !entry.is_empty() && entry.parse::<IpAddr>().is_err() {
            tracing::warn!(
                position,
                "HERMES_HTTP_ALLOWED_IPS entry is not a single IP; ignored"
            );
        }
    }
    let ips = parse_allowed_ips(raw);
    if ips.is_empty() {
        tracing::warn!("HERMES_HTTP_ALLOWED_IPS has no valid IPs; failing closed");
    }
    Some(ips)
}

fn parse_allowed_ips_from_env() -> Option<Vec<IpAddr>> {
    let raw = std::env::var_os("HERMES_HTTP_ALLOWED_IPS")?;
    match raw.to_str() {
        Some(value) => parse_allowed_ips_env_value(Some(value)),
        None => {
            tracing::warn!("HERMES_HTTP_ALLOWED_IPS is not Unicode; failing closed");
            Some(Vec::new())
        }
    }
}

/// Parse a comma-separated IP list (for tests and tooling).
pub fn parse_allowed_ips(raw: &str) -> Vec<IpAddr> {
    raw.split(',')
        .filter_map(|s| s.trim().parse::<IpAddr>().ok())
        .collect()
}

const MAX_TRACKED_KEYS: usize = 16_384;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct RateLimiter {
    inner: Arc<Mutex<LimiterState>>,
    per_minute: u32,
    max_keys: usize,
}

#[derive(Default)]
struct LimiterState {
    buckets: HashMap<String, Vec<Instant>>,
    /// No bucket can empty before this instant, even if a tracked client returns.
    next_expiry: Option<Instant>,
    /// New clients admitted untracked since the last full-table warning.
    untracked: u64,
    last_full_warning: Option<Instant>,
}

impl LimiterState {
    /// Count an untracked admission and warn at most once per window, with counts only.
    fn note_untracked(&mut self, now: Instant, cap: usize) {
        self.untracked += 1;
        if self
            .last_full_warning
            .is_some_and(|t| now.saturating_duration_since(t) < RATE_LIMIT_WINDOW)
        {
            return;
        }
        let (tracked, untracked) = (self.buckets.len(), self.untracked);
        tracing::warn!(
            tracked,
            cap,
            untracked,
            "rate limiter full; new clients untracked"
        );
        self.last_full_warning = Some(now);
        self.untracked = 0;
    }
}

impl RateLimiter {
    pub fn new(per_minute: u32) -> Self {
        Self::with_max_keys(per_minute, MAX_TRACKED_KEYS)
    }

    /// Create a rate limiter with an explicit tracked-key cap.
    pub fn with_max_keys(per_minute: u32, max_keys: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LimiterState::default())),
            per_minute,
            max_keys,
        }
    }

    pub async fn allow(&self, key: String) -> bool {
        self.allow_with_clock(key, Instant::now).await
    }

    #[cfg(test)]
    async fn allow_at(&self, key: String, now: Instant) -> bool {
        self.allow_with_clock(key, || now).await
    }

    async fn allow_with_clock(&self, key: String, clock: impl FnOnce() -> Instant) -> bool {
        if self.per_minute == 0 {
            return true;
        }
        let mut g = self.inner.lock().await;
        let now = clock();
        if let Some(v) = g.buckets.get_mut(&key) {
            v.retain(|t| now.saturating_duration_since(*t) < RATE_LIMIT_WINDOW);
            if v.len() as u32 >= self.per_minute {
                return false;
            }
            v.push(now);
            return true;
        }
        if g.buckets.len() >= self.max_keys {
            if g.next_expiry.is_none_or(|expiry| now >= expiry) {
                prune_expired_buckets(&mut g.buckets, now);
                g.next_expiry = g
                    .buckets
                    .values()
                    .filter_map(|v| v.last())
                    .min()
                    .map(|last| *last + RATE_LIMIT_WINDOW);
            }
            if g.buckets.len() >= self.max_keys {
                // Throttling, not authorisation: a full table must not lock new clients out.
                g.note_untracked(now, self.max_keys);
                return true;
            }
        }
        g.buckets.insert(key, vec![now]);
        true
    }
}

fn prune_expired_buckets(buckets: &mut HashMap<String, Vec<Instant>>, now: Instant) {
    buckets.retain(|_, timestamps| {
        timestamps.retain(|t| now.saturating_duration_since(*t) < RATE_LIMIT_WINDOW);
        !timestamps.is_empty()
    });
}

/// Rate-limit key: the IPv4 address, or the IPv6 /64 so one host cannot rotate addresses.
fn client_key(req: &Request<Body>) -> String {
    match client_ip(req) {
        Some(IpAddr::V6(ip)) => format!(
            "{}/64",
            Ipv6Addr::from_bits(ip.to_bits() & (u128::MAX << 64))
        ),
        Some(ip) => ip.to_string(),
        None => "unknown".to_string(),
    }
}

/// Socket peer address, with IPv4-mapped IPv6 converted to IPv4.
fn client_ip(req: &Request<Body>) -> Option<IpAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip().to_canonical())
}

fn ip_allowed(security: &HttpSecurity, req: &Request<Body>) -> bool {
    let Some(ref allow) = security.allowed_ips else {
        return true;
    };
    let Some(ip) = client_ip(req) else {
        return false;
    };
    allow.iter().any(|entry| entry.to_canonical() == ip)
}

pub async fn request_guard(
    security: Arc<HttpSecurity>,
    rate: Arc<RateLimiter>,
    req: Request<Body>,
    next: Next,
) -> Response<Body> {
    if req.method() == axum::http::Method::OPTIONS {
        return next.run(req).await;
    }

    let path = req.uri().path();
    if path == "/health" {
        return next.run(req).await;
    }
    if path == "/metrics" && !security.metrics_require_auth {
        if !ip_allowed(&security, &req) {
            hermes_telemetry::record_http_reject();
            return (StatusCode::FORBIDDEN, "client IP not in allowlist").into_response();
        }
        return next.run(req).await;
    }

    if !ip_allowed(&security, &req) {
        hermes_telemetry::record_http_reject();
        return (StatusCode::FORBIDDEN, "client IP not in allowlist").into_response();
    }

    if let Some((status, reason)) = request_auth_rejection(&security, path, req.headers()) {
        hermes_telemetry::record_http_reject();
        return (status, reason).into_response();
    }

    let ck = client_key(&req);
    if !rate.allow(ck).await {
        hermes_telemetry::record_http_reject();
        return (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response();
    }

    next.run(req).await
}

fn bearer_authorized(security: &HttpSecurity, headers: &HeaderMap) -> bool {
    security.api_key.as_ref().is_some_and(|key| {
        headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer ").map(str::trim))
            .is_some_and(|token| bool::from(token.as_bytes().ct_eq(key.as_bytes())))
    })
}

fn request_auth_rejection(
    security: &HttpSecurity,
    path: &str,
    headers: &HeaderMap,
) -> Option<(StatusCode, String)> {
    let bearer_ok = bearer_authorized(security, headers);
    if security.dashboard_auth.oidc_enabled()
        && !dashboard_oidc::oidc_exempt_path(path)
        && !bearer_ok
    {
        let Some(ref oidc) = security.dashboard_auth.oidc else {
            let reason = security
                .dashboard_auth
                .config_error
                .clone()
                .unwrap_or_else(|| "dashboard OIDC is not configured".to_string());
            return Some((StatusCode::SERVICE_UNAVAILABLE, reason));
        };
        if let Err(err) = dashboard_oidc::verify_session_from_headers(headers, oidc) {
            return Some((
                StatusCode::UNAUTHORIZED,
                format!("dashboard OIDC session required: {err}"),
            ));
        }
    }

    if security.api_key.is_some() && !bearer_ok && !security.dashboard_auth.oidc_enabled() {
        return Some((
            StatusCode::UNAUTHORIZED,
            "missing or invalid Authorization: Bearer token".to_string(),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard_oidc::DashboardAuthMode;
    use axum::http::HeaderValue;

    #[test]
    fn parse_allowed_ips_trims() {
        let v = parse_allowed_ips(" 127.0.0.1 , ::1 ");
        assert_eq!(v.len(), 2);
        assert!(v.contains(&"127.0.0.1".parse().unwrap()));
        assert!(v.contains(&"::1".parse().unwrap()));
    }

    #[test]
    fn policy_guard_admin_header() {
        let p = PolicyGuardConfig {
            admin_key: Some(Arc::from("secret-token")),
            ..PolicyGuardConfig::default()
        };
        let mut ok = HeaderMap::new();
        ok.insert(
            axum::http::HeaderName::from_static("x-hermes-policy-admin"),
            HeaderValue::from_static("secret-token"),
        );
        assert!(p.check_mutation_admin(&ok).is_ok());

        let bad = HeaderMap::new();
        assert!(p.check_mutation_admin(&bad).is_err());
    }

    #[test]
    fn policy_guard_actor_allowlist() {
        let p = PolicyGuardConfig {
            admin_key: None,
            require_admin: false,
            allowed_actors: vec!["ops".to_string(), "trainer".to_string()],
            export_require_admin: false,
        };
        assert!(p.check_actor("ops").is_ok());
        assert!(p.check_actor("trainer").is_ok());
        assert!(p.check_actor("hacker").is_err());
    }

    #[test]
    fn oidc_auth_fails_closed_but_allows_machine_bearer_and_auth_routes() {
        let security = HttpSecurity {
            api_key: Some(Arc::from("machine-secret")),
            metrics_require_auth: false,
            rate_limit_per_minute: 0,
            allowed_ips: None,
            dashboard_auth: DashboardAuthConfig {
                mode: DashboardAuthMode::Oidc,
                oidc: None,
                config_error: Some("HERMES_DASHBOARD_OIDC_ISSUER is required".to_string()),
            },
        };
        let empty_headers = HeaderMap::new();
        let rejection = request_auth_rejection(&security, "/v1/rpc", &empty_headers)
            .expect("missing OIDC config should fail closed");
        assert_eq!(rejection.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(rejection.1.contains("HERMES_DASHBOARD_OIDC_ISSUER"));

        let mut bearer_headers = HeaderMap::new();
        bearer_headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer machine-secret"),
        );
        assert!(request_auth_rejection(&security, "/v1/rpc", &bearer_headers).is_none());
        assert!(request_auth_rejection(&security, "/auth/status", &empty_headers).is_none());
    }

    #[test]
    fn bearer_key_must_match_exactly() {
        let security = HttpSecurity {
            api_key: Some(Arc::from("machine-secret")),
            metrics_require_auth: false,
            rate_limit_per_minute: 0,
            allowed_ips: None,
            dashboard_auth: DashboardAuthConfig {
                mode: DashboardAuthMode::Bearer,
                oidc: None,
                config_error: None,
            },
        };
        let with = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, HeaderValue::from_static(value));
            bearer_authorized(&security, &headers)
        };
        assert!(with("Bearer machine-secret"));
        assert!(with("Bearer  machine-secret "));
        for wrong in [
            "Bearer machine-secre",
            "Bearer machine-secretx",
            "Bearer machine-secreT",
            "Bearer ",
            "machine-secret",
        ] {
            assert!(!with(wrong), "{wrong:?} must be refused");
        }
        assert!(!bearer_authorized(&security, &HeaderMap::new()));
    }
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "security_coverage_gen.rs"]
mod coverage_gen;

#[cfg(test)]
#[path = "security_tests.rs"]
mod security_tests;
