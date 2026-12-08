//! Local-first cloud escalation policy and strict loopback endpoint validation.

use std::env::VarError;
use std::net::{Ipv4Addr, Ipv6Addr};

use futures::StreamExt;
use hermes_agent::local_backends;
use hermes_agent::provider_profiles::{normalize_runtime_provider_name, provider_default_base_url};
use hermes_agent::vertex::VERTEX_PROVIDER_ID;
use hermes_core::{AgentError, LlmProvider};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CLOUD_ESCALATION_ENV: &str = "HERMES_CLOUD_ESCALATION";

/// Controls whether provider routing may contact non-loopback cloud endpoints.
///
/// Under [`CloudEscalationPolicy::Never`], runtime routing enforces strict loopback URL
/// validation and configures provider HTTP clients with `no_proxy`, disabled HTTP redirects,
/// and `localhost` pinned to `127.0.0.1`. Note that an intentional user-run loopback proxy or
/// gateway service can still forward requests externally; this policy guarantees that
/// `reformed-agent` itself initiates no non-loopback connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudEscalationPolicy {
    /// Cloud and local endpoints are both permitted.
    #[default]
    Allow,
    /// Only verified virtual providers and strict loopback endpoints on allowlisted
    /// `base_url`-honouring adapters are permitted, with local-only HTTP transport.
    Never,
}

impl CloudEscalationPolicy {
    /// Parse a policy string. Empty/whitespace or `"allow"` -> `Allow`; `"never"` -> `Never`;
    /// any unknown/invalid value fails closed to `Never`.
    pub fn parse_value(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("allow") {
            Self::Allow
        } else {
            Self::Never
        }
    }

    /// Parse an environment lookup result. Missing variable defaults to `Allow`;
    /// non-Unicode or unknown values fail closed to `Never`.
    pub fn from_env_result(result: Result<String, VarError>) -> Self {
        match result {
            Ok(raw) => Self::parse_value(&raw),
            Err(VarError::NotPresent) => Self::Allow,
            Err(VarError::NotUnicode(_)) => Self::Never,
        }
    }

    /// Read `HERMES_CLOUD_ESCALATION` from the environment (fail-closed on unknown or
    /// non-Unicode values).
    pub fn from_env() -> Self {
        Self::from_env_result(std::env::var(CLOUD_ESCALATION_ENV))
    }

    /// Return the more restrictive of `Self::from_env()` and `explicit`.
    /// `HERMES_CLOUD_ESCALATION=never` is a hard upper bound that explicit `Allow` cannot override.
    pub fn effective(explicit: Self) -> Self {
        match (Self::from_env(), explicit) {
            (Self::Never, _) | (_, Self::Never) => Self::Never,
            (Self::Allow, Self::Allow) => Self::Allow,
        }
    }

    pub fn is_never(self) -> bool {
        matches!(self, Self::Never)
    }
}

/// Endpoint capability classification owned by `hermes-provider-runtime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderEndpointCapability {
    /// Virtual provider (`moa`) that does not itself open a network connection.
    Virtual,
    /// Cloud-only provider (`vertex`, `openrouter`, `bedrock`, `codex`/`openai-codex`)
    /// rejected under `cloud_escalation = never` even when `base_url` is set.
    CloudOnly,
    /// Explicitly allowlisted adapter that honours an explicit `base_url` (local backends,
    /// `openai`, `anthropic`, `generic`, and known OpenAI-compatible profiles).
    BaseUrlHonouring,
    /// Unknown provider identifier rejected fail-closed under `cloud_escalation = never`.
    Unknown,
}

/// Classify a provider's endpoint capability for local-first policy enforcement.
pub fn classify_provider_capability(provider: &str) -> ProviderEndpointCapability {
    let normalized = normalize_runtime_provider_name(provider);
    if normalized.is_empty() {
        return ProviderEndpointCapability::Unknown;
    }
    if normalized == "moa" {
        return ProviderEndpointCapability::Virtual;
    }
    if normalized == VERTEX_PROVIDER_ID
        || matches!(
            normalized.as_str(),
            "openrouter" | "bedrock" | "codex" | "openai-codex"
        )
    {
        return ProviderEndpointCapability::CloudOnly;
    }
    if local_backends::local_backend_spec(&normalized).is_some()
        || provider_default_base_url(&normalized).is_some()
        || matches!(
            normalized.as_str(),
            "openai"
                | "anthropic"
                | "generic"
                | "custom"
                | "openai-compatible"
                | "qwen"
                | "qwen-oauth"
                | "kimi"
                | "moonshot"
                | "minimax"
                | "gemini"
                | "stepfun"
                | "nous"
                | "nous-api"
                | "copilot"
        )
    {
        ProviderEndpointCapability::BaseUrlHonouring
    } else {
        ProviderEndpointCapability::Unknown
    }
}

/// Whether the provider accepts an explicit static API key for self-verification.
pub fn supports_api_key_verification(provider: &str) -> bool {
    let normalized = normalize_runtime_provider_name(provider);
    !(normalized.is_empty()
        || normalized == VERTEX_PROVIDER_ID
        || matches!(
            normalized.as_str(),
            "moa" | "bedrock" | "codex" | "openai-codex"
        ))
}

/// Strip userinfo, paths, query strings and fragments from a URL before including it in logs or errors.
pub fn sanitize_url_for_diagnostic(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return "<invalid-url>".to_string();
    };
    let after_scheme = &trimmed[scheme_end + 3..];
    let raw_authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if raw_authority.is_empty()
        || raw_authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return "<invalid-url>".to_string();
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        if let Some(host) = parsed.host_str() {
            return match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            };
        }
    }
    "<invalid-url>".to_string()
}

/// Strictly validate that `raw` is an `http` or `https` URL pointing to a loopback host
/// (`127.0.0.0/8`, `[::1]`, or `localhost`) with no userinfo or ambiguous syntax.
pub fn is_strict_loopback_url(raw: &str) -> bool {
    let rest = if let Some(s) = strip_scheme_ignore_ascii_case(raw, "http://") {
        s
    } else if let Some(s) = strip_scheme_ignore_ascii_case(raw, "https://") {
        s
    } else {
        return false;
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }

    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((host, tail)) = after_open.split_once(']') else {
            return false;
        };
        if !valid_optional_port(tail) {
            return false;
        }
        return host.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
    }

    let (host, port_tail) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port_tail {
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
    }

    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

/// Validate a custom verification endpoint URL under `Allow`: permits `https://` for any
/// syntactically valid host or `http://` strictly for loopback hosts, and rejects userinfo,
/// backslashes, whitespace, control characters and ambiguous/normalized host forms.
pub fn is_safe_custom_endpoint_url(raw: &str) -> bool {
    if is_strict_loopback_url(raw) {
        return true;
    }
    let Some(rest) = strip_scheme_ignore_ascii_case(raw, "https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.contains('%')
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let Some(parsed) = url::Url::parse(raw)
        .ok()
        .filter(|u| u.scheme() == "https" && u.username().is_empty() && u.password().is_none())
    else {
        return false;
    };
    if let Some(after_open) = authority.strip_prefix('[') {
        return after_open.split_once(']').is_some_and(|(host, tail)| {
            valid_optional_port(tail)
                && host.parse::<Ipv6Addr>().is_ok()
                && matches!(parsed.host(), Some(url::Host::Ipv6(_)))
        });
    }
    let (raw_host, port_tail) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port_tail {
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
    }
    matches!(parsed.host(), Some(url::Host::Ipv4(ip)) if raw_host == ip.to_string())
        || matches!(parsed.host(), Some(url::Host::Domain(dom)) if !dom.is_empty() && dom != "." && raw_host.eq_ignore_ascii_case(dom))
}

fn strip_scheme_ignore_ascii_case<'a>(raw: &'a str, scheme: &str) -> Option<&'a str> {
    let prefix = raw.get(..scheme.len())?;
    prefix
        .eq_ignore_ascii_case(scheme)
        .then(|| &raw[scheme.len()..])
}

fn valid_optional_port(tail: &str) -> bool {
    if tail.is_empty() {
        return true;
    }
    let Some(port) = tail.strip_prefix(':') else {
        return false;
    };
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

/// Validate a provider and resolved endpoint against `CloudEscalationPolicy`.
pub fn validate_cloud_escalation(
    policy: CloudEscalationPolicy,
    provider_name: &str,
    runtime_provider: &str,
    base_url: Option<&str>,
) -> Result<(), String> {
    if !policy.is_never() {
        return Ok(());
    }

    match classify_provider_capability(runtime_provider) {
        ProviderEndpointCapability::Virtual => Ok(()),
        ProviderEndpointCapability::CloudOnly => Err(format!(
            "cloud escalation blocked by policy (cloud_escalation=never): provider '{}' is cloud-only",
            runtime_provider
        )),
        ProviderEndpointCapability::Unknown => Err(format!(
            "cloud escalation blocked by policy (cloud_escalation=never): provider '{}' has unknown endpoint capability",
            runtime_provider
        )),
        ProviderEndpointCapability::BaseUrlHonouring => {
            if base_url.is_some_and(is_strict_loopback_url) {
                Ok(())
            } else {
                let safe_url = base_url
                    .map(sanitize_url_for_diagnostic)
                    .unwrap_or_else(|| "<default cloud endpoint>".to_string());
                Err(format!(
                    "cloud escalation blocked by policy (cloud_escalation=never): provider '{}' (runtime '{}') requires a strict loopback endpoint, got '{}'",
                    provider_name, runtime_provider, safe_url
                ))
            }
        }
    }
}

/// Provider returned when `cloud_escalation = never` blocks a cloud endpoint.
/// Fails both non-streaming and streaming calls with `AgentError::Config` without
/// constructing any HTTP client, resolving credentials, or performing network I/O.
pub struct CloudEscalationBlockedProvider {
    pub model: String,
    pub reason: String,
}

#[async_trait::async_trait]
impl LlmProvider for CloudEscalationBlockedProvider {
    async fn chat_completion(
        &self,
        _messages: &[hermes_core::Message],
        _tools: &[hermes_core::ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<hermes_core::LlmResponse, AgentError> {
        Err(AgentError::Config(format!(
            "Cloud escalation blocked for model '{}': {}",
            self.model, self.reason
        )))
    }

    fn chat_completion_stream(
        &self,
        _messages: &[hermes_core::Message],
        _tools: &[hermes_core::ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> futures::stream::BoxStream<'static, Result<hermes_core::StreamChunk, AgentError>> {
        let msg = format!(
            "Cloud escalation blocked for model '{}': {}",
            self.model, self.reason
        );
        futures::stream::once(async move { Err(AgentError::Config(msg)) }).boxed()
    }
}
