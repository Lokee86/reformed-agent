use super::*;
use crate::native_reliquary::{
    capture,
    profile::Profile,
    tests::runtime,
    turn::{project, ACTIVE},
};
use hermes_core::{AgentResult, Message};
use reliquary_memory::MemoryDeliveryStatus;
use std::path::Path;

fn recall(home: &Path, direct: bool) -> (Arc<Turn>, Message) {
    let rel = home.join("fixture.rel");
    let phy = home.join("fixture.phy");
    std::fs::write(&rel, include_bytes!("../../../fixtures/context.rel")).unwrap();
    std::fs::write(&phy, include_bytes!("../../../fixtures/context.phy")).unwrap();
    enroll(home, Some(rel), Some(phy)).unwrap();
    let (turn, tool) = if direct {
        (direct_turn(home), DIRECT)
    } else {
        let _profile = Profile::load_with_runtime(home, true, Some(runtime()))
            .unwrap()
            .unwrap();
        (turn(home), CONTEXT)
    };
    let pending = turn
        .invoke("recall", tool, json!({"question":"Quasar packet flag"}))
        .unwrap();
    (turn, Message::tool_result("recall", pending.to_string()))
}

#[tokio::test]
async fn native_reliquary_refuses_direct_projection_when_staging_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (turn, message) = recall(dir.path(), true);
    let db = capture::connection(dir.path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_handoff BEFORE INSERT ON reliquary_model_receipts
         BEGIN SELECT RAISE(ABORT, 'fixture storage failure'); END;",
    )
    .unwrap();
    let id = turn.state.lock().unwrap().results["recall"].clone();
    ACTIVE
        .scope(Some(turn.clone()), async {
            let request = project(&[message], &schemas(vec![]), 32_000).await;
            assert!(
                request.is_none(),
                "unstaged memory reached the provider request"
            );
            assert_eq!(
                turn.history.status(&id).unwrap(),
                MemoryDeliveryStatus::NotFound
            );
        })
        .await;
}

#[tokio::test]
async fn native_reliquary_settlement_failure_preserves_pending_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let (turn, message) = recall(dir.path(), true);
    let db = capture::connection(dir.path()).unwrap();
    let id = turn.state.lock().unwrap().results["recall"].clone();
    ACTIVE
        .scope(Some(turn.clone()), async {
            let messages = [message];
            let tools = schemas(vec![]);
            let request = project(&messages, &tools, 32_000).await.unwrap();
            db.execute_batch(
                "CREATE TABLE attempted_ack(id TEXT);
                 CREATE TRIGGER refuse_ack BEFORE UPDATE OF received ON reliquary_model_receipts
                 BEGIN
                     INSERT INTO attempted_ack VALUES (NEW.operation_id);
                     SELECT RAISE(FAIL, 'fixture storage failure');
                 END;",
            )
            .unwrap();
            request.receipt.unwrap().settle(true).await;
            let attempted: String = db
                .query_row("SELECT id FROM attempted_ack", [], |row| row.get(0))
                .unwrap();
            assert_eq!(attempted, id);
            assert_eq!(
                turn.history.status(&id).unwrap(),
                MemoryDeliveryStatus::Pending
            );
            assert!(turn.history.recoverable().unwrap().is_empty());

            db.execute_batch("DROP TRIGGER refuse_ack").unwrap();
            let retry = project(&messages, &tools, 32_000).await.unwrap();
            retry.receipt.unwrap().settle(true).await;
            assert!(matches!(
                turn.history.status(&id).unwrap(),
                MemoryDeliveryStatus::Confirmed(_)
            ));
            assert!(turn.history.recoverable().unwrap().is_empty());
        })
        .await;
}

#[tokio::test]
async fn native_reliquary_missing_context_projection_cannot_open_exact_tools() {
    let dir = tempfile::tempdir().unwrap();
    let (turn, mut message) = recall(dir.path(), false);
    let stale = "expired-package";
    turn.state
        .lock()
        .unwrap()
        .results
        .insert("recall".into(), stale.into());
    message.content = Some(json!({"memory_context_pending":stale}).to_string());
    ACTIVE
        .scope(Some(turn), async {
            let request = project(std::slice::from_ref(&message), &schemas(vec![]), 32_000)
                .await
                .unwrap();
            assert_eq!(request.messages.last(), Some(&message));
            assert!(request.receipt.is_none());
            assert!(!request.tools.iter().any(|tool| tool.name == "archive_read"));
        })
        .await;
}

#[test]
fn native_reliquary_saved_request_is_visible_only_in_its_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    crate::session_persistence::SessionPersistence::new(home)
        .ensure_db()
        .unwrap();
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .unwrap()
        .unwrap();
    let current = turn(home);
    let pending = current
        .invoke("create", CREATE, json!({"scope":"phy"}))
        .unwrap();
    let result = AgentResult {
        messages: vec![
            Message::user("Remember that I prefer concise answers."),
            Message::assistant("Noted."),
        ],
        finished_naturally: true,
        ..Default::default()
    };
    let memory = current.capture(&result).unwrap();
    let db = capture::connection(home).unwrap();
    capture::commit(&db, "tool-fixture", &result.messages, &memory).unwrap();
    capture::drain(&profile).unwrap();
    let query = json!({"request_id":pending["request_id"]});
    let other = Turn::open(home, "other", &Caller::Local, "test".into(), (0, false))
        .unwrap()
        .unwrap();
    assert_eq!(
        other.invoke("status", STATUS, query.clone()).unwrap(),
        json!({"status":"pending_or_unavailable"})
    );
    let saved = turn(home).invoke("status", STATUS, query).unwrap();
    let status = current
        .scope
        .instance
        .memory_retention_status(current.scope.rel, memory.retention.unwrap().request, None)
        .unwrap()
        .unwrap();
    assert!(matches!(
        status,
        reliquary_memory::MemoryRetentionStatus::Saved { .. }
    ));
    assert_eq!(saved, serde_json::to_value(status).unwrap());
}
