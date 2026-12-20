//! Typed OpenAI-compatible Server-Sent Events (SSE) stream parsing for
//! `GenericProvider`.

use futures::stream::BoxStream;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;

use hermes_core::{
    AgentError, FunctionCallDelta, Message, StreamChunk, StreamDelta, ToolCallDelta, ToolSchema,
    UsageStats,
};

use super::{
    mark_if_rate_limited, resolve_openai_compatible_dynamic_wire_model, ChatRequestParams,
    GenericProvider, SseEvents,
};
use crate::sse_buffer::extract_sse_data;

#[derive(Deserialize)]
struct OpenAiSseChunk {
    #[serde(default)]
    choices: Option<Vec<OpenAiSseChoice>>,
    #[serde(default)]
    usage: Option<OpenAiSseUsage>,
}

#[derive(Deserialize)]
struct OpenAiSseChoice {
    #[serde(default)]
    delta: Option<OpenAiSseDelta>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiSseDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAiSseToolCallDelta>>,
}

#[derive(Deserialize)]
struct OpenAiSseToolCallDelta {
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<OpenAiSseFunctionDelta>,
}

#[derive(Deserialize)]
struct OpenAiSseFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiSseUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    total_tokens: Option<u64>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<OpenAiPromptTokensDetails>,
}

#[derive(Deserialize)]
struct OpenAiPromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
}

impl OpenAiSseUsage {
    fn into_usage_stats(self) -> UsageStats {
        let prompt_tokens = self.prompt_tokens.unwrap_or(0);
        let cached_tokens = self
            .prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens);
        let cache_read_tokens = cached_tokens
            .or(self.prompt_cache_hit_tokens)
            .unwrap_or(0)
            .min(prompt_tokens);
        let cache_write_tokens = self
            .prompt_tokens_details
            .and_then(|details| details.cache_write_tokens)
            .unwrap_or(0)
            .min(prompt_tokens - cache_read_tokens);
        UsageStats {
            prompt_tokens,
            completion_tokens: self.completion_tokens.unwrap_or(0),
            total_tokens: self.total_tokens.unwrap_or(0),
            estimated_cost: None,
            cache_read_tokens,
            cache_write_tokens,
        }
    }
}

impl OpenAiSseToolCallDelta {
    fn into_tool_call_delta(self) -> Option<ToolCallDelta> {
        let index = self.index?;
        let function = self.function.map(|func| FunctionCallDelta {
            name: func.name,
            arguments: func.arguments,
        });
        Some(ToolCallDelta {
            index,
            id: self.id,
            function,
        })
    }
}

impl OpenAiSseDelta {
    fn into_stream_delta(self) -> Option<StreamDelta> {
        let tool_calls = self.tool_calls.map(|items| {
            items
                .into_iter()
                .filter_map(OpenAiSseToolCallDelta::into_tool_call_delta)
                .collect::<Vec<_>>()
        });
        let thinking = self
            .reasoning_content
            .filter(|text| !text.is_empty())
            .or_else(|| self.reasoning.filter(|text| !text.is_empty()))
            .or_else(|| self.thinking.filter(|text| !text.is_empty()));
        let extra = thinking.map(|text| serde_json::json!({ "thinking": text }));
        if self.content.is_none() && tool_calls.is_none() && extra.is_none() {
            return None;
        }
        Some(StreamDelta {
            content: self.content,
            tool_calls,
            extra,
        })
    }
}

fn convert_typed_sse_chunk(parsed: OpenAiSseChunk) -> Option<StreamChunk> {
    let choice = parsed.choices.and_then(|list| list.into_iter().next());
    let (has_delta_obj, delta, finish_reason) = match choice {
        Some(choice) => {
            let has_delta_obj = choice.delta.is_some();
            let delta = choice.delta.and_then(OpenAiSseDelta::into_stream_delta);
            (has_delta_obj, delta, choice.finish_reason)
        }
        None => (false, None, None),
    };
    let usage = parsed.usage.map(OpenAiSseUsage::into_usage_stats);
    if !has_delta_obj && finish_reason.is_none() && usage.is_none() {
        return None;
    }
    Some(StreamChunk {
        delta,
        finish_reason,
        usage,
    })
}

/// Parses a single OpenAI-compatible SSE `data:` JSON payload into a `StreamChunk`.
///
/// Uses direct typed deserialization on the hot path to avoid per-token
/// `serde_json::Value` allocations, falling back to untyped `parse_sse_chunk`
/// only when a server emits valid JSON with unexpected field types.
pub(super) fn parse_openai_sse_chunk(data: &str) -> Result<Option<StreamChunk>, serde_json::Error> {
    if data.is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<OpenAiSseChunk>(data) {
        Ok(parsed) => Ok(convert_typed_sse_chunk(parsed)),
        Err(_) => {
            let value: Value = serde_json::from_str(data)?;
            Ok(parse_untyped_sse_chunk(&value))
        }
    }
}

/// The first non-empty string reasoning field of the first choice's delta,
/// in the same field order as the typed path.
fn untyped_thinking(value: &Value) -> Option<&str> {
    let delta = value.get("choices")?.as_array()?.first()?.get("delta")?;
    ["reasoning_content", "reasoning", "thinking"]
        .into_iter()
        .find_map(|key| delta.get(key)?.as_str().filter(|text| !text.is_empty()))
}

/// Untyped fallback that keeps reasoning text when another field has an
/// unexpected type.
fn parse_untyped_sse_chunk(value: &Value) -> Option<StreamChunk> {
    let mut chunk = super::parse_sse_chunk(value)?;
    if let Some(text) = untyped_thinking(value) {
        let delta = chunk.delta.get_or_insert(StreamDelta {
            content: None,
            tool_calls: None,
            extra: None,
        });
        delta.extra = Some(serde_json::json!({ "thinking": text }));
    }
    Some(chunk)
}

enum SseLineAction {
    Skip,
    Done,
    Chunk(StreamChunk),
}

fn parse_openai_sse_line(line: &str) -> SseLineAction {
    let Some(raw_data) = extract_sse_data(line.trim()) else {
        return SseLineAction::Skip;
    };
    let data = raw_data.trim();
    if data == "[DONE]" {
        return SseLineAction::Done;
    }
    match parse_openai_sse_chunk(data) {
        Ok(Some(chunk)) => SseLineAction::Chunk(chunk),
        Ok(None) => SseLineAction::Skip,
        Err(err) => {
            tracing::warn!("Failed to parse SSE data: {err}");
            SseLineAction::Skip
        }
    }
}

/// Parsed chunks and termination flag produced from one SSE event block.
pub(super) struct ParsedSseBlock {
    pub(super) chunks: Vec<StreamChunk>,
    pub(super) done: bool,
}

/// Parses all `data:` lines within an SSE event block, accepting both
/// `"data: "` and `"data:"` per WHATWG SSE.
pub(super) fn parse_openai_sse_block(block: &str) -> ParsedSseBlock {
    let mut chunks = Vec::new();
    for line in block.lines() {
        match parse_openai_sse_line(line) {
            SseLineAction::Skip => {}
            SseLineAction::Done => return ParsedSseBlock { chunks, done: true },
            SseLineAction::Chunk(chunk) => chunks.push(chunk),
        }
    }
    ParsedSseBlock {
        chunks,
        done: false,
    }
}

/// Owned request parameters for opening a streaming completion.
pub(super) struct StreamRequest {
    pub(super) messages: Vec<Message>,
    pub(super) tools: Vec<ToolSchema>,
    pub(super) max_tokens: Option<u32>,
    pub(super) temperature: Option<f64>,
    pub(super) model: Option<String>,
    pub(super) extra_body: Option<Value>,
}

async fn open_stream_events(
    provider: &GenericProvider,
    request: &StreamRequest,
) -> Result<SseEvents, AgentError> {
    provider.check_rate_limit().await;

    let api_key = provider.effective_api_key();
    let effective_model = resolve_openai_compatible_dynamic_wire_model(
        request.model.as_deref().unwrap_or(&provider.model),
        &api_key,
        &provider.base_url,
    );
    let mut body = provider.chat_request_body(ChatRequestParams {
        messages: &request.messages,
        tools: &request.tools,
        max_tokens: request.max_tokens,
        temperature: request.temperature,
        effective_model: effective_model.as_str(),
        extra_body: request.extra_body.as_ref(),
        stream: true,
    });
    // Request usage in the final streaming chunk.
    body["stream_options"] = serde_json::json!({ "include_usage": true });

    let url = format!(
        "{}/chat/completions",
        provider.base_url.trim_end_matches('/')
    );
    let resp = provider
        .send_with_dead_connection_recovery(&url, &api_key, &body)
        .await?;

    provider.update_rate_limit(resp.headers());
    mark_if_rate_limited(
        provider.credential_pool.as_deref(),
        &api_key,
        resp.status(),
        resp.headers(),
    );
    provider.capture_nous_credits_headers(resp.headers());

    SseEvents::open(resp).await
}

/// Opens an OpenAI-compatible streaming request and yields typed `StreamChunk`s.
pub(super) fn stream_chat_completion(
    provider: GenericProvider,
    request: StreamRequest,
) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
    async_stream::stream! {
        let mut events = match open_stream_events(&provider, &request).await {
            Ok(events) => events,
            Err(err) => {
                yield Err(err);
                return;
            }
        };

        while let Some(event_block) = events.next().await {
            let event_block = match event_block {
                Ok(block) => block,
                Err(err) => {
                    yield Err(err);
                    return;
                }
            };
            let parsed = parse_openai_sse_block(&event_block);
            for chunk in parsed.chunks {
                yield Ok(chunk);
            }
            if parsed.done {
                return;
            }
        }

        let parsed = parse_openai_sse_block(&events.rest());
        for chunk in parsed.chunks {
            yield Ok(chunk);
        }
    }
    .boxed()
}

#[cfg(test)]
#[path = "generic_sse_tests.rs"]
mod tests;
