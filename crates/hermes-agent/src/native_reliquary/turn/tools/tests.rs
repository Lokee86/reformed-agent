use super::*;
use crate::native_reliquary::{enroll, Caller};
use serde_json::json;

mod disruption;

fn turn(home: &std::path::Path) -> Arc<Turn> {
    Turn::open(
        home,
        "tool-fixture",
        &Caller::Local,
        "test".into(),
        (0, false),
    )
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn native_reliquary_pin_tools_enforce_enrollment_and_revision() {
    let dir = tempfile::tempdir().unwrap();
    let disabled = dir.path().join("disabled");
    enroll(&disabled, None, None).unwrap();
    {
        let off = turn(&disabled);
        assert!(off
            .invoke("off", "list_pins", json!({"scope":"phy"}))
            .is_err());
    }
    // Use a fresh enrollment; a background outbox worker may still own the first profile.
    let enabled = dir.path().join("enabled");
    let home = enabled.as_path();
    enroll(home, None, None).unwrap();
    let profile = home.join("reliquary.json");
    let mut settings: Value = serde_json::from_slice(&std::fs::read(&profile).unwrap()).unwrap();
    settings["ego_enabled"] = json!(true);
    std::fs::write(&profile, settings.to_string()).unwrap();
    let on = turn(home);
    super::super::ACTIVE
        .scope(Some(on.clone()), async {
            let schema = schemas(vec![]);
            for name in PINS {
                assert!(schema.iter().any(|tool| tool.name == name));
            }
            assert!(!exact_tool_available("archive_read"));
        })
        .await;

    let call = |name: &str, payload: Value| on.invoke("fixture", name, payload);
    assert!(call("list_pins", json!({"scope":"unknown"})).is_err());
    assert!(call("pin_anchor", json!({"scope":"phy"})).is_err());
    assert!(call(
        "pin_anchor",
        json!({"scope":"phy", "text":"test", "priority":"invalid"})
    )
    .is_err());
    assert_eq!(
        call("list_pins", json!({"scope":"rel"})).unwrap(),
        json!([])
    );

    let saved = call(
        "pin_anchor",
        json!({"scope":"phy","text":"Fixture","priority":"high"}),
    )
    .unwrap();
    assert_eq!(saved["text"], "Fixture");
    assert_eq!(saved["priority"], "High");
    assert_eq!(
        parse_pin_priority(&json!("low")).unwrap(),
        Some(EgoPinPriority::Low)
    );
    assert_eq!(
        parse_pin_priority(&json!("Normal")).unwrap(),
        Some(EgoPinPriority::Normal)
    );
    assert_eq!(parse_pin_priority(&Value::Null).unwrap(), None);
    assert_eq!(
        call("list_pins", json!({"scope":"phy"})).unwrap(),
        json!([saved])
    );
    assert!(call("modify_anchor", json!({"scope":"phy","id":"bad"})).is_err());
    assert!(call("modify_anchor", json!({"scope":"phy","id":saved["id"]})).is_err());
    let edited = call(
        "modify_anchor",
        json!({
            "scope":"phy", "id":saved["id"], "revision":saved["revision"],
            "text":"Revised", "priority":"normal"
        }),
    )
    .unwrap();
    assert_eq!(edited["text"], "Revised");
    assert!(call(
        "delete_anchor",
        json!({
            "scope":"phy", "id":saved["id"], "revision":saved["revision"]
        })
    )
    .is_err());
    assert_eq!(
        call(
            "delete_anchor",
            json!({
                "scope":"phy", "id":edited["id"], "revision":edited["revision"]
            })
        )
        .unwrap(),
        json!({"status":"deleted"})
    );
    assert_eq!(
        call("list_pins", json!({"scope":"phy"})).unwrap(),
        json!([])
    );
}

#[test]
fn native_reliquary_turn_tools_reject_bad_requests_before_model_io() {
    let dir = tempfile::tempdir().unwrap();
    enroll(dir.path(), None, None).unwrap();
    let turn = turn(dir.path());
    let call = |tool: &str, args: Value| turn.invoke("fixture", tool, args);
    assert!(call(CONTEXT, json!({"question":"test", "extra":1})).is_err());
    assert!(call(CONTEXT, json!({"question":"test"}))
        .unwrap_err()
        .to_string()
        .contains("Switchboard"));
    assert!(call(DIRECT, json!({"question":"test"})).is_err());
    assert!(call("archive_read", json!({"reference":"out-of-scope"})).is_err());
    assert!(call(CREATE, json!({"scope":"bad"})).is_err());
    let saved = call(CREATE, json!({"scope":"rel"})).unwrap();
    assert_eq!(saved["status"], "pending");
    assert!(call(CREATE, json!({"scope":"phy"})).is_err());
    assert!(call(STATUS, json!({"request_id":"bad"})).is_err());
    assert_eq!(
        call(STATUS, json!({"request_id":"00".repeat(32)})).unwrap(),
        json!({"status":"pending_or_unavailable"})
    );
}

fn direct_turn(home: &std::path::Path) -> Arc<Turn> {
    use crate::native_reliquary::profile::Profile;

    let registry = home.join("reliquary.json");
    let mut settings: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    settings["memory_context_enabled"] = json!(false);
    std::fs::write(registry, settings.to_string()).unwrap();
    let _profile =
        Profile::load_with_runtime(home, true, Some(crate::native_reliquary::tests::runtime()))
            .unwrap()
            .unwrap();
    turn(home)
}

#[tokio::test]
async fn native_reliquary_empty_recall_has_no_pending_delivery() {
    let dir = tempfile::tempdir().unwrap();
    enroll(dir.path(), None, None).unwrap();
    let turn = direct_turn(dir.path());
    let result = invoke(
        turn.clone(),
        "empty".into(),
        DIRECT.into(),
        json!({"question":"Quasar packet flag"}),
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        serde_json::from_str::<Value>(&result.content).unwrap(),
        json!({"memories": [], "observations": []})
    );
    assert!(turn.state.lock().unwrap().results.is_empty());
}

#[tokio::test]
async fn native_reliquary_direct_receipt_retries_only_after_provider_refusal() {
    use hermes_core::Message;
    use reliquary_memory::MemoryDeliveryStatus;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let rel = home.join("fixture.rel");
    let phy = home.join("fixture.phy");
    std::fs::write(&rel, include_bytes!("../../fixtures/context.rel")).unwrap();
    std::fs::write(&phy, include_bytes!("../../fixtures/context.phy")).unwrap();
    enroll(home, Some(rel), Some(phy)).unwrap();
    let turn = direct_turn(home);
    assert!(turn
        .invoke("wrong-mode", CONTEXT, json!({"question":"Quasar"}))
        .unwrap_err()
        .to_string()
        .contains("direct recall is selected"));
    let pending = turn
        .invoke(
            "recall",
            "memory_recall",
            json!({"question":"Quasar packet flag"}),
        )
        .unwrap();
    let id = pending["memory_context_pending"].as_str().unwrap();
    let content = pending.to_string();
    let messages = [Message::tool_result("recall", &content)];
    let project = super::super::project;
    super::super::ACTIVE
        .scope(Some(turn.clone()), async {
            let available = schemas(vec![]);
            {
                let state = turn.state.lock().unwrap();
                let direct = state.direct.as_ref().unwrap();
                assert!(direct.project(&turn.scope, "different-result").is_err());
            }
            let small = project(&messages, &available, 0).await.unwrap();
            assert!(small.receipt.is_none());
            assert_eq!(small.messages[0].content.as_deref(), Some(content.as_str()));
            assert_eq!(
                turn.history.status(id).unwrap(),
                MemoryDeliveryStatus::NotFound
            );

            let stale = [Message::tool_result(
                "recall",
                r#"{"memory_context_pending":"old"}"#,
            )];
            let skipped = project(&stale, &available, 32_000).await.unwrap();
            assert!(skipped.receipt.is_none());
            assert_eq!(skipped.messages.last(), stale.last());
            assert_eq!(
                turn.history.status(id).unwrap(),
                MemoryDeliveryStatus::NotFound
            );

            let mut first = project(&messages, &available, 32_000).await.unwrap();
            let actual = first
                .messages
                .iter()
                .find(|message| message.tool_call_id.as_deref() == Some("recall"))
                .unwrap();
            assert!(actual.content.as_deref().unwrap().contains("Quasar"));
            assert_eq!(
                turn.history.status(id).unwrap(),
                MemoryDeliveryStatus::Pending
            );
            first.receipt.take().unwrap().settle(false).await;
            assert_eq!(
                turn.history.status(id).unwrap(),
                MemoryDeliveryStatus::Rejected
            );

            let mut retried = project(&messages, &available, 32_000).await.unwrap();
            assert_eq!(
                turn.history.status(id).unwrap(),
                MemoryDeliveryStatus::Pending
            );
            retried.receipt.take().unwrap().settle(true).await;
            assert!(matches!(
                turn.history.status(id).unwrap(),
                MemoryDeliveryStatus::Confirmed(_)
            ));
            let repeated = project(&messages, &available, 32_000).await.unwrap();
            assert!(repeated.receipt.is_none());
            let state = turn.state.lock().unwrap();
            let direct = state.direct.as_ref().unwrap();
            assert!(!direct.prepare(&turn.scope, id).unwrap());
            assert!(direct.prepare(&turn.scope, "expired").is_err());
        })
        .await;
}

#[test]
fn native_reliquary_pending_withdrawal_fences_projection_and_tools() {
    use crate::native_reliquary::capture;
    use hermes_core::Message;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let turn = turn(home);
    let writer = turn.profile.writer.lock().unwrap();
    let db = capture::connection(home).unwrap();
    capture::schema(&db).unwrap();
    db.execute(
        "INSERT INTO reliquary_capture_sources (source, host_session, profile, scope, rel)
         VALUES (?1, 'tool-fixture', ?2, ?3, ?4)",
        rusqlite::params![
            turn.source,
            turn.profile.settings.profile_id.to_string(),
            turn.scope.key,
            turn.scope.rel.to_string(),
        ],
    )
    .unwrap();
    // Simulate a committed withdrawal before the capture worker is woken.
    capture::note_removal(&db, "tool-fixture", None).unwrap();
    assert!(turn.check_authority().is_ok());
    let next = Turn::open(home, "later", &Caller::Local, "hello".into(), (0, false))
        .unwrap()
        .unwrap();
    assert!(next.hint.is_none());
    assert!(next.check().is_err());
    let denied = turn
        .invoke("withdrawn", CONTEXT, json!({"question":"fixture"}))
        .unwrap_err();
    assert!(denied
        .to_string()
        .contains("copied-source change is awaiting acknowledgment"));
    let messages = [Message::user("unchanged question")];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(super::super::ACTIVE.scope(Some(turn.clone()), async {
        let result = invoke(
            turn.clone(),
            "withdrawn".into(),
            CONTEXT.into(),
            json!({"question":"fixture"}),
        )
        .await;
        assert!(result.is_error);
        assert_eq!(result.tool_call_id, "withdrawn");
        assert_eq!(result.content, denied.to_string());
        let request = super::super::project(&messages, &schemas(vec![]), 32_000)
            .await
            .unwrap();
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].content, messages[0].content);
        assert!(request.receipt.is_none());
    }));
    // A removal for another profile cannot clear the fence or be acknowledged.
    db.execute(
        "UPDATE reliquary_capture_events
         SET payload = json_set(payload, '$.profile', 'different-profile') WHERE is_removal = 1",
        [],
    )
    .unwrap();
    drop(writer);
    let error = capture::drain(&turn.profile).unwrap_err();
    assert!(error.to_string().contains("different profile"), "{error}");
    assert!(capture::fenced(&db, [turn.scope.rel]).unwrap());
}

#[tokio::test]
async fn native_reliquary_context_receipt_reconciles_on_next_turn() {
    assert_recovery_after_provider_ack(false).await;
}

#[tokio::test]
async fn native_reliquary_direct_receipt_reconciles_on_next_turn() {
    assert_recovery_after_provider_ack(true).await;
}

async fn assert_recovery_after_provider_ack(direct: bool) {
    use crate::native_reliquary::{capture, profile::Profile};
    use hermes_core::Message;
    use reliquary_memory::MemoryDeliveryStatus;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let rel = home.join("fixture.rel");
    let phy = home.join("fixture.phy");
    std::fs::write(&rel, include_bytes!("../../fixtures/context.rel")).unwrap();
    std::fs::write(&phy, include_bytes!("../../fixtures/context.phy")).unwrap();
    enroll(home, Some(rel), Some(phy)).unwrap();
    let registry = home.join("reliquary.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    saved["memory_context_enabled"] = json!(!direct);
    std::fs::write(&registry, saved.to_string()).unwrap();
    let _profile =
        Profile::load_with_runtime(home, true, Some(crate::native_reliquary::tests::runtime()))
            .unwrap()
            .unwrap();
    let previous = turn(home);
    let tool = if direct { DIRECT } else { CONTEXT };
    let pending = previous
        .invoke("recall", tool, json!({"question":"Quasar packet flag"}))
        .unwrap();
    if direct {
        let second = previous.invoke("again", tool, json!({"question":"different query"}));
        assert!(second.is_err_and(|error| error.to_string().contains("already selected")));
    }
    let pending_content = pending.to_string();
    let messages = [
        Message::user("Quasar packet flag"),
        Message::tool_result("recall", &pending_content),
    ];
    super::super::ACTIVE
        .scope(Some(previous.clone()), async {
            let prepared = super::super::project(&messages, &schemas(vec![]), 32_000)
                .await
                .unwrap();
            assert!(prepared.receipt.is_some());
        })
        .await;
    let db = capture::connection(home).unwrap();
    let id: String = db
        .query_row(
            "SELECT operation_id FROM reliquary_model_receipts WHERE turn = ?1 AND received IS NULL",
            [&previous.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        previous.history.status(&id).unwrap(),
        MemoryDeliveryStatus::Pending
    );
    previous.history.settle(&id, &previous.id, true).unwrap();
    assert_eq!(previous.history.recoverable().unwrap().len(), 1);
    drop(previous);

    // An unreadable acknowledgement must remain recoverable, never count as applied.
    db.execute_batch(
        "CREATE TEMP TABLE saved_receipt AS SELECT operation FROM reliquary_model_receipts;
         UPDATE reliquary_model_receipts SET operation = 'incomplete';",
    )
    .unwrap();
    let interrupted = turn(home);
    assert_eq!(interrupted.history.recoverable().unwrap().len(), 1);
    assert!(interrupted.history.status(&id).is_err());
    drop(interrupted);
    db.execute(
        "UPDATE reliquary_model_receipts SET operation = (SELECT operation FROM saved_receipt)",
        [],
    )
    .unwrap();

    let reopened = turn(home);
    assert!(reopened.history.recoverable().unwrap().is_empty());
    assert!(matches!(
        reopened.history.status(&id).unwrap(),
        MemoryDeliveryStatus::Confirmed(_)
    ));
    let applied: bool = db
        .query_row(
            "SELECT applied FROM reliquary_model_receipts WHERE operation_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(applied, "next turn must finish an acknowledged receipt");
}

#[tokio::test]
async fn native_reliquary_exact_dispatch_opens_after_delivery_and_respects_budget() {
    use crate::native_reliquary::profile::Profile;
    use hermes_core::Message;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let rel = home.join("fixture.rel");
    let phy = home.join("fixture.phy");
    std::fs::write(&rel, include_bytes!("../../fixtures/context.rel")).unwrap();
    std::fs::write(&phy, include_bytes!("../../fixtures/context.phy")).unwrap();
    enroll(home, Some(rel), Some(phy)).unwrap();
    let _profile =
        Profile::load_with_runtime(home, true, Some(crate::native_reliquary::tests::runtime()))
            .unwrap()
            .unwrap();
    let turn = turn(home);
    let controls = json!({"question":"What does Quasar set?"});
    let pending = turn.invoke("context", CONTEXT, controls).unwrap();
    let content = pending.to_string();
    let messages = [
        Message::user("What does Quasar set?"),
        Message::tool_result("context", &content),
    ];
    let project = super::super::project;
    super::super::ACTIVE
        .scope(Some(turn.clone()), async {
            let available = schemas(vec![]);
            let small = project(&messages, &available, 0).await.unwrap();
            assert_eq!(small.messages[1].content.as_deref(), Some(content.as_str()));
            assert!(small.receipt.is_none());
            assert!(!exact_tool_available("memory_read"));

            let mut output = project(&messages, &available, 32_000).await.unwrap();
            let projected: Value = serde_json::from_str(
                output
                    .messages
                    .iter()
                    .find(|message| message.tool_call_id.as_deref() == Some("context"))
                    .unwrap()
                    .content
                    .as_deref()
                    .unwrap(),
            )
            .unwrap();
            let reference = projected["claims"][0]["references"][0].as_str().unwrap();
            assert!(turn
                .invoke("locked", "memory_read", json!({"reference":reference}))
                .is_err());
            output.receipt.take().unwrap().settle(false).await;
            assert!(!exact_tool_available("memory_read"));
            assert!(turn
                .invoke("rejected", "memory_read", json!({"reference":reference}))
                .is_err());
            let mut retried = project(&messages, &available, 32_000).await.unwrap();
            retried.receipt.take().unwrap().settle(true).await;
            assert!(exact_tool_available("memory_read"));
            assert!(!exact_tool_available("not-a-tool"));
            assert!(turn
                .invoke("wrong", "memory_read", json!({"reference":"unissued"}))
                .is_err());
            let result = turn
                .invoke("follow-up", "memory_read", json!({"reference":reference}))
                .unwrap();
            let follow_up = [
                Message::tool_result("context", &content),
                Message::tool_result("follow-up", result.to_string()),
            ];
            let mut output = project(&follow_up, &available, 32_000).await.unwrap();
            let follow_up = output
                .messages
                .iter()
                .find(|message| message.tool_call_id.as_deref() == Some("follow-up"))
                .unwrap();
            assert!(follow_up.content.as_deref().unwrap().contains("Quasar"));
            output.receipt.take().unwrap().settle(true).await;
        })
        .await;
}
