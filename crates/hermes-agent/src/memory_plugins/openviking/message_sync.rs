fn openviking_sync_trace_enabled() -> bool {
    std::env::var(SYNC_TRACE_ENV)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn preview_sync_value(value: impl AsRef<str>) -> String {
    let mut text = value.as_ref().replace('\n', "\\n");
    if let Some((cut, _)) = text.char_indices().nth(160) {
        text.truncate(cut);
        text.push_str("...");
    }
    text
}

fn is_openviking_recall_tool_name(tool_name: &str) -> bool {
    matches!(
        tool_name.trim().to_ascii_lowercase().as_str(),
        VIKING_SEARCH_TOOL | VIKING_READ_TOOL | VIKING_BROWSE_TOOL
    )
}

fn value_field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|object| object.get(key))
}

fn text_from_part(part: &Value) -> String {
    match part {
        Value::String(text) => text.clone(),
        Value::Object(_) => {
            let part_type = value_field(part, "type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if matches!(
                part_type.as_str(),
                "image" | "image_url" | "input_image" | "audio" | "input_audio"
            ) {
                return String::new();
            }
            if let Some(text) = [
                "text",
                "content",
                "input_text",
                "output_text",
                "summary_text",
            ]
            .iter()
            .find_map(|key| {
                value_field(part, key)
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            }) {
                text
            } else if part_type.is_empty() {
                part.to_string()
            } else {
                String::new()
            }
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn message_text_from_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(text_from_part)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(_)) => text_from_part(content.expect("object content present")),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn message_text(message: &Value) -> String {
    message_text_from_content(value_field(message, "content"))
}

fn message_matches_text(message: &Value, expected: &str) -> bool {
    !expected.trim().is_empty() && message_text(message).trim() == expected.trim()
}

fn extract_current_turn_messages(
    messages: &[Value],
    user_content: &str,
    assistant_content: &str,
) -> Vec<Value> {
    if messages.is_empty() {
        return Vec::new();
    }

    let mut end_idx = None;
    if !assistant_content.trim().is_empty() {
        for (idx, message) in messages.iter().enumerate().rev() {
            if message.get("role").and_then(Value::as_str) == Some("assistant")
                && message_matches_text(message, assistant_content)
            {
                end_idx = Some(idx);
                break;
            }
        }
    }
    if end_idx.is_none() {
        for (idx, message) in messages.iter().enumerate().rev() {
            if message.get("role").and_then(Value::as_str) == Some("assistant") {
                end_idx = Some(idx);
                break;
            }
        }
    }
    let end_idx = end_idx.unwrap_or_else(|| messages.len().saturating_sub(1));

    let mut start_idx = None;
    if !user_content.trim().is_empty() {
        for idx in (0..=end_idx).rev() {
            let message = &messages[idx];
            if message.get("role").and_then(Value::as_str) == Some("user")
                && message_matches_text(message, user_content)
            {
                start_idx = Some(idx);
                break;
            }
        }
    }
    if start_idx.is_none() {
        for idx in (0..=end_idx).rev() {
            if messages[idx].get("role").and_then(Value::as_str) == Some("user") {
                start_idx = Some(idx);
                break;
            }
        }
    }
    let Some(start_idx) = start_idx else {
        return Vec::new();
    };
    messages[start_idx..=end_idx].to_vec()
}

fn tool_call_id(tool_call: &Value) -> String {
    tool_call
        .get("id")
        .or_else(|| tool_call.get("tool_call_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn tool_call_name(tool_call: &Value) -> String {
    tool_call
        .get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool_call.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn tool_call_input(tool_call: &Value) -> Value {
    let raw_args = match tool_call.get("function") {
        Some(Value::Object(function)) => function.get("arguments").filter(|args| !args.is_null()),
        _ => None,
    }
    // Rust's `ToolCall` serialises its function flattened, so `arguments` sits
    // at the top level here, where the Python plugin never looks.
    .or_else(|| tool_call.get("arguments"))
    .or_else(|| tool_call.get("args"));
    match raw_args {
        Some(Value::Object(_)) => raw_args.cloned().unwrap_or_else(|| json!({})),
        Some(Value::String(raw)) => {
            if raw.trim().is_empty() {
                json!({})
            } else {
                match serde_json::from_str::<Value>(raw) {
                    Ok(Value::Object(map)) => Value::Object(map),
                    Ok(parsed) => json!({"value": parsed}),
                    Err(_) => json!({"value": raw}),
                }
            }
        }
        Some(Value::Null) | None => json!({}),
        Some(other) => json!({"value": other}),
    }
}

/// Python truthiness of a JSON value.
fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// `str(value or "").lower()`; only a string can match a status alias.
fn status_text(value: Option<&Value>) -> String {
    value
        .filter(|value| py_truthy(value))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase()
}

fn tool_result_status(message: &Value) -> &'static str {
    let raw_status = status_text(
        message
            .get("status")
            .filter(|status| py_truthy(status))
            .or_else(|| message.get("tool_status")),
    );
    if TOOL_STATUS_ERROR_ALIASES.contains(&raw_status.as_str()) {
        return TOOL_STATUS_ERROR;
    }
    if TOOL_STATUS_COMPLETED_ALIASES.contains(&raw_status.as_str()) {
        return TOOL_STATUS_COMPLETED;
    }

    if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(message_text(message).trim()) {
        // Python's `isinstance(exit_code, int)` also holds for a bool.
        let exit_code_error = match parsed.get("exit_code") {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::Number(code)) => code.as_i64().map_or(code.is_u64(), |code| code != 0),
            _ => false,
        };
        if TOOL_STATUS_ERROR_ALIASES.contains(&status_text(parsed.get("status")).as_str())
            || parsed.get("success") == Some(&Value::Bool(false))
            || parsed.get("error").is_some_and(py_truthy)
            || exit_code_error
        {
            return TOOL_STATUS_ERROR;
        }
    }
    TOOL_STATUS_COMPLETED
}

fn payload_message(role: &str, parts: Vec<Value>, assistant_peer_id: Option<&str>) -> Value {
    let mut payload = json!({"role": role, "parts": parts});
    if role == "assistant" {
        if let Some(peer_id) = assistant_peer_id {
            if !peer_id.trim().is_empty() {
                payload["peer_id"] = json!(peer_id);
            }
        }
    }
    payload
}

fn messages_to_openviking_batch(messages: &[Value], assistant_peer_id: Option<&str>) -> Vec<Value> {
    let mut tool_calls_by_id: HashMap<String, (String, Value)> = HashMap::new();
    let mut completed_tool_ids: HashSet<String> = HashSet::new();
    let mut skipped_tool_ids: HashSet<String> = HashSet::new();

    for message in messages {
        match message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "tool" => {
                let tool_id = message
                    .get("tool_call_id")
                    .or_else(|| message.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !tool_id.is_empty() {
                    completed_tool_ids.insert(tool_id.clone());
                    if message
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(is_openviking_recall_tool_name)
                    {
                        skipped_tool_ids.insert(tool_id);
                    }
                }
            }
            "assistant" => {
                for tool_call in message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if !tool_call.is_object() {
                        continue;
                    }
                    let tool_id = tool_call_id(tool_call);
                    let tool_name = tool_call_name(tool_call);
                    if !tool_id.is_empty() {
                        tool_calls_by_id.insert(
                            tool_id.clone(),
                            (tool_name.clone(), tool_call_input(tool_call)),
                        );
                        if is_openviking_recall_tool_name(&tool_name) {
                            skipped_tool_ids.insert(tool_id);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut payload_messages = Vec::new();
    let mut pending_tool_parts = Vec::new();
    let flush_tool_parts = |payload_messages: &mut Vec<Value>,
                            pending_tool_parts: &mut Vec<Value>| {
        if !pending_tool_parts.is_empty() {
            payload_messages.push(payload_message(
                "assistant",
                std::mem::take(pending_tool_parts),
                assistant_peer_id,
            ));
        }
    };

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(role, "system" | "developer") {
            continue;
        }

        if role == "tool" {
            let tool_id = message
                .get("tool_call_id")
                .or_else(|| message.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let prior_call = tool_calls_by_id.get(&tool_id);
            let tool_name = message
                .get("name")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .or_else(|| prior_call.map(|(name, _)| name.clone()))
                .unwrap_or_default();
            if skipped_tool_ids.contains(&tool_id) || is_openviking_recall_tool_name(&tool_name) {
                continue;
            }
            let tool_input = prior_call
                .map(|(_, input)| input.clone())
                .unwrap_or_else(|| json!({}));
            pending_tool_parts.push(json!({
                "type": "tool",
                "tool_id": tool_id,
                "tool_name": tool_name,
                "tool_input": tool_input,
                "tool_output": message_text(message),
                "tool_status": tool_result_status(message),
            }));
            continue;
        }

        if !matches!(role, "user" | "assistant") {
            continue;
        }

        flush_tool_parts(&mut payload_messages, &mut pending_tool_parts);
        let mut parts = Vec::new();
        let text = message_text(message);
        if !text.is_empty() {
            parts.push(json!({"type": "text", "text": text}));
        }

        if role == "assistant" {
            for tool_call in message
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if !tool_call.is_object() {
                    continue;
                }
                let tool_id = tool_call_id(tool_call);
                let tool_name = tool_call_name(tool_call);
                if skipped_tool_ids.contains(&tool_id) || is_openviking_recall_tool_name(&tool_name)
                {
                    continue;
                }
                if completed_tool_ids.contains(&tool_id) {
                    continue;
                }
                let tool_input = tool_calls_by_id
                    .get(&tool_id)
                    .map(|(_, input)| input.clone())
                    .unwrap_or_else(|| tool_call_input(tool_call));
                parts.push(json!({
                    "type": "tool",
                    "tool_id": tool_id,
                    "tool_name": tool_name,
                    "tool_input": tool_input,
                    "tool_status": TOOL_STATUS_PENDING,
                }));
            }
        }

        if !parts.is_empty() {
            payload_messages.push(payload_message(role, parts, assistant_peer_id));
        }
    }
    flush_tool_parts(&mut payload_messages, &mut pending_tool_parts);
    payload_messages
}

/// The plain-text turn: one user and one assistant message, each cut to 4000 characters.
fn fallback_turn_batch(
    user_content: &str,
    assistant_content: &str,
    assistant_peer_id: &str,
) -> Vec<Value> {
    vec![
        payload_message(
            "user",
            vec![
                json!({"type": "text", "text": user_content.chars().take(4000).collect::<String>()}),
            ],
            None,
        ),
        payload_message(
            "assistant",
            vec![
                json!({"type": "text", "text": assistant_content.chars().take(4000).collect::<String>()}),
            ],
            Some(assistant_peer_id),
        ),
    ]
}

/// Most messages one `messages/batch` request carries.
const SESSION_MESSAGE_BATCH_LIMIT: usize = 100;

/// POSTs `body` to `/api/v1/sessions/<session>/<path>`.
fn post_session(st: &VikingState, path: &str, body: &Value) -> Result<(), String> {
    let url = format!(
        "{}/api/v1/sessions/{}/{path}",
        st.endpoint,
        urlencoding::encode(&st.session_id)
    );
    let resp = st
        .client
        .post(&url)
        .headers(viking_headers(st))
        .json(body)
        .send()
        .map_err(|e| format!("OpenViking {path} sync failed: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("OpenViking {path} sync HTTP {}", resp.status()))
    }
}

/// One pass of the turn upload from `next`: structured batches, or the text turn
/// when the first batch fails or there is none. A later batch's failure is returned.
fn post_turn(
    batch: &[Value],
    text_turn: &[Value],
    next: &mut usize,
    post: &mut impl FnMut(&str, &Value) -> Result<(), String>,
) -> Result<(), String> {
    for chunk in batch[*next..].chunks(SESSION_MESSAGE_BATCH_LIMIT) {
        if let Err(error) = post("messages/batch", &json!({"messages": chunk})) {
            if *next > 0 {
                return Err(error);
            }
            tracing::warn!("OpenViking structured sync failed; falling back to text sync: {error}");
            break;
        }
        *next += chunk.len();
    }
    if !batch.is_empty() && *next == batch.len() {
        return Ok(());
    }
    post("messages/batch", &json!({"messages": text_turn}))
}

/// Uploads one turn as the Python plugin's `_TurnUpload.run`: a failed pass is
/// retried once from where it stopped, then the messages left are sent one by one.
fn upload_turn(
    batch: &[Value],
    text_turn: &[Value],
    mut post: impl FnMut(&str, &Value) -> Result<(), String>,
) {
    let mut next = 0;
    let Err(error) = post_turn(batch, text_turn, &mut next, &mut post) else {
        return;
    };
    tracing::debug!("OpenViking sync_turn failed, retrying: {error}");
    let Err(retry_error) = post_turn(batch, text_turn, &mut next, &mut post) else {
        return;
    };
    if next >= batch.len() {
        tracing::warn!("OpenViking sync_turn failed: {retry_error}");
        return;
    }
    let remaining = batch.len() - next;
    tracing::warn!(
        "OpenViking structured sync retry failed; writing {remaining} remaining messages individually: {retry_error}"
    );
    for message in &batch[next..] {
        if let Err(error) = post("messages", message) {
            tracing::warn!(
                "OpenViking sync_turn failed during individual-message fallback: {error}"
            );
            return;
        }
    }
}

#[cfg(test)]
mod sync_preview_tests {
    use super::preview_sync_value;

    #[test]
    fn preview_cuts_multibyte_text_at_160_characters() {
        let preview = preview_sync_value("é".repeat(200));
        assert_eq!(preview, format!("{}...", "é".repeat(160)));
    }

    #[test]
    fn preview_keeps_short_text_and_escapes_newlines() {
        assert_eq!(preview_sync_value("a\nb"), "a\\nb");
        assert_eq!(preview_sync_value("é".repeat(160)), "é".repeat(160));
        assert_eq!(
            preview_sync_value("a".repeat(161)),
            format!("{}...", "a".repeat(160))
        );
    }

    #[test]
    fn preview_cuts_when_byte_160_is_inside_a_character() {
        let preview = preview_sync_value(format!("a{}", "é".repeat(200)));
        assert_eq!(preview, format!("a{}...", "é".repeat(159)));
    }
}
