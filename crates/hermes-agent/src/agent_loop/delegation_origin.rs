//! Cross-origin credential isolation for delegated sub-agent endpoints.
//!
//! Ensures inherited parent provider keys, environment keys, OAuth store tokens,
//! and credential pools are only attached when `delegation_base_url` shares the
//! provider's configured or default HTTP(S) origin (`scheme`, normalised `host`,
//! and effective `port`).

use std::sync::Arc;

use hermes_core::AgentError;
use url::{Host, Url};

use crate::bedrock::{bedrock_runtime_base_url, resolve_bedrock_region};
use crate::credential_pool::CredentialPool;
use crate::provider::{is_codex_chatgpt_token, OPENAI_CODEX_BASE_URL};
use crate::provider_profiles::{
    canonical_provider_profile_id, canonical_store_provider_id, normalize_runtime_provider_name,
    provider_default_base_url, DEFAULT_NOUS_INFERENCE_URL, KIMI_CODE_BASE_URL,
    KIMI_LEGACY_BASE_URL,
};
use crate::vertex::VERTEX_PROVIDER_ID;

pub(crate) const INVALID_DELEGATION_BASE_URL_ERR: &str =
    "Invalid delegation_base_url: must be a valid http(s) URL without embedded credentials";
pub(crate) const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Canonical HTTP(S) origin used to compare a delegated target endpoint against
/// a provider's configured or default endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpOrigin {
    scheme: &'static str,
    host: Host<String>,
    port: u16,
}

impl HttpOrigin {
    pub(crate) fn is_local_or_private(&self) -> bool {
        match &self.host {
            Host::Domain(domain) => domain == "localhost",
            Host::Ipv4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            Host::Ipv6(v6) => v6.is_loopback() || v6.is_unique_local(),
        }
    }
}

/// Controls whether runtime provider construction may fall back to inherited
/// provider keys, environment variables, or the OAuth token store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeCredentialPolicy {
    AllowProviderFallback,
    ExplicitOnly,
}

/// Credential-isolation outcome for a delegated runtime provider build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DelegationOriginDecision {
    InheritProviderCredentials,
    ExplicitKeyOnly,
}

fn has_disallowed_url_chars(raw: &str, trimmed: &str) -> bool {
    trimmed.is_empty()
        || raw.chars().any(char::is_control)
        || trimmed.chars().any(|ch| ch.is_whitespace() || ch == '\\')
}

fn parse_http_scheme(raw_scheme: &str) -> Option<&'static str> {
    if raw_scheme.eq_ignore_ascii_case("https") {
        Some("https")
    } else if raw_scheme.eq_ignore_ascii_case("http") {
        Some("http")
    } else {
        None
    }
}

fn validate_raw_http_authority(trimmed: &str) -> Result<&'static str, &'static str> {
    let Some((raw_scheme, rest)) = trimmed.split_once("://") else {
        return Err(INVALID_DELEGATION_BASE_URL_ERR);
    };
    let scheme = parse_http_scheme(raw_scheme).ok_or(INVALID_DELEGATION_BASE_URL_ERR)?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.ends_with(':') {
        return Err(INVALID_DELEGATION_BASE_URL_ERR);
    }
    Ok(scheme)
}

/// Parses an HTTP(S) URL into its canonical `(scheme, host, port)` origin.
///
/// Rejects empty, malformed, non-HTTP(S), control/whitespace-bearing,
/// backslash-bearing, slash-folded, fragment-bearing, empty-port, or
/// credential-bearing URLs without echoing raw input.
pub(crate) fn parse_http_origin(raw: &str) -> Result<HttpOrigin, &'static str> {
    let trimmed = raw.trim();
    if has_disallowed_url_chars(raw, trimmed) {
        return Err(INVALID_DELEGATION_BASE_URL_ERR);
    }
    let scheme = validate_raw_http_authority(trimmed)?;
    let parsed = Url::parse(trimmed).map_err(|_| INVALID_DELEGATION_BASE_URL_ERR)?;
    if parsed.fragment().is_some() {
        return Err(INVALID_DELEGATION_BASE_URL_ERR);
    }
    let host = parsed.host().expect("http(s) URL has a host").to_owned();
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = parsed.port().unwrap_or(default_port);
    Ok(HttpOrigin { scheme, host, port })
}

pub(crate) fn is_bedrock_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "bedrock" | "aws" | "aws-bedrock" | "amazon-bedrock" | "amazon"
    )
}

pub(crate) fn is_kimi_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "kimi" | "moonshot" | "kimi-coding"
    )
}

pub(crate) fn is_vertex_provider(provider: &str) -> bool {
    hermes_core::providers::canonical_provider_id(provider) == VERTEX_PROVIDER_ID
}

/// Resolves the built-in default HTTP(S) base URL for a provider when neither
/// provider config nor provider environment variables supply one.
pub(crate) fn provider_default_http_base_url(provider: &str) -> Option<String> {
    if canonical_store_provider_id(provider) == Some("qwen-oauth") {
        return Some("https://dashscope.aliyuncs.com/compatible-mode/v1".to_string());
    }
    if is_bedrock_provider(provider) {
        return Some(bedrock_runtime_base_url(&resolve_bedrock_region()));
    }
    let normalized = normalize_runtime_provider_name(provider);
    if let Some(url) = provider_default_base_url(provider)
        .or_else(|| provider_default_base_url(normalized.as_str()))
    {
        return Some(url.to_string());
    }
    builtin_dispatch_default_base_url(provider, normalized.as_str()).map(str::to_string)
}

/// Resolves the effective default HTTP(S) base URL for a provider when neither
/// provider config nor provider environment variables supply one, accounting
/// for credential-selected endpoints (Kimi Code and OpenAI ChatGPT Codex).
pub(crate) fn provider_effective_default_http_base_url(
    provider: &str,
    active_api_key: Option<&str>,
) -> Option<String> {
    if is_kimi_provider(provider) {
        let is_kimi_code = active_api_key.is_some_and(|key| key.trim().starts_with("sk-kimi-"));
        let url = if is_kimi_code {
            KIMI_CODE_BASE_URL
        } else {
            KIMI_LEGACY_BASE_URL
        };
        return Some(url.to_string());
    }
    let normalized = normalize_runtime_provider_name(provider);
    let target = canonical_store_provider_id(provider).unwrap_or(normalized.as_str());
    if target == "openai" && active_api_key.is_some_and(is_codex_chatgpt_token) {
        return Some(OPENAI_CODEX_BASE_URL.to_string());
    }
    provider_default_http_base_url(provider)
}

fn builtin_dispatch_default_base_url(provider: &str, normalized: &str) -> Option<&'static str> {
    let target = canonical_store_provider_id(provider).unwrap_or(normalized);
    match target {
        "openai" => Some("https://api.openai.com/v1"),
        "anthropic" => Some("https://api.anthropic.com"),
        "nous" => Some(DEFAULT_NOUS_INFERENCE_URL),
        "minimax" => Some("https://api.minimax.chat/v1"),
        _ if canonical_provider_profile_id(provider) == Some("openrouter") => {
            Some(OPENROUTER_DEFAULT_BASE_URL)
        }
        _ => None,
    }
}

fn is_same_http_origin(lhs: &str, rhs: &str) -> bool {
    matches!(
        (parse_http_origin(lhs), parse_http_origin(rhs)),
        (Ok(a), Ok(b)) if a == b
    )
}

/// OpenRouter's primary and ordinary runtime routes target OpenRouter's
/// built-in origin. Only allow a non-OpenRouter `base_url` override when
/// cross-origin isolation (`ExplicitOnly`) guarantees no inherited provider
/// credential or primary pool is attached.
pub(crate) fn allow_openrouter_base_url_override(
    url: &str,
    credential_policy: RuntimeCredentialPolicy,
) -> bool {
    credential_policy == RuntimeCredentialPolicy::ExplicitOnly
        || is_same_http_origin(url, OPENROUTER_DEFAULT_BASE_URL)
}

/// Decides whether a delegated route may inherit parent provider credentials.
pub(crate) fn evaluate_delegation_origin(
    provider: &str,
    baseline_base_url: Option<&str>,
    route_base_url: Option<&str>,
) -> Result<DelegationOriginDecision, AgentError> {
    let Some(target_url) = route_base_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DelegationOriginDecision::InheritProviderCredentials);
    };
    let target_origin =
        parse_http_origin(target_url).map_err(|msg| AgentError::Config(msg.to_string()))?;
    if is_vertex_provider(provider) {
        return Err(AgentError::Config(
            "delegation_base_url is not supported for ambient-authenticated provider 'vertex'"
                .to_string(),
        ));
    }
    let baseline_origin = baseline_base_url.and_then(|raw| parse_http_origin(raw).ok());
    if baseline_origin.as_ref() == Some(&target_origin) {
        return Ok(DelegationOriginDecision::InheritProviderCredentials);
    }
    if is_bedrock_provider(provider) {
        return Err(AgentError::Config(format!(
            "Cross-origin delegation_base_url is not permitted for ambient-authenticated provider '{provider}'"
        )));
    }
    Ok(DelegationOriginDecision::ExplicitKeyOnly)
}

pub(crate) fn credential_policy_for_decision(
    decision: DelegationOriginDecision,
) -> RuntimeCredentialPolicy {
    match decision {
        DelegationOriginDecision::InheritProviderCredentials => {
            RuntimeCredentialPolicy::AllowProviderFallback
        }
        DelegationOriginDecision::ExplicitKeyOnly => RuntimeCredentialPolicy::ExplicitOnly,
    }
}

pub(crate) fn select_delegation_credential_pool<'a>(
    pool: Option<&'a Arc<CredentialPool>>,
    decision: DelegationOriginDecision,
    explicit_api_key: Option<&str>,
) -> Option<&'a Arc<CredentialPool>> {
    let has_explicit_key = explicit_api_key
        .map(str::trim)
        .is_some_and(|key| !key.is_empty());
    pool.filter(|_| {
        decision == DelegationOriginDecision::InheritProviderCredentials && !has_explicit_key
    })
}

pub(crate) fn missing_runtime_api_key_error(
    provider: &str,
    policy: RuntimeCredentialPolicy,
) -> AgentError {
    match policy {
        RuntimeCredentialPolicy::AllowProviderFallback => AgentError::Config(format!(
            "No API key configured for runtime-routed provider '{provider}'"
        )),
        RuntimeCredentialPolicy::ExplicitOnly => AgentError::Config(format!(
            "Cross-origin delegation_base_url for provider '{provider}' requires an explicit delegation_api_key"
        )),
    }
}
