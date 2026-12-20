//! Assemble model requests and account for optional memory delivery.

use super::{AgentLoop, ApiMode};
use crate::context::ContextManager;
#[cfg(feature = "reliquary")]
use hermes_core::StreamChunk;
use hermes_core::{AgentError, LlmProvider, LlmResponse, Message, ToolSchema};
#[cfg(feature = "reliquary")]
use hermes_intelligence::get_model_context_length;
use serde_json::Value;

#[derive(Clone, Copy)]
pub(super) struct CompletionLimits {
    pub(super) max_tokens: Option<u32>,
    #[cfg(feature = "reliquary")]
    pub(super) context_chars: usize,
}

#[cfg(feature = "reliquary")]
pub(super) fn has_stream_output(chunk: &StreamChunk) -> bool {
    chunk.finish_reason.is_some()
        || chunk.delta.as_ref().is_some_and(|delta| {
            delta.content.as_ref().is_some_and(|text| !text.is_empty())
                || delta
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
                || delta
                    .extra
                    .as_ref()
                    .and_then(|extra| extra.get("thinking"))
                    .and_then(|value| value.as_str())
                    .is_some_and(|text| !text.is_empty())
        })
}

impl AgentLoop {
    pub(super) fn messages_for_api_call(&self, ctx: &ContextManager) -> Vec<Message> {
        let mut messages = ctx.get_messages().to_vec();
        if let Some(ephemeral) = self
            .config
            .ephemeral_system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            messages.push(Message::system(ephemeral));
        }
        messages
    }

    pub(super) fn tool_schemas_for_turn(&self, tools: Option<Vec<ToolSchema>>) -> Vec<ToolSchema> {
        let mut schemas = tools.unwrap_or_else(|| {
            let mut registered = self.tool_registry.schemas();
            let (provider, _) = self.extract_provider_and_model(&self.config.model);
            if self.config.api_mode == ApiMode::AnthropicMessages || provider == "anthropic" {
                registered.sort_by(|a, b| a.name.cmp(&b.name));
            }
            registered
        });
        // The kanban tools refuse every call below the top level, so a
        // delegated child is not offered them, as upstream hides the kanban
        // toolset from delegated children.
        if self.delegate_depth > 0 {
            schemas.retain(|schema| !schema.name.starts_with("kanban_"));
        }
        #[cfg(feature = "reliquary")]
        return crate::native_reliquary::turn::schemas(schemas);
        #[cfg(not(feature = "reliquary"))]
        schemas
    }

    pub(super) fn extra_body_for_api_mode(&self, api_mode: &ApiMode) -> Option<Value> {
        let mut body = self
            .config
            .extra_body
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        if !body.is_object() {
            return self.config.extra_body.clone();
        }
        if !matches!(api_mode, ApiMode::CodexResponses)
            && body.get("strict_tool_calls").is_none()
            && body.get("strict_api").is_none()
            && body.get("provider_strict").is_none()
        {
            body["strict_api"] = Value::Bool(true);
        }
        if self.prompt_cache_ttl() == hermes_config::PromptCacheTtl::OneHour {
            body[crate::provider::PROMPT_CACHE_TTL_KEY] = Value::String("1h".to_string());
        }
        Some(body)
    }

    pub(super) async fn request_completion(
        &self,
        provider: &dyn LlmProvider,
        messages: &[Message],
        schemas: &[ToolSchema],
        limits: CompletionLimits,
        model: &str,
        extra: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        #[cfg(feature = "reliquary")]
        let prepared = crate::native_reliquary::turn::project(
            messages,
            schemas,
            self.native_request_budget(model, limits.max_tokens, limits.context_chars),
        )
        .await;
        #[cfg(feature = "reliquary")]
        let (messages, schemas) = prepared
            .as_ref()
            .map(|request| (request.messages.as_slice(), request.tools.as_slice()))
            .unwrap_or((messages, schemas));
        let result = self
            .metered_completion(provider.chat_completion(
                messages,
                schemas,
                limits.max_tokens,
                self.config.temperature,
                Some(model),
                extra,
            ))
            .await;
        #[cfg(feature = "reliquary")]
        if let Some(receipt) = prepared.and_then(|request| request.receipt) {
            receipt.settle(result.is_ok()).await;
        }
        result
    }

    #[cfg(feature = "reliquary")]
    pub(super) fn native_request_budget(
        &self,
        model: &str,
        output: Option<u32>,
        context_chars: usize,
    ) -> usize {
        let limit =
            get_model_context_length(model).saturating_sub(u64::from(output.unwrap_or(4096)));
        context_chars.min(usize::try_from(limit.saturating_mul(4)).unwrap_or(usize::MAX))
    }
}
