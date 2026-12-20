//! Fail-closed Zero Data Retention (ZDR) policy and final-boundary provider enforcement.
//!
//! Provider ZDR is a routing and upstream-retention contract enforced at the final
//! inference dispatch boundary (covering completions, streaming, retries, compaction,
//! delegation and fallback). It is NOT equivalent to end-to-end local non-retention
//! (local session transcripts, logs or operator proxies remain governed separately).
//!
//! Loopback endpoints (`127.0.0.1`, `[::1]`, `localhost`) do NOT automatically qualify
//! as ZDR because a local proxy can forward requests to retaining remote upstreams.
//! ZDR never overrides `CloudEscalationPolicy::Never`.

use std::env::VarError;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use hermes_agent::provider_profiles::normalize_runtime_provider_name;
use hermes_config::managed_policy::{zero_data_retention_required, ManagedPolicy};
use hermes_core::{AgentError, LlmProvider, LlmResponse, Message, StreamChunk, ToolSchema};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::local_policy::{is_strict_loopback_url, sanitize_url_for_diagnostic};

#[cfg(test)]
#[path = "zdr_policy_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "zdr_policy_wire_tests.rs"]
mod wire_tests;

/// Environment variable enforcing fail-closed Zero Data Retention (`HERMES_REQUIRE_ZDR=1`).
pub const REQUIRE_ZDR_ENV: &str = "HERMES_REQUIRE_ZDR";
/// Canonical HTTPS base URL for verified OpenRouter ZDR routing.
pub const OPENROUTER_CANONICAL_ZDR_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// Canonical HTTPS base URL for verified Command Code ZDR routing.
pub const COMMAND_CODE_CANONICAL_ZDR_BASE_URL: &str = "https://api.commandcode.ai/v1";
/// Required ZDR request header for Command Code.
pub const COMMAND_CODE_ZDR_HEADER: &str = "x-cmd-zdr";

/// Controls whether provider inference requires verified Zero Data Retention enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZdrPolicy {
    /// Standard provider routing (ZDR not required).
    #[default]
    Allow,
    /// Only verified ZDR adapters on canonical HTTPS endpoints with strict transport
    /// (`NoRedirectNoProxy`) and locked ZDR request parameters are permitted.
    Require,
}

impl ZdrPolicy {
    /// Parse a policy value. Empty/whitespace, `"allow"`, `"false"`, `"0"`, or `"off"`
    /// resolve to [`Self::Allow`]; any other value (including unknown strings) fails closed
    /// to [`Self::Require`].
    #[must_use]
    pub fn parse_value(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("allow")
            || trimmed.eq_ignore_ascii_case("false")
            || trimmed == "0"
            || trimmed.eq_ignore_ascii_case("off")
        {
            Self::Allow
        } else {
            Self::Require
        }
    }

    /// Parse an environment lookup result (missing -> `Allow`, non-Unicode -> `Require`).
    #[must_use]
    pub fn from_env_result(result: Result<String, VarError>) -> Self {
        match result {
            Ok(raw) => Self::parse_value(&raw),
            Err(VarError::NotPresent) => Self::Allow,
            Err(VarError::NotUnicode(_)) => Self::Require,
        }
    }

    /// Read `HERMES_REQUIRE_ZDR` from the environment (fail-closed on unknown/non-Unicode).
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_result(std::env::var(REQUIRE_ZDR_ENV))
    }

    /// Monotonically combine managed policy, environment and explicit caller preference.
    /// Any `Require` or managed `require_zero_data_retention: true` cannot be weakened.
    #[must_use]
    pub fn effective(managed: Option<&ManagedPolicy>, explicit: Self) -> Self {
        let requested = explicit.is_required() || Self::from_env().is_required();
        if zero_data_retention_required(managed, requested) {
            Self::Require
        } else {
            Self::Allow
        }
    }

    #[must_use]
    pub fn is_required(self) -> bool {
        matches!(self, Self::Require)
    }
}

/// Verified ZDR-capable provider adapter with canonical endpoint and wire enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZdrAdapter {
    OpenRouter,
    CommandCode,
}

fn matches_canonical_https_base(raw: &str, expected: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == expected
        || (trimmed.len() == expected.len() + 1
            && trimmed.starts_with(expected)
            && trimmed.ends_with('/'))
}

/// Validates whether `(requested_provider, runtime_provider, base_url)` satisfies `policy`.
///
/// Loopback URLs are explicitly rejected under [`ZdrPolicy::Require`].
pub fn validate_zdr_provider(
    policy: ZdrPolicy,
    requested_provider: &str,
    runtime_provider: &str,
    base_url: Option<&str>,
) -> Result<Option<ZdrAdapter>, String> {
    if !policy.is_required() {
        return Ok(None);
    }

    if let Some(url) = base_url.map(str::trim).filter(|s| !s.is_empty()) {
        if is_strict_loopback_url(url) {
            return Err(format!(
                "zero data retention policy rejected loopback endpoint '{}' for provider '{}': local proxies can forward to retaining remote upstreams",
                sanitize_url_for_diagnostic(url),
                requested_provider
            ));
        }
    }

    let req_norm = requested_provider.trim().to_ascii_lowercase();
    let rt_norm = normalize_runtime_provider_name(runtime_provider);

    if rt_norm == "openrouter" {
        let canonical_ok = match base_url.map(str::trim).filter(|s| !s.is_empty()) {
            None => true,
            Some(url) => matches_canonical_https_base(url, OPENROUTER_CANONICAL_ZDR_BASE_URL),
        };
        if canonical_ok {
            return Ok(Some(ZdrAdapter::OpenRouter));
        }
        return Err(format!(
            "zero data retention policy rejected non-canonical OpenRouter endpoint '{}'",
            sanitize_url_for_diagnostic(base_url.unwrap_or_default())
        ));
    }

    if matches!(req_norm.as_str(), "command-code" | "commandcode")
        || matches!(rt_norm.as_str(), "command-code" | "commandcode")
    {
        let canonical_ok = match base_url.map(str::trim).filter(|s| !s.is_empty()) {
            None => true,
            Some(url) => matches_canonical_https_base(url, COMMAND_CODE_CANONICAL_ZDR_BASE_URL),
        };
        if canonical_ok {
            return Ok(Some(ZdrAdapter::CommandCode));
        }
        return Err(format!(
            "zero data retention policy rejected non-canonical Command Code endpoint '{}'",
            sanitize_url_for_diagnostic(base_url.unwrap_or_default())
        ));
    }

    Err(format!(
        "zero data retention policy rejected unverified provider '{}' (runtime '{}')",
        requested_provider, rt_norm
    ))
}

/// Validates and locks request `extra_body` parameters at the final dispatch boundary.
pub fn enforce_zdr_extra_body(
    adapter: ZdrAdapter,
    extra_body: Option<&Value>,
) -> Result<Value, AgentError> {
    let map = match extra_body {
        None => Map::new(),
        Some(Value::Object(existing)) => existing.clone(),
        Some(_) => {
            return Err(AgentError::Config(
                "zero data retention policy requires object extra_body".to_string(),
            ));
        }
    };

    if map.contains_key("plugins") {
        return Err(AgentError::Config(
            "zero data retention policy prohibits provider-hosted plugins".to_string(),
        ));
    }

    match adapter {
        ZdrAdapter::OpenRouter => enforce_openrouter_zdr_body(map),
        ZdrAdapter::CommandCode => {
            if map.contains_key("headers") || map.contains_key("extra_headers") {
                return Err(AgentError::Config(
                    "zero data retention policy prohibits custom header overrides".to_string(),
                ));
            }
            Ok(Value::Object(map))
        }
    }
}

fn enforce_openrouter_zdr_body(mut map: Map<String, Value>) -> Result<Value, AgentError> {
    if map.contains_key("provider_preferences") {
        return Err(AgentError::Config(
            "zero data retention policy prohibits 'provider_preferences' override".to_string(),
        ));
    }
    if map.contains_key("openrouter_min_coding_score") {
        return Err(AgentError::Config(
            "zero data retention policy prohibits 'openrouter_min_coding_score' plugin injection"
                .to_string(),
        ));
    }
    for key in ["response_cache", "response_cache_enabled"] {
        if let Some(val) = map.get(key) {
            let enables_cache = match val {
                Value::Bool(b) => *b,
                Value::Object(obj) => obj.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                _ => true,
            };
            if enables_cache {
                return Err(AgentError::Config(format!(
                    "zero data retention policy prohibits '{key}' caching"
                )));
            }
        }
    }
    // Explicitly set both cache flags to false so OpenRouterProvider::parse_response_cache_control
    // cannot fall back to HERMES_OPENROUTER_RESPONSE_CACHE=1; merge_extra_body strips both keys
    // before wire transmission.
    map.insert("response_cache".to_string(), Value::Bool(false));
    map.insert("response_cache_enabled".to_string(), Value::Bool(false));
    map.remove("response_cache_ttl_secs");
    map.remove("response_cache_clear");

    let mut provider_obj = match map.remove("provider") {
        None => Map::new(),
        Some(Value::Object(obj)) => obj,
        Some(_) => {
            return Err(AgentError::Config(
                "zero data retention policy requires 'provider' routing field to be a JSON object"
                    .to_string(),
            ));
        }
    };

    if let Some(dc) = provider_obj.get("data_collection") {
        if dc.as_str() != Some("deny") {
            return Err(AgentError::Config(
                "zero data retention policy prohibits overriding provider.data_collection"
                    .to_string(),
            ));
        }
    }
    if let Some(zdr) = provider_obj.get("zdr") {
        if zdr.as_bool() != Some(true) {
            return Err(AgentError::Config(
                "zero data retention policy prohibits disabling provider.zdr".to_string(),
            ));
        }
    }
    if let Some(fallbacks) = provider_obj.get("allow_fallbacks") {
        if fallbacks.as_bool() != Some(false) {
            return Err(AgentError::Config(
                "zero data retention policy prohibits provider.allow_fallbacks".to_string(),
            ));
        }
    }

    provider_obj.insert("data_collection".to_string(), Value::String("deny".into()));
    provider_obj.insert("zdr".to_string(), Value::Bool(true));
    provider_obj.insert("allow_fallbacks".to_string(), Value::Bool(false));
    map.insert("provider".to_string(), Value::Object(provider_obj));
    Ok(Value::Object(map))
}

/// Fail-closed [`LlmProvider`] returned when ZDR policy blocks provider construction.
pub struct ZdrBlockedProvider {
    pub model: String,
    pub reason: String,
}

#[async_trait]
impl LlmProvider for ZdrBlockedProvider {
    async fn chat_completion(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        Err(AgentError::Config(self.reason.clone()))
    }

    fn chat_completion_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        let err = AgentError::Config(self.reason.clone());
        stream::once(async move { Err(err) }).boxed()
    }
}

/// Finalises a ZDR-configured provider result, failing closed to [`ZdrBlockedProvider`]
/// if strict transport setup fails.
pub(crate) fn finish_zdr_provider<P: LlmProvider + 'static>(
    built: Result<P, AgentError>,
    adapter: ZdrAdapter,
    model: String,
) -> Arc<dyn LlmProvider> {
    match built {
        Ok(p) => Arc::new(ZdrEnforcingProvider::new(Arc::new(p), adapter)),
        Err(err) => Arc::new(ZdrBlockedProvider {
            model,
            reason: format!("failed to configure strict ZDR transport: {err}"),
        }),
    }
}

/// Final-boundary [`LlmProvider`] wrapper that enforces ZDR parameters before every
/// completion and streaming call (covering retries, compaction, delegation and fallback).
pub struct ZdrEnforcingProvider {
    inner: Arc<dyn LlmProvider>,
    adapter: ZdrAdapter,
}

impl ZdrEnforcingProvider {
    #[must_use]
    pub(crate) fn new(inner: Arc<dyn LlmProvider>, adapter: ZdrAdapter) -> Self {
        Self { inner, adapter }
    }
}

#[async_trait]
impl LlmProvider for ZdrEnforcingProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        let enforced = enforce_zdr_extra_body(self.adapter, extra_body)?;
        self.inner
            .chat_completion(
                messages,
                tools,
                max_tokens,
                temperature,
                model,
                Some(&enforced),
            )
            .await
    }

    fn chat_completion_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        match enforce_zdr_extra_body(self.adapter, extra_body) {
            Ok(enforced) => self.inner.chat_completion_stream(
                messages,
                tools,
                max_tokens,
                temperature,
                model,
                Some(&enforced),
            ),
            Err(err) => stream::once(async move { Err(err) }).boxed(),
        }
    }
}
