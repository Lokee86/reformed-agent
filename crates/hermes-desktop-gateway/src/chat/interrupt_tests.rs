//! `session.interrupt`: it stops the running turn, which ends with one `message.complete`
//! whose status is `interrupted`; the prompt's admission settles, so no restart runs it again;
//! and a session with no running turn is left as it was.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::Connection;

use super::admissions_restart_tests::runtime;
use super::admissions_tests::{
    canonical, create, eventually, gateway, next_event, rows, settled, silent_model, submit,
};
use super::*;

/// A scripted model: on each connection `stalls` names (counted from 0) it streams `par` and
/// then waits; on the others it streams `done` and ends.
struct Model {
    api: String,
    connections: Arc<AtomicUsize>,
}

fn chunk(piece: &str, finish: Option<&str>) -> String {
    let chunk = json!({"id": "c", "object": "chat.completion.chunk", "model": "m",
        "choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": finish}]});
    format!("data: {chunk}\n\n")
}

fn answer(mut stream: TcpStream, stall: bool) {
    let mut reader = BufReader::new(&stream);
    let (mut line, mut length) = (String::new(), 0);
    while reader.read_line(&mut line).unwrap() > 2 {
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        line.clear();
    }
    reader.read_exact(&mut vec![0; length]).unwrap();
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let body = if stall {
        chunk("par", None)
    } else {
        chunk("done", None) + &chunk("", Some("stop")) + "data: [DONE]\n\n"
    };
    stream
        .write_all(format!("{head}{body}").as_bytes())
        .unwrap();
    if stall {
        std::thread::sleep(Duration::from_secs(120));
    }
}

fn model(stalls: fn(usize) -> bool) -> Model {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}/v1", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || answer(stream, stalls(n)));
        }
    });
    Model { api, connections }
}

async fn interrupt(chat: &Arc<Chat>, conn: &Conn, session: &str) -> Result<Value, RpcError> {
    chat.call(conn, "session.interrupt", json!({"session_id": session}))
        .await
}

/// The saved user and assistant messages of `session`, as role and text.
fn saved(chat: &Chat, session: &str) -> Vec<(String, String)> {
    chat.history(session)
        .unwrap()
        .unwrap()
        .iter()
        .map(|m| {
            let text = |key: &str| m[key].as_str().unwrap().to_string();
            (text("role"), text("content"))
        })
        .collect()
}

fn statuses(home: &std::path::Path) -> Vec<(String, String)> {
    rows(home)
        .into_iter()
        .map(|(input, status, _)| (input, status))
        .collect()
}

fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// Whether no turn event arrives within a short wait (a turn's end is followed by its
/// `session.info`, which does not count).
async fn quiet(events: &mut tokio::sync::mpsc::UnboundedReceiver<Outgoing>) -> bool {
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::iter::from_fn(|| events.try_recv().ok()).all(|frame| !frame.text.contains("\"message."))
}

/// The stock client's Stop: the running turn ends at once with what streamed so far, the call
/// answers within a second, and the prompt waiting behind it runs.
#[tokio::test]
async fn an_interrupt_stops_the_turn_and_the_next_queued_prompt_runs() {
    let home = tempfile::tempdir().unwrap();
    let model = model(|n| n == 0);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    let first = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let second = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    assert_eq!(second["status"], "queued", "{second}");
    let delta = next_event(&mut events, "message.delta").await;
    assert_eq!(delta["payload"]["text"], "par", "{delta}");

    let began = Instant::now();
    let reply = interrupt(&chat, &conn, &session).await.unwrap();
    assert_eq!(reply, json!({"ok": true}));
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "{:?}",
        began.elapsed()
    );

    let stopped = next_event(&mut events, "message.complete").await;
    let payload = &stopped["payload"];
    assert_eq!(payload["status"], "interrupted", "{stopped}");
    assert_eq!(payload["text"], "par", "{stopped}");
    assert_eq!(payload["partial"], true, "{stopped}");
    assert_eq!(stopped["admission_id"], first["admission_id"], "{stopped}");
    let started = next_event(&mut events, "message.start").await;
    assert_eq!(started["admission_id"], second["admission_id"], "{started}");
    let next = next_event(&mut events, "message.complete").await;
    assert_eq!(next["payload"]["status"], "complete", "{next}");
    assert_eq!(next["payload"]["text"], "done", "{next}");

    // The partial reply is kept with its prompt, as a failed turn keeps what streamed; the
    // interrupted prompt is settled as failed, never left started.
    eventually("both outcomes are recorded", || settled(home.path())).await;
    assert_eq!(
        statuses(home.path()),
        pairs(&[("s-1", "failed"), ("s-2", "completed")])
    );
    assert_eq!(
        saved(&chat, &session),
        pairs(&[
            ("user", "U1"),
            ("assistant", "par"),
            ("user", "U2"),
            ("assistant", "done")
        ])
    );
}

/// A model that has not answered at all does not hold the turn: the stop ends the wait.
#[tokio::test]
async fn a_turn_whose_model_has_not_answered_is_stopped() {
    let home = tempfile::tempdir().unwrap();
    let (listener, api) = silent_model();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let chat = gateway(home.path(), &api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    // The turn has sent its request and waits for the answer.
    let (_request, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("the turn reaches the model")
        .unwrap();

    interrupt(&chat, &conn, &session).await.unwrap();
    let stopped = next_event(&mut events, "message.complete").await;
    let payload = &stopped["payload"];
    assert_eq!(payload["status"], "interrupted", "{stopped}");
    assert_eq!(
        (&payload["text"], &payload["partial"]),
        (&json!(""), &json!(false))
    );
    eventually("the outcome is recorded", || settled(home.path())).await;
    assert_eq!(statuses(home.path()), pairs(&[("s-1", "failed")]));
    assert_eq!(saved(&chat, &session), pairs(&[("user", "U1")]));
}

/// Upstream's codes: 4001 for a session the gateway does not have, 4000 for a request that
/// names none.
#[tokio::test]
async fn an_interrupt_names_a_session_the_gateway_has() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), &model(|_| false).api);
    let (conn, _events) = canonical(1);
    let unknown = interrupt(&chat, &conn, "no-such-session").await;
    assert_eq!(unknown.unwrap_err().0, 4001);
    for params in [json!({}), json!({"session_id": 7}), json!(null)] {
        let refused = chat.call(&conn, "session.interrupt", params).await;
        assert_eq!(refused.unwrap_err().0, 4000);
    }
    // Both wires serve it.
    let (outbox, _legacy) = tokio::sync::mpsc::unbounded_channel();
    let legacy = Conn::new(2, outbox, false);
    let unknown = interrupt(&chat, &legacy, "no-such-session").await;
    assert_eq!(unknown.unwrap_err().0, 4001);
}

/// With no turn running the stop is a no-op that succeeds (the client sends it whenever its
/// own turn ends, and ignores a failure), and it waits for no later turn.
#[tokio::test]
async fn an_interrupt_with_no_running_turn_changes_nothing_and_stops_no_later_turn() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), &model(|_| false).api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    assert_eq!(
        interrupt(&chat, &conn, &session).await.unwrap(),
        json!({"ok": true})
    );
    assert!(quiet(&mut events).await, "nothing was sent");

    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let done = next_event(&mut events, "message.complete").await;
    assert_eq!(done["payload"]["status"], "complete", "{done}");
    eventually("the outcome is recorded", || settled(home.path())).await;
    // After the turn's end, too.
    assert_eq!(
        interrupt(&chat, &conn, &session).await.unwrap(),
        json!({"ok": true})
    );
    assert!(quiet(&mut events).await, "nothing was sent");
    assert_eq!(statuses(home.path()), pairs(&[("s-1", "completed")]));

    submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    let later = next_event(&mut events, "message.complete").await;
    assert_eq!(later["payload"]["status"], "complete", "{later}");
}

/// A second stop, sent before the first has taken effect, ends nothing more: the prompt behind
/// the stopped turn runs to its end.
#[tokio::test]
async fn a_second_interrupt_does_not_stop_the_next_turn() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), &model(|n| n == 0).api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    next_event(&mut events, "message.delta").await;

    // Neither call waits, so the stopped turn has not yet ended when the second is made.
    let both = (
        interrupt(&chat, &conn, &session).await,
        interrupt(&chat, &conn, &session).await,
    );
    assert_eq!(both.0.unwrap(), json!({"ok": true}));
    assert_eq!(both.1.unwrap(), json!({"ok": true}));
    let one = next_event(&mut events, "message.complete").await;
    let two = next_event(&mut events, "message.complete").await;
    assert_eq!(one["payload"]["status"], "interrupted", "{one}");
    assert_eq!(two["payload"]["status"], "complete", "{two}");
    assert!(quiet(&mut events).await, "exactly one end for each turn");
}

/// An interrupt that arrives once the model has answered, whilst the reply is being saved, does
/// not undo the turn: it ends once, complete, and its reply is saved.
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "the held write lock is what keeps the turn in its save"
)]
async fn an_interrupt_that_races_the_turns_own_end_leaves_one_complete() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), &model(|_| false).api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    // The reply cannot be saved whilst the test holds the sessions database's writes.
    let writes = Arc::clone(&chat.writes);
    let held = writes.lock().unwrap();
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let delta = next_event(&mut events, "message.delta").await;
    assert_eq!(delta["payload"]["text"], "done", "{delta}");

    assert_eq!(
        interrupt(&chat, &conn, &session).await.unwrap(),
        json!({"ok": true})
    );
    drop(held);
    let end = next_event(&mut events, "message.complete").await;
    assert_eq!(end["payload"]["status"], "complete", "{end}");
    assert_eq!(end["payload"]["text"], "done", "{end}");
    assert!(quiet(&mut events).await, "one end only");
    eventually("the outcome is recorded", || settled(home.path())).await;
    assert_eq!(statuses(home.path()), pairs(&[("s-1", "completed")]));
    assert_eq!(
        saved(&chat, &session),
        pairs(&[("user", "U1"), ("assistant", "done")])
    );
}

/// The gateway has one credential, so every connection holding it may stop any session it can
/// name; the stop reaches the connections that stream the session, not the one that sent it.
#[tokio::test]
async fn another_connection_with_the_credential_can_stop_the_session() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), &model(|n| n == 0).api);
    let (owner, mut owner_events) = canonical(1);
    let (other, mut other_events) = canonical(2);
    let session = create(&chat, &owner).await;
    submit(&chat, &owner, &session, "U1", "s-1").await.unwrap();
    next_event(&mut owner_events, "message.delta").await;

    assert_eq!(
        interrupt(&chat, &other, &session).await.unwrap(),
        json!({"ok": true})
    );
    let stopped = next_event(&mut owner_events, "message.complete").await;
    assert_eq!(stopped["payload"]["status"], "interrupted", "{stopped}");
    assert!(
        quiet(&mut other_events).await,
        "the sender did not subscribe"
    );
}

/// A restart does not run an interrupted prompt again, or report it unknown: its admission
/// was settled when the turn ended.
#[test]
fn a_restarted_gateway_does_not_run_an_interrupted_prompt() {
    let home = tempfile::tempdir().unwrap();
    let model = model(|n| n == 0);
    let session = runtime().block_on(async {
        let chat = gateway(home.path(), &model.api);
        let (conn, mut events) = canonical(1);
        let session = create(&chat, &conn).await;
        submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
        next_event(&mut events, "message.delta").await;
        interrupt(&chat, &conn, &session).await.unwrap();
        next_event(&mut events, "message.complete").await;
        eventually("the outcome is recorded", || settled(home.path())).await;
        session
    });
    runtime().block_on(async {
        let chat = gateway(home.path(), &model.api);
        let (conn, _events) = canonical(2);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let receipt = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
        assert_eq!(receipt["status"], "terminal", "{receipt}");
        assert_eq!(receipt["outcome"], "failed", "{receipt}");
    });
    assert_eq!(
        model.connections.load(Ordering::SeqCst),
        1,
        "the model was asked once"
    );
    assert_eq!(statuses(home.path()), pairs(&[("s-1", "failed")]));
}

/// A turn stopped when its partial reply cannot be saved still ends interrupted, and says so.
#[tokio::test]
async fn an_interrupted_turn_whose_prompt_cannot_be_saved_says_so() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), &model(|n| n == 1).api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    next_event(&mut events, "message.complete").await;
    eventually("the outcome is recorded", || settled(home.path())).await;
    Connection::open(home.path().join("sessions.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER no_save BEFORE INSERT ON messages \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();

    submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    next_event(&mut events, "message.delta").await;
    interrupt(&chat, &conn, &session).await.unwrap();
    let stopped = next_event(&mut events, "message.complete").await;
    assert_eq!(stopped["payload"]["status"], "interrupted", "{stopped}");
    let warning = stopped["payload"]["warning"].as_str().unwrap_or_default();
    assert!(warning.contains("was not saved"), "{stopped}");
}

/// The save error after a stop reaches the warning whole, also when it ends with its own
/// bracket, as an operating system error does.
#[test]
fn a_stopped_turns_warning_keeps_the_save_errors_own_brackets() {
    let error = format!(
        "{} (the prompt was not saved: No space left on device (os error 28))",
        interrupt::STOPPED
    );
    let payload = interrupt::stopped(&error, "par").expect("a stopped turn");
    assert_eq!(payload["status"], "interrupted");
    assert_eq!(
        payload["warning"],
        "the prompt was not saved: No space left on device (os error 28)"
    );
    let plain = interrupt::stopped(interrupt::STOPPED, "").expect("a stopped turn");
    assert!(plain.get("warning").is_none(), "{plain}");
}

/// Only the stop's own error reads as a stop: another failure whose words happen to begin
/// the same way stays an error.
#[test]
fn a_failure_that_only_begins_like_a_stop_is_not_one() {
    assert!(interrupt::stopped("interrupted by the provider", "").is_none());
    assert!(interrupt::stopped("interrupted (provider disconnected)", "").is_none());
    assert!(interrupt::stopped("interrupted(", "").is_none());
}
