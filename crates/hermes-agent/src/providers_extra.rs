//! Additional LLM provider implementations for non-standard APIs.
//!
//! - [`QwenProvider`]: Alibaba Tongyi Qianwen (通义千问)
//! - [`KimiProvider`]: Moonshot AI (月之暗面)
//! - [`MiniMaxProvider`]: MiniMax AI
//! - [`NousProvider`]: Nous Research
//! - [`CopilotProvider`]: GitHub Copilot HTTP

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use serde_json::Value;

use hermes_core::{AgentError, LlmProvider, LlmResponse, Message, StreamChunk, ToolSchema};

use crate::api_bridge::CodexProvider;
use crate::provider::{is_openai_dynamic_model_alias, GenericProvider, HttpTransportPolicy};
use crate::provider_profiles;

fn openrouter_compatible_extra_body(extra_body: Option<&Value>) -> Option<Value> {
    let Some(Value::Object(map)) = extra_body else {
        return extra_body.cloned();
    };

    let mut cleaned = map.clone();

    // Nous' inference API is OpenRouter-compatible. Use the documented
    // cross-provider reasoning object instead of leaking provider-specific or
    // Hermes-local control keys into the request body.
    if !cleaned.contains_key("reasoning") {
        if let Some(effort) = cleaned.remove("reasoning_effort") {
            cleaned.insert(
                "reasoning".to_string(),
                serde_json::json!({ "effort": effort }),
            );
        }
    } else {
        cleaned.remove("reasoning_effort");
    }

    Some(Value::Object(cleaned))
}

// ---------------------------------------------------------------------------
// QwenProvider — Alibaba Tongyi Qianwen (通义千问)
// ---------------------------------------------------------------------------

/// Alibaba Tongyi Qianwen provider via the DashScope OpenAI-compatible endpoint.
///
/// Default base URL: `https://dashscope.aliyuncs.com/compatible-mode/v1`
/// Default model: `qwen-turbo`
#[derive(Debug, Clone)]
pub struct QwenProvider {
    inner: GenericProvider,
}

impl QwenProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            inner: GenericProvider::new(
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                api_key,
                "qwen-turbo",
            )
            .with_provider_profile("qwen-oauth"),
        }
    }

    pub fn with_model(self, model: impl Into<String>) -> Self {
        Self {
            inner: self.inner.with_model(model),
        }
    }

    pub fn with_base_url(self, url: impl Into<String>) -> Self {
        Self {
            inner: self.inner.with_base_url(url),
        }
    }

    pub fn with_optional_request_timeout_seconds(self, seconds: Option<f64>) -> Self {
        Self {
            inner: self.inner.with_optional_request_timeout_seconds(seconds),
        }
    }

    pub fn with_transport_policy(self, policy: HttpTransportPolicy) -> Result<Self, AgentError> {
        Ok(Self {
            inner: self.inner.with_transport_policy(policy)?,
        })
    }
}

#[async_trait]
impl LlmProvider for QwenProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        self.inner
            .chat_completion(messages, tools, max_tokens, temperature, model, extra_body)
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
        self.inner.chat_completion_stream(
            messages,
            tools,
            max_tokens,
            temperature,
            model,
            extra_body,
        )
    }
}

// ---------------------------------------------------------------------------
// KimiProvider — Moonshot AI (月之暗面)
// ---------------------------------------------------------------------------

/// Moonshot AI / Kimi provider.
///
/// Default base URL: `https://api.moonshot.ai/v1`
/// Default model: `kimi-k2-turbo-preview`
#[derive(Debug, Clone)]
pub struct KimiProvider {
    inner: GenericProvider,
}

impl KimiProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            inner: GenericProvider::new(
                provider_profiles::KIMI_LEGACY_BASE_URL,
                api_key,
                "kimi-k2-turbo-preview",
            )
            .with_provider_profile("kimi-coding"),
        }
    }

    pub fn with_model(self, model: impl Into<String>) -> Self {
        Self {
            inner: self.inner.with_model(model),
        }
    }

    pub fn with_base_url(self, url: impl Into<String>) -> Self {
        Self {
            inner: self.inner.with_base_url(url),
        }
    }

    pub fn with_optional_request_timeout_seconds(self, seconds: Option<f64>) -> Self {
        Self {
            inner: self.inner.with_optional_request_timeout_seconds(seconds),
        }
    }

    pub fn with_transport_policy(self, policy: HttpTransportPolicy) -> Result<Self, AgentError> {
        Ok(Self {
            inner: self.inner.with_transport_policy(policy)?,
        })
    }
}

#[async_trait]
impl LlmProvider for KimiProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        self.inner
            .chat_completion(messages, tools, max_tokens, temperature, model, extra_body)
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
        self.inner.chat_completion_stream(
            messages,
            tools,
            max_tokens,
            temperature,
            model,
            extra_body,
        )
    }
}

// ---------------------------------------------------------------------------
// MiniMaxProvider
// ---------------------------------------------------------------------------

/// MiniMax provider.
///
/// Default base URL: `https://api.minimax.chat/v1`
/// Default model: `abab6.5s-chat`
#[derive(Debug, Clone)]
pub struct MiniMaxProvider {
    inner: GenericProvider,
}

impl MiniMaxProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            inner: GenericProvider::new("https://api.minimax.chat/v1", api_key, "abab6.5s-chat")
                .with_provider_profile("minimax"),
        }
    }

    pub fn with_model(self, model: impl Into<String>) -> Self {
        Self {
            inner: self.inner.with_model(model),
        }
    }

    pub fn with_base_url(self, url: impl Into<String>) -> Self {
        Self {
            inner: self.inner.with_base_url(url),
        }
    }

    pub fn with_optional_request_timeout_seconds(self, seconds: Option<f64>) -> Self {
        Self {
            inner: self.inner.with_optional_request_timeout_seconds(seconds),
        }
    }

    pub fn with_transport_policy(self, policy: HttpTransportPolicy) -> Result<Self, AgentError> {
        Ok(Self {
            inner: self.inner.with_transport_policy(policy)?,
        })
    }
}

#[async_trait]
impl LlmProvider for MiniMaxProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        self.inner
            .chat_completion(messages, tools, max_tokens, temperature, model, extra_body)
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
        self.inner.chat_completion_stream(
            messages,
            tools,
            max_tokens,
            temperature,
            model,
            extra_body,
        )
    }
}

// ---------------------------------------------------------------------------
// NousProvider — Nous Research
// ---------------------------------------------------------------------------

/// Nous Research inference API provider.
///
/// Default base URL: `https://inference-api.nousresearch.com/v1`
/// Default model: `hermes-3-llama-3.1-405b`
#[derive(Debug, Clone)]
pub struct NousProvider {
    inner: GenericProvider,
}

impl NousProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            inner: GenericProvider::new(
                "https://inference-api.nousresearch.com/v1",
                api_key,
                "hermes-3-llama-3.1-405b",
            )
            .with_provider_profile("nous"),
        }
    }

    pub fn with_model(self, model: impl Into<String>) -> Self {
        Self {
            inner: self.inner.with_model(model),
        }
    }

    pub fn with_base_url(self, url: impl Into<String>) -> Self {
        Self {
            inner: self.inner.with_base_url(url),
        }
    }

    pub fn with_optional_request_timeout_seconds(self, seconds: Option<f64>) -> Self {
        Self {
            inner: self.inner.with_optional_request_timeout_seconds(seconds),
        }
    }

    pub fn with_transport_policy(self, policy: HttpTransportPolicy) -> Result<Self, AgentError> {
        Ok(Self {
            inner: self.inner.with_transport_policy(policy)?,
        })
    }
}

#[async_trait]
impl LlmProvider for NousProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        let extra_body = openrouter_compatible_extra_body(extra_body);
        self.inner
            .chat_completion(
                messages,
                tools,
                max_tokens,
                temperature,
                model,
                extra_body.as_ref(),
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
        let extra_body = openrouter_compatible_extra_body(extra_body);
        self.inner.chat_completion_stream(
            messages,
            tools,
            max_tokens,
            temperature,
            model,
            extra_body.as_ref(),
        )
    }
}

// ---------------------------------------------------------------------------
// CopilotProvider — GitHub Copilot HTTP
// ---------------------------------------------------------------------------

#[path = "providers_extra/copilot_catalog.rs"]
mod copilot_catalog;

use copilot_catalog::{legacy_support, reconcile_effort, CopilotCatalog, EffortSupport};

/// GitHub Copilot HTTP provider with a configurable inference base URL.
/// GPT-5 and later models go to its Responses API, the rest to Chat
/// Completions.
///
/// Default model: `gpt-4o`
#[derive(Debug, Clone)]
pub struct CopilotProvider {
    inner: GenericProvider,
    responses: CodexProvider,
    catalog: Option<Arc<CopilotCatalog>>,
}

impl CopilotProvider {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        let inner = GenericProvider::new(base_url, api_key, "gpt-4o");
        let responses = CodexProvider::new(inner.api_key.clone())
            .with_base_url(inner.base_url.clone())
            .with_model(inner.model.clone());
        Self {
            inner,
            responses,
            catalog: None,
        }
    }

    pub fn with_model(self, model: impl Into<String>) -> Self {
        let model = model.into();
        Self {
            inner: self.inner.with_model(model.clone()),
            responses: self.responses.with_model(model),
            ..self
        }
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.inner = self.inner.with_base_url(url);
        self.responses = self.responses.with_base_url(self.inner.base_url.clone());
        if self.catalog.is_some() {
            self.catalog = CopilotCatalog::for_base_url(&self.inner.base_url);
        }
        self
    }

    /// Reconcile requested reasoning effort against the account's catalogue.
    /// Lookups use the same recognised HTTPS origin and credential as inference.
    /// A disabled, missing or unavailable lookup leaves inference available.
    pub fn with_model_catalog(mut self) -> Self {
        if !matches!(self.inner.api_key.trim(), "" | "local-no-key") {
            self.catalog = CopilotCatalog::for_base_url(&self.inner.base_url);
        }
        self
    }

    pub fn with_optional_request_timeout_seconds(self, seconds: Option<f64>) -> Self {
        Self {
            inner: self.inner.with_optional_request_timeout_seconds(seconds),
            responses: self
                .responses
                .with_optional_request_timeout_seconds(seconds),
            ..self
        }
    }

    pub fn with_transport_policy(self, policy: HttpTransportPolicy) -> Result<Self, AgentError> {
        Ok(Self {
            inner: self.inner.with_transport_policy(policy)?,
            responses: self.responses.with_transport_policy(policy)?,
            ..self
        })
    }

    /// Whether the request's wire model answers only on the Responses API.
    fn uses_responses_api(&self, model: Option<&str>, extra_body: Option<&Value>) -> bool {
        let wire_model = match extra_body.and_then(|body| body.get("model")) {
            Some(Value::String(model)) => model,
            _ => model.unwrap_or(&self.inner.model),
        };
        requires_responses_api(wire_model)
    }

    /// The effort levels the model is known to accept: the catalogue's
    /// answer, else the pattern list upstream falls back to.
    async fn known_effort_levels(&self, model: Option<&str>, body: Option<&Value>) -> Vec<String> {
        let wire_model = match body.and_then(|body| body.get("model")) {
            Some(Value::String(model)) => model,
            _ => model.unwrap_or(&self.inner.model),
        }
        .trim();
        let lookup = match wire_model.get(..7) {
            Some(prefix) if prefix.eq_ignore_ascii_case("openai/") => &wire_model[7..],
            _ => wire_model,
        };
        let support = match &self.catalog {
            Some(catalog) => catalog.effort_support(&self.inner.api_key, lookup).await,
            None => EffortSupport::Unknown,
        };
        match support {
            EffortSupport::Supported(levels) => levels,
            EffortSupport::Unsupported => Vec::new(),
            EffortSupport::Unknown => match legacy_support(lookup) {
                EffortSupport::Supported(levels) => levels,
                _ => Vec::new(),
            },
        }
    }

    /// The Responses API body, with the effort clamped to known levels.
    async fn responses_body(&self, model: Option<&str>, body: Option<&Value>) -> Option<Value> {
        let levels = self.known_effort_levels(model, body).await;
        responses_extra_body(body, &levels)
    }

    async fn reconcile_reasoning<'a>(
        &self,
        model: Option<&str>,
        extra_body: Option<&'a Value>,
    ) -> Option<Cow<'a, Value>> {
        let body = extra_body?;
        let Some((catalog, effort)) = self.catalog.as_ref().zip(requested_catalog_effort(body))
        else {
            return Some(Cow::Borrowed(body));
        };
        let wire_model = match body.get("model") {
            Some(Value::String(model)) => model,
            Some(_) => return Some(Cow::Borrowed(body)),
            None => model.unwrap_or(&self.inner.model).trim(),
        };
        if is_openai_dynamic_model_alias(wire_model) {
            return Some(Cow::Borrowed(body));
        }
        let support = catalog
            .effort_support(&self.inner.api_key, wire_model)
            .await;
        let replacement = match support {
            EffortSupport::Unknown => return Some(Cow::Borrowed(body)),
            EffortSupport::Unsupported => None,
            EffortSupport::Supported(levels) => {
                let value = reconcile_effort(effort, &levels).expect("supported levels non-empty");
                if body.get("reasoning_effort").and_then(Value::as_str) == Some(value.as_str()) {
                    return Some(Cow::Borrowed(body));
                }
                Some(value)
            }
        };
        let mut adjusted = body.as_object()?.clone();
        if let Some(value) = replacement {
            adjusted.insert("reasoning_effort".into(), Value::String(value));
        } else {
            adjusted.remove("reasoning_effort");
        }
        Some(Cow::Owned(Value::Object(adjusted)))
    }
}

fn reasoning_disabled(body: &Value) -> bool {
    [
        "/reasoning/enabled",
        "/reasoning_config/enabled",
        "/supports_reasoning",
    ]
    .iter()
    .any(|field| body.pointer(field).and_then(Value::as_bool) == Some(false))
        || body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .is_some_and(|effort| effort.trim().eq_ignore_ascii_case("none"))
}

fn requested_catalog_effort(body: &Value) -> Option<&str> {
    if reasoning_disabled(body) {
        return None;
    }
    body.get("reasoning_effort")?
        .as_str()
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
}

/// GPT-5 and later answer only on Copilot's Responses API, except the
/// `gpt-5-mini` family; other models use Chat Completions.
fn requires_responses_api(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    let name = model.strip_prefix("openai/").unwrap_or(&model);
    let Some(version) = name.strip_prefix("gpt-") else {
        return false;
    };
    let major = &version[..version
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(version.len())];
    major.parse::<u32>().is_ok_and(|major| major >= 5) && !name.starts_with("gpt-5-mini")
}

/// The Chat Completions extra body as the Responses API takes it. Unless
/// reasoning is off, the effort asked for (medium by default, as upstream
/// sends) is clamped to `levels` and goes in `reasoning` with a summary, as
/// the reasoning text comes back only with one. With no known levels, no
/// effort is sent.
fn responses_extra_body(body: Option<&Value>, levels: &[String]) -> Option<Value> {
    let mut map = match body {
        Some(Value::Object(map)) => map.clone(),
        None => serde_json::Map::new(),
        Some(other) => return Some(other.clone()),
    };
    let effort = match body {
        Some(body) if reasoning_disabled(body) => None,
        _ => reconcile_effort(
            body.and_then(requested_catalog_effort).unwrap_or("medium"),
            levels,
        ),
    };
    if body.is_none() && effort.is_none() {
        return None;
    }
    for key in [
        "reasoning_effort",
        "reasoning",
        "reasoning_config",
        "supports_reasoning",
    ] {
        map.remove(key);
    }
    // The Responses API names its output limit `max_output_tokens`.
    for limit in ["max_completion_tokens", "max_tokens"] {
        if let Some(value) = map.remove(limit) {
            map.entry("max_output_tokens").or_insert(value);
        }
    }
    if let Some(effort) = effort {
        map.insert(
            "reasoning".into(),
            serde_json::json!({"effort": effort, "summary": "auto"}),
        );
    }
    Some(Value::Object(map))
}

#[async_trait]
impl LlmProvider for CopilotProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        if self.uses_responses_api(model, extra_body) {
            let body = self.responses_body(model, extra_body).await;
            return self
                .responses
                .chat_completion(
                    messages,
                    tools,
                    max_tokens,
                    temperature,
                    model,
                    body.as_ref(),
                )
                .await;
        }
        let adjusted = self.reconcile_reasoning(model, extra_body).await;
        self.inner
            .chat_completion(
                messages,
                tools,
                max_tokens,
                temperature,
                model,
                adjusted.as_deref(),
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
        let responses = self.uses_responses_api(model, extra_body);
        if !responses
            && (self.catalog.is_none() || extra_body.and_then(requested_catalog_effort).is_none())
        {
            return self.inner.chat_completion_stream(
                messages,
                tools,
                max_tokens,
                temperature,
                model,
                extra_body,
            );
        }

        let provider = self.clone();
        let messages = messages.to_vec();
        let tools = tools.to_vec();
        let model = model.map(str::to_owned);
        let extra_body = extra_body.cloned();
        Box::pin(async_stream::stream! {
            let mut stream = if responses {
                let body = provider
                    .responses_body(model.as_deref(), extra_body.as_ref())
                    .await;
                provider.responses.chat_completion_stream(
                    &messages,
                    &tools,
                    max_tokens,
                    temperature,
                    model.as_deref(),
                    body.as_ref(),
                )
            } else {
                let adjusted = provider
                    .reconcile_reasoning(model.as_deref(), extra_body.as_ref())
                    .await;
                provider.inner.chat_completion_stream(
                    &messages,
                    &tools,
                    max_tokens,
                    temperature,
                    model.as_deref(),
                    adjusted.as_deref(),
                )
            };
            while let Some(chunk) = stream.next().await {
                yield chunk;
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn loopback_provider_wrappers_forward_chat_and_stream_requests() {
        use futures::StreamExt;
        use serde_json::json;
        use wiremock::matchers::{body_partial_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let base = format!("{}/v1", server.uri());
        let mut qwen = QwenProvider::new("fixture-only")
            .with_base_url(&base)
            .with_model("fixture-a");
        qwen.inner = qwen.inner.with_direct_endpoint().unwrap();
        let mut kimi = KimiProvider::new("fixture-only")
            .with_base_url(&base)
            .with_model("fixture-b");
        kimi.inner = kimi.inner.with_direct_endpoint().unwrap();
        let mut minimax = MiniMaxProvider::new("fixture-only")
            .with_base_url(&base)
            .with_model("fixture-c");
        minimax.inner = minimax.inner.with_direct_endpoint().unwrap();
        let mut nous = NousProvider::new("fixture-only")
            .with_base_url(&base)
            .with_model("fixture-d");
        nous.inner = nous.inner.with_direct_endpoint().unwrap();

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer fixture-only"))
            .and(body_partial_json(json!({"stream": true, "stream_options": {"include_usage": true}})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Fixture stream\"}}]}\n\n",
                    "data: [DONE]\n\n"
                ),
                "text/event-stream",
            ))
            .with_priority(1)
            .expect(4)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer fixture-only"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"role": "assistant", "content": "Fixture response"}, "finish_reason": "stop"}]
            })))
            .with_priority(2)
            .expect(4)
            .mount(&server)
            .await;

        let providers: [&dyn LlmProvider; 4] = [&qwen, &kimi, &minimax, &nous];
        let messages = [Message::user("Summarise the fixture")];
        let effort = json!({"reasoning_effort": "low", "supports_reasoning": true});
        for (index, provider) in providers.into_iter().enumerate() {
            let extra = (index == 3).then_some(&effort);
            let result = provider
                .chat_completion(&messages, &[], None, None, None, extra)
                .await
                .unwrap();
            assert_eq!(result.message.content.as_deref(), Some("Fixture response"));
            assert_eq!(result.finish_reason.as_deref(), Some("stop"));
            let chunks = provider
                .chat_completion_stream(&messages, &[], None, None, None, extra)
                .collect::<Vec<_>>()
                .await;
            let text: String = chunks
                .into_iter()
                .filter_map(|chunk| chunk.unwrap().delta.and_then(|delta| delta.content))
                .collect();
            assert_eq!(text, "Fixture stream");
        }
        let requests = server.received_requests().await.unwrap();
        let models = ["fixture-a", "fixture-b", "fixture-c", "fixture-d"];
        let qwen_content = json!([{"type": "text", "text": "Summarise the fixture"}]);
        let plain_content = json!("Summarise the fixture");
        assert_eq!(requests.len(), models.len() * 2);
        for (index, request) in requests.iter().enumerate() {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["model"], models[index / 2]);
            assert_eq!(body["messages"][0]["role"], "user");
            let expected_content = if index / 2 == 0 {
                &qwen_content
            } else {
                &plain_content
            };
            assert_eq!(&body["messages"][0]["content"], expected_content);
            assert_eq!(body["stream"].as_bool(), (index % 2 == 1).then_some(true));
            if index / 2 == 3 {
                assert_eq!(body["reasoning"], json!({"effort": "low"}));
                assert!(body.get("reasoning_effort").is_none());
                assert!(body.get("supports_reasoning").is_none());
            }
        }
    }

    #[test]
    fn qwen_provider_defaults() {
        let p = QwenProvider::new("test-key");
        assert_eq!(
            p.inner.base_url,
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(p.inner.model, "qwen-turbo");
    }

    #[test]
    fn qwen_provider_with_model() {
        let p = QwenProvider::new("test-key").with_model("qwen-max");
        assert_eq!(p.inner.model, "qwen-max");
    }

    #[test]
    fn kimi_provider_defaults() {
        let p = KimiProvider::new("test-key");
        assert_eq!(p.inner.base_url, provider_profiles::KIMI_LEGACY_BASE_URL);
        assert_eq!(p.inner.model, "kimi-k2-turbo-preview");
    }

    #[test]
    fn kimi_provider_with_model() {
        let p = KimiProvider::new("test-key").with_model("moonshot-v1-128k");
        assert_eq!(p.inner.model, "moonshot-v1-128k");
    }

    #[test]
    fn minimax_provider_defaults() {
        let p = MiniMaxProvider::new("test-key");
        assert_eq!(p.inner.base_url, "https://api.minimax.chat/v1");
        assert_eq!(p.inner.model, "abab6.5s-chat");
    }

    #[test]
    fn nous_provider_defaults() {
        let p = NousProvider::new("test-key");
        assert_eq!(
            p.inner.base_url,
            "https://inference-api.nousresearch.com/v1"
        );
        assert_eq!(p.inner.model, "hermes-3-llama-3.1-405b");
    }

    #[test]
    fn nous_extra_body_uses_openrouter_reasoning_shape_and_preserves_local_controls() {
        let extra = serde_json::json!({
            "strict_api": true,
            "provider_strict": true,
            "reasoning_effort": "xhigh",
            "temperature": 0.1
        });
        let cleaned = openrouter_compatible_extra_body(Some(&extra)).expect("cleaned body");
        assert_eq!(cleaned["strict_api"], true);
        assert_eq!(cleaned["provider_strict"], true);
        assert!(cleaned.get("reasoning_effort").is_none());
        assert_eq!(cleaned["reasoning"]["effort"], "xhigh");
        assert_eq!(cleaned["temperature"], 0.1);
    }

    #[test]
    fn copilot_provider_custom_base_url() {
        let p = CopilotProvider::new("https://copilot.example.com/v1", "token");
        assert_eq!(p.inner.base_url, "https://copilot.example.com/v1");
        assert_eq!(p.inner.model, "gpt-4o");
    }

    #[test]
    fn copilot_provider_with_model() {
        let p = CopilotProvider::new("https://copilot.example.com/v1", "token")
            .with_model("gpt-4o-mini");
        assert_eq!(p.inner.model, "gpt-4o-mini");
    }

    #[test]
    fn openai_compatible_extra_providers_apply_request_timeout_seconds() {
        let timeout = Some(Duration::from_secs(45));

        assert_eq!(
            QwenProvider::new("test-key")
                .with_optional_request_timeout_seconds(Some(45.0))
                .inner
                .configured_request_timeout(),
            timeout
        );
        assert_eq!(
            KimiProvider::new("test-key")
                .with_optional_request_timeout_seconds(Some(45.0))
                .inner
                .configured_request_timeout(),
            timeout
        );
        assert_eq!(
            MiniMaxProvider::new("test-key")
                .with_optional_request_timeout_seconds(Some(45.0))
                .inner
                .configured_request_timeout(),
            timeout
        );
        assert_eq!(
            NousProvider::new("test-key")
                .with_optional_request_timeout_seconds(Some(45.0))
                .inner
                .configured_request_timeout(),
            timeout
        );
        assert_eq!(
            CopilotProvider::new("https://copilot.example.com/v1", "token")
                .with_optional_request_timeout_seconds(Some(45.0))
                .inner
                .configured_request_timeout(),
            timeout
        );
    }

    #[tokio::test]
    async fn providers_extra_misc_and_copilot_paths() {
        let with_both = serde_json::json!({
            "reasoning": {"effort": "high"},
            "reasoning_effort": "low"
        });
        let cleaned = openrouter_compatible_extra_body(Some(&with_both)).unwrap();
        assert!(cleaned.get("reasoning_effort").is_none());
        assert_eq!(cleaned["reasoning"]["effort"], "high");

        assert_eq!(
            responses_extra_body(Some(&Value::Bool(true)), &[]),
            Some(Value::Bool(true))
        );
        assert!(responses_extra_body(None, &[]).is_none());

        let copilot = CopilotProvider::new("https://api.githubcopilot.com", "token")
            .with_model("gpt-4o")
            .with_model_catalog()
            .with_base_url("https://api.individual.githubcopilot.com");
        assert!(copilot.catalog.is_some());

        let non_str_model = serde_json::json!({
            "model": 42,
            "reasoning_effort": "high"
        });
        let reconciled = copilot
            .reconcile_reasoning(None, Some(&non_str_model))
            .await
            .unwrap();
        assert_eq!(reconciled.as_ref(), &non_str_model);

        let no_catalog =
            CopilotProvider::new("https://copilot.example.com/v1", "token").with_model("gpt-4o");
        let _stream = no_catalog.chat_completion_stream(&[], &[], None, None, None, None);
    }
}

#[cfg(test)]
#[path = "providers_extra/copilot_catalog_tests.rs"]
mod copilot_catalog_tests;
