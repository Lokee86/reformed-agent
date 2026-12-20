//! Deterministic AWS Bedrock `toolUseId` sanitization and `toolUse`/`toolResult` pairing.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;

use serde_json::json;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use hermes_core::AgentError;
use hermes_core::Message;
use hermes_core::StreamChunk;
use hermes_core::ToolCall;

/// Maximum length permitted by AWS Bedrock Converse `toolUseId` validation.
pub const MAX_BEDROCK_TOOL_USE_ID_LEN: usize = 64;

const DEFAULT_TOOL_ID_PREFIX: &str = "tool";
const HASH_SUFFIX_HEX_LEN: usize = 16;
const MAX_SANITIZED_PREFIX_LEN: usize = MAX_BEDROCK_TOOL_USE_ID_LEN - HASH_SUFFIX_HEX_LEN - 1;

/// Returns whether `id` satisfies the Bedrock Converse `^[a-zA-Z0-9_-]{1,64}$` constraint.
#[must_use]
pub fn is_valid_bedrock_tool_use_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_BEDROCK_TOOL_USE_ID_LEN
        && id.bytes().all(is_valid_bedrock_id_byte)
}

/// Deterministically maps `raw_id` to a Bedrock-valid `[a-zA-Z0-9_-]{1,64}` identifier.
///
/// Already-valid IDs pass through unchanged. Empty, invalid, or overlong IDs are mapped
/// to `<sanitized_prefix>_<16-char lowercase sha256 hex>` within 64 ASCII characters.
#[must_use]
pub fn sanitize_bedrock_tool_use_id(raw_id: &str) -> String {
    if is_valid_bedrock_tool_use_id(raw_id) {
        return raw_id.to_string();
    }
    let prefix = sanitized_readable_prefix(raw_id);
    let digest = short_sha256_hex(raw_id);
    format!("{prefix}_{digest}")
}

/// Per-conversation Bedrock `toolUseId` sanitizer and replay pairer.
///
/// Valid, unique IDs pass through unchanged. Invalid, empty, overlong, or repeated IDs
/// are deterministically remapped to collision-free `[a-zA-Z0-9_-]{1,64}` wire IDs while
/// preserving FIFO pairing between assistant `toolUse` blocks and user `toolResult` blocks.
#[derive(Debug, Default, Clone)]
pub struct ToolUseIdRemapper {
    used_wire_ids: HashSet<String>,
    pending_by_raw: HashMap<String, VecDeque<String>>,
    last_wire_by_raw: HashMap<String, String>,
    raw_by_wire: HashMap<String, String>,
}

impl ToolUseIdRemapper {
    /// Creates an empty per-conversation Bedrock `toolUseId` remapper.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an assistant `toolUse` ID and returns its unique Bedrock wire ID.
    pub fn register_tool_use(&mut self, raw_id: &str) -> String {
        let base = sanitize_bedrock_tool_use_id(raw_id);
        let wire_id = self.allocate_unique_wire_id(&base);
        self.pending_by_raw
            .entry(raw_id.to_string())
            .or_default()
            .push_back(wire_id.clone());
        self.last_wire_by_raw
            .insert(raw_id.to_string(), wire_id.clone());
        self.raw_by_wire.insert(wire_id.clone(), raw_id.to_string());
        wire_id
    }

    /// Resolves a user `toolResult` ID to its paired Bedrock wire ID.
    ///
    /// Consumes the oldest pending `toolUse` wire ID for the same raw ID when present,
    /// falls back to the last paired wire ID for duplicate results, and deterministically
    /// sanitizes orphaned or empty IDs without panicking.
    pub fn resolve_tool_result(&mut self, raw_id: Option<&str>) -> String {
        let raw = raw_id.unwrap_or_default();
        if let Some(wire_id) = self.pop_pending(raw) {
            return wire_id;
        }
        if let Some(origin_raw) = self.raw_by_wire.get(raw).cloned() {
            if let Some(wire_id) = self.take_pending_wire(&origin_raw, raw) {
                return wire_id;
            }
        }
        if let Some(wire_id) = self.last_wire_by_raw.get(raw) {
            return wire_id.clone();
        }
        if self.raw_by_wire.contains_key(raw) {
            return raw.to_string();
        }
        let base = sanitize_bedrock_tool_use_id(raw);
        let wire_id = self.allocate_unique_wire_id(&base);
        self.last_wire_by_raw
            .insert(raw.to_string(), wire_id.clone());
        self.raw_by_wire.insert(wire_id.clone(), raw.to_string());
        wire_id
    }

    /// Returns the original raw ID associated with a Bedrock wire `toolUseId`, if mapped.
    #[must_use]
    pub fn original_id_for(&self, wire_id: &str) -> Option<&str> {
        self.raw_by_wire.get(wire_id).map(String::as_str)
    }

    /// Returns the most recently assigned Bedrock wire `toolUseId` for a raw ID, if any.
    #[must_use]
    pub fn wire_id_for(&self, raw_id: &str) -> Option<&str> {
        self.last_wire_by_raw.get(raw_id).map(String::as_str)
    }

    fn pop_pending(&mut self, raw_id: &str) -> Option<String> {
        let queue = self.pending_by_raw.get_mut(raw_id)?;
        let wire_id = queue.pop_front();
        if queue.is_empty() {
            self.pending_by_raw.remove(raw_id);
        }
        wire_id
    }

    fn take_pending_wire(&mut self, raw_id: &str, target_wire_id: &str) -> Option<String> {
        let queue = self.pending_by_raw.get_mut(raw_id)?;
        let pos = queue.iter().position(|id| id == target_wire_id)?;
        let wire_id = queue.remove(pos);
        if queue.is_empty() {
            self.pending_by_raw.remove(raw_id);
        }
        wire_id
    }

    fn allocate_unique_wire_id(&mut self, base: &str) -> String {
        if self.used_wire_ids.insert(base.to_string()) {
            return base.to_string();
        }
        let mut suffix_index: usize = 2;
        loop {
            let candidate = disambiguated_wire_id(base, suffix_index);
            if self.used_wire_ids.insert(candidate.clone()) {
                return candidate;
            }
            suffix_index = suffix_index.saturating_add(1);
        }
    }
}

/// Normalizes inbound assistant `tool_calls` IDs against the conversation remapper.
pub fn normalize_response_tool_calls(message: &mut Message, remapper: &mut ToolUseIdRemapper) {
    if let Some(calls) = message.tool_calls.as_mut() {
        for call in calls {
            call.id = remapper.register_tool_use(&call.id);
        }
    }
}

/// Normalizes inbound streamed `ToolCallDelta` IDs per `contentBlockIndex`.
pub fn normalize_stream_chunk_tool_ids(
    chunk: &mut StreamChunk,
    remapper: &mut ToolUseIdRemapper,
    stream_block_ids: &mut HashMap<u32, String>,
) {
    let Some(calls) = chunk
        .delta
        .as_mut()
        .and_then(|delta| delta.tool_calls.as_mut())
    else {
        return;
    };
    for call in calls {
        if let Some(existing) = stream_block_ids.get(&call.index) {
            if call.id.is_some() {
                call.id = Some(existing.clone());
            }
            continue;
        }
        let starts_tool = call.id.is_some()
            || call
                .function
                .as_ref()
                .and_then(|function| function.name.as_deref())
                .is_some_and(|name| !name.trim().is_empty());
        if starts_tool {
            let wire_id = remapper.register_tool_use(call.id.as_deref().unwrap_or_default());
            stream_block_ids.insert(call.index, wire_id.clone());
            call.id = Some(wire_id);
        }
    }
}

pub(super) fn build_assistant_content_blocks(
    message: &Message,
    base_blocks: Vec<Value>,
    remapper: &mut ToolUseIdRemapper,
) -> Vec<Value> {
    let mut content = base_blocks;
    if let Some(reasoning) = message
        .reasoning_content
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        content.insert(0, json!({"reasoningContent": {"text": reasoning}}));
    }
    if let Some(tool_calls) = message.tool_calls.as_ref() {
        for call in tool_calls {
            content.push(build_bedrock_tool_use_block(call, remapper));
        }
    }
    if content.is_empty() {
        content.push(json!({"text": " "}));
    }
    content
}

pub(super) fn build_bedrock_tool_use_block(
    call: &ToolCall,
    remapper: &mut ToolUseIdRemapper,
) -> Value {
    let tool_use_id = remapper.register_tool_use(&call.id);
    let input: Value = serde_json::from_str(&call.function.arguments)
        .unwrap_or_else(|_| json!({ "arguments": call.function.arguments }));
    json!({
        "toolUse": {
            "toolUseId": tool_use_id,
            "name": call.function.name,
            "input": input,
        }
    })
}

pub(super) fn build_bedrock_tool_result_block(
    tool_call_id: Option<&str>,
    content_blocks: Vec<Value>,
    remapper: &mut ToolUseIdRemapper,
) -> Value {
    let tool_use_id = remapper.resolve_tool_result(tool_call_id);
    json!({
        "toolResult": {
            "toolUseId": tool_use_id,
            "content": content_blocks,
        }
    })
}

fn is_valid_bedrock_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_prefix_passthrough_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

fn sanitized_readable_prefix(raw_id: &str) -> String {
    let mut cleaned = String::with_capacity(raw_id.len().min(MAX_SANITIZED_PREFIX_LEN));
    for byte in raw_id.bytes() {
        if cleaned.len() >= MAX_SANITIZED_PREFIX_LEN {
            break;
        }
        if is_prefix_passthrough_byte(byte) {
            cleaned.push(char::from(byte));
        } else if !cleaned.is_empty() && !cleaned.ends_with('_') {
            cleaned.push('_');
        }
    }
    let trimmed = cleaned.trim_end_matches('_');
    if trimmed.is_empty() {
        DEFAULT_TOOL_ID_PREFIX.to_string()
    } else {
        trimmed.to_string()
    }
}

fn short_sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(&digest[..HASH_SUFFIX_HEX_LEN / 2])
}

fn disambiguated_wire_id(base: &str, suffix_index: usize) -> String {
    let suffix = format!("_{suffix_index}");
    let max_prefix = MAX_BEDROCK_TOOL_USE_ID_LEN.saturating_sub(suffix.len());
    let prefix = &base[..base.len().min(max_prefix)];
    format!("{prefix}{suffix}")
}

pub(super) struct BedrockStreamState {
    buffer: Vec<u8>,
    saw_tool_delta: bool,
    remapper: ToolUseIdRemapper,
    stream_block_ids: HashMap<u32, String>,
}

impl BedrockStreamState {
    pub(super) fn new(remapper: ToolUseIdRemapper) -> Self {
        Self {
            buffer: Vec::new(),
            saw_tool_delta: false,
            remapper,
            stream_block_ids: HashMap::new(),
        }
    }

    /// Pushes each chunk to `emitted` as its frame decodes, so an error in a later
    /// frame of the same read does not drop chunks already decoded.
    pub(super) fn push_bytes(
        &mut self,
        bytes: &[u8],
        emitted: &mut Vec<StreamChunk>,
    ) -> Result<(), AgentError> {
        self.buffer.extend_from_slice(bytes);
        while let Some(message) = super::take_aws_event_stream_message(&mut self.buffer)? {
            let Some(event) = super::decode_bedrock_event_stream_message(&message)? else {
                continue;
            };
            for chunk in super::bedrock_stream_event_to_chunks(&event)? {
                emitted.push(self.normalize_chunk(chunk));
            }
        }
        Ok(())
    }

    fn normalize_chunk(&mut self, mut chunk: StreamChunk) -> StreamChunk {
        normalize_stream_chunk_tool_ids(&mut chunk, &mut self.remapper, &mut self.stream_block_ids);
        if chunk_has_tool_deltas(&chunk) {
            self.saw_tool_delta = true;
        }
        if self.saw_tool_delta && chunk.finish_reason.as_deref() == Some("stop") {
            chunk.finish_reason = Some("tool_calls".to_string());
        }
        chunk
    }

    pub(super) fn finish(&self) -> Result<(), AgentError> {
        if !self.buffer.is_empty() {
            return Err(AgentError::LlmApi(format!(
                "Incomplete Bedrock ConverseStream event frame: {} trailing bytes",
                self.buffer.len()
            )));
        }
        Ok(())
    }
}

fn chunk_has_tool_deltas(chunk: &StreamChunk) -> bool {
    chunk
        .delta
        .as_ref()
        .and_then(|delta| delta.tool_calls.as_ref())
        .is_some_and(|calls| !calls.is_empty())
}
