//! Delegation tool: spawn sub-agents with isolated contexts

use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::{json, Value};

use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};

use std::sync::Arc;

// ---------------------------------------------------------------------------
// DelegationBackend trait
// ---------------------------------------------------------------------------

/// Backend for task delegation operations.
#[async_trait]
pub trait DelegationBackend: Send + Sync {
    /// Delegate a task to a sub-agent.
    // One argument per field of the `delegate_task` tool schema; a request struct would be
    // a redesign of the backend contract, not a lint fix.
    #[allow(clippy::too_many_arguments)]
    async fn delegate(
        &self,
        task: &str,
        context: Option<&str>,
        toolset: Option<&str>,
        model: Option<&str>,
        child_depth: Option<u32>,
        max_depth: Option<u32>,
        parent_budget_remaining_usd: Option<f64>,
        background: Option<bool>,
    ) -> Result<String, ToolError>;
}

// ---------------------------------------------------------------------------
// DelegateTaskHandler
// ---------------------------------------------------------------------------

/// Tool for delegating tasks to sub-agents.
pub struct DelegateTaskHandler {
    backend: Arc<dyn DelegationBackend>,
}

impl DelegateTaskHandler {
    pub fn new(backend: Arc<dyn DelegationBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for DelegateTaskHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let task = params
            .get("task")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'task' parameter".into()))?;

        let context = params.get("context").and_then(|v| v.as_str());
        let toolset = params.get("toolset").and_then(|v| v.as_str());
        let model = params.get("model").and_then(|v| v.as_str());
        let child_depth = params
            .get("child_depth")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let max_depth = params
            .get("max_depth")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let parent_budget_remaining_usd = params
            .get("parent_budget_remaining_usd")
            .and_then(|v| v.as_f64());
        let background = params.get("background").and_then(|v| v.as_bool());

        self.backend
            .delegate(
                task,
                context,
                toolset,
                model,
                child_depth,
                max_depth,
                parent_budget_remaining_usd,
                background,
            )
            .await
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "task".into(),
            json!({
                "type": "string",
                "description": "The task description for the sub-agent"
            }),
        );
        props.insert(
            "context".into(),
            json!({
                "type": "string",
                "description": "Additional context or instructions for the sub-agent"
            }),
        );
        props.insert(
            "model".into(),
            json!({
                "type": "string",
                "description": "Model to use for the sub-agent (default: same as parent)"
            }),
        );
        props.insert(
            "child_depth".into(),
            json!({
                "type": "integer",
                "description": "Current child-agent depth (injected by orchestration layer)"
            }),
        );
        props.insert(
            "max_depth".into(),
            json!({
                "type": "integer",
                "description": "Maximum delegation depth allowed for this request"
            }),
        );
        props.insert(
            "parent_budget_remaining_usd".into(),
            json!({
                "type": "number",
                "description": "Remaining parent budget in USD to propagate to child orchestration"
            }),
        );
        props.insert(
            "background".into(),
            json!({
                "type": "boolean",
                "description": "Run the delegated sub-agent asynchronously and return a handle immediately (default: false)"
            }),
        );

        tool_schema(
            "delegate_task",
            "Delegate a task to a sub-agent with an isolated context. Sub-agents inherit the current session's enabled parent tools.",
            JsonSchema::object(props, vec!["task".into()]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SignalDelegationBackend;

    #[tokio::test]
    async fn test_delegate_task_schema() {
        let handler = DelegateTaskHandler::new(Arc::new(SignalDelegationBackend::default()));
        assert_eq!(handler.schema().name, "delegate_task");
        let rendered = serde_json::to_string(&handler.schema()).expect("schema json");
        assert!(rendered.contains("inherit"));
        assert!(rendered.contains("current session"));
        assert!(rendered.contains("enabled parent tools"));
        assert!(!rendered.contains("\"toolset\""));
        assert!(rendered.contains("background"));
    }

    #[tokio::test]
    async fn test_delegate_task_serializes_a_background_request() {
        let backend = SignalDelegationBackend::new().with_parent_budget(1.25);
        let handler = DelegateTaskHandler::new(Arc::new(backend));
        let result = handler
            .execute(json!({
                "task": "Summarise the example inventory",
                "context": "Use the fixture list",
                "model": "fixture-model",
                "background": true,
            }))
            .await
            .unwrap();
        let request: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(request["type"], "delegation_request");
        assert_eq!(request["task"], "Summarise the example inventory");
        assert_eq!(request["context"], "Use the fixture list");
        assert_eq!(request["model"], "fixture-model");
        assert_eq!(request["background"], true);
        assert_eq!(request["status"], "background_pending");
        assert_eq!(request["child_depth"], 1);
        assert_eq!(request["max_depth"], 4);
        assert_eq!(request["parent_budget_remaining_usd"], 1.25);
    }

    #[tokio::test]
    async fn test_delegate_task_requires_a_task() {
        let handler = DelegateTaskHandler::new(Arc::new(SignalDelegationBackend::default()));
        let result = handler.execute(json!({"model": "fixture-model"})).await;
        assert!(matches!(
            result,
            Err(ToolError::InvalidParams(message)) if message == "Missing 'task' parameter"
        ));
    }

    #[tokio::test]
    async fn test_delegate_task_forwards_optional_numeric_and_toolset_fields() {
        let handler = DelegateTaskHandler::new(Arc::new(SignalDelegationBackend::default()));
        let result = handler
            .execute(json!({
                "task": "Check depth",
                "toolset": "core",
                "child_depth": 2,
                "max_depth": 5,
                "parent_budget_remaining_usd": 0.75,
            }))
            .await
            .unwrap();
        let request: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(request["child_depth"], 2);
        assert_eq!(request["max_depth"], 5);
        assert_eq!(request["parent_budget_remaining_usd"], 0.75);
    }
}
