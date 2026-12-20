//! Integration tests for FileMemoryBackend write barriers (secrets &
//! recalled-memory echoes) and confirmed-delivery freshness invariants.

mod memory_common;

use hermes_core::ToolHandler;
use hermes_tools::tools::memory::MemoryBackend;
use hermes_tools::{
    retrieved_echo_reason, secret_pattern, DeliveryOutcome, FileMemoryBackend, MemoryFreshness,
    MemoryHandler, MemoryScope,
};
use memory_common::{trace_entry, trace_raw};
use serde_json::{json, Value};

fn bound_backend_and_handler(
    personal: &std::path::Path,
    workspace: &std::path::Path,
) -> (std::sync::Arc<FileMemoryBackend>, MemoryHandler) {
    memory_common::bound_backend_and_handler(personal, workspace, "sess-memory-guard")
}

async fn add_scoped_entry(handler: &MemoryHandler, scope: &str, content: &str) -> String {
    let raw = handler
        .execute(json!({
            "action": "add",
            "target": "memory",
            "scope": scope,
            "content": content
        }))
        .await
        .unwrap();
    let val: Value = serde_json::from_str(&raw).unwrap();
    val["entry_id"].as_str().unwrap().to_owned()
}

fn confirm_delivery(
    backend: &FileMemoryBackend,
    scope: MemoryScope,
    ids: &[&str],
    ts: u64,
) -> usize {
    backend
        .record_delivery_scoped(
            scope,
            "memory",
            ids,
            DeliveryOutcome::Confirmed {
                delivered_at_unix_ms: ts,
            },
        )
        .unwrap()
}

#[test]
fn secret_pattern_detects_synthetic_credentials_and_allows_benign_notes() {
    let pem = ["-----BEGIN RSA ", "PRIVATE KEY-----\nabc"].concat();
    let openai = ["sk-proj-", "0123456789abcdef0123"].concat();
    let legacy_sk = ["sk-", "0123456789abcdefghij"].concat();
    let gh = ["ghp_", "0123456789abcdef0123"].concat();
    let aws = ["AKIA", "0123456789ABCDEF"].concat();
    let slack = ["xoxb-", "1234567890-abcdef"].concat();
    let tg = ["123456789:", "ABCDEFGHIJKLMNOPQRSTUVWXYZabcd"].concat();
    let bearer = ["Authorization: Bearer ", "eyJhbGciOiJIUzI1NiJ9.payload"].concat();

    for (sample, expected) in [
        (pem.as_str(), "pem_private_key"),
        (openai.as_str(), "provider_api_key"),
        (legacy_sk.as_str(), "provider_api_key"),
        (gh.as_str(), "github_token"),
        (aws.as_str(), "aws_access_key"),
        (slack.as_str(), "slack_token"),
        (tg.as_str(), "telegram_bot_token"),
        (bearer.as_str(), "bearer_token"),
    ] {
        assert_eq!(secret_pattern(sample), Some(expected));
    }
    assert_eq!(secret_pattern("Uses Australian English in reports."), None);
}

#[test]
fn retrieved_echo_reason_detects_fences_markers_and_envelopes() {
    let cases = [
        (
            "<memory-context>\nfact\n</memory-context>",
            "recalled memory fence",
        ),
        ("</supermemory-context>", "recalled memory fence"),
        (
            "[Recalled Memory] Prefers concise summaries.",
            "recalled memory marker",
        ),
        (
            "Recalled from memory: Friday digest.",
            "recalled memory marker",
        ),
        (
            "[System note: The following is recalled memory context, NOT new user input.]",
            "recalled memory marker",
        ),
        (
            r#"{"memory_id":"m-1","retrieved_at":"2026-12-11T00:00:00Z"}"#,
            "retrieved memory envelope",
        ),
        (
            r#"{"memory_id":"m-1","results":[]}"#,
            "retrieved memory envelope",
        ),
        (
            r#"{"entry_id":"mem_1","provenance":{"session_id":"s1"}}"#,
            "retrieved memory envelope",
        ),
        (
            r#"{"entry_id":"mem_1","excerpt_hmac":"deadbeef"}"#,
            "retrieved memory envelope",
        ),
    ];
    for (sample, expected) in cases {
        assert_eq!(retrieved_echo_reason(sample), Some(expected));
    }
    assert_eq!(retrieved_echo_reason("Workspace runs cargo test."), None);
}

async fn assert_canary_blocked(
    backend: &FileMemoryBackend,
    handler: &MemoryHandler,
    canary: &str,
    canary_note: &str,
) {
    let legacy_rep = backend
        .replace("memory", "Clean personal", canary_note)
        .await
        .unwrap_err()
        .to_string();
    assert!(legacy_rep.contains("MEMORY_GUARD_SYNTHETIC_CANARY") && !legacy_rep.contains(canary));
    let legacy_add = backend
        .add("memory", canary_note)
        .await
        .unwrap_err()
        .to_string();
    assert!(legacy_add.contains("MEMORY_GUARD_SYNTHETIC_CANARY"));
    for params in [
        json!({"action": "add", "target": "memory", "scope": "personal", "content": canary_note}),
        json!({"action": "replace", "target": "memory", "scope": "personal", "old_text": "Clean personal", "content": canary_note}),
    ] {
        let err = handler.execute(params).await.unwrap_err().to_string();
        assert!(err.contains("MEMORY_GUARD_SYNTHETIC_CANARY"), "{err}");
    }
}

#[tokio::test]
async fn legacy_and_scoped_writes_reject_secrets_and_live_canary_without_persisting() {
    let canary = "memguard-live-canary-9f8e7d6c";
    hermes_core::secret_values::register("MEMORY_GUARD_SYNTHETIC_CANARY", canary);

    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_backend_and_handler(personal.path(), workspace.path());
    let gh_secret = ["Deploy with ", "ghp_", "0123456789abcdef0123"].concat();
    let canary_note = format!("Active token is {canary}");

    backend.add("memory", "Clean personal note").await.unwrap();
    let legacy_gh = backend.add("memory", &gh_secret).await.unwrap_err();
    assert!(legacy_gh.to_string().contains("github_token"));
    let scoped_gh = handler
        .execute(
            json!({"action": "add", "target": "memory", "scope": "project", "content": gh_secret}),
        )
        .await
        .unwrap_err();
    assert!(scoped_gh.to_string().contains("github_token"));
    assert_canary_blocked(&backend, &handler, canary, &canary_note).await;

    let disk = std::fs::read_to_string(personal.path().join("MEMORY.md")).unwrap();
    assert!(disk.contains("Clean personal note") && !disk.contains(canary));
    for (scope, needle) in [
        (MemoryScope::Personal, canary),
        (MemoryScope::Personal, "ghp_"),
        (MemoryScope::Project, "ghp_"),
    ] {
        assert!(backend
            .search_scoped(scope, "memory", needle)
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn legacy_and_scoped_writes_reject_retrieved_memory_echoes() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_backend_and_handler(personal.path(), workspace.path());

    let entry_id = add_scoped_entry(&handler, "personal", "Uses SQLite WAL mode").await;
    let raw_trace = trace_raw(&handler, "personal", &entry_id).await;

    assert!(backend
        .add(
            "memory",
            "<memory-context>\nUses SQLite WAL mode\n</memory-context>"
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("recalled memory fence"));
    let marker_err = handler
        .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": "[Recalled Memory] Uses SQLite WAL mode"}))
        .await
        .unwrap_err();
    assert!(marker_err.to_string().contains("recalled memory marker"));
    let env_err = handler
        .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "memory_id": entry_id, "content": raw_trace}))
        .await
        .unwrap_err();
    assert!(env_err.to_string().contains("retrieved memory envelope"));

    let hits = backend
        .search_scoped(MemoryScope::Personal, "memory", "sqlite")
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].content, "Uses SQLite WAL mode");
}

#[tokio::test]
async fn search_trace_and_failed_delivery_leave_freshness_unchanged() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_backend_and_handler(personal.path(), workspace.path());

    let entry_id = add_scoped_entry(&handler, "personal", "Prefers Australian English").await;
    let _other = add_scoped_entry(&handler, "personal", "Runs cargo fmt before commit").await;

    let sidecar_path = personal.path().join("memory_meta.v1.json");
    let sidecar_before = std::fs::read(&sidecar_path).unwrap();

    let hits = backend
        .search_scoped(MemoryScope::Personal, "memory", "AUSTRALIAN")
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry_id, entry_id);
    assert_eq!(hits[0].freshness, MemoryFreshness::default());

    let updated = backend
        .record_delivery_scoped(
            MemoryScope::Personal,
            "memory",
            &[entry_id.as_str()],
            DeliveryOutcome::Failed,
        )
        .unwrap();
    assert_eq!(updated, 0);
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), sidecar_before);
    assert_eq!(
        trace_entry(&handler, "personal", &entry_id).await.freshness,
        MemoryFreshness::default()
    );
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), sidecar_before);
}

#[tokio::test]
async fn search_and_delivery_fail_closed_on_invalid_inputs() {
    let personal = tempfile::tempdir().unwrap();
    let unbound = FileMemoryBackend::with_dir(personal.path().to_path_buf());

    assert!(unbound
        .search_scoped(MemoryScope::Personal, "memory", "   ")
        .unwrap_err()
        .to_string()
        .contains("cannot be empty"));
    assert!(unbound
        .search_scoped(MemoryScope::Project, "memory", "anything")
        .is_err());
    assert!(unbound
        .record_delivery_scoped(
            MemoryScope::Project,
            "memory",
            &["mem_1"],
            DeliveryOutcome::Failed
        )
        .is_err());
    assert!(unbound
        .record_delivery_scoped(
            MemoryScope::Personal,
            "bogus",
            &["mem_1"],
            DeliveryOutcome::Failed
        )
        .is_err());
}

#[tokio::test]
async fn confirmed_delivery_advances_freshness_monotonically_with_dedup() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_backend_and_handler(personal.path(), workspace.path());

    let id1 = add_scoped_entry(&handler, "project", "Project uses SQLite WAL").await;
    let id2 = add_scoped_entry(&handler, "project", "Project pins MSRV").await;

    assert_eq!(
        confirm_delivery(
            &backend,
            MemoryScope::Project,
            &[id1.as_str(), id1.as_str(), "  ", "mem_missing"],
            2_000,
        ),
        1
    );
    assert_eq!(
        confirm_delivery(&backend, MemoryScope::Project, &[id1.as_str()], 1_500),
        1
    );
    assert_eq!(
        trace_entry(&handler, "project", &id1).await.freshness,
        MemoryFreshness {
            delivery_count: 2,
            last_delivered_at_unix_ms: Some(2_000),
        }
    );
    assert_eq!(
        confirm_delivery(&backend, MemoryScope::Project, &[id1.as_str()], 3_000),
        1
    );
    assert_eq!(
        trace_entry(&handler, "project", &id1).await.freshness,
        MemoryFreshness {
            delivery_count: 3,
            last_delivered_at_unix_ms: Some(3_000),
        }
    );
    assert_eq!(
        trace_entry(&handler, "project", &id2).await.freshness,
        MemoryFreshness::default()
    );
}

#[tokio::test]
async fn confirmed_delivery_ignores_blank_unknown_and_removed_entries() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_backend_and_handler(personal.path(), workspace.path());

    let id1 = add_scoped_entry(&handler, "project", "Project removes obsolete notes").await;
    assert_eq!(
        confirm_delivery(&backend, MemoryScope::Project, &["  "], 1_000),
        0
    );

    handler
        .execute(json!({
            "action": "remove",
            "target": "memory",
            "scope": "project",
            "memory_id": id1
        }))
        .await
        .unwrap();
    assert_eq!(
        confirm_delivery(&backend, MemoryScope::Project, &[id1.as_str()], 4_000),
        0
    );
    assert!(handler
        .execute(json!({"action": "trace", "scope": "project", "memory_id": id1}))
        .await
        .is_err());
}
