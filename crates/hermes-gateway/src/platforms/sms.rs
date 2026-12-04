//! SMS gateway adapter (Twilio API).

use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tracing::{debug, info};

use hermes_core::errors::GatewayError;
use hermes_core::traits::{ParseMode, PlatformAdapter};

use crate::adapter::{AdapterProxyConfig, BasePlatformAdapter};

const TWILIO_API_BASE: &str = "https://api.twilio.com/2010-04-01";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsConfig {
    pub provider: String,
    pub account_sid: String,
    pub auth_token: String,
    pub from_number: String,
    #[serde(default)]
    pub proxy: AdapterProxyConfig,
}

pub struct SmsAdapter {
    base: BasePlatformAdapter,
    config: SmsConfig,
    client: Client,
    messages_url: String,
    stop_signal: Arc<Notify>,
}

impl SmsAdapter {
    pub fn new(config: SmsConfig) -> Result<Self, GatewayError> {
        let base = BasePlatformAdapter::new(&config.account_sid).with_proxy(config.proxy.clone());
        base.validate_token()?;
        let client = base.build_client()?;
        let messages_url = format!(
            "{TWILIO_API_BASE}/Accounts/{}/Messages.json",
            urlencoding::encode(&config.account_sid)
        );
        Ok(Self {
            base,
            config,
            client,
            messages_url,
            stop_signal: Arc::new(Notify::new()),
        })
    }

    pub fn config(&self) -> &SmsConfig {
        &self.config
    }

    /// Send an SMS via Twilio API.
    pub async fn send_sms(&self, to: &str, body: &str) -> Result<(), GatewayError> {
        let params = [
            ("To", to),
            ("From", &self.config.from_number),
            ("Body", body),
        ];

        let resp = self
            .client
            .post(&self.messages_url)
            .basic_auth(&self.config.account_sid, Some(&self.config.auth_token))
            .form(&params)
            .send()
            .await
            .map_err(|e| request_error("Twilio send failed", e))?;

        if !resp.status().is_success() {
            return Err(twilio_rejection(resp, "Twilio API error").await);
        }
        Ok(())
    }
}

/// Map a request that produced no reply. Only a connect-phase failure is
/// `ConnectionFailed`, because then nothing reached Twilio. After the request
/// may have been read the message may be sent already, and an SMS is paid and
/// cannot be recalled, so it is `SendFailed`. The URL carries the account SID
/// and is left out of the text, which the gateway sends to the chat.
fn request_error(label: &str, e: reqwest::Error) -> GatewayError {
    let connect = e.is_connect();
    let text = format!("{label}: {}", e.without_url());
    if connect {
        GatewayError::ConnectionFailed(text)
    } else {
        GatewayError::SendFailed(text)
    }
}

/// Map a Twilio rejection so `send_error_kind` sees rate limits and the status.
async fn twilio_rejection(resp: reqwest::Response, label: &str) -> GatewayError {
    let status = resp.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after = resp.headers().get(reqwest::header::RETRY_AFTER);
        let retry_after_secs = retry_after.and_then(|v| v.to_str().ok()?.parse().ok());
        return GatewayError::RateLimited { retry_after_secs };
    }
    let text = resp.text().await.unwrap_or_default();
    GatewayError::SendFailed(format!("{label}: HTTP {status}: {text}"))
}

#[async_trait]
impl PlatformAdapter for SmsAdapter {
    async fn start(&self) -> Result<(), GatewayError> {
        info!(
            "SMS adapter starting (provider: {}, from: {})",
            self.config.provider, self.config.from_number
        );
        self.base.mark_running();
        Ok(())
    }

    async fn stop(&self) -> Result<(), GatewayError> {
        info!("SMS adapter stopping");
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
        self.send_sms(chat_id, text).await
    }

    async fn edit_message(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), GatewayError> {
        debug!("SMS does not support message editing");
        Ok(())
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_path: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        // Twilio MMS: send a message with MediaUrl pointing to a publicly accessible URL.
        // If file_path is a local file, we need to host it or base64-encode it.
        // For URLs, we can use them directly via the MediaUrl parameter.
        let body_text = caption.unwrap_or("");

        if file_path.starts_with("http://") || file_path.starts_with("https://") {
            // Direct URL - Twilio can fetch it
            let params = [
                ("To", chat_id),
                ("From", &self.config.from_number),
                ("Body", body_text),
                ("MediaUrl", file_path),
            ];

            let resp = self
                .client
                .post(&self.messages_url)
                .basic_auth(&self.config.account_sid, Some(&self.config.auth_token))
                .form(&params)
                .send()
                .await
                .map_err(|e| request_error("Twilio MMS send failed", e))?;

            if !resp.status().is_success() {
                return Err(twilio_rejection(resp, "Twilio MMS error").await);
            }
        } else {
            // Local file: send as text with file info since Twilio requires a public URL
            let file_name = std::path::Path::new(file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file");
            let msg = format!("[Attachment: {}] {}", file_name, body_text);
            self.send_sms(chat_id, &msg).await?;
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.base.is_running()
    }
    fn platform_name(&self) -> &str {
        "sms"
    }
}

#[cfg(test)]
#[path = "sms_tests.rs"]
mod tests;
