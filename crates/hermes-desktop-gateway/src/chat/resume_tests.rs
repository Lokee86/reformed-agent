//! Exercise the canonical snapshot even when no provider request can run.
use super::admissions_tests::{canonical, create, gateway, rows, CLOSED};
use super::*;

#[tokio::test]
async fn a_cold_resume_checks_the_input_before_restoring_the_session() {
    let home = tempfile::tempdir().unwrap();
    let id = "20261127_080000_a1b2c3";
    SessionPersistence::new(home.path())
        .persist_session(
            id,
            &[Message::user("question"), Message::assistant("answer")],
            Some("m"),
            Some("desktop"),
            None,
            None,
        )
        .unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, _events) = canonical(1);
    let resume = |input: Value| {
        chat.call(
            &conn,
            "session.resume",
            json!({"session_id": id, "submission_id": input}),
        )
    };
    for input in [Value::Null, json!(""), json!("é".repeat(65))] {
        let (code, message) = resume(input).await.unwrap_err();
        assert_eq!(code, 4001);
        assert!(message.contains("submission_id"));
        assert!(!chat.lock_sessions().contains_key(id));
    }
    let snapshot = resume(json!("é".repeat(64))).await.unwrap();
    assert_eq!(snapshot["messages"][1]["content"], "answer");
    assert_eq!(snapshot["running"], false);
    assert!(snapshot.get("submission").is_none());
    assert!(chat.lock_sessions().contains_key(id));
    assert!(rows(home.path()).is_empty());
}

#[tokio::test]
async fn an_unreadable_history_is_not_an_empty_or_unknown_turn() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    std::fs::create_dir(home.path().join("sessions.db")).unwrap();
    let (conn, _events) = canonical(1);
    let id = "20261127_080000_a1b2c3";
    let refused = chat
        .call(
            &conn,
            "session.resume",
            json!({"session_id": id, "submission_id": "ours"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.0, STORAGE_UNAVAILABLE);
    assert!(!chat.lock_sessions().contains_key(id));
    assert!(rows(home.path()).is_empty());
}

fn record_unsaved(chat: &Chat, id: &str) {
    let prompt = Queued {
        owner: 1,
        allow_workspace_instructions: false,
        text: "question".into(),
        images: Vec::new(),
        receipt: "a".into(),
        admission: Some(Box::new(Admission::new(
            chat,
            "a".into(),
            Some("ours".into()),
            "question".into(),
        ))),
        turn_config: Box::default(),
    };
    let store = chat.admissions.get().unwrap();
    store
        .insert(id, &prompt, 1, Some(1), &prompt.turn_config)
        .unwrap();
    store
        .set("a", "completed", None, Some(admissions::UNSAVED_REPLY))
        .unwrap();
}

#[tokio::test]
async fn a_retained_reply_obeys_the_snapshot_input_and_omit_flag() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, _events) = canonical(1);
    let id = create(&chat, &conn).await;
    record_unsaved(&chat, &id);
    let session = chat.lock_sessions()[&id].clone();
    for (key, answer) in [("a", "retained"), ("b", "other")] {
        session.publish(
            json!({"type": "message.complete", "admission_id": key,
            "payload": {"status": "complete", "text": answer}}),
            None,
        );
    }
    let resume = |input: &str, omit| {
        chat.call(
            &conn,
            "session.resume",
            json!({"session_id": id, "submission_id": input, "omit_messages": omit}),
        )
    };
    let omitted = resume("ours", true).await.unwrap();
    assert_eq!(omitted["submission"]["error"], admissions::UNSAVED_REPLY);
    assert!(omitted["submission"].get("unsaved_reply").is_none());
    let other = resume("other", false).await.unwrap();
    assert!(other.get("submission").is_none());
    let restored = resume("ours", false).await.unwrap();
    assert_eq!(restored["submission"]["unsaved_reply"], "retained");
    assert_eq!(restored["messages"], json!([]));
    assert_eq!(rows(home.path()).len(), 1);
}
