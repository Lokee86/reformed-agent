//! Typed session listing, history loading, and streaming Markdown AST translation.

use std::collections::HashMap;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::gateway::GatewayStatus;
use crate::markdown;
use crate::markdown::MAX_INPUT_BYTES;
use crate::markdown::MarkdownBlock;
use crate::onboarding::OnboardingStatus;
use crate::rpc::GatewayNotification;

/// Tauri event name emitted for live streaming assistant tokens and disconnect notices.
pub const CHAT_STREAM_EVENT: &str = "desktop://chat-stream";
/// Default page size requested from `session.list`.
pub const DEFAULT_SESSION_LIMIT: u32 = 50;
/// Maximum page size allowed by `hermes-desktop-gateway` `session.list`.
pub const MAX_SESSION_LIMIT: u32 = 200;

const MAX_ACTIVE_STREAMS: usize = 32;

/// Summary row for one stored session returned by `session.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub message_count: usize,
    #[serde(default)]
    pub source: String,
}

/// Paginated session list returned by `list_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListPage {
    pub sessions: Vec<SessionSummary>,
    pub next_offset: Option<usize>,
}

/// Transcript speaker role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Assistant,
    System,
    Error,
}

/// Lifecycle state of one transcript message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageStatus {
    Streaming,
    Complete,
    Interrupted,
    Failed,
}

/// Transcript message pre-rendered in Rust into XSS-safe Markdown AST blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessageView {
    pub id: String,
    pub role: MessageRole,
    pub content: String,
    pub blocks: Vec<MarkdownBlock>,
    pub status: MessageStatus,
}

/// Full loaded session transcript returned by `load_session_history`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistory {
    pub session_id: String,
    pub messages: Vec<ChatMessageView>,
    pub message_count: usize,
    pub running: bool,
}

/// Receipt returned by `send_message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendMessageAck {
    pub session_id: String,
    pub submission_id: String,
    pub admission_id: Option<String>,
    pub status: String,
}

/// Confirmation returned by `cancel_turn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelTurnAck {
    pub session_id: String,
    pub cancelled: bool,
}

/// Combined state returned by `connect_gateway`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectOutcome {
    pub status: GatewayStatus,
    pub replay_epoch: String,
    pub sessions: Vec<SessionSummary>,
    pub next_offset: Option<usize>,
    pub active_session: Option<SessionHistory>,
    pub onboarding: OnboardingStatus,
}

/// Live streaming event emitted over Tauri IPC (`CHAT_STREAM_EVENT`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamEvent {
    MessageStart {
        session_id: String,
        message_id: String,
        seq: Option<u64>,
    },
    MessageDelta {
        session_id: String,
        message_id: String,
        delta: String,
        blocks: Vec<MarkdownBlock>,
        seq: Option<u64>,
    },
    MessageComplete {
        session_id: String,
        message_id: String,
        content: String,
        blocks: Vec<MarkdownBlock>,
        status: MessageStatus,
        error: Option<String>,
        warning: Option<String>,
        reply_saved: bool,
        seq: Option<u64>,
    },
    GatewayDisconnected {
        reason: String,
    },
}

/// Clamps an optional `session.list` page size into `1..=MAX_SESSION_LIMIT`.
#[must_use]
pub fn clamp_session_limit(limit: Option<u32>) -> u32 {
    limit
        .unwrap_or(DEFAULT_SESSION_LIMIT)
        .clamp(1, MAX_SESSION_LIMIT)
}

/// Parses a `session.list` JSON-RPC result into a typed page.
pub fn parse_session_list(value: Value) -> Result<SessionListPage, String> {
    serde_json::from_value(value).map_err(|err| format!("invalid session.list payload: {err}"))
}

/// Parses a `session.resume` or `session.create` JSON-RPC result and renders every message
/// through the Rust XSS-safe Markdown AST parser.
pub fn parse_session_history(fallback_id: &str, value: Value) -> Result<SessionHistory, String> {
    let session_id = value["session_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_id)
        .to_owned();
    let running = value["running"].as_bool().unwrap_or(false);
    let raw_messages = value["messages"]
        .as_array()
        .ok_or_else(|| "session history missing messages array".to_owned())?;

    let mut messages = Vec::with_capacity(raw_messages.len());
    for (idx, row) in raw_messages.iter().enumerate() {
        messages.push(parse_message_row(idx, row));
    }
    let message_count = value["message_count"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(messages.len());

    Ok(SessionHistory {
        session_id,
        messages,
        message_count,
        running,
    })
}

fn parse_message_row(idx: usize, row: &Value) -> ChatMessageView {
    let role = parse_role(row["role"].as_str().unwrap_or("assistant"));
    let raw_text = row["content"]
        .as_str()
        .or_else(|| row["text"].as_str())
        .unwrap_or_default();
    let bounded = bound_utf8(raw_text, MAX_INPUT_BYTES);
    let blocks = markdown::render_markdown(bounded).blocks;
    let id = row["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("msg-{idx}"), str::to_owned);

    ChatMessageView {
        id,
        role,
        content: bounded.to_owned(),
        blocks,
        status: MessageStatus::Complete,
    }
}

fn parse_role(raw: &str) -> MessageRole {
    match raw {
        "user" => MessageRole::User,
        "system" => MessageRole::System,
        "error" => MessageRole::Error,
        _ => MessageRole::Assistant,
    }
}

/// Parses a `prompt.submit` canonical admission receipt.
#[must_use]
pub fn parse_submit_ack(
    session_id: String,
    submission_id: String,
    value: &Value,
) -> SendMessageAck {
    let admission_id = value["admission_id"].as_str().map(str::to_owned);
    let status = value["status"].as_str().unwrap_or("started").to_owned();
    SendMessageAck {
        session_id,
        submission_id,
        admission_id,
        status,
    }
}

/// Extracts `(ready, reason, provider_configured)` from a `setup.status` JSON-RPC result.
#[must_use]
pub fn parse_setup_status(value: &Value) -> Option<(bool, String, bool)> {
    let ready = value.get("ready")?.as_bool()?;
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(if ready { "ready" } else { "no_model" })
        .to_owned();
    let provider_configured = value
        .get("provider_configured")
        .and_then(Value::as_bool)
        .unwrap_or(ready);
    Some((ready, reason, provider_configured))
}

/// Accumulates streaming assistant deltas and produces Rust-sanitised Markdown AST events.
#[derive(Debug, Default)]
pub struct StreamAccumulator {
    in_flight: HashMap<String, String>,
    active_turns: HashMap<String, String>,
}

impl StreamAccumulator {
    /// Translates one gateway notification into a WebView-safe `StreamEvent`.
    pub fn translate(&mut self, note: &GatewayNotification) -> Option<StreamEvent> {
        match note.kind.as_str() {
            "message.start" => Some(self.on_start(note)),
            "message.delta" => Some(self.on_delta(note)),
            "message.complete" => Some(self.on_complete(note)),
            _ => None,
        }
    }

    fn ensure_capacity(&mut self, message_id: &str) {
        if self.in_flight.len() >= MAX_ACTIVE_STREAMS && !self.in_flight.contains_key(message_id) {
            self.in_flight.clear();
            self.active_turns.clear();
        }
    }

    fn remember_active_turn(&mut self, session_id: &str, message_id: &str) {
        if !session_id.is_empty() {
            self.active_turns
                .insert(session_id.to_owned(), message_id.to_owned());
        }
    }

    fn on_start(&mut self, note: &GatewayNotification) -> StreamEvent {
        let session_id = note.session_id.clone().unwrap_or_default();
        let message_id = resolve_message_id(note);
        self.ensure_capacity(&message_id);
        self.in_flight.entry(message_id.clone()).or_default();
        self.remember_active_turn(&session_id, &message_id);
        StreamEvent::MessageStart {
            session_id,
            message_id,
            seq: note.seq,
        }
    }

    fn on_delta(&mut self, note: &GatewayNotification) -> StreamEvent {
        let session_id = note.session_id.clone().unwrap_or_default();
        let message_id = resolve_message_id(note);
        let raw_delta = note.payload["text"].as_str().unwrap_or_default();
        self.ensure_capacity(&message_id);
        let buf = self.in_flight.entry(message_id.clone()).or_default();
        let remaining = MAX_INPUT_BYTES.saturating_sub(buf.len());
        let bounded = bound_utf8(raw_delta, remaining);
        buf.push_str(bounded);
        let delta = bounded.to_owned();
        let blocks = markdown::render_markdown(buf).blocks;
        self.remember_active_turn(&session_id, &message_id);
        StreamEvent::MessageDelta {
            session_id,
            message_id,
            delta,
            blocks,
            seq: note.seq,
        }
    }

    fn on_complete(&mut self, note: &GatewayNotification) -> StreamEvent {
        let session_id = note.session_id.clone().unwrap_or_default();
        let active_for_session = self.active_turns.remove(&session_id);
        let message_id = explicit_message_id(note)
            .or(active_for_session)
            .unwrap_or_else(|| format!("assistant-{}", note.seq.unwrap_or(0)));
        let accumulated = self.in_flight.remove(&message_id).unwrap_or_default();
        let wire_text = note.payload["text"]
            .as_str()
            .or_else(|| note.payload["content"].as_str())
            .filter(|text| !text.is_empty());
        let final_text = match wire_text {
            Some(text) => bound_utf8(text, MAX_INPUT_BYTES).to_owned(),
            None => accumulated,
        };
        let blocks = markdown::render_markdown(&final_text).blocks;
        let status = parse_completion_status(note.payload["status"].as_str().unwrap_or("complete"));
        let error = note.payload["error"].as_str().map(str::to_owned);
        let warning = note.payload["warning"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let reply_saved = note.payload["reply_saved"].as_bool().unwrap_or(true);
        StreamEvent::MessageComplete {
            session_id,
            message_id,
            content: final_text,
            blocks,
            status,
            error,
            warning,
            reply_saved,
            seq: note.seq,
        }
    }
}

fn explicit_message_id(note: &GatewayNotification) -> Option<String> {
    note.admission_id
        .as_deref()
        .or_else(|| note.payload["admission_id"].as_str())
        .or_else(|| note.payload["turn_id"].as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn resolve_message_id(note: &GatewayNotification) -> String {
    explicit_message_id(note).unwrap_or_else(|| format!("assistant-{}", note.seq.unwrap_or(0)))
}

fn parse_completion_status(raw: &str) -> MessageStatus {
    match raw {
        "complete" => MessageStatus::Complete,
        "interrupted" => MessageStatus::Interrupted,
        _ => MessageStatus::Failed,
    }
}

fn bound_utf8(text: &str, max_bytes: usize) -> &str {
    let end = text.floor_char_boundary(max_bytes.min(text.len()));
    &text[..end]
}

#[cfg(test)]
#[path = "sessions_tests.rs"]
mod tests;
