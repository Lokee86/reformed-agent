//! Integration tests for PR M3: traceable memory provenance, personal vs project scope
//! separation, workspace containment, optimistic revisions and concurrent locked updates.

use std::sync::Arc;

use hermes_core::ToolHandler;
use hermes_tools::{
    FileMemoryBackend, MemoryContext, MemoryHandler, WorkspaceBinding, PROVENANCE_HMAC_VERSION,
};
use serde_json::{json, Value};

fn runtime_ctx(session_id: &str, turn: u64, excerpt: &str) -> MemoryContext {
    MemoryContext {
        session_id: session_id.to_owned(),
        turn_index: turn,
        workspace_id: None,
        recorded_at_unix_ms: 1_796_940_000_000,
        source_excerpt: Some(excerpt.to_owned()),
    }
}

#[tokio::test]
async fn project_scope_isolates_workspaces_fails_closed_when_unbound_and_rejects_user_target() {
    let personal = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap();
    let ws_b = tempfile::tempdir().unwrap();

    // Unbound backend fails closed on project scope (never falls back to current_dir).
    let unbound = MemoryHandler::new(Arc::new(FileMemoryBackend::with_dir(
        personal.path().to_path_buf(),
    )));
    let err = unbound
        .execute(json!({
            "action": "add",
            "target": "memory",
            "scope": "project",
            "content": "should fail"
        }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("bound workspace"), "{err}");

    let bind_a = WorkspaceBinding::bind(ws_a.path()).unwrap();
    let bind_b = WorkspaceBinding::bind(ws_b.path()).unwrap();
    assert_ne!(bind_a.workspace_id(), bind_b.workspace_id());

    let handler_a = MemoryHandler::with_context_provider(
        Arc::new(FileMemoryBackend::with_workspace(
            personal.path().to_path_buf(),
            Some(bind_a.clone()),
        )),
        Arc::new(|| Some(runtime_ctx("sess-a", 3, "raw secret conversation excerpt"))),
    );
    let handler_b = MemoryHandler::with_context_provider(
        Arc::new(FileMemoryBackend::with_workspace(
            personal.path().to_path_buf(),
            Some(bind_b.clone()),
        )),
        Arc::new(|| Some(runtime_ctx("sess-b", 1, "other excerpt"))),
    );

    // target='user' with scope='project' is rejected.
    assert!(handler_a
        .execute(json!({
            "action": "add",
            "target": "user",
            "scope": "project",
            "content": "nope"
        }))
        .await
        .is_err());

    // Project memory written in ws_a stays inside ws_a/.hermes/project-memory with .gitignore.
    let added: Value = serde_json::from_str(
        &handler_a
            .execute(json!({
                "action": "add",
                "target": "memory",
                "scope": "project",
                "content": "Project A uses SQLite WAL"
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    let entry_id = added["entry_id"].as_str().unwrap().to_owned();
    assert_eq!(added["revision"], 1);
    assert_eq!(
        std::fs::read_to_string(ws_a.path().join(".hermes/project-memory/.gitignore")).unwrap(),
        "*\n"
    );

    // Workspace B cannot trace Workspace A's project memory.
    assert!(handler_b
        .execute(json!({
            "action": "trace",
            "scope": "project",
            "memory_id": entry_id
        }))
        .await
        .is_err());

    // Personal memory written in ws_a IS visible/traceable from ws_b.
    let p_added: Value = serde_json::from_str(
        &handler_a
            .execute(json!({
                "action": "add",
                "target": "memory",
                "scope": "personal",
                "content": "Prefers Australian English"
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    let p_id = p_added["entry_id"].as_str().unwrap();
    let p_trace: Value = serde_json::from_str(
        &handler_b
            .execute(json!({
                "action": "trace",
                "scope": "personal",
                "memory_id": p_id
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(p_trace["entry_id"], p_id);
    assert_eq!(p_trace["scope"], "personal");
}

#[tokio::test]
async fn trace_uses_runtime_provenance_ignores_model_forged_fields_and_never_leaks_excerpt() {
    let personal = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let binding = WorkspaceBinding::bind(ws.path()).unwrap();

    let secret_excerpt = "TOP_SECRET_CONVERSATION_EXCERPT_98765";
    let handler = MemoryHandler::with_context_provider(
        Arc::new(FileMemoryBackend::with_workspace(
            personal.path().to_path_buf(),
            Some(binding.clone()),
        )),
        Arc::new(move || Some(runtime_ctx("real-session-42", 7, secret_excerpt))),
    );

    // Model attempts to forge session_id, turn_index, recorded_at, and workspace_root.
    let added: Value = serde_json::from_str(
        &handler
            .execute(json!({
                "action": "add",
                "target": "memory",
                "scope": "project",
                "content": "Build uses workspace cargo target",
                "session_id": "forged-session",
                "turn_index": 999,
                "recorded_at": "1999-01-01T00:00:00Z",
                "workspace_root": "/etc"
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    let entry_id = added["entry_id"].as_str().unwrap();

    let raw_trace = handler
        .execute(json!({
            "action": "trace",
            "scope": "project",
            "memory_id": entry_id
        }))
        .await
        .unwrap();
    // Never leaks raw excerpt or memory content.
    assert!(!raw_trace.contains(secret_excerpt));
    assert!(!raw_trace.contains("Build uses workspace cargo target"));

    let trace: Value = serde_json::from_str(&raw_trace).unwrap();
    assert_eq!(trace["provenance"]["session_id"], "real-session-42");
    assert_eq!(trace["provenance"]["turn_index"], 7);
    assert_eq!(trace["provenance"]["workspace_id"], binding.workspace_id());
    assert_eq!(trace["provenance"]["hmac_version"], PROVENANCE_HMAC_VERSION);
    assert!(trace["provenance"]["excerpt_hmac"]
        .as_str()
        .is_some_and(|h| h.len() == 64));
    assert!(trace["provenance"]["key_id"]
        .as_str()
        .is_some_and(|k| k.len() == 8));
}

#[tokio::test]
async fn legacy_untagged_entries_stay_personal_and_optimistic_revisions_fence_stale_edits() {
    let personal = tempfile::tempdir().unwrap();
    // Pre-seed a legacy MEMORY.md with no sidecar metadata using the exact section delimiter.
    std::fs::write(
        personal.path().join("MEMORY.md"),
        "Legacy entry one\n\u{00a7}\nLegacy entry two",
    )
    .unwrap();

    let handler = MemoryHandler::new(Arc::new(FileMemoryBackend::with_dir(
        personal.path().to_path_buf(),
    )));

    // Replace legacy entry with expected_revision=1 succeeds, bumps revision to 2, and
    // preserves the second legacy entry independently.
    let replaced: Value = serde_json::from_str(
        &handler
            .execute(json!({
                "action": "replace",
                "target": "memory",
                "scope": "personal",
                "old_text": "Legacy entry one",
                "content": "Updated legacy entry one",
                "expected_revision": 1
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(replaced["revision"], 2);
    let after_replace = std::fs::read_to_string(personal.path().join("MEMORY.md")).unwrap();
    assert!(after_replace.contains("Updated legacy entry one"));
    assert!(after_replace.contains("Legacy entry two"));
    let id = replaced["entry_id"].as_str().unwrap().to_owned();

    // Stale expected_revision=1 is rejected.
    let stale = handler
        .execute(json!({
            "action": "replace",
            "target": "memory",
            "scope": "personal",
            "memory_id": id,
            "content": "Should be rejected",
            "expected_revision": 1
        }))
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("stale_revision"), "{stale}");

    // Stale remove is rejected; current revision=2 remove succeeds.
    assert!(handler
        .execute(json!({
            "action": "remove",
            "target": "memory",
            "scope": "personal",
            "memory_id": id,
            "expected_revision": 1
        }))
        .await
        .is_err());
    let removed: Value = serde_json::from_str(
        &handler
            .execute(json!({
                "action": "remove",
                "target": "memory",
                "scope": "personal",
                "memory_id": id,
                "expected_revision": 2
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(removed["success"], true);
}

#[tokio::test]
async fn concurrent_scoped_adds_preserve_every_update_under_store_lock() {
    let personal = tempfile::tempdir().unwrap();
    let dir = personal.path().to_path_buf();
    let mut handles = Vec::new();
    for i in 0..8 {
        let d = dir.clone();
        handles.push(tokio::spawn(async move {
            let h = MemoryHandler::new(Arc::new(FileMemoryBackend::with_dir(d)));
            h.execute(json!({
                "action": "add",
                "target": "memory",
                "scope": "personal",
                "content": format!("Concurrent note #{i}")
            }))
            .await
            .unwrap()
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let raw = std::fs::read_to_string(personal.path().join("MEMORY.md")).unwrap();
    for i in 0..8 {
        assert!(raw.contains(&format!("Concurrent note #{i}")), "{raw}");
    }
}
