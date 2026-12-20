//! Delegation backends: in-process signal vs HTTP RPC.
//!
//! [`SignalDelegationBackend`] returns a JSON envelope for the agent loop to
//! interpret (spawn / route locally). [`RpcDelegationBackend`] POSTs JSON to
//! a user-provided HTTP endpoint and returns the response body as the tool
//! result; use when a remote worker implements delegation.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, Response, Url};
use serde_json::json;
use url::Host;

use crate::tools::delegation::DelegationBackend;
use hermes_core::ToolError;

const RPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RPC_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const RPC_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const RPC_MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
const LOOPBACK_ADDRS: [SocketAddr; 2] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
];

fn is_loopback_domain(host: &str) -> bool {
    let bare = host.strip_suffix('.').unwrap_or(host);
    bare.eq_ignore_ascii_case("localhost")
        || bare.rsplit_once('.').is_some_and(|(prefix, suffix)| {
            suffix.eq_ignore_ascii_case("localhost")
                && prefix.split('.').all(|label| !label.is_empty())
        })
}

pub(super) fn is_loopback_host(host: Host<&str>) -> bool {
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

fn validate_raw_scheme_and_authority(trimmed: &str, label: &str) -> Result<(), String> {
    let Some((scheme, after_scheme)) = trimmed.split_once("://") else {
        return Err(format!("Invalid {label} URL: must use http:// or https://"));
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err(format!(
            "Invalid {label} URL scheme '{scheme}': only http:// and https:// are allowed"
        ));
    }
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(format!(
            "Invalid {label} URL: requires a host without embedded credentials"
        ));
    }
    Ok(())
}

pub(super) fn validate_backend_http_url(
    raw: &str,
    label: &str,
    allow_query: bool,
) -> Result<(Url, bool), String> {
    let trimmed = raw.trim();
    if has_disallowed_url_chars(raw, trimmed) {
        return Err(format!("Invalid {label} URL"));
    }
    validate_raw_scheme_and_authority(trimmed, label)?;
    let url = Url::parse(trimmed).map_err(|e| format!("Invalid {label} URL: {e}"))?;
    if url.fragment().is_some() || (!allow_query && url.query().is_some()) {
        return Err(format!(
            "Invalid {label} URL: disallowed query or fragment component"
        ));
    }
    let is_loopback = url.host().is_some_and(is_loopback_host);
    Ok((url, is_loopback))
}

pub(super) fn build_backend_http_client_from_builder(
    builder: ClientBuilder,
    label: &str,
) -> Result<Client, String> {
    builder
        .build()
        .map_err(|e| format!("Failed to build {label} HTTP client: {e}"))
}

pub(super) fn build_backend_http_client(
    is_loopback: bool,
    connect_timeout: Duration,
    request_timeout: Duration,
    label: &str,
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
    build_backend_http_client_from_builder(builder, label)
}

pub(super) async fn read_bounded_response_bytes(
    mut resp: Response,
    max_bytes: usize,
    err_prefix: &str,
) -> Result<Vec<u8>, ToolError> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(ToolError::ExecutionFailed(format!(
            "{err_prefix}: response exceeded maximum size of {max_bytes} bytes"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("{err_prefix}: {e}")))?
    {
        if chunk.len() > max_bytes.saturating_sub(body.len()) {
            return Err(ToolError::ExecutionFailed(format!(
                "{err_prefix}: response exceeded maximum size of {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) async fn read_bounded_error_body(mut resp: Response, max_bytes: usize) -> String {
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

/// Delegation backend that returns a signal for the agent loop to spawn a sub-agent.
/// The actual spawning is handled by the orchestration layer (hermes-agent).
pub struct SignalDelegationBackend {
    current_depth: u32,
    max_depth: u32,
    parent_budget_remaining_usd: Option<f64>,
}

impl SignalDelegationBackend {
    pub fn new() -> Self {
        Self {
            current_depth: 0,
            max_depth: 4,
            parent_budget_remaining_usd: None,
        }
    }

    pub fn with_depth(mut self, current: u32, max: u32) -> Self {
        self.current_depth = current;
        self.max_depth = max;
        self
    }

    pub fn with_parent_budget(mut self, remaining_usd: f64) -> Self {
        self.parent_budget_remaining_usd = Some(remaining_usd);
        self
    }
}

impl Default for SignalDelegationBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl DelegationBackend for SignalDelegationBackend {
    async fn delegate(
        &self,
        task: &str,
        context: Option<&str>,
        toolset: Option<&str>,
        model: Option<&str>,
        child_depth: Option<u32>,
        max_depth: Option<u32>,
        parent_budget_remaining_usd: Option<f64>,
        background: Option<bool>,
    ) -> Result<String, ToolError> {
        let effective_child_depth = child_depth.unwrap_or(self.current_depth + 1);
        let effective_max_depth = max_depth.unwrap_or(self.max_depth);
        if effective_child_depth > effective_max_depth {
            return Err(ToolError::ExecutionFailed(format!(
                "Delegation depth limit reached ({}/{}); cannot spawn further sub-agents",
                effective_child_depth, effective_max_depth
            )));
        }
        let sub_agent_id = format!("subagent-{}", uuid::Uuid::new_v4());
        let background = background.unwrap_or(false);
        Ok(json!({
            "type": "delegation_request",
            "sub_agent_id": sub_agent_id,
            "task": task,
            "context": context,
            "toolset": toolset,
            "model": model,
            "child_depth": effective_child_depth,
            "max_depth": effective_max_depth,
            "parent_budget_remaining_usd": parent_budget_remaining_usd.or(self.parent_budget_remaining_usd),
            "background": background,
            "status": if background { "background_pending" } else { "pending" },
        })
        .to_string())
    }
}

/// Delegation backend that forwards requests to an RPC endpoint.
pub struct RpcDelegationBackend {
    transport: Result<(Client, Url), String>,
    max_response_bytes: usize,
    max_error_bytes: usize,
}

impl RpcDelegationBackend {
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self::with_limits(
            endpoint.into(),
            RPC_CONNECT_TIMEOUT,
            RPC_REQUEST_TIMEOUT,
            RPC_MAX_RESPONSE_BYTES,
            RPC_MAX_ERROR_BODY_BYTES,
        )
    }

    fn with_limits(
        endpoint: String,
        connect_timeout: Duration,
        request_timeout: Duration,
        max_response_bytes: usize,
        max_error_bytes: usize,
    ) -> Self {
        let transport = validate_backend_http_url(&endpoint, "RPC delegation", true).and_then(
            |(url, is_loopback)| {
                build_backend_http_client(
                    is_loopback,
                    connect_timeout,
                    request_timeout,
                    "RPC delegation",
                )
                .map(|client| (client, url))
            },
        );
        Self {
            transport,
            max_response_bytes,
            max_error_bytes,
        }
    }

    async fn parse_response(&self, resp: Response) -> Result<String, ToolError> {
        let status = resp.status();
        if status.is_redirection() {
            return Err(ToolError::ExecutionFailed(format!(
                "RPC delegation redirect blocked ({status})"
            )));
        }
        if !status.is_success() {
            let detail = read_bounded_error_body(resp, self.max_error_bytes).await;
            let message = if detail.is_empty() {
                format!("RPC delegation failed ({status})")
            } else {
                format!("RPC delegation failed ({status}): {detail}")
            };
            return Err(ToolError::ExecutionFailed(message));
        }
        let body = read_bounded_response_bytes(
            resp,
            self.max_response_bytes,
            "Failed reading RPC response",
        )
        .await?;
        String::from_utf8(body).map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed reading RPC response: invalid UTF-8: {e}"))
        })
    }
}

#[async_trait]
impl DelegationBackend for RpcDelegationBackend {
    async fn delegate(
        &self,
        task: &str,
        context: Option<&str>,
        toolset: Option<&str>,
        model: Option<&str>,
        child_depth: Option<u32>,
        max_depth: Option<u32>,
        parent_budget_remaining_usd: Option<f64>,
        background: Option<bool>,
    ) -> Result<String, ToolError> {
        let (client, endpoint) = self
            .transport
            .as_ref()
            .map_err(|e| ToolError::ExecutionFailed(e.clone()))?;
        let payload = json!({
            "task": task,
            "context": context,
            "toolset": toolset,
            "model": model,
            "child_depth": child_depth,
            "max_depth": max_depth,
            "parent_budget_remaining_usd": parent_budget_remaining_usd,
            "background": background.unwrap_or(false),
        });
        let resp = client
            .post(endpoint.clone())
            .json(&payload)
            .send()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("RPC delegation failed: {e}")))?;
        self.parse_response(resp).await
    }
}

#[cfg(test)]
#[path = "delegation_tests.rs"]
pub(super) mod tests;

#[cfg(test)]
#[path = "delegation_mutants_tests.rs"]
mod mutants_tests;
