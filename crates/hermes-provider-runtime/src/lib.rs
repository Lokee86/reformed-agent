//! Provider/model routing and LLM backend construction.
//!
//! This crate is intentionally below `hermes-cli`: provider/auth routing tests
//! should not compile terminal UI, slash-command handling, or gateway adapter
//! feature surfaces.

use std::sync::Arc;

use base64::Engine as _;
use futures::StreamExt;
use hermes_agent::bedrock::{bedrock_runtime_base_url, resolve_bedrock_region, BedrockProvider};
use hermes_agent::local_backends;
use hermes_agent::provider::{
    is_codex_chatgpt_token, AnthropicProvider, GenericProvider, HttpTransportPolicy,
    OpenAiProvider, OpenRouterProvider, OPENAI_CODEX_BASE_URL,
};
use hermes_agent::provider_profiles;
use hermes_agent::providers_extra::{
    CopilotProvider, KimiProvider, MiniMaxProvider, NousProvider, QwenProvider,
};
use hermes_agent::vertex::{
    has_vertex_credentials, VertexProvider, VERTEX_AUTH_SOURCE, VERTEX_PROVIDER_ID,
};
use hermes_agent::CodexProvider;
use hermes_config::{GatewayConfig, LlmProviderConfig};
use hermes_core::{AgentError, LlmProvider};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod handoff_switch;
pub mod key_verify;
pub mod local_policy;
pub mod routing_policy;
pub mod zdr_policy;

pub use handoff_switch::{
    prepare_provider_handoff, DestinationCapabilities, HandoffSwitchError, HandoffTrigger,
    PreparedProviderHandoff, ProviderHandoffInput, SessionInvariants,
    MAX_CONTEXT_EXHAUSTION_RETRIES,
};
pub use hermes_agent::local_backends::LocalBackendSpec;
pub use hermes_agent::provider_profiles::{
    normalize_runtime_provider_name, provider_api_key_from_env, provider_base_url_from_env,
    provider_default_base_url, AI_GATEWAY_BASE_URL, ALIBABA_CODING_PLAN_BASE_URL, ARCEE_BASE_URL,
    COPILOT_BASE_URL, DEEPINFRA_BASE_URL, DEEPSEEK_BASE_URL, DEFAULT_NOUS_INFERENCE_URL,
    FIREWORKS_BASE_URL, GMI_BASE_URL, GOOGLE_GEMINI_CLI_BASE_URL, HUGGINGFACE_BASE_URL,
    KILOCODE_BASE_URL, MINIMAX_CN_BASE_URL, NOVITA_BASE_URL, NVIDIA_BASE_URL,
    OLLAMA_CLOUD_BASE_URL, OPENCODE_GO_BASE_URL, OPENCODE_ZEN_BASE_URL, QWEN_BASE_URL,
    STEPFUN_BASE_URL, TENCENT_TOKENHUB_BASE_URL, UPSTAGE_BASE_URL, XAI_BASE_URL, XIAOMI_BASE_URL,
    ZAI_BASE_URL,
};
use hermes_agent::provider_profiles::{
    resolve_api_key_literal_or_env_ref, resolve_provider_api_key_with_env_source,
};
pub use key_verify::{
    effective_cloud_escalation_policy, verify_api_key, ApiKeyVerificationRequest,
    ApiKeyVerificationResult, ApiKeyVerificationStatus, DEFAULT_VERIFY_TIMEOUT_SECONDS,
};
pub use local_policy::{
    classify_provider_capability, is_strict_loopback_url, supports_api_key_verification,
    validate_cloud_escalation, CloudEscalationBlockedProvider, CloudEscalationPolicy,
    ProviderEndpointCapability, CLOUD_ESCALATION_ENV,
};
pub use zdr_policy::{
    enforce_zdr_extra_body, validate_zdr_provider, ZdrAdapter, ZdrBlockedProvider,
    ZdrEnforcingProvider, ZdrPolicy, COMMAND_CODE_CANONICAL_ZDR_BASE_URL, COMMAND_CODE_ZDR_HEADER,
    OPENROUTER_CANONICAL_ZDR_BASE_URL, REQUIRE_ZDR_ENV,
};

pub const GEMINI_BASE_URL: &str = provider_profiles::GEMINI_OPENAI_BASE_URL;
pub const KIMI_CODING_BASE_URL: &str = provider_profiles::KIMI_CODE_BASE_URL;
pub const KIMI_LEGACY_BASE_URL: &str = provider_profiles::KIMI_LEGACY_BASE_URL;
pub const KIMI_CODING_CN_BASE_URL: &str = provider_profiles::KIMI_CN_BASE_URL;
pub const OLLAMA_LOCAL_BASE_URL: &str = local_backends::OLLAMA_LOCAL_BASE_URL;
pub const LLAMA_CPP_BASE_URL: &str = local_backends::LLAMA_CPP_BASE_URL;
pub const VLLM_BASE_URL: &str = local_backends::VLLM_BASE_URL;
pub const MLX_BASE_URL: &str = local_backends::MLX_BASE_URL;
pub const APPLE_ANE_BASE_URL: &str = local_backends::APPLE_ANE_BASE_URL;
pub const SGLANG_BASE_URL: &str = local_backends::SGLANG_BASE_URL;
pub const TGI_BASE_URL: &str = local_backends::TGI_BASE_URL;
pub const LMSTUDIO_BASE_URL: &str = local_backends::LMSTUDIO_BASE_URL;
pub const LMDEPLOY_BASE_URL: &str = local_backends::LMDEPLOY_BASE_URL;
pub const LOCALAI_BASE_URL: &str = local_backends::LOCALAI_BASE_URL;
pub const KOBOLDCPP_BASE_URL: &str = local_backends::KOBOLDCPP_BASE_URL;
pub const TEXT_GENERATION_WEBUI_BASE_URL: &str = local_backends::TEXT_GENERATION_WEBUI_BASE_URL;
pub const TABBYAPI_BASE_URL: &str = local_backends::TABBYAPI_BASE_URL;

pub type OAuthTokenResolver<'a> = dyn Fn(&str) -> Option<String> + 'a;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRuntimeDiagnostic {
    pub requested_provider: String,
    pub runtime_provider: String,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key_present: bool,
    pub api_key_source: Option<String>,
    pub local_no_key_allowed: bool,
    pub uses_openai_pro_backend: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAuthSmokeCase {
    pub id: String,
    pub model: String,
    pub expected_runtime_provider: String,
    pub expected_api_key_present: bool,
    pub expected_api_key_source: Option<String>,
    pub expected_local_no_key_allowed: bool,
    pub expected_openai_pro_backend: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAuthSmokeResult {
    pub id: String,
    pub model: String,
    pub runtime_provider: String,
    pub api_key_present: bool,
    pub api_key_source: Option<String>,
    pub local_no_key_allowed: bool,
    pub uses_openai_pro_backend: bool,
    pub pass: bool,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAuthSmokeSummary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub covered_runtime_providers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAuthSmokeMatrix {
    pub pass: bool,
    pub summary: ProviderAuthSmokeSummary,
    pub results: Vec<ProviderAuthSmokeResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupModelSelection {
    pub requested_model: String,
    pub selected_model: String,
    pub fallback_used: bool,
    pub skipped_unavailable_models: Vec<String>,
}

impl StartupModelSelection {
    pub fn primary(model: impl Into<String>) -> Self {
        let model = model.into();
        Self {
            requested_model: model.clone(),
            selected_model: model,
            fallback_used: false,
            skipped_unavailable_models: Vec::new(),
        }
    }
}

pub fn local_backend_specs() -> &'static [LocalBackendSpec] {
    local_backends::local_backend_specs()
}

pub fn local_backend_spec(provider: &str) -> Option<&'static LocalBackendSpec> {
    local_backends::local_backend_spec(provider)
}

pub fn local_backend_resolved_base_url(
    provider: &str,
    config: Option<&GatewayConfig>,
) -> Option<String> {
    let spec = local_backend_spec(provider)?;
    config
        .and_then(|cfg| {
            cfg.llm_providers
                .get(spec.provider)
                .or_else(|| cfg.llm_providers.get(provider))
                .and_then(|entry| entry.base_url.clone())
        })
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| local_backends::local_backend_base_url_from_env(provider))
        .or_else(|| Some(spec.default_base_url.to_string()))
}

pub fn provider_runtime_diagnostic(
    config: &GatewayConfig,
    model: &str,
) -> ProviderRuntimeDiagnostic {
    provider_runtime_diagnostic_with_auth_resolver(config, model, None)
}

pub fn provider_runtime_diagnostic_with_auth_resolver(
    config: &GatewayConfig,
    model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
) -> ProviderRuntimeDiagnostic {
    let (provider_name, model_name) = resolve_provider_and_model(config, model);
    let runtime_provider = normalize_runtime_provider_name(provider_name.as_str());
    let provider_config =
        active_llm_provider_config(config, provider_name.as_str(), runtime_provider.as_str());
    let default_base_url = provider_default_base_url(provider_name.as_str())
        .or_else(|| provider_default_base_url(runtime_provider.as_str()));
    let base_url = provider_config
        .and_then(|c| c.base_url.clone())
        .or_else(|| provider_base_url_from_env(provider_name.as_str()))
        .or_else(|| provider_base_url_from_env(runtime_provider.as_str()))
        .or_else(|| default_base_url.map(ToString::to_string));
    let (api_key_present, api_key_source) = provider_runtime_api_key_source(
        provider_config,
        provider_name.as_str(),
        runtime_provider.as_str(),
        oauth_token_resolver,
    );
    let local_no_key_allowed = allow_no_api_key(
        provider_name.as_str(),
        runtime_provider.as_str(),
        base_url.as_deref(),
    );
    let api_key_for_backend_probe = provider_config
        .and_then(|c| c.api_key.as_deref())
        .and_then(resolve_api_key_literal_or_env_ref)
        .or_else(|| provider_api_key_from_env(provider_name.as_str()))
        .or_else(|| provider_api_key_from_env(runtime_provider.as_str()))
        .or_else(|| oauth_token_resolver.and_then(|resolver| resolver(provider_name.as_str())))
        .or_else(|| oauth_token_resolver.and_then(|resolver| resolver(runtime_provider.as_str())));
    let uses_openai_pro_backend = matches!(runtime_provider.as_str(), "openai-codex" | "codex")
        || (runtime_provider == "openai"
            && api_key_for_backend_probe
                .as_deref()
                .is_some_and(is_codex_chatgpt_token));
    ProviderRuntimeDiagnostic {
        requested_provider: provider_name,
        runtime_provider,
        model: model_name,
        base_url,
        api_key_present,
        api_key_source,
        local_no_key_allowed,
        uses_openai_pro_backend,
    }
}

pub fn provider_auth_smoke_matrix_with_auth_resolver(
    config: &GatewayConfig,
    cases: &[ProviderAuthSmokeCase],
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
) -> ProviderAuthSmokeMatrix {
    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        let diagnostic = provider_runtime_diagnostic_with_auth_resolver(
            config,
            case.model.as_str(),
            oauth_token_resolver,
        );
        let mut failures = Vec::new();
        if diagnostic.runtime_provider != case.expected_runtime_provider {
            failures.push(format!(
                "runtime_provider expected={} actual={}",
                case.expected_runtime_provider, diagnostic.runtime_provider
            ));
        }
        if diagnostic.api_key_present != case.expected_api_key_present {
            failures.push(format!(
                "api_key_present expected={} actual={}",
                case.expected_api_key_present, diagnostic.api_key_present
            ));
        }
        if diagnostic.api_key_source != case.expected_api_key_source {
            failures.push(format!(
                "api_key_source expected={:?} actual={:?}",
                case.expected_api_key_source, diagnostic.api_key_source
            ));
        }
        if diagnostic.local_no_key_allowed != case.expected_local_no_key_allowed {
            failures.push(format!(
                "local_no_key_allowed expected={} actual={}",
                case.expected_local_no_key_allowed, diagnostic.local_no_key_allowed
            ));
        }
        if diagnostic.uses_openai_pro_backend != case.expected_openai_pro_backend {
            failures.push(format!(
                "uses_openai_pro_backend expected={} actual={}",
                case.expected_openai_pro_backend, diagnostic.uses_openai_pro_backend
            ));
        }

        results.push(ProviderAuthSmokeResult {
            id: case.id.clone(),
            model: case.model.clone(),
            runtime_provider: diagnostic.runtime_provider,
            api_key_present: diagnostic.api_key_present,
            api_key_source: diagnostic.api_key_source,
            local_no_key_allowed: diagnostic.local_no_key_allowed,
            uses_openai_pro_backend: diagnostic.uses_openai_pro_backend,
            pass: failures.is_empty(),
            failures,
        });
    }

    let passed = results.iter().filter(|result| result.pass).count();
    let mut covered_runtime_providers = results
        .iter()
        .map(|result| result.runtime_provider.clone())
        .collect::<Vec<_>>();
    covered_runtime_providers.sort();
    covered_runtime_providers.dedup();
    ProviderAuthSmokeMatrix {
        pass: passed == results.len(),
        summary: ProviderAuthSmokeSummary {
            total: results.len(),
            passed,
            failed: results.len().saturating_sub(passed),
            covered_runtime_providers,
        },
        results,
    }
}

pub fn default_provider_auth_smoke_cases() -> Vec<ProviderAuthSmokeCase> {
    vec![
        provider_auth_smoke_case(
            "openai_dynamic_chatgpt_oauth",
            "openai:dynamic",
            "openai",
            true,
            Some("config.api_key"),
            false,
            true,
        ),
        provider_auth_smoke_case(
            "codex_oauth_resolver",
            "codex:gpt-5.5",
            "openai-codex",
            true,
            Some("oauth_resolver:codex"),
            false,
            true,
        ),
        provider_auth_smoke_case(
            "nous_key",
            "nous:Hermes-4",
            "nous",
            true,
            Some("config.api_key"),
            false,
            false,
        ),
        provider_auth_smoke_case(
            "anthropic_key",
            "anthropic:claude-sonnet-4-6",
            "anthropic",
            true,
            Some("config.api_key"),
            false,
            false,
        ),
        provider_auth_smoke_case(
            "gemini_oauth_resolver",
            "gemini-cli:gemini-2.5-pro",
            "google-gemini-cli",
            true,
            Some("oauth_resolver:gemini-cli"),
            false,
            false,
        ),
        provider_auth_smoke_case(
            "qwen_oauth_resolver",
            "qwen-cli:qwen3-coder",
            "qwen-oauth",
            true,
            Some("oauth_resolver:qwen-cli"),
            false,
            false,
        ),
        provider_auth_smoke_case(
            "openrouter_key",
            "openrouter:anthropic/claude-sonnet-4.6",
            "openrouter",
            true,
            Some("config.api_key"),
            false,
            false,
        ),
        provider_auth_smoke_case(
            "local_no_key_llamafile",
            "llamafile:local-gguf",
            "llama-cpp",
            false,
            None,
            true,
            false,
        ),
        provider_auth_smoke_case(
            "moa_virtual_no_key",
            "moa:default",
            "moa",
            false,
            None,
            true,
            false,
        ),
    ]
}

pub fn deterministic_provider_auth_smoke_matrix() -> ProviderAuthSmokeMatrix {
    let mut config = GatewayConfig::default();
    config.llm_providers.insert(
        "openai".to_string(),
        LlmProviderConfig {
            api_key: Some(chatgpt_oauth_fixture_token("matrix-openai-dynamic")),
            ..LlmProviderConfig::default()
        },
    );
    for (provider, key) in [
        ("nous", "nous-smoke-key"),
        ("anthropic", "anthropic-smoke-key"),
        ("openrouter", "openrouter-smoke-key"),
    ] {
        config.llm_providers.insert(
            provider.to_string(),
            LlmProviderConfig {
                api_key: Some(key.to_string()),
                ..LlmProviderConfig::default()
            },
        );
    }
    let resolver = |provider: &str| match provider {
        "codex" | "openai-codex" => Some("codex-oauth-smoke-token".to_string()),
        "gemini-cli" | "google-gemini-cli" => Some("gemini-oauth-smoke-token".to_string()),
        "qwen-cli" | "qwen-oauth" => Some("qwen-oauth-smoke-token".to_string()),
        _ => None,
    };
    provider_auth_smoke_matrix_with_auth_resolver(
        &config,
        &default_provider_auth_smoke_cases(),
        Some(&resolver),
    )
}

fn provider_auth_smoke_case(
    id: &str,
    model: &str,
    expected_runtime_provider: &str,
    expected_api_key_present: bool,
    expected_api_key_source: Option<&str>,
    expected_local_no_key_allowed: bool,
    expected_openai_pro_backend: bool,
) -> ProviderAuthSmokeCase {
    ProviderAuthSmokeCase {
        id: id.to_string(),
        model: model.to_string(),
        expected_runtime_provider: expected_runtime_provider.to_string(),
        expected_api_key_present,
        expected_api_key_source: expected_api_key_source.map(ToString::to_string),
        expected_local_no_key_allowed,
        expected_openai_pro_backend,
    }
}

fn chatgpt_oauth_fixture_token(account_id: &str) -> String {
    let payload = base64_url_no_pad(format!(
        r#"{{"sub":"user-smoke","https://api.openai.com/auth":{{"chatgpt_account_id":"{account_id}","chatgpt_plan_type":"plus"}}}}"#
    )
    .as_bytes());
    format!("eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.{payload}.sig")
}

fn base64_url_no_pad(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn provider_runtime_api_key_source(
    provider_config: Option<&LlmProviderConfig>,
    provider_name: &str,
    runtime_provider: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
) -> (bool, Option<String>) {
    if runtime_provider == VERTEX_PROVIDER_ID {
        // Vertex mints OAuth2 tokens per request, so no static key applies.
        // Like upstream's setup status, report the fast no-network check.
        let present = has_vertex_credentials();
        return (present, present.then(|| VERTEX_AUTH_SOURCE.to_string()));
    }
    if let Some(config) = provider_config {
        if config
            .api_key
            .as_deref()
            .and_then(resolve_api_key_literal_or_env_ref)
            .is_some()
        {
            return (true, Some("config.api_key".to_string()));
        }
        if let Some(env_name) = config
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if std::env::var(env_name)
                .ok()
                .is_some_and(|value| !value.trim().is_empty())
            {
                return (true, Some(format!("env:{env_name}")));
            }
        }
    }
    if provider_api_key_from_env(provider_name).is_some() {
        return (true, Some(format!("provider_env:{provider_name}")));
    }
    if provider_api_key_from_env(runtime_provider).is_some() {
        return (true, Some(format!("provider_env:{runtime_provider}")));
    }
    if oauth_token_resolver
        .and_then(|resolver| resolver(provider_name))
        .is_some()
    {
        return (true, Some(format!("oauth_resolver:{provider_name}")));
    }
    if oauth_token_resolver
        .and_then(|resolver| resolver(runtime_provider))
        .is_some()
    {
        return (true, Some(format!("oauth_resolver:{runtime_provider}")));
    }
    (false, None)
}

fn model_has_startup_backend_with_policy(
    config: &GatewayConfig,
    model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
    effective_policy: CloudEscalationPolicy,
) -> bool {
    let (provider_name, _model_name) = resolve_provider_and_model(config, model);
    let runtime_provider = normalize_runtime_provider_name(provider_name.as_str());
    let provider_config =
        active_llm_provider_config(config, provider_name.as_str(), runtime_provider.as_str());
    let effective_base_url = resolve_effective_base_url(
        provider_config,
        provider_name.as_str(),
        runtime_provider.as_str(),
    );
    if validate_cloud_escalation(
        effective_policy,
        provider_name.as_str(),
        runtime_provider.as_str(),
        effective_base_url.as_deref(),
    )
    .is_err()
    {
        return false;
    }
    let diag = provider_runtime_diagnostic_with_auth_resolver(config, model, oauth_token_resolver);
    diag.api_key_present || diag.local_no_key_allowed
}

fn resolve_effective_base_url(
    provider_config: Option<&LlmProviderConfig>,
    provider_name: &str,
    runtime_provider: &str,
) -> Option<String> {
    let default_base_url = provider_default_base_url(provider_name)
        .or_else(|| provider_default_base_url(runtime_provider))
        .or_else(|| {
            local_backends::local_backend_spec(runtime_provider).map(|spec| spec.default_base_url)
        });
    provider_config
        .and_then(|c| c.base_url.clone())
        .or_else(|| provider_base_url_from_env(provider_name))
        .or_else(|| provider_base_url_from_env(runtime_provider))
        .or_else(|| default_base_url.map(ToString::to_string))
}

pub fn configured_model_fallback_chain(config: &GatewayConfig) -> Vec<String> {
    if let Ok(raw) = std::env::var("HERMES_FALLBACK_MODELS") {
        let parsed: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .collect();
        if !parsed.is_empty() {
            return dedupe_model_chain(parsed);
        }
    }

    if let Ok(raw) = std::env::var("HERMES_FALLBACK_MODEL") {
        let value = raw.trim();
        if !value.is_empty() {
            return vec![value.to_string()];
        }
    }

    let mut chain = config.fallback_models.clone();
    if let Some(model) = config.fallback_model.as_deref() {
        chain.push(model.to_string());
    }
    dedupe_model_chain(chain)
}

fn dedupe_model_chain(chain: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for model in chain {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub fn select_startup_model_with_fallback(
    config: &GatewayConfig,
    requested_model: &str,
) -> StartupModelSelection {
    select_startup_model_with_fallback_and_auth_resolver(config, requested_model, None)
}

pub fn select_startup_model_with_fallback_and_auth_resolver(
    config: &GatewayConfig,
    requested_model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
) -> StartupModelSelection {
    select_startup_model_with_policy(
        config,
        requested_model,
        oauth_token_resolver,
        CloudEscalationPolicy::Allow,
    )
}

pub fn select_startup_model_with_policy(
    config: &GatewayConfig,
    requested_model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
    policy: CloudEscalationPolicy,
) -> StartupModelSelection {
    let effective_policy = CloudEscalationPolicy::effective(policy);
    let requested = requested_model.trim();
    let requested = if requested.is_empty() {
        "gpt-5.5"
    } else {
        requested
    };

    if model_has_startup_backend_with_policy(
        config,
        requested,
        oauth_token_resolver,
        effective_policy,
    ) {
        return StartupModelSelection::primary(requested.to_string());
    }

    let mut skipped = vec![requested.to_string()];
    for fallback in configured_model_fallback_chain(config) {
        if fallback.eq_ignore_ascii_case(requested) {
            continue;
        }
        if model_has_startup_backend_with_policy(
            config,
            &fallback,
            oauth_token_resolver,
            effective_policy,
        ) {
            tracing::warn!(
                "startup provider for '{}' has no configured credentials; using fallback model '{}'",
                requested,
                fallback
            );
            return StartupModelSelection {
                requested_model: requested.to_string(),
                selected_model: fallback,
                fallback_used: true,
                skipped_unavailable_models: skipped,
            };
        }
        skipped.push(fallback);
    }

    StartupModelSelection {
        requested_model: requested.to_string(),
        selected_model: requested.to_string(),
        fallback_used: false,
        skipped_unavailable_models: skipped,
    }
}

pub fn active_llm_provider_config<'a>(
    config: &'a GatewayConfig,
    provider_name: &str,
    runtime_provider: &str,
) -> Option<&'a LlmProviderConfig> {
    active_llm_provider_entry(config, provider_name, runtime_provider).map(|(_, cfg)| cfg)
}

/// The `llm_providers` entry a provider build reads: the one named exactly `provider_name`,
/// else the one named exactly `runtime_provider`, else the first by name of those named
/// either in another case.
pub fn active_llm_provider_entry<'a>(
    config: &'a GatewayConfig,
    provider_name: &str,
    runtime_provider: &str,
) -> Option<(&'a String, &'a LlmProviderConfig)> {
    let providers = &config.llm_providers;
    providers
        .get_key_value(provider_name)
        .or_else(|| providers.get_key_value(runtime_provider))
        .or_else(|| {
            providers
                .iter()
                .filter(|(name, _)| {
                    name.eq_ignore_ascii_case(provider_name)
                        || name.eq_ignore_ascii_case(runtime_provider)
                })
                .min_by_key(|(name, _)| name.as_str())
        })
}

pub fn resolve_provider_and_model(config: &GatewayConfig, model: &str) -> (String, String) {
    let trimmed = model.trim();
    if let Some((provider, model_name)) = trimmed.split_once(':') {
        return (provider.trim().to_string(), model_name.trim().to_string());
    }

    if let Some((provider, _)) = config.llm_providers.iter().find(|(_, cfg)| {
        cfg.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .is_some_and(|m| m == trimmed)
    }) {
        return (provider.to_string(), trimmed.to_string());
    }

    if let Some((provider, _)) = config
        .llm_providers
        .iter()
        .next()
        .filter(|_| config.llm_providers.len() == 1)
    {
        return (provider.to_string(), trimmed.to_string());
    }

    ("openai".to_string(), trimmed.to_string())
}

pub fn allow_no_api_key(
    provider_name: &str,
    runtime_provider: &str,
    base_url: Option<&str>,
) -> bool {
    local_backends::is_local_backend_provider(runtime_provider)
        || local_backends::is_local_backend_provider(provider_name)
        || runtime_provider == "moa"
        || provider_name == "moa"
        || runtime_provider == "bedrock"
        || provider_name == "bedrock"
        || base_url.is_some_and(local_backends::is_local_or_private_base_url)
}

pub fn build_provider(config: &GatewayConfig, model: &str) -> Arc<dyn LlmProvider> {
    build_provider_with_auth_resolver(config, model, None)
}

pub fn build_provider_with_auth_resolver(
    config: &GatewayConfig,
    model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
) -> Arc<dyn LlmProvider> {
    build_provider_with_policy(
        config,
        model,
        oauth_token_resolver,
        CloudEscalationPolicy::Allow,
    )
}

pub fn build_provider_with_policy(
    config: &GatewayConfig,
    model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
    policy: CloudEscalationPolicy,
) -> Arc<dyn LlmProvider> {
    build_provider_with_policies(
        config,
        model,
        oauth_token_resolver,
        policy,
        ZdrPolicy::Allow,
    )
}

pub fn build_provider_with_policies(
    config: &GatewayConfig,
    model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
    policy: CloudEscalationPolicy,
    zdr_policy: ZdrPolicy,
) -> Arc<dyn LlmProvider> {
    build_provider_with_managed_policy_result(
        config,
        model,
        oauth_token_resolver,
        hermes_config::managed_policy::load_managed_policy(),
        policy,
        zdr_policy,
    )
}

pub(crate) fn build_provider_with_managed_policy_result(
    config: &GatewayConfig,
    model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
    managed_result: Result<
        Option<hermes_config::managed_policy::ManagedPolicy>,
        hermes_config::managed_policy::ManagedPolicyError,
    >,
    policy: CloudEscalationPolicy,
    zdr_policy: ZdrPolicy,
) -> Arc<dyn LlmProvider> {
    let managed = match managed_result {
        Ok(policy) => policy,
        Err(err) => {
            return Arc::new(ZdrBlockedProvider {
                model: model.to_string(),
                reason: format!("managed policy load failed (fail-closed): {err}"),
            });
        }
    };
    build_provider_with_managed_policy(
        config,
        model,
        oauth_token_resolver,
        managed.as_ref(),
        policy,
        zdr_policy,
    )
}

pub(crate) fn build_provider_with_managed_policy(
    config: &GatewayConfig,
    model: &str,
    oauth_token_resolver: Option<&OAuthTokenResolver<'_>>,
    managed_policy: Option<&hermes_config::managed_policy::ManagedPolicy>,
    policy: CloudEscalationPolicy,
    zdr_policy: ZdrPolicy,
) -> Arc<dyn LlmProvider> {
    let (provider_name, model_name) = resolve_provider_and_model(config, model);
    let runtime_provider = normalize_runtime_provider_name(provider_name.as_str());
    if runtime_provider == "moa" {
        return Arc::new(NoBackendProvider {
            model: model.to_string(),
        });
    }

    let provider_config =
        active_llm_provider_config(config, provider_name.as_str(), runtime_provider.as_str());
    let request_timeout_seconds = provider_config.and_then(|c| c.request_timeout_seconds);

    let default_base_url = provider_default_base_url(provider_name.as_str())
        .or_else(|| provider_default_base_url(runtime_provider.as_str()));
    let base_url = provider_config
        .and_then(|c| c.base_url.clone())
        .or_else(|| provider_base_url_from_env(provider_name.as_str()))
        .or_else(|| provider_base_url_from_env(runtime_provider.as_str()))
        .or_else(|| default_base_url.map(ToString::to_string));

    let effective_policy = CloudEscalationPolicy::effective(policy);
    let effective_base_url = base_url.as_deref().or_else(|| {
        local_backends::local_backend_spec(runtime_provider.as_str())
            .map(|spec| spec.default_base_url)
    });
    if let Err(reason) = validate_cloud_escalation(
        effective_policy,
        provider_name.as_str(),
        runtime_provider.as_str(),
        effective_base_url,
    ) {
        return Arc::new(CloudEscalationBlockedProvider {
            model: model.to_string(),
            reason,
        });
    }

    let effective_zdr = ZdrPolicy::effective(managed_policy, zdr_policy);
    let zdr_adapter = match validate_zdr_provider(
        effective_zdr,
        provider_name.as_str(),
        runtime_provider.as_str(),
        effective_base_url,
    ) {
        Ok(adapter) => adapter,
        Err(reason) => {
            return Arc::new(ZdrBlockedProvider {
                model: model.to_string(),
                reason,
            });
        }
    };

    let model_name = hermes_agent::model_normalize::normalize_model_for_provider(
        model_name.as_str(),
        runtime_provider.as_str(),
    );

    if runtime_provider == VERTEX_PROVIDER_ID {
        // Resolved before any api_key or base_url lookup, as upstream does: the
        // credentials path must never be read as a static key, and the base URL
        // comes from the project and region when each token is minted.
        return Arc::new(
            VertexProvider::new(model_name)
                .with_optional_request_timeout_seconds(request_timeout_seconds),
        );
    }

    let resolved = resolve_provider_api_key_with_env_source(
        &[provider_name.as_str(), runtime_provider.as_str()],
        provider_config.and_then(|c| c.api_key.as_deref()),
        provider_config.and_then(|c| c.api_key_env_source.as_deref()),
        provider_config.and_then(|c| c.api_key_env.as_deref()),
        |name| oauth_token_resolver.and_then(|resolver| resolver(name)),
    );

    let local_no_key_ok = allow_no_api_key(
        provider_name.as_str(),
        runtime_provider.as_str(),
        base_url.as_deref(),
    );

    let (api_key, from_oauth_store) = match resolved {
        Some(pair) => pair,
        None if local_no_key_ok => ("local-no-key".to_string(), false),
        None => {
            tracing::warn!(
                "No API key for provider '{}'(runtime '{}'); using NoBackendProvider",
                provider_name,
                runtime_provider
            );
            return Arc::new(NoBackendProvider {
                model: model.to_string(),
            });
        }
    };

    let use_openai_pro_backend = matches!(runtime_provider.as_str(), "openai-codex" | "codex")
        || (runtime_provider == "openai" && is_codex_chatgpt_token(&api_key));
    if effective_policy.is_never() && use_openai_pro_backend {
        return Arc::new(CloudEscalationBlockedProvider {
            model: model.to_string(),
            reason: "cloud escalation blocked by policy (cloud_escalation=never): OpenAI Codex token routes to cloud-only backend".to_string(),
        });
    }
    if effective_policy.is_never() {
        let local_url = effective_base_url
            .expect("validate_cloud_escalation verified strict loopback base_url")
            .to_string();
        if runtime_provider == "anthropic" {
            let built = AnthropicProvider::new(&api_key)
                .with_model(model_name.as_str())
                .with_optional_request_timeout_seconds(request_timeout_seconds)
                .with_base_url(local_url)
                .with_transport_policy(HttpTransportPolicy::LocalOnly);
            return finish_local_provider(built, model_name);
        }
        let built = GenericProvider::new(local_url, &api_key, model_name.as_str())
            .with_optional_request_timeout_seconds(request_timeout_seconds)
            .with_provider_profile(runtime_provider.as_str())
            .with_transport_policy(HttpTransportPolicy::LocalOnly);
        return finish_local_provider(built, model_name);
    }
    let base_url = if use_openai_pro_backend {
        Some(base_url.unwrap_or_else(|| OPENAI_CODEX_BASE_URL.to_string()))
    } else {
        base_url
    };

    if let Some(adapter) = zdr_adapter {
        return match adapter {
            ZdrAdapter::OpenRouter => {
                let built = OpenRouterProvider::new(&api_key)
                    .with_model(model_name.as_str())
                    .with_optional_request_timeout_seconds(request_timeout_seconds)
                    .with_transport_policy(HttpTransportPolicy::NoRedirectNoProxy);
                zdr_policy::finish_zdr_provider(built, adapter, model.to_string())
            }
            ZdrAdapter::CommandCode => {
                let built = GenericProvider::new(
                    COMMAND_CODE_CANONICAL_ZDR_BASE_URL,
                    &api_key,
                    model_name.as_str(),
                )
                .with_optional_request_timeout_seconds(request_timeout_seconds)
                .with_header(COMMAND_CODE_ZDR_HEADER, "1")
                .with_transport_policy(HttpTransportPolicy::NoRedirectNoProxy);
                zdr_policy::finish_zdr_provider(built, adapter, model.to_string())
            }
        };
    }

    match runtime_provider.as_str() {
        "openai" => {
            if use_openai_pro_backend {
                let mut p = CodexProvider::openai_pro(&api_key, model_name.as_str())
                    .with_oauth_store_credential(from_oauth_store)
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                if let Some(url) = base_url {
                    p = p.with_base_url(url);
                }
                Arc::new(p)
            } else {
                let mut p = OpenAiProvider::new(&api_key)
                    .with_model(model_name.as_str())
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                if let Some(url) = base_url {
                    p = p.with_base_url(url);
                }
                Arc::new(p)
            }
        }
        "openai-codex" | "codex" => {
            let mut p = CodexProvider::openai_pro(&api_key, model_name.as_str())
                .with_oauth_store_credential(from_oauth_store)
                .with_optional_request_timeout_seconds(request_timeout_seconds);
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Arc::new(p)
        }
        "anthropic" => {
            let mut p = AnthropicProvider::new(&api_key)
                .with_oauth_store_credential(from_oauth_store)
                .with_model(model_name.as_str())
                .with_optional_request_timeout_seconds(request_timeout_seconds);
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Arc::new(p)
        }
        "bedrock" => {
            let mut p = BedrockProvider::new()
                .with_region(resolve_bedrock_region())
                .with_model(model_name.as_str());
            if let Some(url) =
                base_url.or_else(|| Some(bedrock_runtime_base_url(&resolve_bedrock_region())))
            {
                p = p.with_base_url(url);
            }
            Arc::new(p)
        }
        "openrouter" => {
            let p = OpenRouterProvider::new(&api_key)
                .with_model(model_name.as_str())
                .with_optional_request_timeout_seconds(request_timeout_seconds);
            Arc::new(p)
        }
        "qwen" | "qwen-oauth" => {
            let mut p = QwenProvider::new(&api_key)
                .with_model(model_name.as_str())
                .with_optional_request_timeout_seconds(request_timeout_seconds);
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Arc::new(p)
        }
        "kimi" | "moonshot" => {
            let mut p = KimiProvider::new(&api_key)
                .with_model(model_name.as_str())
                .with_optional_request_timeout_seconds(request_timeout_seconds);
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Arc::new(p)
        }
        "minimax" => {
            let mut p = MiniMaxProvider::new(&api_key)
                .with_model(model_name.as_str())
                .with_optional_request_timeout_seconds(request_timeout_seconds);
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Arc::new(p)
        }
        "gemini" => {
            let url = base_url
                .as_deref()
                .map(provider_profiles::gemini_openai_compatible_base_url)
                .unwrap_or_else(|| provider_profiles::GEMINI_OPENAI_BASE_URL.to_string());
            Arc::new(
                GenericProvider::new(url, &api_key, model_name.as_str())
                    .with_optional_request_timeout_seconds(request_timeout_seconds)
                    .with_provider_profile(runtime_provider.as_str()),
            )
        }
        "stepfun" => {
            let url = base_url.unwrap_or_else(|| STEPFUN_BASE_URL.to_string());
            Arc::new(
                GenericProvider::new(url, &api_key, model_name.as_str())
                    .with_optional_request_timeout_seconds(request_timeout_seconds)
                    .with_provider_profile(runtime_provider.as_str()),
            )
        }
        "nous" | "nous-api" => {
            let mut p = NousProvider::new(&api_key)
                .with_model(model_name.as_str())
                .with_optional_request_timeout_seconds(request_timeout_seconds);
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Arc::new(p)
        }
        "copilot" => {
            let p = CopilotProvider::new(
                base_url.unwrap_or_else(|| COPILOT_BASE_URL.to_string()),
                &api_key,
            )
            .with_model(model_name.as_str())
            .with_optional_request_timeout_seconds(request_timeout_seconds)
            .with_model_catalog();
            Arc::new(p)
        }
        local if local_backends::local_backend_spec(local).is_some() => {
            let spec = local_backends::local_backend_spec(local).expect("local spec checked");
            let url = base_url.unwrap_or_else(|| spec.default_base_url.to_string());
            Arc::new(
                GenericProvider::new(url, &api_key, model_name.as_str())
                    .with_optional_request_timeout_seconds(request_timeout_seconds)
                    .with_provider_profile(runtime_provider.as_str()),
            )
        }
        _ => {
            let url = base_url.unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            Arc::new(
                GenericProvider::new(url, &api_key, model_name.as_str())
                    .with_optional_request_timeout_seconds(request_timeout_seconds)
                    .with_provider_profile(runtime_provider.as_str()),
            )
        }
    }
}

pub struct NoBackendProvider {
    pub model: String,
}

#[async_trait::async_trait]
impl LlmProvider for NoBackendProvider {
    async fn chat_completion(
        &self,
        _messages: &[hermes_core::Message],
        _tools: &[hermes_core::ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<hermes_core::LlmResponse, AgentError> {
        Err(AgentError::LlmApi(format!(
            "NoBackendProvider: no LLM backend configured for model '{}'. \
             Configure an API key and provider in the config file.",
            self.model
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
        futures::stream::once(async move {
            Err(AgentError::LlmApi(
                "NoBackendProvider: no LLM backend configured for streaming.".to_string(),
            ))
        })
        .boxed()
    }
}

pub(crate) fn finish_local_provider<P: LlmProvider + 'static>(
    built: Result<P, AgentError>,
    model: String,
) -> Arc<dyn LlmProvider> {
    match built {
        Ok(p) => Arc::new(p),
        Err(e) => Arc::new(CloudEscalationBlockedProvider {
            model,
            reason: e.to_string(),
        }),
    }
}

include!("lib_tests.rs");

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "lib_coverage_gen.rs"]
mod coverage_gen;
