//! The code index turns reuse: a turn reads only the files changed since the last, not the
//! whole working folder (the test process's folder, this crate's).

use super::admissions_tests::{
    canonical, create, eventually, next_event, settled, silent_model, submit, CLOSED,
};
use super::*;

/// A gateway over `home` whose model is at `api`, with the code index on.
fn indexing_gateway(home: &std::path::Path, api: &str) -> Arc<Chat> {
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "model:\n  default: m\n  provider: local\nproviders:\n  local:\n    api: {api}\n    \
             name: Local\n    api_mode: chat_completions\n"
        ),
    )
    .unwrap();
    let chat = Arc::new(Chat::new(
        hermes_config::load_config(home.to_str()).unwrap(),
    ));
    chat.claim_admissions();
    chat
}

fn kept(chat: &Chat) -> Option<Arc<Mutex<CodeIndex>>> {
    chat.code_index.lock().unwrap().clone()
}

#[tokio::test]
async fn a_second_turn_refreshes_the_first_turns_index_reading_no_unchanged_file() {
    let home = tempfile::tempdir().unwrap();
    let chat = indexing_gateway(home.path(), CLOSED);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;

    let mut turns = Vec::new();
    for (text, submission) in [("U1", "s-1"), ("U2", "s-2")] {
        submit(&chat, &conn, &session, text, submission)
            .await
            .unwrap();
        next_event(&mut events, "message.complete").await;
        eventually("the turn is recorded", || settled(home.path())).await;
        let index = kept(&chat).expect("a kept index");
        let stats = index.lock().unwrap().last_stats().clone();
        turns.push((index, stats));
    }
    let [(first, read), (second, refreshed)] = <[_; 2]>::try_from(turns).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(
        read.files_read > 0 && read.files_read == read.files_scanned,
        "{read:?}"
    );
    assert_eq!(refreshed.files_read, 0, "{refreshed:?}");
    assert_eq!(refreshed.files_indexed, read.files_indexed);
}

/// A turn takes the index until it ends, so a turn that overlaps it (another session's) cannot
/// refresh the index whilst this one reads it, and builds its own instead.
#[tokio::test]
async fn a_running_turn_holds_the_index_until_it_ends() {
    let home = tempfile::tempdir().unwrap();
    let (listener, api) = silent_model();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let chat = indexing_gateway(home.path(), &api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;

    let mut first = None;
    for submission in ["s-1", "s-2"] {
        submit(&chat, &conn, &session, "U", submission)
            .await
            .unwrap();
        // The turn has refreshed its index and waits for the model.
        let (_request, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("the turn reaches the model")
            .unwrap();
        assert!(kept(&chat).is_none(), "{submission}: the index is taken");
        chat.call(&conn, "session.interrupt", json!({"session_id": session}))
            .await
            .unwrap();
        next_event(&mut events, "message.complete").await;
        eventually("the turn is recorded", || settled(home.path())).await;
        eventually("the index is back", || kept(&chat).is_some()).await;
        let index = kept(&chat).unwrap();
        let first = first.get_or_insert_with(|| Arc::clone(&index));
        assert!(Arc::ptr_eq(first, &index), "{submission}");
    }
}
