use super::*;
use crate::chat::{
    admissions_tests::{unclaimed_gateway, CLOSED},
    Conn, Message, SessionPersistence,
};

fn save(store: &SessionPersistence, rows: &[Message]) {
    store
        .persist_session("cold", rows, Some("m"), Some("desktop"), None, None)
        .unwrap();
}

#[tokio::test]
async fn cold_resume_requires_an_active_visible_message() {
    let home = tempfile::tempdir().unwrap();
    let chat = unclaimed_gateway(home.path(), CLOSED);
    let store = SessionPersistence::new(home.path());
    let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
    let conn = Conn::new(1, outbox, false);
    let resume = |id: &str| chat.call(&conn, "session.resume", json!({"session_id": id}));
    let missing = (RESUME_NOT_FOUND, "session not found".to_string());
    assert_eq!(resume("../bad").await.unwrap_err(), missing);
    assert!(!store.db_path().exists());
    assert_eq!(resume("cold").await.unwrap_err(), missing);
    save(
        &store,
        &[
            Message::system("hidden"),
            Message::tool_result("call", "tool"),
            Message::user("old"),
        ],
    );
    let db = rusqlite::Connection::open(store.db_path()).unwrap();
    db.execute_batch("UPDATE messages SET active = 0 WHERE content = 'old'")
        .unwrap();
    assert_eq!(resume("cold").await.unwrap_err(), missing);
    assert!(!chat.lock_sessions().contains_key("cold"));
    db.execute_batch("UPDATE messages SET role = 'future', tool_calls = '{' WHERE role = 'tool'")
        .unwrap();
    let reply = resume("cold").await.unwrap();
    assert_eq!(
        reply["messages"],
        json!([{
            "session_id": "cold", "id": 2, "role": "user", "content": "tool", "text": "tool"
        }])
    );
}

#[tokio::test]
async fn cold_resume_checks_even_hidden_rows_after_a_match_before_subscribing() {
    let home = tempfile::tempdir().unwrap();
    let chat = unclaimed_gateway(home.path(), CLOSED);
    let store = SessionPersistence::new(home.path());
    save(
        &store,
        &[Message::assistant("first"), Message::system("last")],
    );
    assert!(store.has_chat_messages("cold").unwrap());
    let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
    let conn = Conn::new(1, outbox, false);
    let db = rusqlite::Connection::open(store.db_path()).unwrap();
    for assignment in [
        "role = x'ff'",
        "content = x'ff'",
        "tool_call_id = x'ff'",
        "name = x'ff'",
        "tool_calls = x'ff'",
        "reasoning_content = CAST(x'ff' AS TEXT)",
    ] {
        save(
            &store,
            &[Message::assistant("first"), Message::system("last")],
        );
        db.execute_batch(&format!(
            "UPDATE messages SET {assignment} WHERE role = 'system'"
        ))
        .unwrap();
        let expected = saved_rows(&chat, "cold").await.unwrap_err();
        assert_eq!(expected.0, RESUME_STORAGE);
        let result = chat
            .call(&conn, "session.resume", json!({"session_id": "cold"}))
            .await;
        assert_eq!(result.unwrap_err(), expected, "{assignment}");
        assert!(!chat.lock_sessions().contains_key("cold"));
    }
}

// Queue a barrier on a runtime's only blocking worker. The next store read cannot
// start until the sender drops. Reaching the barrier completes all earlier reads.
fn hold_worker() -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || {
        entered.send(()).unwrap();
        let _ = wait.recv();
    });
    (ready, release)
}

#[test]
fn cold_resume_takes_a_racing_live_session_and_reads_after_subscribing() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let home = tempfile::tempdir().unwrap();
            let chat = unclaimed_gateway(home.path(), CLOSED);
            let store = SessionPersistence::new(home.path());
            let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
            let conn = Conn::new(1, outbox, false);
            let mut resume = chat.call(&conn, "session.resume", json!({"session_id": "cold"}));
            let (ready, first) = hold_worker();
            ready.await.unwrap();
            assert!(futures::poll!(&mut resume).is_pending()); // Admission
            assert!(futures::poll!(&mut resume).is_pending()); // Empty probe queued
            let session = chat.restore_session("cold");
            chat.lock_sessions()
                .insert("cold".into(), Arc::clone(&session));
            let (ready, second) = hold_worker();
            drop(first);
            ready.await.unwrap();
            assert!(futures::poll!(&mut resume).is_pending()); // Subscribed, full read queued
            assert_eq!(session.publish(json!({"type": "test"}), None), 1);
            save(&store, &[Message::user("arrived after subscription")]);
            drop(second);
            let reply = resume.await.unwrap();
            assert_eq!(reply["messages"][0]["text"], "arrived after subscription");
        });
}

#[tokio::test]
async fn a_failed_subscribed_read_keeps_the_subscription() {
    let home = tempfile::tempdir().unwrap();
    let chat = unclaimed_gateway(home.path(), CLOSED);
    let session = chat.restore_session("cold");
    chat.lock_sessions()
        .insert("cold".into(), Arc::clone(&session));
    tokio::fs::create_dir(home.path().join("sessions.db"))
        .await
        .unwrap();
    let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
    let conn = Conn::new(1, outbox, false);
    let result = chat
        .call(&conn, "session.resume", json!({"session_id": "cold"}))
        .await;
    assert_eq!(result.unwrap_err().0, RESUME_STORAGE);
    assert_eq!(session.publish(json!({"type": "test"}), None), 1);
}
