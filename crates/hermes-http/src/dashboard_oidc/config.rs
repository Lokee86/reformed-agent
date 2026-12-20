//! Environment configuration and redacted status/Debug formatting for dashboard OIDC.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::validate::{
    parse_allowed_origin, validate_endpoint_url, validate_issuer_url, validate_override_triple,
};

#[derive(Clone, Deserialize, Serialize)]
pub struct OidcProviderMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
}

fn redact_url_query(raw: &str) -> &str {
    raw.split(['?', '#']).next().unwrap_or("")
}

impl fmt::Debug for OidcProviderMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcProviderMetadata")
            .field("issuer", &redact_url_query(&self.issuer))
            .field(
                "authorization_endpoint",
                &redact_url_query(&self.authorization_endpoint),
            )
            .field("token_endpoint", &redact_url_query(&self.token_endpoint))
            .field("jwks_uri", &redact_url_query(&self.jwks_uri))
            .finish()
    }
}

#[derive(Clone, Deserialize)]
pub struct OidcTokenResponse {
    pub id_token: String,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub refresh_token: Option<String>,
}

impl fmt::Debug for OidcTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcTokenResponse")
            .field("id_token", &"<redacted>")
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "<redacted>"),
            )
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Audience {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DashboardIdTokenClaims {
    pub iss: String,
    pub sub: String,
    pub aud: Audience,
    pub exp: u64,
    #[serde(default)]
    pub iat: Option<u64>,
    #[serde(default)]
    pub nbf: Option<u64>,
    #[serde(default)]
    pub azp: Option<String>,
    #[serde(default)]
    pub nonce: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub email_verified: Option<bool>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DashboardSessionClaims {
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub iss: String,
    pub exp: i64,
}

pub(super) const DEFAULT_SESSION_TTL_SECONDS: i64 = 8 * 60 * 60;
const MAX_SESSION_TTL_SECONDS: i64 = 365 * 24 * 60 * 60;
const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:8787/auth/oidc/callback";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardAuthMode {
    Bearer,
    None,
    Oidc,
}

impl DashboardAuthMode {
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::None => "none",
            Self::Oidc => "oidc",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DashboardAuthConfig {
    pub mode: DashboardAuthMode,
    pub oidc: Option<DashboardOidcConfig>,
    pub config_error: Option<String>,
}

impl DashboardAuthConfig {
    pub fn from_env() -> Self {
        let provider = env_trim("HERMES_DASHBOARD_AUTH_PROVIDER")
            .or_else(|| env_trim("HERMES_DASHBOARD_AUTH_MODE"))
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_else(|| {
                if env_raw_present("HERMES_DASHBOARD_OIDC_ISSUER")
                    || env_trim("HERMES_DASHBOARD_OIDC_CLIENT_ID").is_some()
                {
                    "oidc".to_string()
                } else {
                    "bearer".to_string()
                }
            });

        match provider.as_str() {
            "none" | "off" | "disabled" => Self {
                mode: DashboardAuthMode::None,
                oidc: None,
                config_error: None,
            },
            "oidc" | "openid" | "sso" => match DashboardOidcConfig::from_env() {
                Ok(oidc) => Self {
                    mode: DashboardAuthMode::Oidc,
                    oidc: Some(oidc),
                    config_error: None,
                },
                Err(err) => Self {
                    mode: DashboardAuthMode::Oidc,
                    oidc: None,
                    config_error: Some(err),
                },
            },
            _ => Self {
                mode: DashboardAuthMode::Bearer,
                oidc: None,
                config_error: None,
            },
        }
    }

    pub fn oidc_enabled(&self) -> bool {
        self.mode == DashboardAuthMode::Oidc
    }
}

#[derive(Clone)]
pub struct DashboardOidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub allowed_emails: HashSet<String>,
    pub allowed_domains: HashSet<String>,
    pub allowed_endpoint_origins: HashSet<String>,
    pub session_ttl_seconds: i64,
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub jwks_uri: Option<String>,
    pub cookie_secure: bool,
    pub(super) session_secret: Vec<u8>,
}

impl fmt::Debug for DashboardOidcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_secret = self.client_secret.as_ref().map(|_| "<redacted>");
        let redirect = redact_url_query(&self.redirect_uri);
        f.debug_struct("DashboardOidcConfig")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &redacted_secret)
            .field("redirect_uri", &redirect)
            .field("scopes", &self.scopes)
            .field("allowed_email_count", &self.allowed_emails.len())
            .field("allowed_domain_count", &self.allowed_domains.len())
            .field("allowed_origin_count", &self.allowed_endpoint_origins.len())
            .field("session_ttl_seconds", &self.session_ttl_seconds)
            .field("auth_ep_configured", &self.authorization_endpoint.is_some())
            .field("token_ep_configured", &self.token_endpoint.is_some())
            .field("jwks_uri_configured", &self.jwks_uri.is_some())
            .field("cookie_secure", &self.cookie_secure)
            .field("session_secret", &"<redacted>")
            .finish()
    }
}

struct EnvEndpoints {
    issuer: String,
    redirect_uri: String,
    redirect_is_https: bool,
    allowed_endpoint_origins: HashSet<String>,
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    jwks_uri: Option<String>,
}

fn load_validated_env_endpoints() -> Result<EnvEndpoints, String> {
    let issuer = required_raw_env("HERMES_DASHBOARD_OIDC_ISSUER")?;
    let validated_issuer = validate_issuer_url(&issuer)?;
    let redirect_uri = optional_raw_env("HERMES_DASHBOARD_OIDC_REDIRECT_URI")
        .unwrap_or_else(|| DEFAULT_REDIRECT_URI.to_string());
    let validated_redirect = validate_endpoint_url(&redirect_uri, "redirect_uri")?;
    let allowed_endpoint_origins =
        parse_allowed_origins_env("HERMES_DASHBOARD_OIDC_ALLOWED_ENDPOINT_ORIGINS")?;
    let authorization_endpoint = optional_raw_env("HERMES_DASHBOARD_OIDC_AUTHORIZATION_ENDPOINT");
    let token_endpoint = optional_raw_env("HERMES_DASHBOARD_OIDC_TOKEN_ENDPOINT");
    let jwks_uri = optional_raw_env("HERMES_DASHBOARD_OIDC_JWKS_URI");
    validate_override_triple(
        &validated_issuer,
        &allowed_endpoint_origins,
        authorization_endpoint.as_deref(),
        token_endpoint.as_deref(),
        jwks_uri.as_deref(),
    )?;
    Ok(EnvEndpoints {
        issuer,
        redirect_uri,
        redirect_is_https: validated_redirect.url.scheme() == "https",
        allowed_endpoint_origins,
        authorization_endpoint,
        token_endpoint,
        jwks_uri,
    })
}

impl DashboardOidcConfig {
    pub fn from_env() -> Result<Self, String> {
        let endpoints = load_validated_env_endpoints()?;
        let client_id = required_env("HERMES_DASHBOARD_OIDC_CLIENT_ID")?;
        let session_secret = required_env("HERMES_DASHBOARD_SESSION_SECRET")
            .or_else(|_| required_env("HERMES_DASHBOARD_OIDC_SESSION_SECRET"))?;
        if session_secret.len() < 16 {
            return Err("HERMES_DASHBOARD_SESSION_SECRET must be at least 16 bytes".to_string());
        }
        let cookie_secure =
            env_bool("HERMES_DASHBOARD_COOKIE_SECURE").unwrap_or(endpoints.redirect_is_https);
        Ok(Self {
            issuer: endpoints.issuer,
            client_id,
            client_secret: env_trim("HERMES_DASHBOARD_OIDC_CLIENT_SECRET"),
            redirect_uri: endpoints.redirect_uri,
            scopes: parse_list_env("HERMES_DASHBOARD_OIDC_SCOPES")
                .unwrap_or_else(|| vec!["openid".into(), "email".into(), "profile".into()]),
            allowed_emails: parse_allowlist_env("HERMES_DASHBOARD_OIDC_ALLOWED_EMAILS", true)?,
            allowed_domains: parse_allowlist_env("HERMES_DASHBOARD_OIDC_ALLOWED_DOMAINS", false)?,
            allowed_endpoint_origins: endpoints.allowed_endpoint_origins,
            session_ttl_seconds: parse_session_ttl_os(std::env::var_os(
                "HERMES_DASHBOARD_SESSION_TTL_SECONDS",
            ))?,
            authorization_endpoint: endpoints.authorization_endpoint,
            token_endpoint: endpoints.token_endpoint,
            jwks_uri: endpoints.jwks_uri,
            cookie_secure,
            session_secret: session_secret.into_bytes(),
        })
    }

    pub(crate) fn session_secret(&self) -> &[u8] {
        &self.session_secret
    }
}

pub(super) fn oidc_public_status(config: &DashboardOidcConfig) -> Value {
    json!({
        "issuer": config.issuer,
        "client_id_configured": !config.client_id.is_empty(),
        "redirect_uri": redact_url_query(&config.redirect_uri),
        "scopes": config.scopes,
        "allowed_email_count": config.allowed_emails.len(),
        "allowed_domain_count": config.allowed_domains.len(),
        "authorization_endpoint_configured": config.authorization_endpoint.is_some(),
        "token_endpoint_configured": config.token_endpoint.is_some(),
        "jwks_uri_configured": config.jwks_uri.is_some(),
        "cookie_secure": config.cookie_secure,
        "session_ttl_seconds": config.session_ttl_seconds,
    })
}

fn env_raw_present(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .is_some_and(|value| !value.is_empty())
}

fn optional_raw_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

fn required_raw_env(key: &str) -> Result<String, String> {
    optional_raw_env(key).ok_or_else(|| format!("{key} is required for dashboard OIDC"))
}

fn env_trim(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn required_env(key: &str) -> Result<String, String> {
    env_trim(key).ok_or_else(|| format!("{key} is required for dashboard OIDC"))
}

fn parse_list_env(key: &str) -> Option<Vec<String>> {
    let raw = env_trim(key)?;
    let values: Vec<String> = raw
        .split([',', ' '])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect();
    (!values.is_empty()).then_some(values)
}

fn is_valid_domain_entry(domain: &str) -> bool {
    !domain.is_empty()
        && domain.len() <= 253
        && domain.is_ascii()
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

fn is_rfc5322_atext(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b)
}

fn is_valid_email_entry(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    email.len() <= 254
        && !local.is_empty()
        && local.len() <= 64
        && !local.starts_with('.')
        && !local.ends_with('.')
        && local
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(is_rfc5322_atext))
        && is_valid_domain_entry(domain)
}

pub(super) fn parse_allowlist_os(
    key: &str,
    raw_os: Option<OsString>,
    is_email: bool,
) -> Result<HashSet<String>, String> {
    let Some(raw_os) = raw_os else {
        return Ok(HashSet::new());
    };
    let raw = raw_os
        .into_string()
        .map_err(|_| format!("{key} must be valid UTF-8"))?;
    let values: HashSet<String> = raw
        .split([',', ' '])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if values.is_empty() {
        return Err(format!("{key} must contain at least one entry when set"));
    }
    let valid = if is_email {
        values.iter().all(|v| is_valid_email_entry(v))
    } else {
        values.iter().all(|v| is_valid_domain_entry(v))
    };
    if !valid {
        return Err(format!("{key} contains an invalid entry"));
    }
    Ok(values)
}

fn parse_allowlist_env(key: &str, is_email: bool) -> Result<HashSet<String>, String> {
    parse_allowlist_os(key, std::env::var_os(key), is_email)
}

pub(super) fn parse_session_ttl_os(raw_os: Option<OsString>) -> Result<i64, String> {
    let Some(raw_os) = raw_os else {
        return Ok(DEFAULT_SESSION_TTL_SECONDS);
    };
    let raw = raw_os
        .into_string()
        .map_err(|_| "HERMES_DASHBOARD_SESSION_TTL_SECONDS must be valid UTF-8".to_string())?;
    let ttl = raw.trim().parse::<i64>().map_err(|_| {
        "HERMES_DASHBOARD_SESSION_TTL_SECONDS must be a positive integer".to_string()
    })?;
    if ttl <= 0 || ttl > MAX_SESSION_TTL_SECONDS {
        return Err(format!(
            "HERMES_DASHBOARD_SESSION_TTL_SECONDS must be between 1 and {MAX_SESSION_TTL_SECONDS}"
        ));
    }
    Ok(ttl)
}

fn parse_allowed_origins_env(key: &str) -> Result<HashSet<String>, String> {
    let mut origins = HashSet::new();
    let Some(raw) = optional_raw_env(key) else {
        return Ok(origins);
    };
    for token in raw.split(',') {
        origins.insert(parse_allowed_origin(token)?);
    }
    Ok(origins)
}

pub(super) fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn env_bool(key: &str) -> Option<bool> {
    parse_bool_flag(&std::env::var(key).ok()?)
}
