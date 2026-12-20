//! Replay of stored assistant tool calls to strict Chat Completions APIs.

use serde_json::{Map, Value};

use crate::tool_call_args;

/// Whether a Gemini or Gemma model needs tool-call `extra_content` (its thought
/// signatures) replayed. Other strict providers reject the key, so it is dropped there.
pub(super) fn consumes_thought_signature(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("gemini") || model.contains("gemma")
}

/// Rebuilds every tool call of an API message with [`sanitize`].
pub(super) fn sanitize_tool_calls(api_msg: &mut Value, keep_signature: bool) {
    if let Some(tool_calls) = api_msg.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for obj in tool_calls.iter_mut().filter_map(Value::as_object_mut) {
            *obj = sanitize(obj, keep_signature);
        }
    }
}

/// Rebuilds a stored tool call from `id`, `type` and `function` only, which drops Codex
/// Responses fields such as `call_id` and `response_item_id`. A non-null `extra_content`
/// is kept when `keep_signature` is set.
pub(super) fn sanitize(obj: &Map<String, Value>, keep_signature: bool) -> Map<String, Value> {
    let id = obj.get("id").cloned();
    let function = obj.get("function").cloned().or_else(|| {
        let name = obj.get("name").and_then(|v| v.as_str())?.to_string();
        let args_raw = obj
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| Value::String("{}".to_string()));
        let (args, _) = tool_call_args::arguments_value_to_string(Some(&args_raw));
        Some(serde_json::json!({
            "name": name,
            "arguments": args,
        }))
    });
    let mut stripped = Map::new();
    if let Some(v) = id {
        stripped.insert("id".to_string(), v);
    }
    stripped.insert(
        "type".to_string(),
        obj.get("type")
            .cloned()
            .unwrap_or_else(|| Value::String("function".to_string())),
    );
    if let Some(v) = function {
        stripped.insert("function".to_string(), v);
    }
    if let Some(v) = obj
        .get("extra_content")
        .filter(|v| keep_signature && !v.is_null())
    {
        stripped.insert("extra_content".to_string(), v.clone());
    }
    stripped
}

#[cfg(test)]
mod tests {
    use hermes_core::{FunctionCall, Message, ToolCall};
    use serde_json::{json, Value};

    use crate::provider::{ChatRequestParams, GenericProvider};

    use super::{consumes_thought_signature, sanitize};

    fn replayed_tool_calls(model: &str, extra_content: Vec<Option<Value>>) -> Value {
        let extra_body = json!({"strict_api": true});
        request_body(model, &extra_body, extra_content)["messages"][0]["tool_calls"].clone()
    }

    fn request_body(model: &str, extra_body: &Value, extra_content: Vec<Option<Value>>) -> Value {
        let calls = extra_content
            .into_iter()
            .map(|extra_content| ToolCall {
                id: "call_1".to_string(),
                function: FunctionCall {
                    name: "read_file".to_string(),
                    arguments: "{\"path\":\"a.txt\"}".to_string(),
                },
                extra_content,
            })
            .collect();
        let messages = [Message::assistant_with_tool_calls(None, calls)];
        let provider = GenericProvider::new("https://openrouter.ai/api/v1", "key", model);
        provider.chat_request_body(ChatRequestParams {
            messages: &messages,
            tools: &[],
            max_tokens: None,
            temperature: None,
            effective_model: model,
            extra_body: Some(extra_body),
            stream: false,
        })
    }

    fn wire_body(model: &str, tool_call: Value) -> Value {
        json!({
            "model": model,
            "messages": [{"role": "assistant", "tool_calls": [tool_call]}],
        })
    }

    fn stripped_call() -> Value {
        json!({
            "id": "call_1",
            "type": "function",
            "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"},
        })
    }

    fn signature() -> Value {
        json!({"google": {"thought_signature": "c2lnLTE="}})
    }

    #[test]
    fn strict_gemini_route_keeps_extra_content_byte_for_byte() {
        let signature = r#"{"google":{"thought_signature":"c2lnLTE="}}"#;
        let extra: Value = serde_json::from_str(signature).expect("signature fixture is JSON");
        let calls = replayed_tool_calls("google/gemini-3-pro-preview", vec![Some(extra)]);
        let mut expected = stripped_call();
        expected["extra_content"] = json!({"google": {"thought_signature": "c2lnLTE="}});
        assert_eq!(calls, json!([expected]));
        let replayed = serde_json::to_string(&calls[0]["extra_content"]).expect("serialises");
        assert_eq!(replayed, signature);
    }

    #[test]
    fn strict_gemini_route_adds_no_key_for_null_or_absent_extra_content() {
        let calls =
            replayed_tool_calls("google/gemini-3-pro-preview", vec![Some(Value::Null), None]);
        assert_eq!(calls, json!([stripped_call(), stripped_call()]));
    }

    #[test]
    fn strict_non_gemini_route_drops_extra_content() {
        let calls = replayed_tool_calls("openai/gpt-4o", vec![Some(signature())]);
        assert_eq!(calls, json!([stripped_call()]));
    }

    #[test]
    fn extra_body_model_other_than_gemini_drops_extra_content() {
        let to_gpt = json!({"strict_api": true, "model": "openai/gpt-4o"});
        let body = request_body(
            "google/gemini-3-pro-preview",
            &to_gpt,
            vec![Some(signature())],
        );
        assert_eq!(body, wire_body("openai/gpt-4o", stripped_call()));
    }

    #[test]
    fn extra_body_gemini_model_keeps_extra_content() {
        let to_gemini = json!({"strict_api": true, "model": "google/gemini-3-pro-preview"});
        let body = request_body("openai/gpt-4o", &to_gemini, vec![Some(signature())]);
        let mut kept = stripped_call();
        kept["extra_content"] = signature();
        assert_eq!(body, wire_body("google/gemini-3-pro-preview", kept));
    }

    #[test]
    fn extra_body_dynamic_alias_keeps_the_effective_gemini_model() {
        let to_alias = json!({"strict_api": true, "model": "openai:dynamic"});
        let body = request_body(
            "google/gemini-3-pro-preview",
            &to_alias,
            vec![Some(signature())],
        );
        let mut kept = stripped_call();
        kept["extra_content"] = signature();
        assert_eq!(body, wire_body("google/gemini-3-pro-preview", kept));
    }

    #[test]
    fn sanitize_drops_codex_fields_and_keeps_signature_only_when_asked() {
        let stored = json!({
            "id": "call_1",
            "call_id": "call_1",
            "response_item_id": "fc_1",
            "_codex_output_index": 0,
            "type": "function",
            "function": {"name": "terminal", "arguments": "{\"command\":\"pwd\"}"},
            "extra_content": signature(),
        });
        let stored = stored.as_object().expect("fixture is an object");
        let mut expected = json!({
            "id": "call_1",
            "type": "function",
            "function": {"name": "terminal", "arguments": "{\"command\":\"pwd\"}"},
        });
        assert_eq!(Value::Object(sanitize(stored, false)), expected);
        expected["extra_content"] = signature();
        assert_eq!(Value::Object(sanitize(stored, true)), expected);
    }

    #[test]
    fn sanitize_builds_function_from_flattened_name_without_arguments() {
        let stored = json!({"name": "skills_list"});
        let stored = stored.as_object().expect("fixture is an object");
        let expected = json!({
            "type": "function",
            "function": {"name": "skills_list", "arguments": "{}"},
        });
        assert_eq!(Value::Object(sanitize(stored, true)), expected);
    }

    #[test]
    fn thought_signature_models_are_gemini_or_gemma_in_any_case() {
        assert!(
            consumes_thought_signature("google/gemini-3-pro-preview"),
            "Gemini model"
        );
        assert!(
            consumes_thought_signature("GEMMA-3-27B-IT"),
            "Gemma model, upper case"
        );
        assert!(
            !consumes_thought_signature("openai/gpt-4o"),
            "other model family"
        );
    }
}
