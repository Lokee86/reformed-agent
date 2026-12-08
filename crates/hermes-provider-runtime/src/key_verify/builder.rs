//! Isolated provider construction for explicit API-key verification.

use std::sync::Arc;

use hermes_agent::provider::{
    AnthropicProvider, GenericProvider, HttpTransportPolicy, OpenAiProvider, OpenRouterProvider,
};
use hermes_agent::provider_profiles::{self, COPILOT_BASE_URL, STEPFUN_BASE_URL};
use hermes_agent::providers_extra::{
    CopilotProvider, KimiProvider, MiniMaxProvider, NousProvider, QwenProvider,
};
use hermes_core::{AgentError, LlmProvider};

pub(crate) fn has_builtin_verify_endpoint(runtime_provider: &str) -> bool {
    matches!(
        runtime_provider,
        "openai"
            | "anthropic"
            | "openrouter"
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
}

pub(crate) fn build_explicit_api_key_provider(
    runtime_provider: &str,
    api_key: &str,
    model: &str,
    base_url: Option<String>,
    timeout_secs: u64,
    transport_policy: HttpTransportPolicy,
) -> Result<Arc<dyn LlmProvider>, AgentError> {
    let timeout = Some(timeout_secs as f64);
    if let Some(url) = base_url.as_deref().filter(|_| {
        transport_policy == HttpTransportPolicy::LocalOnly && runtime_provider != "anthropic"
    }) {
        return Ok(Arc::new(
            GenericProvider::new(url.to_string(), api_key, model)
                .with_optional_request_timeout_seconds(timeout)
                .with_provider_profile(runtime_provider)
                .with_transport_policy(HttpTransportPolicy::LocalOnly)?,
        ));
    }
    match runtime_provider {
        "openai" => {
            let mut p = OpenAiProvider::new(api_key)
                .with_model(model)
                .with_optional_request_timeout_seconds(timeout)
                .with_transport_policy(transport_policy)?;
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Ok(Arc::new(p))
        }
        "anthropic" => {
            let mut p = AnthropicProvider::new(api_key)
                .with_model(model)
                .with_optional_request_timeout_seconds(timeout)
                .with_transport_policy(transport_policy)?;
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Ok(Arc::new(p))
        }
        "openrouter" => match base_url {
            Some(url) => Ok(Arc::new(
                GenericProvider::new(url, api_key, model)
                    .with_optional_request_timeout_seconds(timeout)
                    .with_provider_profile(runtime_provider)
                    .with_transport_policy(transport_policy)?,
            )),
            None => Ok(Arc::new(
                OpenRouterProvider::new(api_key)
                    .with_model(model)
                    .with_optional_request_timeout_seconds(timeout)
                    .with_transport_policy(transport_policy)?,
            )),
        },
        "qwen" | "qwen-oauth" => {
            let mut p = QwenProvider::new(api_key)
                .with_model(model)
                .with_optional_request_timeout_seconds(timeout)
                .with_transport_policy(transport_policy)?;
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Ok(Arc::new(p))
        }
        "kimi" | "moonshot" => {
            let mut p = KimiProvider::new(api_key)
                .with_model(model)
                .with_optional_request_timeout_seconds(timeout)
                .with_transport_policy(transport_policy)?;
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Ok(Arc::new(p))
        }
        "minimax" => {
            let mut p = MiniMaxProvider::new(api_key)
                .with_model(model)
                .with_optional_request_timeout_seconds(timeout)
                .with_transport_policy(transport_policy)?;
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Ok(Arc::new(p))
        }
        "gemini" => {
            let url = base_url
                .as_deref()
                .map(provider_profiles::gemini_openai_compatible_base_url)
                .unwrap_or_else(|| provider_profiles::GEMINI_OPENAI_BASE_URL.to_string());
            Ok(Arc::new(
                GenericProvider::new(url, api_key, model)
                    .with_optional_request_timeout_seconds(timeout)
                    .with_provider_profile(runtime_provider)
                    .with_transport_policy(transport_policy)?,
            ))
        }
        "stepfun" => {
            let url = base_url.unwrap_or_else(|| STEPFUN_BASE_URL.to_string());
            Ok(Arc::new(
                GenericProvider::new(url, api_key, model)
                    .with_optional_request_timeout_seconds(timeout)
                    .with_provider_profile(runtime_provider)
                    .with_transport_policy(transport_policy)?,
            ))
        }
        "nous" | "nous-api" => {
            let mut p = NousProvider::new(api_key)
                .with_model(model)
                .with_optional_request_timeout_seconds(timeout)
                .with_transport_policy(transport_policy)?;
            if let Some(url) = base_url {
                p = p.with_base_url(url);
            }
            Ok(Arc::new(p))
        }
        "copilot" => Ok(Arc::new(
            CopilotProvider::new(
                base_url.unwrap_or_else(|| COPILOT_BASE_URL.to_string()),
                api_key,
            )
            .with_model(model)
            .with_optional_request_timeout_seconds(timeout)
            .with_transport_policy(transport_policy)?,
        )),
        _ => {
            let url = base_url.ok_or_else(|| {
                AgentError::Config(format!(
                    "Provider '{runtime_provider}' has no canonical endpoint and requires an explicitly authorised base_url."
                ))
            })?;
            Ok(Arc::new(
                GenericProvider::new(url, api_key, model)
                    .with_optional_request_timeout_seconds(timeout)
                    .with_provider_profile(runtime_provider)
                    .with_transport_policy(transport_policy)?,
            ))
        }
    }
}
