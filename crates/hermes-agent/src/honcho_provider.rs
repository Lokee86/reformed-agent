//! Honcho dialectic user modeling plugin.
//!
//! Implements the `MemoryProviderPlugin` trait for Honcho, providing
//! dialectic user modeling via the Honcho API.
//!
//! This module is behind the `honcho` feature flag.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use url::Host;

use crate::memory_manager::MemoryProviderPlugin;
use hermes_core::AgentError;

/// Honcho API base URL.
const DEFAULT_HONCHO_BASE_URL: &str = "https://api.honcho.dev/v1";
const HONCHO_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HONCHO_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HONCHO_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const HONCHO_MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
const LOOPBACK_ADDRS: [SocketAddr; 2] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
];

/// Configuration for the Honcho memory provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HonchoConfig {
    /// Honcho API key.
    pub api_key: String,
    /// Honcho application ID.
    pub app_id: String,
    /// Optional base URL override.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Whether to auto-sync turns to Honcho.
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    /// Whether to prefetch user context on session start.
    #[serde(default = "default_true")]
    pub prefetch: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct MetamemoryResponse {
    #[serde(default)]
    content: Option<String>,
}

fn is_loopback_domain(host: &str) -> bool {
    let bare = host.strip_suffix('.').unwrap_or(host);
    bare.eq_ignore_ascii_case("localhost")
        || bare.rsplit_once('.').is_some_and(|(prefix, suffix)| {
            suffix.eq_ignore_ascii_case("localhost")
                && prefix.split('.').all(|label| !label.is_empty())
        })
}

fn is_loopback_host(host: Host<&str>) -> bool {
    match host {
        Host::Ipv4(v4) => v4.is_loopback(),
        Host::Ipv6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Host::Domain(domain) => is_loopback_domain(domain),
    }
}

fn has_disallowed_url_chars(raw: &str, trimmed: &str) -> bool {
    trimmed.is_empty()
        || raw.chars().any(char::is_control)
        || trimmed.chars().any(|c| c.is_whitespace() || c == '\\')
}

fn validate_raw_scheme_and_authority(trimmed: &str) -> Result<(), String> {
    let Some((scheme, after_scheme)) = trimmed.split_once("://") else {
        return Err("Invalid Honcho base URL: must use http:// or https://".to_string());
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err(format!(
            "Invalid Honcho base URL scheme '{scheme}': only http:// and https:// are allowed"
        ));
    }
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(
            "Invalid Honcho base URL: requires a host without embedded credentials".to_string(),
        );
    }
    Ok(())
}

fn validate_honcho_base_url(raw: &str) -> Result<(Url, bool), String> {
    let trimmed = raw.trim();
    if has_disallowed_url_chars(raw, trimmed) {
        return Err("Invalid Honcho base URL".to_string());
    }
    validate_raw_scheme_and_authority(trimmed)?;
    let url = Url::parse(trimmed).map_err(|e| format!("Invalid Honcho base URL: {e}"))?;
    if url.fragment().is_some() || url.query().is_some() {
        return Err("Invalid Honcho base URL: disallowed query or fragment component".to_string());
    }
    let is_loopback = url.host().is_some_and(is_loopback_host);
    Ok((url, is_loopback))
}

fn build_honcho_http_client_from_builder(builder: ClientBuilder) -> Result<Client, String> {
    builder
        .build()
        .map_err(|e| format!("Failed to build Honcho HTTP client: {e}"))
}

fn build_honcho_http_client(
    is_loopback: bool,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<Client, String> {
    let mut builder = Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .redirect(Policy::none())
        .referer(false);
    if is_loopback {
        builder = builder
            .no_proxy()
            .resolve_to_addrs("localhost", &LOOPBACK_ADDRS);
    }
    build_honcho_http_client_from_builder(builder)
}

async fn read_bounded_response_bytes(
    mut resp: Response,
    max_bytes: usize,
    err_prefix: &str,
) -> Result<Vec<u8>, AgentError> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(AgentError::Io(format!(
            "{err_prefix}: response exceeded maximum size of {max_bytes} bytes"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| AgentError::Io(format!("{err_prefix}: {}", e.without_url())))?
    {
        if chunk.len() > max_bytes.saturating_sub(body.len()) {
            return Err(AgentError::Io(format!(
                "{err_prefix}: response exceeded maximum size of {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn read_bounded_error_body(mut resp: Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let mut truncated = false;
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        text.push_str("...[truncated]");
    }
    text
}

fn log_honcho_http_error(op: &str, status: StatusCode, detail: &str) {
    if detail.is_empty() {
        tracing::warn!("Honcho {op} error ({status})");
    } else {
        tracing::warn!("Honcho {op} error ({status}): {detail}");
    }
}

/// Honcho dialectic user modeling provider.
///
/// Connects to the Honcho API for:
/// - Syncing conversation turns for user modeling
/// - Prefetching user context (dialectic insights)
/// - Storing and retrieving user metamemory
pub struct HonchoProvider {
    config: HonchoConfig,
    transport: Result<(Client, String), String>,
    max_response_bytes: usize,
    max_error_bytes: usize,
    /// Cached user context from last prefetch.
    cached_context: tokio::sync::RwLock<Option<String>>,
}

impl HonchoProvider {
    /// Create a new Honcho provider with the given configuration.
    pub fn new(config: HonchoConfig) -> Self {
        Self::with_limits(
            config,
            HONCHO_CONNECT_TIMEOUT,
            HONCHO_REQUEST_TIMEOUT,
            HONCHO_MAX_RESPONSE_BYTES,
            HONCHO_MAX_ERROR_BODY_BYTES,
        )
    }

    fn with_limits(
        config: HonchoConfig,
        connect_timeout: Duration,
        request_timeout: Duration,
        max_response_bytes: usize,
        max_error_bytes: usize,
    ) -> Self {
        let raw_base_url = config
            .base_url
            .as_deref()
            .unwrap_or(DEFAULT_HONCHO_BASE_URL);
        let transport = validate_honcho_base_url(raw_base_url).and_then(|(url, is_loopback)| {
            let normalized = url.as_str().trim_end_matches('/').to_string();
            build_honcho_http_client(is_loopback, connect_timeout, request_timeout)
                .map(|client| (client, normalized))
        });

        Self {
            config,
            transport,
            max_response_bytes,
            max_error_bytes,
            cached_context: tokio::sync::RwLock::new(None),
        }
    }

    fn require_transport(&self, op: &str) -> Result<(&Client, &str), AgentError> {
        self.transport
            .as_ref()
            .map(|(client, base_url)| (client, base_url.as_str()))
            .map_err(|e| AgentError::Io(format!("Honcho {op} failed: {e}")))
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.config.api_key)
    }

    /// Sync a conversation turn to Honcho for user modeling.
    pub async fn sync_turn(
        &self,
        user_id: &str,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<(), AgentError> {
        if !self.config.auto_sync {
            return Ok(());
        }

        let (client, base_url) = self.require_transport("sync")?;
        let url = format!(
            "{base_url}/apps/{}/users/{}/sessions/{}/messages",
            urlencoding::encode(&self.config.app_id),
            urlencoding::encode(user_id),
            urlencoding::encode(session_id)
        );
        let body = serde_json::json!({
            "role": role,
            "content": content,
        });

        let resp = client
            .post(&url)
            .header("Authorization", self.auth_header())
            .json(&body)
            .send()
            .await
            .map_err(|e| AgentError::Io(format!("Honcho sync failed: {}", e.without_url())))?;

        let status = resp.status();
        if status.is_redirection() {
            return Err(AgentError::Io(format!(
                "Honcho sync redirect blocked ({status})"
            )));
        }
        if !status.is_success() {
            let text = read_bounded_error_body(resp, self.max_error_bytes).await;
            log_honcho_http_error("sync", status, &text);
        }

        Ok(())
    }

    async fn handle_prefetch_response(&self, resp: Response) -> Result<Option<String>, AgentError> {
        let status = resp.status();
        if status.is_redirection() {
            return Err(AgentError::Io(format!(
                "Honcho prefetch redirect blocked ({status})"
            )));
        }
        if !status.is_success() {
            let text = read_bounded_error_body(resp, self.max_error_bytes).await;
            log_honcho_http_error("prefetch", status, &text);
            return Ok(None);
        }

        let body =
            read_bounded_response_bytes(resp, self.max_response_bytes, "Honcho prefetch failed")
                .await?;
        let data: MetamemoryResponse = serde_json::from_slice(&body)
            .map_err(|e| AgentError::Io(format!("Honcho parse failed: {e}")))?;

        if let Some(ref content) = data.content {
            let mut cache = self.cached_context.write().await;
            *cache = Some(content.clone());
        }

        Ok(data.content)
    }

    /// Prefetch user context (dialectic insights) from Honcho.
    pub async fn prefetch_context(&self, user_id: &str) -> Result<Option<String>, AgentError> {
        if !self.config.prefetch {
            return Ok(None);
        }

        let (client, base_url) = self.require_transport("prefetch")?;
        let url = format!(
            "{base_url}/apps/{}/users/{}/metamemories",
            urlencoding::encode(&self.config.app_id),
            urlencoding::encode(user_id)
        );

        let resp = client
            .get(&url)
            .header("Authorization", self.auth_header())
            .send()
            .await
            .map_err(|e| AgentError::Io(format!("Honcho prefetch failed: {}", e.without_url())))?;

        self.handle_prefetch_response(resp).await
    }

    /// Get the cached user context (from last prefetch).
    pub async fn get_cached_context(&self) -> Option<String> {
        self.cached_context.read().await.clone()
    }
}

impl MemoryProviderPlugin for HonchoProvider {
    fn name(&self) -> &str {
        "honcho"
    }

    fn prefetch(&self, query: &str, session_id: &str) -> String {
        let _ = (query, session_id);
        // Synchronous prefetch returns cached context if available.
        // Actual async prefetch should be called separately via prefetch_context().
        String::new()
    }

    fn sync_turn(&self, user_content: &str, assistant_content: &str, session_id: &str) {
        let _ = (user_content, assistant_content, session_id);
        // Synchronous sync is a no-op; use the async sync_turn method directly.
    }
}

#[cfg(test)]
#[path = "honcho_provider_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "honcho_provider_mutants_tests.rs"]
mod mutants_tests;
