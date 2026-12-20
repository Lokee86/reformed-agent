//! Real clarify backend: returns JSON signal for the agent loop to ask the user.

use async_trait::async_trait;
use serde_json::json;

use crate::tools::clarify::ClarifyBackend;
use hermes_core::ToolError;

/// Clarify backend that returns a JSON signal for the CLI/gateway layer
/// to present the question to the user. The actual UI interaction is
/// handled by the caller.
pub struct SignalClarifyBackend;

impl SignalClarifyBackend {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SignalClarifyBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ClarifyBackend for SignalClarifyBackend {
    async fn ask(&self, question: &str, choices: Option<&[String]>) -> Result<String, ToolError> {
        // Return a structured JSON response that signals the agent loop
        // to pause and ask the user for input.
        let result = json!({
            "type": "clarify_request",
            "question": question,
            "choices": choices.unwrap_or(&[]),
            "awaiting_response": true,
        });
        Ok(result.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[tokio::test]
    #[allow(clippy::default_constructed_unit_structs)]
    async fn signal_clarify_backend_returns_structured_payload() {
        let backend = SignalClarifyBackend::default();
        let choices = vec!["yes".to_string(), "no".to_string()];
        let with_choices: Value =
            serde_json::from_str(&backend.ask("Proceed?", Some(&choices)).await.unwrap()).unwrap();
        assert_eq!(with_choices["type"], "clarify_request");
        assert_eq!(with_choices["question"], "Proceed?");
        assert_eq!(with_choices["choices"], json!(["yes", "no"]));
        assert_eq!(with_choices["awaiting_response"], true);

        let without_choices: Value =
            serde_json::from_str(&backend.ask("Why?", None).await.unwrap()).unwrap();
        assert_eq!(without_choices["choices"], json!([]));
    }
}
