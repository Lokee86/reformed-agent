//! Relay connector protocol contracts.
//!
//! Reformed Agent does not register the upstream experimental relay connector as a
//! default platform adapter, but the gateway crate owns the stable wire
//! contracts we need to preserve when/if a transport is enabled.

use base64::{engine::general_purpose, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

pub const RELAY_UNAUTHORIZED_CLOSE_CODE: u16 = 4401;
const RELAY_CLIENT_CREDENTIALS_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayCloseDisposition {
    Retryable,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayIdentityTokenMode {
    NousPortal,
    GenericOidcClientCredentials,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RelayIdentityProviderConfig {
    pub token_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub scope: String,
}

impl RelayIdentityProviderConfig {
    pub fn new(
        token_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        scope: impl Into<String>,
    ) -> Self {
        Self {
            token_url: token_url.into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            scope: scope.into(),
        }
        .normalized()
    }

    pub fn normalized(mut self) -> Self {
        self.token_url = self.token_url.trim().to_string();
        self.client_id = self.client_id.trim().to_string();
        self.client_secret = self.client_secret.trim().to_string();
        self.scope = self.scope.trim().to_string();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayIdentityTokenError {
    MissingClientCredentials,
    Request(String),
    MissingAccessToken,
}

impl std::fmt::Display for RelayIdentityTokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingClientCredentials => {
                write!(
                    f,
                    "gateway.idp.token_url configured but client_id/client_secret missing"
                )
            }
            Self::Request(err) => write!(f, "IdP client_credentials request failed: {err}"),
            Self::MissingAccessToken => {
                write!(f, "IdP client_credentials response had no access_token")
            }
        }
    }
}

impl std::error::Error for RelayIdentityTokenError {}

/// Connector-forwarded passthrough-plane request (`passthrough_forward`).
///
/// The connector edge already verified provider signatures and stripped shared
/// identity credentials before forwarding this frame over the authenticated
/// outbound relay socket. `body` is decoded back to the exact byte payload carried
/// by the connector's `bodyB64` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayPassthroughForward {
    pub platform: String,
    pub bot_id: String,
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub buffer_id: Option<String>,
}

impl RelayPassthroughForward {
    pub fn body_b64(&self) -> String {
        general_purpose::STANDARD.encode(&self.body)
    }
}

/// Decode a relay `passthrough_forward` frame.
///
/// Malformed base64 is tolerated as an empty body so a bad forwarded request
/// cannot kill the relay reader loop.
pub fn relay_passthrough_forward_from_frame(frame: &Value) -> Option<RelayPassthroughForward> {
    if frame.get("type").and_then(Value::as_str) != Some("passthrough_forward") {
        return None;
    }
    let raw = frame.get("forward")?.as_object()?;
    let body = raw
        .get("bodyB64")
        .and_then(Value::as_str)
        .and_then(|body| general_purpose::STANDARD.decode(body).ok())
        .unwrap_or_default();
    let headers = raw
        .get("headers")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    if pair.len() != 2 {
                        return None;
                    }
                    Some((
                        pair[0].as_str().unwrap_or_default().to_string(),
                        pair[1].as_str().unwrap_or_default().to_string(),
                    ))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(RelayPassthroughForward {
        platform: raw
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        bot_id: raw
            .get("botId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        method: raw
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        path: raw
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        headers,
        body,
        buffer_id: frame
            .get("bufferId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned),
    })
}

pub fn relay_going_idle_frame() -> Value {
    json!({"type": "going_idle"})
}

pub fn relay_inbound_ack_frame(buffer_id: &str) -> Option<Value> {
    let buffer_id = buffer_id.trim();
    (!buffer_id.is_empty()).then(|| json!({"type": "inbound_ack", "bufferId": buffer_id}))
}

pub fn relay_identity_provider_config_from_sources(
    env: RelayIdentityProviderConfig,
    config: RelayIdentityProviderConfig,
) -> RelayIdentityProviderConfig {
    let env = env.normalized();
    if !env.token_url.is_empty() {
        return env;
    }
    let config = config.normalized();
    RelayIdentityProviderConfig {
        token_url: config.token_url,
        client_id: first_nonempty(env.client_id, config.client_id),
        client_secret: first_nonempty(env.client_secret, config.client_secret),
        scope: first_nonempty(env.scope, config.scope),
    }
}

pub fn relay_identity_token_mode(config: &RelayIdentityProviderConfig) -> RelayIdentityTokenMode {
    if config.token_url.trim().is_empty() {
        RelayIdentityTokenMode::NousPortal
    } else {
        RelayIdentityTokenMode::GenericOidcClientCredentials
    }
}

pub fn relay_client_credentials_form(
    config: &RelayIdentityProviderConfig,
) -> Result<Vec<(String, String)>, RelayIdentityTokenError> {
    let config = config.clone().normalized();
    if config.client_id.is_empty() || config.client_secret.is_empty() {
        return Err(RelayIdentityTokenError::MissingClientCredentials);
    }
    let mut form = vec![
        ("grant_type".to_string(), "client_credentials".to_string()),
        ("client_id".to_string(), config.client_id),
        ("client_secret".to_string(), config.client_secret),
    ];
    if !config.scope.is_empty() {
        form.push(("scope".to_string(), config.scope));
    }
    Ok(form)
}

pub async fn relay_fetch_client_credentials_identity_token(
    config: &RelayIdentityProviderConfig,
) -> Result<String, RelayIdentityTokenError> {
    let config = config.clone().normalized();
    let form = relay_client_credentials_form(&config)?;
    let validated_url = require_tls_or_loopback_relay_url(&config.token_url)
        .map_err(RelayIdentityTokenError::Request)?;
    if !matches!(validated_url.scheme(), "https" | "http") {
        return Err(RelayIdentityTokenError::Request(format!(
            "token URL must use https (or http on loopback), got '{}'",
            validated_url.scheme()
        )));
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(
            RELAY_CLIENT_CREDENTIALS_TIMEOUT_SECS,
        ))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| RelayIdentityTokenError::Request(err.to_string()))?;
    let response = client
        .post(validated_url)
        .form(&form)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|err| RelayIdentityTokenError::Request(err.to_string()))?;
    if !response.status().is_success() {
        return Err(RelayIdentityTokenError::Request(format!(
            "token endpoint returned {}",
            response.status()
        )));
    }
    let payload = response
        .json::<Value>()
        .await
        .map_err(|err| RelayIdentityTokenError::Request(err.to_string()))?;
    payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned)
        .ok_or(RelayIdentityTokenError::MissingAccessToken)
}

/// Resolve the platform-neutral relay scope discriminator.
///
/// `scope_id` is canonical; `guild_id` is a deprecated compatibility alias
/// retained during the cross-repo relay wire migration.
pub fn relay_scope_id_from_source(source: &Value) -> Option<String> {
    source
        .get("scope_id")
        .or_else(|| source.get("guild_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// Dual-write canonical `scope_id` and deprecated `guild_id` alias.
pub fn relay_dual_write_scope_id(source: &mut Value, scope_id: &str) -> bool {
    let scope_id = scope_id.trim();
    if scope_id.is_empty() {
        return false;
    }
    let Some(map) = source.as_object_mut() else {
        return false;
    };
    map.insert("scope_id".to_string(), Value::String(scope_id.to_string()));
    map.insert("guild_id".to_string(), Value::String(scope_id.to_string()));
    true
}

/// Classify relay socket close events.
///
/// A connector `4401` before the first successful descriptor/handshake remains
/// retryable because provisioning may still be racing. The same close code after
/// a successful handshake is a terminal opt-out/credential-revocation signal.
pub fn relay_close_disposition(
    close_code: Option<u16>,
    handshake_succeeded: bool,
) -> RelayCloseDisposition {
    if close_code == Some(RELAY_UNAUTHORIZED_CLOSE_CODE) && handshake_succeeded {
        RelayCloseDisposition::Disabled
    } else {
        RelayCloseDisposition::Retryable
    }
}

pub fn relay_platform_state_for_close(
    close_code: Option<u16>,
    handshake_succeeded: bool,
) -> &'static str {
    match relay_close_disposition(close_code, handshake_succeeded) {
        RelayCloseDisposition::Disabled => "disabled",
        RelayCloseDisposition::Retryable => "retrying",
    }
}

/// Return `true` when `host` is a loopback host (`localhost`, `127.0.0.0/8`, `::1`, or
/// IPv4-mapped loopback `::ffff:127.0.0.0/104`).
#[must_use]
pub fn is_loopback_relay_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(domain) => {
            let trimmed = domain.trim_end_matches('.');
            trimmed.eq_ignore_ascii_case("localhost")
        }
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Gate relay URLs so credentials are only sent over TLS (`https://`/`wss://`) or to loopback
/// (`http://`/`ws://` on `localhost`, `127.0.0.0/8`, or `::1`).
pub fn require_tls_or_loopback_relay_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("relay URL must not be empty".to_string());
    }
    let url = Url::parse(trimmed).map_err(|err| format!("invalid relay URL: {err}"))?;
    let host = url
        .host()
        .ok_or_else(|| "relay URL must include a host".to_string())?;
    match url.scheme() {
        "https" | "wss" => Ok(url),
        "http" | "ws" if is_loopback_relay_host(&host) => Ok(url),
        "http" | "ws" => Err(format!(
            "refusing plaintext {}:// relay URL to non-loopback host '{}'; use TLS (https/wss) or loopback",
            url.scheme(),
            host
        )),
        other => Err(format!(
            "unsupported relay URL scheme '{other}'; expected https, wss, or loopback http/ws"
        )),
    }
}

fn parse_relay_dial_url(relay_url: &str) -> Result<Url, String> {
    let url = require_tls_or_loopback_relay_url(relay_url)?;
    match url.scheme() {
        "wss" | "ws" => Ok(url),
        other => Err(format!(
            "relay dial URL must use wss (or ws on loopback), got '{other}'"
        )),
    }
}

/// Validate an authenticated relay WebSocket dial URL (`wss://` anywhere or `ws://` on loopback).
pub fn relay_dial_url(relay_url: &str) -> Result<String, String> {
    parse_relay_dial_url(relay_url).map(|url| url.to_string())
}

/// Validate a redirect hop during a credentialed relay WebSocket dial.
///
/// Resolves `location` against `current_url`, enforces TLS-or-loopback on the target hop,
/// and refuses any `wss://` -> `ws://` downgrade (even to loopback).
pub fn validate_relay_dial_redirect_hop(
    current_url: &str,
    location: &str,
) -> Result<String, String> {
    let current = parse_relay_dial_url(current_url)?;
    let loc = location.trim();
    if loc.is_empty() {
        return Err("relay redirect location must not be empty".to_string());
    }
    let resolved = current
        .join(loc)
        .map_err(|err| format!("invalid relay redirect location: {err}"))?;
    let target = parse_relay_dial_url(resolved.as_str())?;
    if current.scheme() == "wss" && target.scheme() == "ws" {
        return Err(
            "refusing TLS downgrade from wss:// to ws:// on relay WebSocket redirect".to_string(),
        );
    }
    Ok(target.to_string())
}

/// Convert a validated relay URL into its HTTP(S) media/management base URL.
pub fn relay_media_base_url(relay_url: &str) -> Result<String, String> {
    let mut url = require_tls_or_loopback_relay_url(relay_url)?;
    let scheme = match url.scheme() {
        "ws" | "http" => "http",
        _ => "https",
    };
    let _ = url.set_scheme(scheme);
    Ok(url.to_string().trim_end_matches('/').to_string())
}

/// Convert a relay dial URL to the management-plane `/relay/policy` URL.
///
/// Refuses remote plaintext `ws://`/`http://` URLs so relay credentials are never sent in
/// cleartext off loopback.
pub fn relay_policy_url(relay_url: &str) -> Option<String> {
    let mut url = require_tls_or_loopback_relay_url(relay_url).ok()?;
    let scheme = match url.scheme() {
        "ws" | "http" => "http",
        _ => "https",
    };
    url.set_scheme(scheme).ok()?;
    let path = url.path().trim_end_matches('/');
    url.set_path(&format!("{path}/policy"));
    Some(url.to_string())
}

/// Wake URL precedence: managed/container env first, then config.yaml.
pub fn relay_wake_url_from_sources(
    env_value: Option<&str>,
    config_value: Option<&str>,
) -> Option<String> {
    env_value
        .and_then(normalize_relay_urlish)
        .or_else(|| config_value.and_then(normalize_relay_urlish))
}

fn normalize_relay_urlish(value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches('/');
    (!value.is_empty()).then(|| value.to_string())
}

fn first_nonempty(primary: String, fallback: String) -> String {
    if primary.trim().is_empty() {
        fallback
    } else {
        primary
    }
}

/// Connector-side relevance policy projected from platform mention controls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayRelevancePolicy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_address: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub free_response_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_other_bots: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

pub fn relay_relevance_policy<I, S>(
    require_mention: Option<bool>,
    free_response_scopes: I,
    allow_bots: Option<&str>,
) -> Option<RelayRelevancePolicy>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let free_response_scopes = free_response_scopes
        .into_iter()
        .flat_map(|item| {
            item.as_ref()
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let allow_other_bots = allow_bots
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .is_some_and(|value| matches!(value.as_str(), "mentions" | "all" | "true" | "1" | "yes"));
    if require_mention.is_none() && free_response_scopes.is_empty() && !allow_other_bots {
        return None;
    }
    Some(RelayRelevancePolicy {
        require_address: require_mention,
        free_response_scopes,
        allow_other_bots,
    })
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "relay_security_tests.rs"]
mod security_tests;
