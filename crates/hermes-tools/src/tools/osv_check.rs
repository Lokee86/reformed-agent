use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::{json, Value};

use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};

pub struct OsvCheckHandler;

#[async_trait]
impl ToolHandler for OsvCheckHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let package = params.get("package").and_then(|v| v.as_str()).unwrap_or("");
        if package.trim().is_empty() {
            return Err(ToolError::InvalidParams("Missing 'package'".into()));
        }
        Err(ToolError::ExecutionFailed(
            "OSV check unavailable. No package lookup was performed.".into(),
        ))
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert("package".into(), json!({"type":"string"}));
        props.insert("version".into(), json!({"type":"string"}));
        tool_schema(
            "osv_check",
            "Unavailable in this build. No package lookup is performed.",
            JsonSchema::object(props, vec!["package".into()]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn osv_check_never_reports_a_clean_result_without_a_lookup() {
        let handler = OsvCheckHandler;
        assert_eq!(handler.schema().name, "osv_check");
        assert!(matches!(
            handler.execute(json!({})).await,
            Err(ToolError::InvalidParams(_))
        ));
        assert!(handler.schema().description.contains("Unavailable"));
        for params in [
            json!({"package":"example"}),
            json!({"package":"example","version":"1.0"}),
        ] {
            let err = handler.execute(params).await.unwrap_err();
            assert!(
                matches!(err, ToolError::ExecutionFailed(ref message) if message.contains("unavailable"))
            );
        }
    }
}
