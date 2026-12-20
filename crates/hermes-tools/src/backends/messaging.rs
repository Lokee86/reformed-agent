//! Real messaging backend: delegates to hermes-gateway for cross-platform sending.

use async_trait::async_trait;
use serde_json::json;

use crate::tools::messaging::MessagingBackend;
use hermes_core::ToolError;

/// Messaging backend that signals the gateway for cross-platform message sending.
/// The actual sending is handled by the hermes-gateway crate's platform adapters.
pub struct SignalMessagingBackend;

impl SignalMessagingBackend {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SignalMessagingBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MessagingBackend for SignalMessagingBackend {
    async fn send(
        &self,
        platform: &str,
        recipient: &str,
        message: &str,
        thread_id: Option<&str>,
    ) -> Result<String, ToolError> {
        let mut response = json!({
            "type": "messaging_request",
            "platform": platform,
            "recipient": recipient,
            "message": message,
            "status": "pending",
        });
        if let Some(thread_id) = thread_id {
            response["thread_id"] = json!(thread_id);
        }
        Ok(response.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[tokio::test]
    #[allow(clippy::default_constructed_unit_structs)]
    async fn signal_messaging_backend_returns_pending_payload() {
        let backend = SignalMessagingBackend::default();
        let with_thread: Value = serde_json::from_str(
            &backend
                .send("slack", "#general", "hello", Some("t-1"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(with_thread["type"], "messaging_request");
        assert_eq!(with_thread["platform"], "slack");
        assert_eq!(with_thread["recipient"], "#general");
        assert_eq!(with_thread["message"], "hello");
        assert_eq!(with_thread["thread_id"], "t-1");
        assert_eq!(with_thread["status"], "pending");

        let without_thread: Value =
            serde_json::from_str(&backend.send("telegram", "@user", "hi", None).await.unwrap())
                .unwrap();
        assert!(without_thread.get("thread_id").is_none());
    }
}
