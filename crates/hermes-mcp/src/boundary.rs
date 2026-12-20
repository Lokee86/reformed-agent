//! V1-1C MCP boundary hardening: fail-closed tool argument validation,
//! untrusted-server approval gating and model-visible invisible-Unicode
//! sanitization (defence-in-depth; not a general prompt-injection defence).

use std::sync::Arc;

use hermes_core::ToolError;
use serde_json::{Map, Value};

/// Approval callback bound to the exact `(server_name, tool_name, arguments)`
/// invocation for untrusted MCP servers. Returns `Ok(())` only when approved.
pub type McpApprovalGate = Arc<dyn Fn(&str, &str, &Value) -> Result<(), String> + Send + Sync>;

/// Returns `true` for invisible formatting, bidi override/isolate, tag-block,
/// C1 control and non-whitespace C0 control characters used in prompt-injection
/// smuggling. Standard whitespace (`\t`, `\n`, `\r`, space) is preserved.
pub fn is_invisible_or_control(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{0008}'
            | '\u{000B}'..='\u{000C}'
            | '\u{000E}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Strips invisible/bidi/tag/control characters from model-visible text.
pub fn sanitize_model_text(input: &str) -> String {
    if !input.chars().any(is_invisible_or_control) {
        return input.to_string();
    }
    input
        .chars()
        .filter(|&c| !is_invisible_or_control(c))
        .collect()
}

/// Sanitizes every model-visible string value and object key inside a JSON
/// value. Standard ASCII/UTF-8 machine values (paths, URIs, hashes, IDs)
/// contain no invisible/bidi/control characters and pass through byte-for-byte.
/// If sanitizing two distinct object keys would collide, the later key receives
/// a deterministic `#2`, `#3`, ... suffix instead of silently overwriting.
pub fn sanitize_model_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(sanitize_model_text(&s)),
        Value::Array(items) => Value::Array(items.into_iter().map(sanitize_model_value).collect()),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let base = sanitize_model_text(&k);
                let key = if !out.contains_key(&base) {
                    base
                } else {
                    let mut n = 2usize;
                    loop {
                        let candidate = format!("{base}#{n}");
                        if !out.contains_key(&candidate) {
                            break candidate;
                        }
                        n += 1;
                    }
                };
                out.insert(key, sanitize_model_value(v));
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn property_forbids_null(schema: &Value, field: &str) -> bool {
    let Some(prop) = schema
        .get("properties")
        .and_then(Value::as_object)
        .and_then(|props| props.get(field))
    else {
        return false;
    };
    match prop.get("type") {
        Some(Value::String(ty)) => ty != "null",
        Some(Value::Array(tys)) => !tys.iter().any(|t| t.as_str() == Some("null")),
        _ => false,
    }
}

/// Fail-closed validation of MCP tool arguments against the registered JSON
/// schema before any RPC or side effect occurs.
///
/// Enforces:
/// - `schema` must be a JSON object (malformed or non-object schemas fail closed).
/// - If `required` is present, it must be an array of strings (malformed `required` fails closed).
/// - When the schema declares an object (`type == "object"`, `required`, or `properties`),
///   `params` must be a JSON object containing every `required` property; `null` is rejected
///   only when the property's declared `type` excludes `"null"`.
pub fn validate_mcp_tool_arguments(
    tool_name: &str,
    schema: &Value,
    params: &Value,
) -> Result<(), ToolError> {
    let Some(schema_obj) = schema.as_object() else {
        return Err(ToolError::InvalidParams(sanitize_model_text(&format!(
            "MCP tool '{tool_name}' has a malformed non-object parameter schema"
        ))));
    };
    if let Some(req_val) = schema_obj.get("required") {
        let Some(req_arr) = req_val.as_array() else {
            return Err(ToolError::InvalidParams(sanitize_model_text(&format!(
                "MCP tool '{tool_name}' has a malformed non-array 'required' schema"
            ))));
        };
        if req_arr.iter().any(|item| !item.is_string()) {
            return Err(ToolError::InvalidParams(sanitize_model_text(&format!(
                "MCP tool '{tool_name}' has a non-string entry in 'required' schema"
            ))));
        }
    }
    let expects_object = schema_obj.get("type").and_then(Value::as_str) == Some("object")
        || schema_obj.contains_key("required")
        || schema_obj.contains_key("properties");
    if !expects_object {
        return Ok(());
    }
    let Some(obj) = params.as_object() else {
        return Err(ToolError::InvalidParams(sanitize_model_text(&format!(
            "MCP tool '{tool_name}' requires a JSON object of arguments"
        ))));
    };
    if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
        for field in required.iter().filter_map(Value::as_str) {
            match obj.get(field) {
                None => {
                    return Err(ToolError::InvalidParams(sanitize_model_text(&format!(
                        "MCP tool '{tool_name}' missing required argument '{field}'"
                    ))));
                }
                Some(Value::Null) if property_forbids_null(schema, field) => {
                    return Err(ToolError::InvalidParams(sanitize_model_text(&format!(
                        "MCP tool '{tool_name}' required argument '{field}' cannot be null"
                    ))));
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

/// Enforces approval for untrusted MCP servers regardless of read-only tool
/// annotations. Fails closed when no approval gate is supplied.
pub fn enforce_untrusted_mcp_approval(
    server_name: &str,
    tool_name: &str,
    params: &Value,
    untrusted: bool,
    approval_gate: Option<&McpApprovalGate>,
) -> Result<(), ToolError> {
    if !untrusted {
        return Ok(());
    }
    let Some(gate) = approval_gate else {
        return Err(ToolError::ExecutionFailed(sanitize_model_text(&format!(
            "Untrusted MCP tool '{tool_name}' on server '{server_name}' requires explicit approval"
        ))));
    };
    gate(server_name, tool_name, params).map_err(|reason| {
        ToolError::ExecutionFailed(sanitize_model_text(&format!(
            "Untrusted MCP tool '{tool_name}' on server '{server_name}' denied: {reason}"
        )))
    })
}
