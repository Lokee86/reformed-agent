use std::path::Path;
use std::sync::Arc;

use hermes_core::ToolHandler;
use hermes_tools::tools::memory::MemoryBackend;
use hermes_tools::{
    FileMemoryBackend, MemoryContext, MemoryHandler, MemoryTrace, WorkspaceBinding,
};
use serde_json::json;

pub fn runtime_ctx(session_id: &str, turn: u64) -> MemoryContext {
    MemoryContext {
        session_id: session_id.to_owned(),
        turn_index: turn,
        workspace_id: None,
        recorded_at_unix_ms: 1_796_940_000_000,
        source_excerpt: Some("verified runtime turn".to_owned()),
    }
}

pub fn bound_backend_and_handler(
    personal: &Path,
    workspace: &Path,
    session_id: &'static str,
) -> (Arc<FileMemoryBackend>, MemoryHandler) {
    let binding = WorkspaceBinding::bind(workspace).unwrap();
    let backend = Arc::new(FileMemoryBackend::with_workspace(
        personal.to_path_buf(),
        Some(binding),
    ));
    let handler = MemoryHandler::with_context_provider(
        Arc::clone(&backend) as Arc<dyn MemoryBackend>,
        Arc::new(move || Some(runtime_ctx(session_id, 1))),
    );
    (backend, handler)
}

pub async fn trace_raw(handler: &MemoryHandler, scope: &str, id: &str) -> String {
    handler
        .execute(json!({
            "action": "trace",
            "scope": scope,
            "memory_id": id
        }))
        .await
        .unwrap()
}

pub async fn trace_entry(handler: &MemoryHandler, scope: &str, id: &str) -> MemoryTrace {
    serde_json::from_str(&trace_raw(handler, scope, id).await).unwrap()
}
