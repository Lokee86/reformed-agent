//! Edge-case, schema-version, content-fingerprint reconciliation, symlink/nofollow and
//! default-trait tests for PR M3 traceable memory provenance and scope separation.

use std::sync::Arc;

use hermes_core::ToolHandler;
use hermes_tools::{FileMemoryBackend, MemoryContext, MemoryHandler, WorkspaceBinding};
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

#[test]
fn workspace_binding_rejects_traversal_obstructions_and_repairs_gitignore() {
    let ws = tempfile::tempdir().unwrap();
    let binding = WorkspaceBinding::bind(ws.path()).unwrap();
    assert!(binding.canonical_root().is_dir());
    assert!(binding
        .resolve_strict_relative(std::path::Path::new("../escape"))
        .is_err());
    assert!(WorkspaceBinding::bind(&ws.path().join("does-not-exist")).is_err());

    let file = ws.path().join("not_a_dir");
    std::fs::write(&file, "x").unwrap();
    assert!(WorkspaceBinding::bind(&file).is_err());

    assert!(
        hermes_tools::backends::memory_scope::existing_project_memory_file(&binding)
            .unwrap()
            .is_none()
    );
    let mem_dir =
        hermes_tools::backends::memory_scope::ensure_private_project_memory_dir(&binding).unwrap();
    // Weak existing .gitignore (without '*') is repaired to '*\n'.
    std::fs::write(mem_dir.join(".gitignore"), "# empty\n").unwrap();
    hermes_tools::backends::memory_scope::ensure_private_project_memory_dir(&binding).unwrap();
    assert_eq!(
        std::fs::read_to_string(mem_dir.join(".gitignore")).unwrap(),
        "*\n"
    );

    let mem_file = mem_dir.join("MEMORY.md");
    std::fs::create_dir(&mem_file).unwrap();
    assert!(hermes_tools::backends::memory_scope::existing_project_memory_file(&binding).is_err());
    std::fs::remove_dir(&mem_file).unwrap();
    std::fs::write(&mem_file, "hello").unwrap();
    assert_eq!(
        hermes_tools::backends::memory_scope::existing_project_memory_file(&binding).unwrap(),
        Some(mem_file)
    );

    let ws2 = tempfile::tempdir().unwrap();
    std::fs::write(ws2.path().join(".hermes"), "blocker").unwrap();
    let bind2 = WorkspaceBinding::bind(ws2.path()).unwrap();
    assert!(
        hermes_tools::backends::memory_scope::ensure_private_project_memory_dir(&bind2).is_err()
    );

    assert!(hermes_tools::backends::memory_scope::write_private_atomic(
        &ws2.path().join("missing_parent/file.txt"),
        b"data",
    )
    .is_err());
}

#[tokio::test]
async fn scoped_store_validation_edges_reconciliation_and_schema_version_guards() {
    let personal = tempfile::tempdir().unwrap();
    let handler = MemoryHandler::with_context_provider(
        Arc::new(FileMemoryBackend::with_dir(personal.path().to_path_buf())),
        Arc::new(|| Some(runtime_ctx("sess-edge", 2, "edge excerpt"))),
    );
    assert_eq!(handler.schema().name, "memory");

    // Non-string scope (P2-6), invalid scope, invalid target, empty content, missing trace id, unknown action.
    assert!(handler
        .execute(json!({"action": "add", "target": "memory", "scope": 42, "content": "x"}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "add", "target": "memory", "scope": "global", "content": "x"}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "add", "scope": "personal", "target": "bogus", "content": "x"}))
        .await
        .is_err());
    assert!(handler
        .execute(
            json!({"action": "add", "target": "memory", "scope": "personal", "content": "   "})
        )
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "trace", "scope": "personal"}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "trace", "scope": "personal", "memory_id": "   "}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "nope", "target": "memory", "scope": "personal"}))
        .await
        .is_err());

    // Legacy duplicate add persists reconciled entry_id so immediate trace succeeds (P2-2).
    let legacy_dir = tempfile::tempdir().unwrap();
    std::fs::write(legacy_dir.path().join("MEMORY.md"), "Legacy note").unwrap();
    let legacy_h = MemoryHandler::new(Arc::new(FileMemoryBackend::with_dir(
        legacy_dir.path().to_path_buf(),
    )));
    let dup_legacy: Value = serde_json::from_str(
        &legacy_h
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": "Legacy note"}))
            .await
            .unwrap(),
    )
    .unwrap();
    let legacy_id = dup_legacy["entry_id"].as_str().unwrap();
    let traced: Value = serde_json::from_str(
        &legacy_h
            .execute(json!({"action": "trace", "scope": "personal", "memory_id": legacy_id}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(traced["entry_id"], legacy_id);

    // Personal target='user' enforces duplicate and budget limit.
    let u1: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "add", "target": "user", "scope": "personal", "content": "Prefers concise output"}))
            .await
            .unwrap(),
    )
    .unwrap();
    let dup: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "add", "target": "user", "scope": "personal", "content": "Prefers concise output"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(dup["entry_id"], u1["entry_id"]);
    assert!(handler
        .execute(json!({"action": "add", "target": "user", "scope": "personal", "content": "x".repeat(2000)}))
        .await
        .is_err());

    // Multiple entries: reorder in MEMORY.md preserves provenance by content_sha256 (P2-1).
    let a1: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": "shared alpha"}))
            .await
            .unwrap(),
    )
    .unwrap();
    let a2: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": "shared beta"}))
            .await
            .unwrap(),
    )
    .unwrap();
    std::fs::write(
        personal.path().join("MEMORY.md"),
        "shared beta\n§\nshared alpha",
    )
    .unwrap();
    let t_a1: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "trace", "scope": "personal", "memory_id": a1["entry_id"]}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(t_a1["entry_id"], a1["entry_id"]);
    assert_eq!(t_a1["provenance"]["session_id"], "sess-edge");

    // Ambiguous/absent/empty/overflow replace and remove guards.
    assert!(handler
        .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "old_text": "shared", "content": "x"}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "old_text": "absent", "content": "x"}))
        .await
        .is_err());
    assert!(handler
        .execute(
            json!({"action": "replace", "target": "memory", "scope": "personal", "content": "x"})
        )
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "old_text": "alpha", "content": "  "}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "old_text": "alpha", "content": "z".repeat(3000)}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "remove", "target": "memory", "scope": "personal"}))
        .await
        .is_err());
    assert!(handler
        .execute(
            json!({"action": "remove", "target": "memory", "scope": "personal", "old_text": "   "})
        )
        .await
        .is_err());

    let rep: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "memory_id": a1["entry_id"], "content": "shared alpha v2"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rep["revision"], 2);
    handler
        .execute(json!({"action": "remove", "target": "memory", "scope": "personal", "memory_id": a1["entry_id"]}))
        .await
        .unwrap();
    let t2: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "trace", "scope": "personal", "memory_id": a2["entry_id"]}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(t2["entry_id"], a2["entry_id"]);

    // Unsupported future sidecar schema version (P2-5) and corrupt JSON fail closed.
    std::fs::write(
        personal.path().join("memory_meta.v1.json"),
        r#"{"version": 99, "entries": []}"#,
    )
    .unwrap();
    assert!(handler
        .execute(json!({"action": "trace", "scope": "personal", "memory_id": a2["entry_id"]}))
        .await
        .is_err());
    std::fs::write(personal.path().join("memory_meta.v1.json"), "{not-json").unwrap();
    assert!(handler
        .execute(json!({"action": "trace", "scope": "personal", "memory_id": a2["entry_id"]}))
        .await
        .is_err());

    // Directory obstructions and direct store validation edges fail closed.
    let dir_obstruct = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir_obstruct.path().join("MEMORY.md")).unwrap();
    assert!(hermes_tools::backends::memory_store::scoped_add(
        dir_obstruct.path(),
        None,
        hermes_tools::MemoryScope::Personal,
        "memory",
        "blocked",
        None,
    )
    .is_err());
    let fresh = tempfile::tempdir().unwrap();
    assert!(hermes_tools::backends::memory_store::scoped_add(
        fresh.path(),
        None,
        hermes_tools::MemoryScope::Personal,
        "memory",
        "   ",
        None,
    )
    .is_err());
    assert!(hermes_tools::backends::memory_store::scoped_add(
        fresh.path(),
        None,
        hermes_tools::MemoryScope::Personal,
        "bogus",
        "valid",
        None,
    )
    .is_err());
}

#[cfg(unix)]
#[test]
fn unix_symlinks_are_refused_across_scope_read_and_lock_paths() {
    use std::os::unix::fs::symlink;
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let binding = WorkspaceBinding::bind(ws.path()).unwrap();

    symlink(outside.path(), ws.path().join(".hermes")).unwrap();
    assert!(
        hermes_tools::backends::memory_scope::ensure_private_project_memory_dir(&binding).is_err()
    );
    std::fs::remove_file(ws.path().join(".hermes")).unwrap();

    let target_link = ws.path().join("target.md");
    symlink(outside.path().join("out.md"), &target_link).unwrap();
    assert!(
        hermes_tools::backends::memory_scope::write_private_atomic(&target_link, b"x").is_err()
    );
    assert!(
        hermes_tools::backends::memory_scope::read_regular_file_nofollow(&target_link).is_err()
    );
    let lock_dir = tempfile::tempdir().unwrap();
    symlink(
        outside.path().join("lock"),
        lock_dir.path().join("memory.lock"),
    )
    .unwrap();
    assert!(hermes_tools::backends::memory_scope::acquire_store_lock(lock_dir.path()).is_err());
}

struct LegacyOnlyBackend;

#[async_trait::async_trait]
impl hermes_tools::tools::memory::MemoryBackend for LegacyOnlyBackend {
    async fn add(&self, target: &str, content: &str) -> Result<String, hermes_core::ToolError> {
        Ok(format!("add:{target}:{content}"))
    }
    async fn replace(
        &self,
        target: &str,
        old_text: &str,
        new_content: &str,
    ) -> Result<String, hermes_core::ToolError> {
        Ok(format!("replace:{target}:{old_text}->{new_content}"))
    }
    async fn remove(&self, target: &str, old_text: &str) -> Result<String, hermes_core::ToolError> {
        Ok(format!("remove:{target}:{old_text}"))
    }
}

#[tokio::test]
async fn default_memory_backend_trait_methods_delegate_personal_and_reject_project_or_trace() {
    let handler = MemoryHandler::new(Arc::new(LegacyOnlyBackend));
    assert_eq!(
        handler
            .execute(
                json!({"action": "add", "target": "memory", "scope": "personal", "content": "hi"})
            )
            .await
            .unwrap(),
        "add:memory:hi"
    );
    assert_eq!(
        handler
            .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "old_text": "a", "content": "b"}))
            .await
            .unwrap(),
        "replace:memory:a->b"
    );
    assert_eq!(
        handler
            .execute(json!({"action": "remove", "target": "memory", "scope": "personal", "old_text": "a"}))
            .await
            .unwrap(),
        "remove:memory:a"
    );
    assert!(handler
        .execute(json!({"action": "add", "target": "memory", "scope": "project", "content": "hi"}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "replace", "target": "memory", "scope": "project", "old_text": "a", "content": "b"}))
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "memory_id": "m1", "content": "b"}))
        .await
        .is_err());
    assert!(handler
        .execute(
            json!({"action": "remove", "target": "memory", "scope": "project", "old_text": "a"})
        )
        .await
        .is_err());
    assert!(handler
        .execute(
            json!({"action": "remove", "target": "memory", "scope": "personal", "memory_id": "m1"})
        )
        .await
        .is_err());
    assert!(handler
        .execute(json!({"action": "trace", "scope": "personal", "memory_id": "m1"}))
        .await
        .is_err());
}

#[tokio::test]
async fn negative_expected_revision_external_pruning_and_publish_failure_paths() {
    let personal = tempfile::tempdir().unwrap();
    let handler = MemoryHandler::with_context_provider(
        Arc::new(FileMemoryBackend::with_dir(personal.path().to_path_buf())),
        Arc::new(|| Some(runtime_ctx("sess-neg", 1, "excerpt"))),
    );

    // Negative JSON number for expected_revision hits Number->as_u64 None branch.
    assert!(handler
        .execute(json!({
            "action": "replace",
            "target": "memory",
            "scope": "personal",
            "memory_id": "m1",
            "content": "updated",
            "expected_revision": -1
        }))
        .await
        .is_err());

    // Add 2 entries, then remove one externally from MEMORY.md so reconcile_sidecar drops leftover sidecar meta.
    let first: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": "Keep entry"}))
            .await
            .unwrap(),
    )
    .unwrap();
    let _second: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": "Drop entry"}))
            .await
            .unwrap(),
    )
    .unwrap();
    std::fs::write(personal.path().join("MEMORY.md"), "Keep entry").unwrap();
    let first_id = first["entry_id"].as_str().unwrap();
    let traced: Value = serde_json::from_str(
        &handler
            .execute(json!({
                "action": "trace",
                "scope": "personal",
                "memory_id": first_id
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(traced["entry_id"], first_id);

    // Atomic publish onto a non-empty directory fails rename and cleans up the temp file.
    let blocker = personal.path().join("non-empty-target");
    std::fs::create_dir_all(blocker.join("keep")).unwrap();
    assert!(hermes_tools::backends::memory_scope::write_private_atomic(&blocker, b"data").is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ws = tempfile::tempdir().unwrap();
        let binding = WorkspaceBinding::bind(ws.path()).unwrap();
        let mem_dir =
            hermes_tools::backends::memory_scope::ensure_private_project_memory_dir(&binding)
                .unwrap();
        std::fs::set_permissions(&mem_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            hermes_tools::backends::memory_scope::existing_project_memory_file(&binding).is_err()
        );
        std::fs::set_permissions(&mem_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
