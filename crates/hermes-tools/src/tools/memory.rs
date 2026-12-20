//! Memory tool: add, replace, remove operations on persistent memory

use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::backends::memory_store::{MemoryContext, MemoryScope, MemorySelector};
use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};

use std::sync::Arc;

// ---------------------------------------------------------------------------
// MemoryBackend trait (extends MemoryProvider for memory-specific ops)
// ---------------------------------------------------------------------------

/// Backend for persistent memory operations (MEMORY.md and USER.md).
#[async_trait]
pub trait MemoryBackend: Send + Sync {
    /// Add a memory entry.
    async fn add(&self, target: &str, content: &str) -> Result<String, ToolError>;
    /// Replace a memory entry.
    async fn replace(
        &self,
        target: &str,
        old_text: &str,
        new_content: &str,
    ) -> Result<String, ToolError>;
    /// Remove a memory entry.
    async fn remove(&self, target: &str, old_text: &str) -> Result<String, ToolError>;

    /// Scoped `add` with runtime-generated provenance. Defaults to legacy personal `add`.
    async fn add_scoped(
        &self,
        scope: MemoryScope,
        target: &str,
        content: &str,
        _ctx: Option<&MemoryContext>,
    ) -> Result<String, ToolError> {
        if scope == MemoryScope::Project {
            return Err(ToolError::ExecutionFailed(
                "Project-scoped memory is not supported by this backend".into(),
            ));
        }
        self.add(target, content).await
    }

    /// Scoped `replace` with optional `memory_id`, `expected_revision` and runtime provenance.
    async fn replace_scoped(
        &self,
        scope: MemoryScope,
        target: &str,
        selector: &MemorySelector<'_>,
        new_content: &str,
        _ctx: Option<&MemoryContext>,
    ) -> Result<String, ToolError> {
        if scope == MemoryScope::Project {
            return Err(ToolError::ExecutionFailed(
                "Project-scoped memory is not supported by this backend".into(),
            ));
        }
        let old_text = selector
            .old_text
            .ok_or_else(|| ToolError::InvalidParams("Missing 'old_text' parameter".into()))?;
        self.replace(target, old_text, new_content).await
    }

    /// Scoped `remove` with optional `memory_id` and `expected_revision`.
    async fn remove_scoped(
        &self,
        scope: MemoryScope,
        target: &str,
        selector: &MemorySelector<'_>,
    ) -> Result<String, ToolError> {
        if scope == MemoryScope::Project {
            return Err(ToolError::ExecutionFailed(
                "Project-scoped memory is not supported by this backend".into(),
            ));
        }
        let old_text = selector
            .old_text
            .ok_or_else(|| ToolError::InvalidParams("Missing 'old_text' parameter".into()))?;
        self.remove(target, old_text).await
    }

    /// Returns safe provenance metadata for `memory_id` without exposing content or raw excerpts.
    async fn trace(
        &self,
        _scope: MemoryScope,
        _target: &str,
        _memory_id: &str,
    ) -> Result<String, ToolError> {
        Err(ToolError::ExecutionFailed(
            "Memory provenance trace is not supported by this backend".into(),
        ))
    }
}

/// Trusted runtime context provider injected by the agent loop (never supplied by the model).
pub type MemoryContextProvider = Arc<dyn Fn() -> Option<MemoryContext> + Send + Sync>;

// ---------------------------------------------------------------------------
// MemoryHandler
// ---------------------------------------------------------------------------

/// Tool for managing persistent memory (MEMORY.md and USER.md).
pub struct MemoryHandler {
    backend: Arc<dyn MemoryBackend>,
    context_provider: Option<MemoryContextProvider>,
}

impl MemoryHandler {
    pub fn new(backend: Arc<dyn MemoryBackend>) -> Self {
        Self {
            backend,
            context_provider: None,
        }
    }

    /// Attaches a trusted runtime provenance context provider.
    pub fn with_context_provider(
        backend: Arc<dyn MemoryBackend>,
        provider: MemoryContextProvider,
    ) -> Self {
        Self {
            backend,
            context_provider: Some(provider),
        }
    }

    fn runtime_context(&self) -> Option<MemoryContext> {
        self.context_provider.as_ref().and_then(|f| f())
    }
}

#[async_trait]
impl ToolHandler for MemoryHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".into()))?;
        let scope_raw = match params.get("scope") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return Err(ToolError::InvalidParams(
                    "Invalid 'scope' parameter. Use 'personal' or 'project'.".into(),
                ));
            }
        };
        let scope = MemoryScope::parse(scope_raw)?;
        let has_scoped_opts = params.get("scope").is_some()
            || params.get("memory_id").is_some()
            || params.get("expected_revision").is_some()
            || self.context_provider.is_some();
        let target = match params.get("target").and_then(|v| v.as_str()) {
            Some(t) => t,
            None if action == "trace" => "memory",
            None => {
                return Err(ToolError::InvalidParams(
                    "Missing 'target' parameter".into(),
                ))
            }
        };
        if target != "memory" && target != "user" {
            return Err(ToolError::InvalidParams(
                "Invalid 'target' parameter. Use 'memory' or 'user'.".into(),
            ));
        }
        let memory_id = params.get("memory_id").and_then(|v| v.as_str());
        let expected_revision = match params.get("expected_revision") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => Some(n.as_u64().ok_or_else(|| {
                ToolError::InvalidParams("expected_revision must be a non-negative integer".into())
            })?),
            Some(_) => {
                return Err(ToolError::InvalidParams(
                    "expected_revision must be a non-negative integer".into(),
                ));
            }
        };
        // Provenance and workspace identity come exclusively from runtime_context(),
        // never from model-supplied tool parameters.
        let runtime_ctx = self.runtime_context();

        match action {
            "add" => {
                let content = params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ToolError::InvalidParams("Missing 'content' parameter".into())
                    })?;
                if has_scoped_opts {
                    self.backend
                        .add_scoped(scope, target, content, runtime_ctx.as_ref())
                        .await
                } else {
                    self.backend.add(target, content).await
                }
            }
            "replace" => {
                let old_text = params.get("old_text").and_then(|v| v.as_str());
                if old_text.is_none() && memory_id.is_none() {
                    return Err(ToolError::InvalidParams(
                        "Missing 'old_text' parameter".into(),
                    ));
                }
                let content = params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ToolError::InvalidParams("Missing 'content' parameter".into())
                    })?;
                if has_scoped_opts {
                    let selector = MemorySelector {
                        memory_id,
                        old_text,
                        expected_revision,
                    };
                    self.backend
                        .replace_scoped(scope, target, &selector, content, runtime_ctx.as_ref())
                        .await
                } else {
                    self.backend
                        .replace(target, old_text.unwrap_or_default(), content)
                        .await
                }
            }
            "remove" => {
                let old_text = params.get("old_text").and_then(|v| v.as_str());
                if old_text.is_none() && memory_id.is_none() {
                    return Err(ToolError::InvalidParams(
                        "Missing 'old_text' parameter".into(),
                    ));
                }
                if has_scoped_opts {
                    let selector = MemorySelector {
                        memory_id,
                        old_text,
                        expected_revision,
                    };
                    self.backend.remove_scoped(scope, target, &selector).await
                } else {
                    self.backend
                        .remove(target, old_text.unwrap_or_default())
                        .await
                }
            }
            "trace" => {
                let id = memory_id.ok_or_else(|| {
                    ToolError::InvalidParams("Missing 'memory_id' parameter".into())
                })?;
                self.backend.trace(scope, target, id).await
            }
            other => Err(ToolError::InvalidParams(format!(
                "Unknown action: '{}'. Use 'add', 'replace', 'remove', or 'trace'.",
                other
            ))),
        }
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "action".into(),
            json!({
                "type": "string",
                "description": "Action to perform.",
                "enum": ["add", "replace", "remove", "trace"]
            }),
        );
        props.insert(
            "target".into(),
            json!({
                "type": "string",
                "description": "Which memory store to update.",
                "enum": ["memory", "user"]
            }),
        );
        props.insert(
            "scope".into(),
            json!({
                "type": "string",
                "description": "Storage scope: 'personal' (profile-wide, default) or 'project' (bound workspace only).",
                "enum": ["personal", "project"]
            }),
        );
        props.insert(
            "memory_id".into(),
            json!({
                "type": "string",
                "description": "Stable opaque memory entry identifier (for trace, replace, or remove)."
            }),
        );
        props.insert(
            "expected_revision".into(),
            json!({
                "type": "integer",
                "description": "Optional expected entry revision for optimistic concurrency on replace or remove."
            }),
        );
        props.insert(
            "content".into(),
            json!({
                "type": "string",
                "description": "Entry content (required for add and replace)."
            }),
        );
        props.insert(
            "old_text".into(),
            json!({
                "type": "string",
                "description": "Short unique substring identifying entry to replace or remove."
            }),
        );

        tool_schema(
            "memory",
            "Save durable information to persistent memory across sessions. Use scope='personal' (default) for cross-project profile notes, scope='project' for workspace-local notes, target='user' for personal user preferences, and action='trace' to inspect entry provenance.",
            JsonSchema::object(props, vec!["action".into()]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockMemoryBackend;
    #[async_trait]
    impl MemoryBackend for MockMemoryBackend {
        async fn add(&self, target: &str, content: &str) -> Result<String, ToolError> {
            Ok(format!("Added: {} => {}", target, content))
        }
        async fn replace(
            &self,
            target: &str,
            old_text: &str,
            new_content: &str,
        ) -> Result<String, ToolError> {
            Ok(format!(
                "Replaced: {} => {} -> {}",
                target, old_text, new_content
            ))
        }
        async fn remove(&self, target: &str, old_text: &str) -> Result<String, ToolError> {
            Ok(format!("Removed: {} => {}", target, old_text))
        }
    }

    #[tokio::test]
    async fn test_memory_add() {
        let handler = MemoryHandler::new(Arc::new(MockMemoryBackend));
        let result = handler
            .execute(json!({"action": "add", "target": "memory", "content": "User prefers concise answers"}))
            .await
            .unwrap();
        assert!(result.contains("Added"));
    }

    #[tokio::test]
    async fn test_memory_replace() {
        let handler = MemoryHandler::new(Arc::new(MockMemoryBackend));
        let result = handler
            .execute(
                json!({"action":"replace","target":"user","old_text":"prefers concise","content":"Prefers concise Chinese answers"}),
            )
            .await
            .unwrap();
        assert!(result.contains("Replaced"));
    }

    #[tokio::test]
    async fn test_memory_remove_forwards_target_and_text() {
        let handler = MemoryHandler::new(Arc::new(MockMemoryBackend));
        let result = handler
            .execute(json!({"action": "remove", "target": "memory", "old_text": "fixture note"}))
            .await
            .unwrap();
        assert_eq!(result, "Removed: memory => fixture note");
    }

    #[tokio::test]
    async fn test_memory_requires_action_target_and_mutation_fields() {
        let handler = MemoryHandler::new(Arc::new(MockMemoryBackend));
        for (params, expected) in [
            (json!({}), "Missing 'action' parameter"),
            (json!({"action": "add"}), "Missing 'target' parameter"),
            (
                json!({"action": "add", "target": "memory"}),
                "Missing 'content' parameter",
            ),
            (
                json!({"action": "replace", "target": "user", "old_text": "fixture note"}),
                "Missing 'content' parameter",
            ),
            (
                json!({"action": "remove", "target": "memory"}),
                "Missing 'old_text' parameter",
            ),
        ] {
            let error = handler.execute(params).await.unwrap_err();
            assert!(
                matches!(&error, ToolError::InvalidParams(message) if message == expected),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_memory_schema() {
        let handler = MemoryHandler::new(Arc::new(MockMemoryBackend));
        assert_eq!(handler.schema().name, "memory");
    }
}
