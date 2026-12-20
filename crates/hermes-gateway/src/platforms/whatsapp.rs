//! WhatsApp Business Cloud API adapter.
//!
//! Implements the `PlatformAdapter` trait for WhatsApp using the Cloud API.
//! Sends messages via `POST /v1/messages` and receives via webhook.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tracing::{debug, info};

use hermes_core::errors::GatewayError;
use hermes_core::sync::MutexExt;
use hermes_core::traits::{ParseMode, PlatformAdapter};

use crate::adapter::{AdapterProxyConfig, BasePlatformAdapter};

mod context_trust;
mod status_callbacks;
pub use context_trust::{
    VerifiedWhatsAppMessage, WhatsAppContextKind, WhatsAppContextTrust, WhatsAppQuotedContext,
    WhatsAppUntrustedReason,
};
pub use status_callbacks::{
    RejectedStatusCallback, WhatsAppDeliveryStatus, WhatsAppStatusBatch, WhatsAppStatusCallback,
    WhatsAppStatusRejectionReason,
};

const DEFAULT_WHATSAPP_API_BASE: &str = "https://graph.facebook.com/v18.0";
const MAX_WHATSAPP_MESSAGE_LENGTH: usize = 4096;

// ---------------------------------------------------------------------------
// Incoming message types
// ---------------------------------------------------------------------------

/// Parsed incoming WhatsApp message from a webhook notification.
#[derive(Debug, Clone)]
pub struct IncomingWhatsAppMessage {
    pub from: String,
    pub message_id: String,
    pub text: String,
    pub message_type: String,
    pub timestamp: String,
}

// ---------------------------------------------------------------------------
// WhatsAppConfig
// ---------------------------------------------------------------------------

/// Configuration for the WhatsApp adapter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhatsAppConfig {
    /// WhatsApp Business API access token.
    pub token: String,

    /// Phone number ID for sending messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_number_id: Option<String>,

    /// WhatsApp Business Account ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub business_account_id: Option<String>,

    /// Optional WhatsApp Cloud API base URL override for tests/private gateways.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,

    /// Webhook verify token for incoming events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_token: Option<String>,

    /// Optional prefix prepended to outbound text replies. Empty string disables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_prefix: Option<String>,

    /// Whether group chats must directly mention or command the bot.
    #[serde(default)]
    pub require_mention: bool,

    /// Additional regex wake patterns accepted in group chats.
    #[serde(default)]
    pub mention_patterns: Vec<String>,

    /// Group chats where free-response text is accepted without a mention.
    #[serde(default)]
    pub free_response_chats: Vec<String>,

    /// DM policy: open, disabled, or allowlist.
    #[serde(default = "default_whatsapp_open_policy")]
    pub dm_policy: String,

    /// Sender allowlist for DM allowlist mode.
    #[serde(default)]
    pub allow_from: Vec<String>,

    /// Group policy: open, disabled, or allowlist.
    #[serde(default = "default_whatsapp_open_policy")]
    pub group_policy: String,

    /// Group chat allowlist for group allowlist mode.
    #[serde(default)]
    pub group_allow_from: Vec<String>,

    /// Proxy configuration for outbound requests.
    #[serde(default)]
    pub proxy: AdapterProxyConfig,
}

fn default_whatsapp_open_policy() -> String {
    "open".to_string()
}

// ---------------------------------------------------------------------------
// WhatsAppAdapter
// ---------------------------------------------------------------------------

/// WhatsApp Business API platform adapter.
pub struct WhatsAppAdapter {
    base: BasePlatformAdapter,
    config: WhatsAppConfig,
    client: Client,
    stop_signal: Arc<Notify>,
    status_tracker: Mutex<status_callbacks::WhatsAppStatusTracker>,
}

impl WhatsAppAdapter {
    /// Create a new WhatsApp adapter with the given configuration.
    pub fn new(config: WhatsAppConfig) -> Result<Self, GatewayError> {
        let base = BasePlatformAdapter::new(&config.token).with_proxy(config.proxy.clone());
        base.validate_token()?;
        let client = base.build_client()?;

        Ok(Self {
            base,
            config,
            client,
            stop_signal: Arc::new(Notify::new()),
            status_tracker: Mutex::new(status_callbacks::WhatsAppStatusTracker::with_capacity(
                status_callbacks::DEFAULT_MAX_TRACKED_STATUS_MESSAGES,
            )),
        })
    }

    pub fn config(&self) -> &WhatsAppConfig {
        &self.config
    }

    fn phone_endpoint(&self, phone_id: &str, endpoint: &str) -> String {
        let base = self
            .config
            .api_base_url
            .as_deref()
            .unwrap_or(DEFAULT_WHATSAPP_API_BASE)
            .trim_end_matches('/');
        format!(
            "{}/{}/{}",
            base,
            urlencoding::encode(phone_id),
            endpoint.trim_start_matches('/')
        )
    }

    /// Convert common Markdown shapes to WhatsApp's lightweight formatting.
    pub fn format_message(content: &str) -> String {
        if content.is_empty() {
            return String::new();
        }

        let mut out = String::with_capacity(content.len());
        let mut in_code_block = false;
        for (idx, part) in content.split("```").enumerate() {
            if idx > 0 {
                out.push_str("```");
                in_code_block = !in_code_block;
            }
            if in_code_block {
                out.push_str(part);
            } else {
                out.push_str(&format_non_code_markdown(part));
            }
        }
        out
    }

    pub fn formatted_outbound_text(&self, content: &str) -> String {
        let prefixed = match self.config.reply_prefix.as_deref() {
            Some("") | None => content.to_string(),
            Some(prefix) if prefix.ends_with('\n') => format!("{prefix}{content}"),
            Some(prefix) => format!("{prefix}\n{content}"),
        };
        Self::format_message(&prefixed)
    }

    pub fn split_message_chunks(content: &str, max_len: usize) -> Vec<String> {
        if content.is_empty() {
            return Vec::new();
        }
        let max_len = max_len.max(1);
        let mut chunks = Vec::new();
        let mut current = String::new();
        for paragraph in content.split_inclusive('\n') {
            if current.chars().count() + paragraph.chars().count() <= max_len {
                current.push_str(paragraph);
                continue;
            }
            if !current.is_empty() {
                chunks.push(current.trim_end().to_string());
                current = String::new();
            }
            let mut segment = String::new();
            for ch in paragraph.chars() {
                if segment.chars().count() >= max_len {
                    chunks.push(segment);
                    segment = String::new();
                }
                segment.push(ch);
            }
            current.push_str(&segment);
        }
        if !current.trim().is_empty() {
            chunks.push(current.trim_end().to_string());
        }
        chunks
    }

    pub fn should_process_message(&self, data: &serde_json::Value) -> bool {
        let body = data.get("body").and_then(|v| v.as_str()).unwrap_or("");
        let chat_id = data
            .get("chatId")
            .or_else(|| data.get("chat_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let sender_id = data
            .get("senderId")
            .or_else(|| data.get("from"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let is_group = data
            .get("isGroup")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| chat_id.ends_with("@g.us"));

        if !is_group {
            return self.dm_allows(sender_id);
        }
        if !self.group_allows(chat_id) {
            return false;
        }
        if !self.config.require_mention || self.free_response_allows(chat_id) {
            return true;
        }
        if body.trim_start().starts_with('/') {
            return true;
        }
        if self.custom_mention_pattern_matches(body) {
            return true;
        }
        self.bot_was_mentioned_or_quoted(data)
    }

    pub fn clean_bot_mention_text(&self, text: &str, data: &serde_json::Value) -> String {
        let mut cleaned = text.to_string();
        for bot_id in string_array(data.get("botIds").or_else(|| data.get("bot_ids"))) {
            let phone = bot_id
                .split('@')
                .next()
                .unwrap_or(bot_id.as_str())
                .trim_start_matches('+');
            cleaned = cleaned.replace(&format!("@{phone}"), "");
            cleaned = cleaned.replace(&bot_id, "");
        }
        cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Send a text message via WhatsApp Cloud API.
    pub async fn send_text(&self, to: &str, text: &str) -> Result<(), GatewayError> {
        let phone_id = self
            .config
            .phone_number_id
            .as_deref()
            .ok_or_else(|| GatewayError::SendFailed("phone_number_id not configured".into()))?;

        let url = self.phone_endpoint(phone_id, "messages");
        let body = build_text_body(to, text);

        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .json(&body)
            .send()
            .await
            .map_err(|e| GatewayError::SendFailed(format!("WhatsApp send failed: {}", e)))?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::SendFailed(format!(
                "WhatsApp API error: {}",
                text
            )));
        }
        Ok(())
    }

    fn dm_allows(&self, sender_id: &str) -> bool {
        match self.config.dm_policy.trim().to_ascii_lowercase().as_str() {
            "disabled" => false,
            "allowlist" => contains_normalized_whatsapp_id(&self.config.allow_from, sender_id),
            _ => true,
        }
    }

    fn group_allows(&self, chat_id: &str) -> bool {
        match self
            .config
            .group_policy
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "disabled" => false,
            "allowlist" => contains_normalized_whatsapp_id(&self.config.group_allow_from, chat_id),
            _ => true,
        }
    }

    fn free_response_allows(&self, chat_id: &str) -> bool {
        contains_normalized_whatsapp_id(&self.config.free_response_chats, chat_id)
    }

    fn custom_mention_pattern_matches(&self, body: &str) -> bool {
        self.config.mention_patterns.iter().any(|pattern| {
            Regex::new(pattern)
                .map(|regex| regex.is_match(body))
                .unwrap_or(false)
        })
    }

    fn bot_was_mentioned_or_quoted(&self, data: &serde_json::Value) -> bool {
        let mentioned = string_array(
            data.get("mentionedIds")
                .or_else(|| data.get("mentioned_ids")),
        );
        let bots = string_array(data.get("botIds").or_else(|| data.get("bot_ids")));
        let quoted = data
            .get("quotedParticipant")
            .or_else(|| data.get("quoted_participant"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        bots.iter().any(|bot| {
            mentioned.iter().any(|id| id == bot)
                || (!quoted.trim().is_empty() && quoted.trim() == bot.trim())
        })
    }

    /// Verify a WhatsApp webhook subscription challenge.
    ///
    /// Returns `Some(challenge)` if `mode` is `"subscribe"` and `token` matches
    /// the configured `verify_token`; otherwise returns `None`.
    pub fn verify_webhook(
        mode: &str,
        token: &str,
        challenge: &str,
        verify_token: &str,
    ) -> Option<String> {
        if mode == "subscribe" && token == verify_token {
            Some(challenge.to_string())
        } else {
            None
        }
    }

    /// Parse incoming messages from a WhatsApp webhook notification body.
    ///
    /// Walks through `entry[].changes[].value.messages[]` and extracts text
    /// messages (other types are recorded with an empty `text` field).
    pub fn parse_webhook_event(body: &serde_json::Value) -> Vec<IncomingWhatsAppMessage> {
        let mut messages = Vec::new();
        for msg in webhook_message_values(body) {
            messages.push(parse_raw_webhook_message(msg));
        }
        messages
    }

    /// Parse incoming WhatsApp Cloud messages and evaluate trust for any
    /// quoted, forwarded, or channel context against configured allowlists.
    pub fn parse_webhook_messages(&self, body: &serde_json::Value) -> Vec<VerifiedWhatsAppMessage> {
        let mut messages = Vec::new();
        for msg in webhook_message_values(body) {
            let message = parse_raw_webhook_message(msg);
            let quoted_context = self.extract_quoted_context(msg);
            let effective_text = match &quoted_context {
                Some(context) => context_trust::format_annotated_text(&message.text, context),
                None => message.text.clone(),
            };
            messages.push(VerifiedWhatsAppMessage {
                message,
                quoted_context,
                effective_text,
            });
        }
        messages
    }

    /// Validate WhatsApp Cloud `statuses[]` delivery callbacks statelessly.
    pub fn parse_status_callbacks(body: &serde_json::Value) -> WhatsAppStatusBatch {
        status_callbacks::validate_status_batch(body, None, None)
    }

    /// Validate and ingest WhatsApp Cloud `statuses[]` delivery callbacks
    /// against this adapter's `phone_number_id` and delivery lifecycle state.
    ///
    /// Contradictory or malformed callbacks are dropped, logged, and counted
    /// without mutating recorded delivery state.
    pub fn ingest_status_callbacks(&self, body: &serde_json::Value) -> WhatsAppStatusBatch {
        let mut tracker = self.status_tracker.lock_or_recover();
        status_callbacks::validate_status_batch(
            body,
            self.config.phone_number_id.as_deref(),
            Some(&mut tracker),
        )
    }

    /// Return the latest accepted delivery status recorded for `message_id`.
    pub fn recorded_delivery_status(&self, message_id: &str) -> Option<WhatsAppStatusCallback> {
        self.status_tracker.lock_or_recover().recorded(message_id)
    }

    /// Total number of contradictory or malformed status callbacks rejected by
    /// this adapter instance.
    pub fn rejected_status_callback_count(&self) -> u64 {
        self.status_tracker.lock_or_recover().rejected_count()
    }

    /// Extract quoted, forwarded, or channel context from an inbound WhatsApp
    /// message payload and classify its trust against `allow_from` and
    /// `group_allow_from`.
    pub fn extract_quoted_context(
        &self,
        data: &serde_json::Value,
    ) -> Option<WhatsAppQuotedContext> {
        context_trust::extract_quoted_context(&self.config, data)
    }

    /// Format a prompt-safe quoted/channel context block for an inbound
    /// WhatsApp message, explicitly tagging unverified/untrusted context.
    pub fn format_inbound_context(&self, data: &serde_json::Value) -> Option<String> {
        self.extract_quoted_context(data)
            .map(|context| context.format_tag())
    }

    /// Annotate inbound message text with trusted or explicitly fenced
    /// unverified quoted/channel context when present.
    pub fn annotate_inbound_text(&self, text: &str, data: &serde_json::Value) -> String {
        match self.extract_quoted_context(data) {
            Some(context) => context_trust::format_annotated_text(text, &context),
            None => text.to_string(),
        }
    }

    /// Mark a message as read via the WhatsApp Cloud API.
    pub async fn mark_as_read(&self, message_id: &str) -> Result<(), GatewayError> {
        let phone_id = self
            .config
            .phone_number_id
            .as_deref()
            .ok_or_else(|| GatewayError::SendFailed("phone_number_id not configured".into()))?;

        let url = self.phone_endpoint(phone_id, "messages");
        let body = serde_json::json!({
            "messaging_product": "whatsapp",
            "status": "read",
            "message_id": message_id
        });

        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                GatewayError::SendFailed(format!("WhatsApp mark_as_read failed: {}", e))
            })?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::SendFailed(format!(
                "WhatsApp mark_as_read error: {}",
                text
            )));
        }
        Ok(())
    }

    /// Send a reaction emoji to a specific message.
    pub async fn send_reaction(
        &self,
        to: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), GatewayError> {
        let phone_id = self
            .config
            .phone_number_id
            .as_deref()
            .ok_or_else(|| GatewayError::SendFailed("phone_number_id not configured".into()))?;

        let url = self.phone_endpoint(phone_id, "messages");
        let body = build_reaction_body(to, message_id, emoji);

        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                GatewayError::SendFailed(format!("WhatsApp reaction send failed: {}", e))
            })?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::SendFailed(format!(
                "WhatsApp reaction error: {}",
                text
            )));
        }
        Ok(())
    }

    /// Send a media message (image/document) via WhatsApp Cloud API.
    pub async fn send_media(
        &self,
        to: &str,
        media_type: &str,
        media_url: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        let phone_id = self
            .config
            .phone_number_id
            .as_deref()
            .ok_or_else(|| GatewayError::SendFailed("phone_number_id not configured".into()))?;

        let url = self.phone_endpoint(phone_id, "messages");
        let body = build_link_media_body(to, media_type, media_url, caption);

        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .json(&body)
            .send()
            .await
            .map_err(|e| GatewayError::SendFailed(format!("WhatsApp media send failed: {}", e)))?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::SendFailed(format!(
                "WhatsApp API error: {}",
                text
            )));
        }
        Ok(())
    }
}

fn non_empty_str(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn webhook_message_values(body: &serde_json::Value) -> Vec<&serde_json::Value> {
    let mut messages = Vec::new();
    let Some(entries) = body.get("entry").and_then(|v| v.as_array()) else {
        return messages;
    };
    for entry in entries {
        let Some(changes) = entry.get("changes").and_then(|v| v.as_array()) else {
            continue;
        };
        for change in changes {
            let Some(msgs) = change
                .get("value")
                .and_then(|v| v.get("messages"))
                .and_then(|v| v.as_array())
            else {
                continue;
            };
            messages.extend(msgs.iter());
        }
    }
    messages
}

fn parse_raw_webhook_message(msg: &serde_json::Value) -> IncomingWhatsAppMessage {
    IncomingWhatsAppMessage {
        from: msg
            .get("from")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        message_id: msg
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        text: msg
            .get("text")
            .and_then(|t| t.get("body"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        message_type: msg
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("text")
            .to_string(),
        timestamp: msg
            .get("timestamp")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}

fn build_link_media_body(
    to: &str,
    media_type: &str,
    media_url: &str,
    caption: Option<&str>,
) -> serde_json::Value {
    let mut media_obj = serde_json::json!({ "link": media_url });
    if let Some(cap) = caption.map(str::trim).filter(|s| !s.is_empty()) {
        media_obj["caption"] = serde_json::Value::String(cap.to_string());
    }

    serde_json::json!({
        "messaging_product": "whatsapp",
        "to": normalize_cloud_recipient(to),
        "type": media_type,
        media_type: media_obj
    })
}

fn build_text_body(to: &str, text: &str) -> serde_json::Value {
    serde_json::json!({
        "messaging_product": "whatsapp",
        "to": normalize_cloud_recipient(to),
        "type": "text",
        "text": { "body": text }
    })
}

fn build_reaction_body(to: &str, message_id: &str, emoji: &str) -> serde_json::Value {
    serde_json::json!({
        "messaging_product": "whatsapp",
        "to": normalize_cloud_recipient(to),
        "type": "reaction",
        "reaction": {
            "message_id": message_id,
            "emoji": emoji
        }
    })
}

fn build_uploaded_media_body(
    to: &str,
    media_type: &str,
    media_obj: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "messaging_product": "whatsapp",
        "to": normalize_cloud_recipient(to),
        "type": media_type,
        media_type: media_obj
    })
}

#[async_trait]
impl PlatformAdapter for WhatsAppAdapter {
    async fn start(&self) -> Result<(), GatewayError> {
        info!("WhatsApp adapter starting");
        self.base.mark_running();
        Ok(())
    }

    async fn stop(&self) -> Result<(), GatewayError> {
        info!("WhatsApp adapter stopping");
        self.base.mark_stopped();
        self.stop_signal.notify_one();
        Ok(())
    }

    async fn send_message(
        &self,
        chat_id: &str,
        text: &str,
        _parse_mode: Option<ParseMode>,
    ) -> Result<(), GatewayError> {
        let formatted = self.formatted_outbound_text(text);
        for chunk in Self::split_message_chunks(&formatted, MAX_WHATSAPP_MESSAGE_LENGTH) {
            self.send_text(chat_id, &chunk).await?;
        }
        Ok(())
    }

    async fn edit_message(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), GatewayError> {
        // WhatsApp does not natively support message editing
        debug!("WhatsApp does not support message editing");
        Ok(())
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_path: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        use crate::platforms::helpers::{media_category, mime_from_extension};

        let phone_id = self
            .config
            .phone_number_id
            .as_deref()
            .ok_or_else(|| GatewayError::SendFailed("phone_number_id not configured".into()))?;

        let path = std::path::Path::new(file_path);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let mime = mime_from_extension(ext);
        let file_bytes = tokio::fs::read(file_path)
            .await
            .map_err(|e| GatewayError::SendFailed(format!("Failed to read file: {e}")))?;
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");

        // Step 1: Upload media to WhatsApp Cloud API
        let upload_url = self.phone_endpoint(phone_id, "media");
        let part = reqwest::multipart::Part::bytes(file_bytes)
            .file_name(file_name.to_string())
            .mime_str(mime)
            .expect("static MIME type is valid");
        let form = reqwest::multipart::Form::new()
            .text("messaging_product", "whatsapp")
            .part("file", part);

        let resp = self
            .client
            .post(&upload_url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .multipart(form)
            .send()
            .await
            .map_err(|e| GatewayError::SendFailed(format!("WhatsApp media upload failed: {e}")))?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::SendFailed(format!(
                "WhatsApp media upload error: {text}"
            )));
        }

        let result: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| GatewayError::SendFailed(format!("WhatsApp upload parse failed: {e}")))?;
        let media_id = result.get("id").and_then(|v| v.as_str()).unwrap_or("");

        // Step 2: Send message with uploaded media ID
        let media_type = match media_category(ext) {
            "image" => "image",
            "video" => "video",
            "audio" => "audio",
            _ => "document",
        };

        let send_url = self.phone_endpoint(phone_id, "messages");
        let mut media_obj = serde_json::json!({ "id": media_id });
        if let Some(cap) = caption {
            media_obj["caption"] = serde_json::Value::String(cap.to_string());
        }
        if media_type == "document" {
            media_obj["filename"] = serde_json::Value::String(file_name.to_string());
        }

        let body = build_uploaded_media_body(chat_id, media_type, media_obj);

        let resp = self
            .client
            .post(&send_url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .json(&body)
            .send()
            .await
            .map_err(|e| GatewayError::SendFailed(format!("WhatsApp media send failed: {e}")))?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::SendFailed(format!(
                "WhatsApp media send error: {text}"
            )));
        }
        Ok(())
    }

    async fn send_image_url(
        &self,
        chat_id: &str,
        image_url: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        self.send_media(chat_id, "image", image_url, caption).await
    }

    fn is_running(&self) -> bool {
        self.base.is_running()
    }

    fn splits_long_messages(&self) -> bool {
        true
    }

    fn platform_name(&self) -> &str {
        "whatsapp"
    }
}

fn format_non_code_markdown(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut inline_code = false;
    for (idx, segment) in content.split('`').enumerate() {
        if idx > 0 {
            out.push('`');
            inline_code = !inline_code;
        }
        if inline_code {
            out.push_str(segment);
        } else {
            out.push_str(&format_markdown_segment(segment));
        }
    }
    out
}

fn format_markdown_segment(segment: &str) -> String {
    let header = Regex::new(r"(?m)^(#{1,6})\s+(.+)$").expect("valid header regex");
    let links = Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").expect("valid link regex");
    let bold_star = Regex::new(r"\*\*([^*\n][^*]*?)\*\*").expect("valid bold regex");
    let bold_under = Regex::new(r"__([^_\n][^_]*?)__").expect("valid bold regex");
    let strike = Regex::new(r"~~([^~\n][^~]*?)~~").expect("valid strike regex");

    let segment = header.replace_all(segment, "*$2*");
    let segment = links.replace_all(&segment, "$1 ($2)");
    let segment = bold_star.replace_all(&segment, "*$1*");
    let segment = bold_under.replace_all(&segment, "*$1*");
    strike.replace_all(&segment, "~$1~").into_owned()
}

fn string_array(value: Option<&serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn normalize_whatsapp_id(value: &str) -> String {
    value
        .trim()
        .trim_start_matches('+')
        .trim_end_matches("@s.whatsapp.net")
        .trim_end_matches("@lid")
        .to_ascii_lowercase()
}

fn normalize_cloud_recipient(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower == "status@broadcast" || lower.ends_with("@g.us") || lower.ends_with("@newsletter") {
        return trimmed.to_string();
    }

    if lower.ends_with("@s.whatsapp.net") || lower.ends_with("@lid") {
        let local = trimmed
            .split('@')
            .next()
            .unwrap_or(trimmed)
            .split(':')
            .next()
            .unwrap_or(trimmed);
        let digits = digits_only(local);
        return if digits.is_empty() {
            local.trim_start_matches('+').to_string()
        } else {
            digits
        };
    }

    if trimmed.contains('@') {
        return trimmed.to_string();
    }

    let phone_like = trimmed
        .chars()
        .all(|ch| ch.is_ascii_digit() || matches!(ch, '+' | ' ' | '-' | '(' | ')' | '.'));
    if phone_like {
        let digits = digits_only(trimmed);
        if !digits.is_empty() {
            return digits;
        }
    }

    trimmed.to_string()
}

fn digits_only(value: &str) -> String {
    value.chars().filter(|ch| ch.is_ascii_digit()).collect()
}

fn contains_normalized_whatsapp_id(list: &[String], candidate: &str) -> bool {
    let candidate = normalize_whatsapp_id(candidate);
    list.iter()
        .map(|entry| normalize_whatsapp_id(entry))
        .any(|entry| entry == candidate)
}

#[cfg(test)]
mod tests {
    mod cloud_contract;
    mod trust_contract;

    use super::*;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn config() -> WhatsAppConfig {
        WhatsAppConfig {
            token: "token".to_string(),
            phone_number_id: Some("phone-1".to_string()),
            business_account_id: None,
            api_base_url: None,
            verify_token: None,
            reply_prefix: None,
            require_mention: false,
            mention_patterns: Vec::new(),
            free_response_chats: Vec::new(),
            dm_policy: "open".to_string(),
            allow_from: Vec::new(),
            group_policy: "open".to_string(),
            group_allow_from: Vec::new(),
            proxy: AdapterProxyConfig::default(),
        }
    }

    #[test]
    fn build_link_media_body_with_caption() {
        let body = build_link_media_body(
            "+1 (555) 123-4567",
            "image",
            "https://example.com/preview.png",
            Some("Status update"),
        );

        assert_eq!(body["messaging_product"], "whatsapp");
        assert_eq!(body["to"], "15551234567");
        assert_eq!(body["type"], "image");
        assert_eq!(body["image"]["link"], "https://example.com/preview.png");
        assert_eq!(body["image"]["caption"], "Status update");
    }

    #[test]
    fn build_link_media_body_omits_blank_caption() {
        let body = build_link_media_body(
            "15551234567",
            "image",
            "https://example.com/preview.png",
            Some("   "),
        );

        assert_eq!(body["type"], "image");
        assert_eq!(body["image"]["link"], "https://example.com/preview.png");
        assert!(body["image"]["caption"].is_null());
    }

    #[test]
    fn outbound_payload_builders_normalize_cloud_recipients() {
        let text = build_text_body("+1 555 123 4567", "hello");
        assert_eq!(text["to"], "15551234567");
        assert_eq!(text["text"]["body"], "hello");

        let reaction = build_reaction_body("15551234567:7@s.whatsapp.net", "wamid.1", "👍");
        assert_eq!(reaction["to"], "15551234567");
        assert_eq!(reaction["reaction"]["message_id"], "wamid.1");

        let uploaded = build_uploaded_media_body(
            "+1 (555) 123-4567",
            "document",
            serde_json::json!({"id": "media-1"}),
        );
        assert_eq!(uploaded["to"], "15551234567");
        assert_eq!(uploaded["document"]["id"], "media-1");
    }

    #[test]
    fn normalize_cloud_recipient_accepts_phone_like_values() {
        assert_eq!(
            normalize_cloud_recipient(" +1 (555) 123-4567 "),
            "15551234567"
        );
        assert_eq!(normalize_cloud_recipient("1555.123.4567"), "15551234567");
    }

    #[test]
    fn normalize_cloud_recipient_converts_user_jids_to_cloud_phone() {
        assert_eq!(
            normalize_cloud_recipient("15551234567:11@s.whatsapp.net"),
            "15551234567"
        );
        assert_eq!(
            normalize_cloud_recipient("+15551234567@s.whatsapp.net"),
            "15551234567"
        );
    }

    #[test]
    fn normalize_cloud_recipient_preserves_non_cloud_group_targets() {
        assert_eq!(
            normalize_cloud_recipient("120363001234567890@g.us"),
            "120363001234567890@g.us"
        );
        assert_eq!(
            normalize_cloud_recipient("status@broadcast"),
            "status@broadcast"
        );
    }

    #[test]
    fn format_message_converts_markdown_without_touching_code() {
        let text =
            "## Title\nbefore **bold** and ~~gone~~ [docs](https://example.com) `**raw**`\n```python\n**raw**\n```";
        let formatted = WhatsAppAdapter::format_message(text);

        assert!(formatted.starts_with("*Title*"));
        assert!(formatted.contains("*bold*"));
        assert!(formatted.contains("~gone~"));
        assert!(formatted.contains("docs (https://example.com)"));
        assert!(formatted.contains("`**raw**`"));
        assert!(formatted.contains("```python\n**raw**\n```"));
    }

    #[test]
    fn formatted_outbound_text_applies_reply_prefix() {
        let cfg = WhatsAppConfig {
            reply_prefix: Some("Hermes Bot".to_string()),
            ..config()
        };
        let adapter = WhatsAppAdapter::new(cfg).expect("adapter");

        assert_eq!(
            adapter.formatted_outbound_text("**hello**"),
            "Hermes Bot\n*hello*"
        );
    }

    #[test]
    fn split_message_chunks_respects_char_boundary_limit() {
        let chunks = WhatsAppAdapter::split_message_chunks("ååååå", 2);
        assert_eq!(chunks, vec!["åå", "åå", "å"]);
    }

    #[test]
    fn should_process_message_applies_dm_and_group_policies() {
        let adapter = WhatsAppAdapter::new(WhatsAppConfig {
            require_mention: true,
            dm_policy: "allowlist".to_string(),
            allow_from: vec!["6281234567890".to_string()],
            group_policy: "allowlist".to_string(),
            group_allow_from: vec!["120363001234567890@g.us".to_string()],
            mention_patterns: vec![r"^\s*chompy\b".to_string()],
            ..config()
        })
        .expect("adapter");

        assert!(adapter.should_process_message(&serde_json::json!({
            "isGroup": false,
            "senderId": "6281234567890@s.whatsapp.net",
            "body": "hello"
        })));
        assert!(!adapter.should_process_message(&serde_json::json!({
            "isGroup": false,
            "senderId": "6289999999999@s.whatsapp.net",
            "body": "hello"
        })));
        assert!(adapter.should_process_message(&serde_json::json!({
            "isGroup": true,
            "chatId": "120363001234567890@g.us",
            "body": "chompy status",
            "mentionedIds": [],
            "botIds": ["15551230000@s.whatsapp.net"]
        })));
        assert!(!adapter.should_process_message(&serde_json::json!({
            "isGroup": true,
            "chatId": "999999@g.us",
            "body": "chompy status",
            "mentionedIds": [],
            "botIds": ["15551230000@s.whatsapp.net"]
        })));
    }

    #[test]
    fn clean_bot_mention_text_removes_configured_bot_phone() {
        let adapter = WhatsAppAdapter::new(config()).expect("adapter");
        let cleaned = adapter.clean_bot_mention_text(
            "@15551230000 what is the weather?",
            &serde_json::json!({"botIds": ["15551230000@s.whatsapp.net"]}),
        );
        assert_eq!(cleaned, "what is the weather?");
    }

    #[tokio::test]
    async fn send_file_uploads_then_sends_native_image_payload() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/phone-1/media"))
            .and(header("authorization", "Bearer token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "media-123"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/phone-1/messages"))
            .and(header("authorization", "Bearer token"))
            .and(body_json(serde_json::json!({
                "messaging_product": "whatsapp",
                "to": "15551234567",
                "type": "image",
                "image": {
                    "id": "media-123",
                    "caption": "native caption"
                }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "messages": [{"id": "wamid.1"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let image_path = dir.path().join("photo.png");
        tokio::fs::write(&image_path, b"fake-png")
            .await
            .expect("write image");
        let adapter = WhatsAppAdapter::new(WhatsAppConfig {
            api_base_url: Some(server.uri()),
            ..config()
        })
        .expect("adapter");

        adapter
            .send_file(
                "+1 (555) 123-4567",
                image_path.to_str().expect("utf8 path"),
                Some("native caption"),
            )
            .await
            .expect("send native image");
        server.verify().await;
    }

    #[test]
    fn whatsapp_policy_mention_format_and_recipient_edge_cases() {
        // default_whatsapp_open_policy via serde default
        let deserialized: WhatsAppConfig =
            serde_json::from_value(serde_json::json!({ "token": "tok" })).expect("cfg");
        assert_eq!(deserialized.dm_policy, "open");
        assert_eq!(deserialized.group_policy, "open");

        assert_eq!(WhatsAppAdapter::format_message(""), "");
        assert!(WhatsAppAdapter::split_message_chunks("", 10).is_empty());

        let open_adapter = WhatsAppAdapter::new(deserialized).expect("open adapter");
        assert!(open_adapter.should_process_message(&serde_json::json!({
            "senderId": "15551234567",
            "isGroup": false,
            "body": "hi"
        })));
        assert!(open_adapter.should_process_message(&serde_json::json!({
            "chatId": "123@g.us",
            "isGroup": true,
            "body": "hi"
        })));

        let mut mention_cfg = config();
        mention_cfg.group_policy = "open".into();
        mention_cfg.require_mention = true;
        let mention_adapter = WhatsAppAdapter::new(mention_cfg).expect("mention adapter");
        assert!(mention_adapter.should_process_message(&serde_json::json!({
            "chatId": "123@g.us",
            "body": "/status"
        })));
        assert!(mention_adapter.should_process_message(&serde_json::json!({
            "chatId": "123@g.us",
            "body": "hey",
            "mentionedIds": ["bot@s.whatsapp.net"],
            "botIds": ["bot@s.whatsapp.net"]
        })));
        assert!(mention_adapter.should_process_message(&serde_json::json!({
            "chatId": "123@g.us",
            "body": "hey",
            "quoted_participant": "bot@s.whatsapp.net",
            "bot_ids": "bot@s.whatsapp.net"
        })));
        assert!(!mention_adapter.should_process_message(&serde_json::json!({
            "chatId": "123@g.us",
            "body": "hey",
            "botIds": ["bot@s.whatsapp.net"]
        })));

        assert_eq!(string_array(Some(&serde_json::json!("one"))), vec!["one"]);
        assert!(string_array(None).is_empty());
        assert_eq!(normalize_cloud_recipient("   "), "");
        assert_eq!(normalize_cloud_recipient("abc@lid"), "abc");
        assert_eq!(
            normalize_cloud_recipient("user@example.com"),
            "user@example.com"
        );
        assert_eq!(normalize_cloud_recipient("---"), "---");
        assert_eq!(normalize_cloud_recipient("not-a-phone"), "not-a-phone");
    }

    #[tokio::test]
    async fn whatsapp_transport_and_send_file_error_branches() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // send_file without phone_number_id
        let no_phone = WhatsAppAdapter::new(WhatsAppConfig {
            phone_number_id: None,
            ..config()
        })
        .expect("no_phone");
        assert!(no_phone
            .send_file("15551234567", "/x.txt", None)
            .await
            .is_err());

        // send_file missing file
        let server = MockServer::start().await;
        let adapter = WhatsAppAdapter::new(WhatsAppConfig {
            api_base_url: Some(server.uri()),
            ..config()
        })
        .expect("adapter");
        assert!(adapter
            .send_file("15551234567", "/nonexistent/wa.txt", None)
            .await
            .is_err());

        // send_file invalid JSON on upload
        Mock::given(method("POST"))
            .and(path("/phone-1/media"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let tmp = tempfile::Builder::new()
            .suffix(".txt")
            .tempfile()
            .expect("tmp");
        std::fs::write(tmp.path(), b"hello").expect("write");
        assert!(adapter
            .send_file("15551234567", tmp.path().to_str().unwrap(), None)
            .await
            .is_err());

        // transport errors: mark_as_read, send_reaction, send_file upload (closed port)
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let closed_adapter = WhatsAppAdapter::new(WhatsAppConfig {
            api_base_url: Some(format!("http://{closed_addr}")),
            ..config()
        })
        .expect("closed");
        assert!(closed_adapter.mark_as_read("m1").await.is_err());
        assert!(closed_adapter
            .send_reaction("1555", "m1", "👍")
            .await
            .is_err());
        assert!(closed_adapter
            .send_file("15551234567", tmp.path().to_str().unwrap(), None)
            .await
            .is_err());

        // transport error on send_file step 2 (/messages)
        let drop_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let drop_addr = drop_listener.local_addr().unwrap();
        let mut srv = tokio::spawn(async move {
            let accept_timeout = std::time::Duration::from_secs(5);
            let (mut s1, _) = tokio::time::timeout(accept_timeout, drop_listener.accept())
                .await
                .expect("accept upload timed out")
                .expect("accept upload");
            let mut buf = [0u8; 4096];
            let _ = s1.read(&mut buf).await;
            let body = r#"{"id":"m1"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s1.write_all(resp.as_bytes()).await;
            drop(s1);
            let (s2, _) = tokio::time::timeout(accept_timeout, drop_listener.accept())
                .await
                .expect("accept send timed out")
                .expect("accept send");
            drop(s2);
        });
        let drop_adapter = WhatsAppAdapter::new(WhatsAppConfig {
            api_base_url: Some(format!("http://{drop_addr}")),
            ..config()
        })
        .expect("drop");
        assert!(drop_adapter
            .send_file("15551234567", tmp.path().to_str().unwrap(), None)
            .await
            .is_err());
        let res = tokio::time::timeout(std::time::Duration::from_secs(5), &mut srv).await;
        srv.abort();
        res.expect("drop server task timed out")
            .expect("drop server task failed");
    }
}
