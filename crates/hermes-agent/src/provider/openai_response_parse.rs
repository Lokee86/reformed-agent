// ---------------------------------------------------------------------------
// SSE chunk parsing helpers
// ---------------------------------------------------------------------------

/// The parts of an OpenAI-style `usage` the provider read from and wrote to its prompt
/// cache. Reads: `prompt_tokens_details.cached_tokens` (OpenAI, OpenRouter and most
/// compatible servers) or `prompt_cache_hit_tokens` (DeepSeek). Writes:
/// `prompt_tokens_details.cache_write_tokens` (OpenRouter). Together never more than
/// `prompt_tokens`.
pub(crate) fn openai_cache_tokens(usage: &Value, prompt_tokens: u64) -> (u64, u64) {
    let read = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| usage.get("prompt_cache_hit_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt_tokens);
    let write = usage
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt_tokens - read);
    (read, write)
}

fn parse_sse_tool_calls(delta_obj: Option<&Value>) -> Option<Vec<ToolCallDelta>> {
    let arr = delta_obj?.get("tool_calls")?.as_array()?;
    let calls = arr
        .iter()
        .filter_map(|tc| {
            let index = tc.get("index").and_then(|i| i.as_u64())? as u32;
            let id = tc.get("id").and_then(|i| i.as_str()).map(str::to_string);
            let function = tc.get("function").map(|f| FunctionCallDelta {
                name: f.get("name").and_then(|n| n.as_str()).map(str::to_string),
                arguments: f
                    .get("arguments")
                    .and_then(|a| a.as_str())
                    .map(str::to_string),
            });
            Some(ToolCallDelta {
                index,
                id,
                function,
            })
        })
        .collect();
    Some(calls)
}

fn parse_sse_usage(json: &Value) -> Option<UsageStats> {
    let u = json.get("usage")?;
    let prompt_tokens = u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
    let (cache_read_tokens, cache_write_tokens) = openai_cache_tokens(u, prompt_tokens);
    Some(UsageStats {
        prompt_tokens,
        completion_tokens: u
            .get("completion_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        total_tokens: u.get("total_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
        estimated_cost: None,
        cache_read_tokens,
        cache_write_tokens,
    })
}

/// Parse a single SSE data JSON object into a StreamChunk (OpenAI format).
fn parse_sse_chunk(json: &Value) -> Option<StreamChunk> {
    // The usage chunk that `include_usage` adds at the end has no choices.
    let choice = json
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|choices| choices.first());
    let delta_obj = choice.and_then(|c| c.get("delta"));

    let content = delta_obj
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str())
        .map(str::to_string);
    let tool_calls = parse_sse_tool_calls(delta_obj);

    let delta = if content.is_some() || tool_calls.is_some() {
        Some(StreamDelta {
            content,
            tool_calls,
            extra: None,
        })
    } else {
        None
    };

    let finish_reason = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|f| f.as_str())
        .map(str::to_string);
    let usage = parse_sse_usage(json);

    if delta_obj.is_none() && finish_reason.is_none() && usage.is_none() {
        return None;
    }
    Some(StreamChunk {
        delta,
        finish_reason,
        usage,
    })
}

// ---------------------------------------------------------------------------
// Response parsing helpers
// ---------------------------------------------------------------------------

fn parse_openai_tool_calls(message_obj: &Value) -> Option<Vec<hermes_core::ToolCall>> {
    let arr = message_obj.get("tool_calls")?.as_array()?;
    let calls = arr
        .iter()
        .filter_map(|tc| {
            let id = tc.get("id")?.as_str()?.to_string();
            let function = tc.get("function")?;
            let name = function.get("name")?.as_str()?.to_string();
            let (arguments, _) = arguments_value_to_string(function.get("arguments"));
            let extra_content = tc.get("extra_content").filter(|v| !v.is_null()).cloned();

            Some(hermes_core::ToolCall {
                id,
                function: hermes_core::FunctionCall { name, arguments },
                extra_content,
            })
        })
        .collect();
    Some(calls)
}

fn parse_openai_usage(json: &Value) -> Option<UsageStats> {
    let u = json.get("usage")?;
    let prompt_tokens = u.get("prompt_tokens")?.as_u64()?;
    let (cache_read_tokens, cache_write_tokens) = openai_cache_tokens(u, prompt_tokens);
    Some(UsageStats {
        prompt_tokens,
        completion_tokens: u.get("completion_tokens")?.as_u64()?,
        total_tokens: u.get("total_tokens")?.as_u64()?,
        estimated_cost: None,
        cache_read_tokens,
        cache_write_tokens,
    })
}

fn parse_openai_message_role(role: &str) -> MessageRole {
    match role {
        "user" => MessageRole::User,
        "system" => MessageRole::System,
        "tool" => MessageRole::Tool,
        _ => MessageRole::Assistant,
    }
}

fn parse_openai_message(message_obj: &Value) -> Message {
    let content = message_obj
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let role = message_obj
        .get("role")
        .and_then(|r| r.as_str())
        .unwrap_or("assistant");
    let reasoning_content = message_obj
        .get("reasoning_content")
        .and_then(|r| r.as_str())
        .map(str::to_string);
    Message {
        role: parse_openai_message_role(role),
        content: Some(content),
        tool_calls: parse_openai_tool_calls(message_obj),
        tool_call_id: None,
        name: None,
        reasoning_content,
        anthropic_content_blocks: None,
        cache_control: None,
    }
}

/// Parse an OpenAI-style chat completion response.
fn parse_openai_response(json: &Value) -> Result<LlmResponse, AgentError> {
    let choices = json
        .get("choices")
        .and_then(|c| c.as_array())
        .ok_or_else(|| {
            AgentError::LlmApi(format!(
                "No choices in response ({})",
                summarize_openai_response_shape(json)
            ))
        })?;
    let choice = choices.first().ok_or_else(|| {
        AgentError::LlmApi(format!(
            "Empty choices array ({})",
            summarize_openai_response_shape(json)
        ))
    })?;
    let message_obj = choice
        .get("message")
        .ok_or_else(|| AgentError::LlmApi("No message in choice".to_string()))?;

    let finish_reason = choice
        .get("finish_reason")
        .and_then(|f| f.as_str())
        .map(str::to_string);
    let model = json
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("unknown")
        .to_string();

    Ok(LlmResponse {
        message: parse_openai_message(message_obj),
        usage: parse_openai_usage(json),
        model,
        finish_reason,
    })
}

fn summarize_openai_response_shape(json: &Value) -> String {
    fn truncate_chars(value: &str, max_chars: usize) -> String {
        if value.chars().count() <= max_chars {
            return value.to_string();
        }
        let mut out = value
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>();
        out.push('…');
        out
    }

    let mut parts = Vec::new();
    if let Some(status) = json.get("status").and_then(|v| v.as_i64()) {
        parts.push(format!("status={status}"));
    }
    if let Some(message) = json.get("message").and_then(|v| v.as_str()) {
        parts.push(format!("message={}", truncate_chars(message, 240)));
    }
    if let Some(error) = json.get("error") {
        let error_text = error
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        parts.push(format!("error={}", truncate_chars(&error_text, 240)));
    }
    if parts.is_empty() {
        let keys = json
            .as_object()
            .map(|obj| obj.keys().cloned().collect::<Vec<_>>().join(","))
            .unwrap_or_else(|| json.to_string());
        parts.push(format!("keys={}", truncate_chars(&keys, 240)));
    }
    parts.join("; ")
}
