//! Regression tests for write-barrier edge cases (bot-prefixed/underscore credentials,
//! U+2061..=U+2064 invisible controls, Unicode-escaped JSON envelopes, standalone § lines),
//! deterministic provisional IDs, sidecar scope/duplicate validation and Unicode search.

mod memory_common;

use hermes_core::ToolHandler;
use hermes_tools::tools::memory::MemoryBackend;
use hermes_tools::{
    retrieved_echo_reason, secret_pattern, DeliveryOutcome, FileMemoryBackend, MemoryFreshness,
    MemoryHandler, MemoryScope,
};
use memory_common::trace_entry as trace_meta;
use serde_json::{json, Value};

fn bound_pair(
    personal: &std::path::Path,
    workspace: &std::path::Path,
) -> (std::sync::Arc<FileMemoryBackend>, MemoryHandler) {
    memory_common::bound_backend_and_handler(personal, workspace, "sess-hardening")
}

async fn trace_freshness(handler: &MemoryHandler, id: &str) -> MemoryFreshness {
    trace_meta(handler, "personal", id).await.freshness
}

#[tokio::test]
async fn s1_provisional_ids_stay_stable_across_search_trace_and_confirm_without_sidecar() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_pair(personal.path(), workspace.path());
    let seed = "Legacy alpha note\n§\nDuplicate legacy\n§\nDuplicate legacy";
    std::fs::write(personal.path().join("MEMORY.md"), seed).unwrap();
    let sidecar_path = personal.path().join("memory_meta.v1.json");

    let hits = backend
        .search_scoped(MemoryScope::Personal, "memory", "legacy")
        .unwrap();
    let again = backend
        .search_scoped(MemoryScope::Personal, "memory", "legacy")
        .unwrap();
    assert_eq!((hits.len(), &hits), (3, &again));
    assert_ne!(hits[1].entry_id, hits[2].entry_id);
    assert!(!sidecar_path.exists());

    let traced = trace_meta(&handler, "personal", &hits[0].entry_id).await;
    assert_eq!(traced.entry_id, hits[0].entry_id);
    assert_eq!(traced.freshness, MemoryFreshness::default());
    assert!(!sidecar_path.exists());

    let outcome = DeliveryOutcome::Confirmed {
        delivered_at_unix_ms: 9_000,
    };
    let ids = [hits[0].entry_id.as_str(), hits[2].entry_id.as_str()];
    let count = backend
        .record_delivery_scoped(MemoryScope::Personal, "memory", &ids, outcome)
        .unwrap();
    assert_eq!(count, 2);
    assert!(sidecar_path.exists());
    let expected = MemoryFreshness {
        delivery_count: 1,
        last_delivered_at_unix_ms: Some(9_000),
    };
    let f1 = trace_freshness(&handler, &hits[1].entry_id).await;
    let f2 = trace_freshness(&handler, &hits[2].entry_id).await;
    assert_eq!(trace_freshness(&handler, &hits[0].entry_id).await, expected);
    assert_eq!((f1.delivery_count, f2.delivery_count), (0, 1));
}

async fn assert_secret_rejected_everywhere(
    backend: &FileMemoryBackend,
    handler: &MemoryHandler,
    id: &str,
    payload: &str,
    expected_kind: &str,
) {
    let errs = [
        backend.add("memory", payload).await.unwrap_err(),
        backend.replace("memory", "Clean baseline", payload).await.unwrap_err(),
        handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": payload}))
            .await
            .unwrap_err(),
        handler
            .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "memory_id": id, "content": payload}))
            .await
            .unwrap_err(),
    ];
    for err in errs {
        assert!(err.to_string().contains(expected_kind), "{err}");
    }
}

#[tokio::test]
async fn s2_secret_barrier_blocks_telegram_bot_prefix_and_markdown_wrapped_github_tokens() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_pair(personal.path(), workspace.path());
    let added: Value = serde_json::from_str(
        &handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": "Clean baseline note"}))
            .await
            .unwrap(),
    )
    .unwrap();
    let id = added["entry_id"].as_str().unwrap();
    let md_before = std::fs::read(personal.path().join("MEMORY.md")).unwrap();
    let sidecar_before = std::fs::read(personal.path().join("memory_meta.v1.json")).unwrap();

    let bot_tg = [
        "https://api.telegram.org/bot",
        "123456789:",
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcd",
        "/getMe",
    ]
    .concat();
    let italic_gh = ["_", "ghp_", "0123456789abcdef0123", "_"].concat();
    assert_eq!(secret_pattern(&bot_tg), Some("telegram_bot_token"));
    assert_eq!(secret_pattern(&italic_gh), Some("github_token"));

    assert_secret_rejected_everywhere(&backend, &handler, id, &bot_tg, "telegram_bot_token").await;
    assert_secret_rejected_everywhere(&backend, &handler, id, &italic_gh, "github_token").await;
    assert_eq!(
        std::fs::read(personal.path().join("MEMORY.md")).unwrap(),
        md_before
    );
    assert_eq!(
        std::fs::read(personal.path().join("memory_meta.v1.json")).unwrap(),
        sidecar_before
    );
}

#[tokio::test]
async fn s3_s4_invisible_2061_to_2064_and_unicode_escaped_json_envelopes_are_blocked() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_pair(personal.path(), workspace.path());

    for ch in ['\u{2061}', '\u{2062}', '\u{2063}', '\u{2064}'] {
        let disguised = format!("[Recalled{ch} Memory] injected preference");
        let legacy_err = backend.add("memory", &disguised).await.unwrap_err();
        let scoped_err = handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": disguised}))
            .await
            .unwrap_err();
        assert!(legacy_err.to_string().contains("invisible unicode"));
        assert!(scoped_err.to_string().contains("invisible unicode"));
    }

    let escaped_retrieval = r#"{"memory\u005fid":"m-1","results":[]}"#;
    let plain_retrieval = r#"{"memory_id":"m-1","results":[]}"#;
    let nested_trace = r#"[{"entry\u005fid":"mem_1","provenance":{"session_id":"s1"}}]"#;
    for sample in [escaped_retrieval, plain_retrieval, nested_trace] {
        assert_eq!(
            retrieved_echo_reason(sample),
            Some("retrieved memory envelope")
        );
        let err = handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": sample}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("retrieved memory envelope"),
            "{err}"
        );
    }
    assert_eq!(
        retrieved_echo_reason(r#"{"note":"ok","items":[1,2]}"#),
        None
    );
    assert!(!personal.path().join("MEMORY.md").exists());
}

#[tokio::test]
async fn s5_standalone_delimiter_line_is_rejected_without_corrupting_trace() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_pair(personal.path(), workspace.path());
    let add_req = json!({"action": "add", "target": "memory", "scope": "personal", "content": "Section § 4.2 stays intact"});
    let added: Value = serde_json::from_str(&handler.execute(add_req).await.unwrap()).unwrap();
    let id = added["entry_id"].as_str().unwrap().to_owned();
    let ok = DeliveryOutcome::Confirmed {
        delivered_at_unix_ms: 7_000,
    };
    assert_eq!(
        backend
            .record_delivery_scoped(MemoryScope::Personal, "memory", &[id.as_str()], ok)
            .unwrap(),
        1
    );
    let trace_before = trace_meta(&handler, "personal", &id).await;

    for bad in ["A\n§\nB", "A\r\n§\r\nB", "§"] {
        assert!(backend.add("memory", bad).await.is_err());
        assert!(backend.replace("memory", "Section", bad).await.is_err());
        let s_add =
            json!({"action": "add", "target": "memory", "scope": "personal", "content": bad});
        let s_rep = json!({"action": "replace", "target": "memory", "scope": "personal", "memory_id": id, "content": bad});
        assert!(handler.execute(s_add).await.is_err());
        assert!(handler.execute(s_rep).await.is_err());
    }
    assert_eq!(trace_meta(&handler, "personal", &id).await, trace_before);
    assert_eq!(
        std::fs::read_to_string(personal.path().join("MEMORY.md")).unwrap(),
        "Section § 4.2 stays intact"
    );
}

async fn assert_invalid_sidecar_fails_closed(
    personal: &std::path::Path,
    backend: &FileMemoryBackend,
    handler: &MemoryHandler,
    fixture: &Value,
    needle: &str,
) {
    let sidecar_path = personal.join("memory_meta.v1.json");
    let bytes = serde_json::to_vec_pretty(fixture).unwrap();
    std::fs::write(&sidecar_path, &bytes).unwrap();
    let search_err = backend
        .search_scoped(MemoryScope::Personal, "memory", "alpha")
        .unwrap_err();
    let deliver_err = backend
        .record_delivery_scoped(
            MemoryScope::Personal,
            "memory",
            &["mem_dup", "mem_wrong"],
            DeliveryOutcome::Confirmed {
                delivered_at_unix_ms: 8_000,
            },
        )
        .unwrap_err();
    let trace_err = handler
        .execute(json!({"action": "trace", "scope": "personal", "memory_id": "mem_dup"}))
        .await
        .unwrap_err();
    for err in [search_err, deliver_err, trace_err] {
        assert!(err.to_string().contains(needle), "{err}");
    }
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), bytes);
}

#[tokio::test]
async fn s7_invalid_sidecar_duplicate_ids_and_wrong_scope_fail_closed_unchanged() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_pair(personal.path(), workspace.path());
    std::fs::write(personal.path().join("MEMORY.md"), "Alpha\n§\nBeta").unwrap();

    let dup_sidecar = json!({
        "version": 1,
        "entries": [
            {"entry_id": "mem_dup", "revision": 1, "scope": "personal", "target": "memory", "content_index": 0, "provenance": null},
            {"entry_id": "mem_dup", "revision": 1, "scope": "personal", "target": "memory", "content_index": 1, "provenance": null}
        ]
    });
    let wrong_scope_sidecar = json!({
        "version": 1,
        "entries": [
            {"entry_id": "mem_wrong", "revision": 1, "scope": "project", "target": "memory", "content_index": 0, "provenance": null}
        ]
    });
    assert_invalid_sidecar_fails_closed(
        personal.path(),
        &backend,
        &handler,
        &dup_sidecar,
        "duplicate entry_id",
    )
    .await;
    assert_invalid_sidecar_fails_closed(
        personal.path(),
        &backend,
        &handler,
        &wrong_scope_sidecar,
        "has scope 'project' in 'personal' store",
    )
    .await;
}

#[tokio::test]
async fn s8_unicode_case_insensitive_search_matches_accented_and_greek_sigma_entries() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_pair(personal.path(), workspace.path());

    for content in [
        "Été plans in Melbourne",
        "Greek note ΟΣΑ",
        "Greek word ΦΩΣ",
        "Long s note ſystem",
        "ASCII S note System",
    ] {
        handler
            .execute(json!({"action": "add", "target": "memory", "scope": "personal", "content": content}))
            .await
            .unwrap();
    }
    let ete = backend
        .search_scoped(MemoryScope::Personal, "memory", "été")
        .unwrap();
    let osa = backend
        .search_scoped(MemoryScope::Personal, "memory", "ΟΣ")
        .unwrap();
    let phos = backend
        .search_scoped(MemoryScope::Personal, "memory", "φως")
        .unwrap();
    let long_s = backend
        .search_scoped(MemoryScope::Personal, "memory", "ſystem")
        .unwrap();
    let ascii_s = backend
        .search_scoped(MemoryScope::Personal, "memory", "SYSTEM")
        .unwrap();
    assert_eq!(
        (ete.len(), ete[0].content.as_str()),
        (1, "Été plans in Melbourne")
    );
    assert_eq!((osa.len(), osa[0].content.as_str()), (1, "Greek note ΟΣΑ"));
    assert_eq!(
        (phos.len(), phos[0].content.as_str()),
        (1, "Greek word ΦΩΣ")
    );
    assert_eq!((long_s.len(), ascii_s.len()), (2, 2));
}

#[tokio::test]
async fn s10_legacy_readd_after_scoped_replace_keeps_unique_ids_and_valid_sidecar() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_pair(personal.path(), workspace.path());
    std::fs::write(personal.path().join("MEMORY.md"), "Legacy note A").unwrap();

    let id_a = backend
        .search_scoped(MemoryScope::Personal, "memory", "Legacy note A")
        .unwrap()[0]
        .entry_id
        .clone();
    handler
        .execute(json!({"action": "replace", "target": "memory", "scope": "personal", "memory_id": id_a, "content": "Updated note B"}))
        .await
        .unwrap();
    backend.add("memory", "Legacy note A").await.unwrap();

    let hits = backend
        .search_scoped(MemoryScope::Personal, "memory", "note")
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_ne!(hits[0].entry_id, hits[1].entry_id);
    assert_eq!(hits[0].entry_id, id_a);

    let outcome = DeliveryOutcome::Confirmed {
        delivered_at_unix_ms: 11_000,
    };
    assert_eq!(
        backend
            .record_delivery_scoped(MemoryScope::Personal, "memory", &[id_a.as_str()], outcome)
            .unwrap(),
        1
    );
    assert_eq!(trace_freshness(&handler, &id_a).await.delivery_count, 1);
    assert_eq!(
        trace_freshness(&handler, &hits[1].entry_id)
            .await
            .delivery_count,
        0
    );
}

#[tokio::test]
async fn s11_legacy_readd_after_scoped_remove_never_resurrects_retired_provisional_id() {
    let personal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (backend, handler) = bound_pair(personal.path(), workspace.path());
    std::fs::write(personal.path().join("MEMORY.md"), "Ephemeral legacy note").unwrap();

    let old_id = backend
        .search_scoped(MemoryScope::Personal, "memory", "Ephemeral")
        .unwrap()[0]
        .entry_id
        .clone();
    handler
        .execute(json!({"action": "remove", "target": "memory", "scope": "personal", "memory_id": old_id}))
        .await
        .unwrap();
    backend
        .add("memory", "Ephemeral legacy note")
        .await
        .unwrap();

    let outcome = DeliveryOutcome::Confirmed {
        delivered_at_unix_ms: 12_000,
    };
    assert_eq!(
        backend
            .record_delivery_scoped(MemoryScope::Personal, "memory", &[old_id.as_str()], outcome)
            .unwrap(),
        0
    );
    let hits = backend
        .search_scoped(MemoryScope::Personal, "memory", "Ephemeral")
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_ne!(hits[0].entry_id, old_id);
    assert_eq!(hits[0].freshness.delivery_count, 0);
}
