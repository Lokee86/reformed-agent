//! Admissions after a restart, the stored text, the store's files and lock, and resends: the
//! rest of the admissions tests, with their helpers.

use std::path::Path;

use rusqlite::Connection;

use super::admissions_tests::{
    canonical, create, eventually, gateway, next_event, rows, settled, silent_model, sql, submit,
    CLOSED,
};
use super::*;

pub(super) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// The status and turn generation recorded for submission `input_id`.
fn admission(home: &Path, input_id: &str) -> (String, Option<i64>) {
    Connection::open(home.join("desktop_admissions.db"))
        .unwrap()
        .query_row(
            "SELECT status, generation FROM desktop_admissions WHERE input_id = ?1",
            [input_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

/// Stops a gateway over `home` as a crash does, with submission `s-1` running and `s-2`
/// waiting behind it; answers the session.
pub(super) fn crash_with_a_prompt_waiting(home: &Path) -> String {
    let (model, api) = silent_model();
    let session = runtime().block_on(async {
        let chat = gateway(home, &api);
        let (conn, _events) = canonical(1);
        let session = create(&chat, &conn).await;
        submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
        submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
        session
    });
    drop(model);
    session
}

/// A model that sends back the model each request names, then refuses the request.
fn recording_model() -> (std::sync::mpsc::Receiver<String>, String) {
    use std::io::{BufRead, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}/v1", listener.local_addr().unwrap());
    let (seen, models) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = std::io::BufReader::new(&stream);
            let (mut line, mut length) = (String::new(), 0);
            while reader.read_line(&mut line).unwrap() > 2 {
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap_or_default();
            if let Some(model) = request["model"].as_str() {
                let _ = seen.send(model.to_string());
            }
            let refusal = "HTTP/1.1 400 Bad Request\r\ncontent-length: 2\r\n\
                           content-type: application/json\r\nconnection: close\r\n\r\n{}";
            let _ = (&stream).write_all(refusal.as_bytes());
        }
    });
    (models, api)
}

pub(super) async fn choose(chat: &Arc<Chat>, conn: &Conn, session: &str, model: &str) {
    chat.call(
        conn,
        "config.set",
        json!({"session_id": session, "key": "model", "value": model}),
    )
    .await
    .unwrap();
}

/// A prompt left waiting runs after a restart on the model its session chose, also when the
/// choice changed whilst it waited, as it would have run had the gateway not stopped, and a
/// prompt sent after the last choice is recorded with it.
#[test]
fn a_recovered_prompt_runs_on_the_model_its_session_chose() {
    let home = tempfile::tempdir().unwrap();
    let (silent, api) = silent_model();
    runtime().block_on(async {
        let chat = gateway(home.path(), &api);
        let (conn, _events) = canonical(1);
        let session = create(&chat, &conn).await;
        choose(&chat, &conn, &session, "local:first").await;
        submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
        let queued = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
        assert_eq!(queued["status"], "queued", "{queued}");
        choose(&chat, &conn, &session, "local:chosen").await;
        submit(&chat, &conn, &session, "U3", "s-3").await.unwrap();
    });
    drop(silent);

    let (models, api) = recording_model();
    let model = runtime().block_on(async {
        let _chat = gateway(home.path(), &api);
        // Under parallel Windows CI load, SQLite `synchronous = EXTRA` fsyncs and cold runner
        // startup can exceed 10 s before the recovered prompt posts to `recording_model`.
        tokio::task::spawn_blocking(move || models.recv_timeout(Duration::from_secs(30)))
            .await
            .unwrap()
    });
    assert_eq!(model.as_deref(), Ok("chosen"));
}

/// A prompt left waiting longer than receipts are kept is not run after a restart: it is
/// recorded as failed, with no turn.
#[test]
fn a_prompt_left_waiting_past_the_receipt_window_is_not_run() {
    let home = tempfile::tempdir().unwrap();
    let session = crash_with_a_prompt_waiting(home.path());
    sql(
        home.path(),
        "UPDATE desktop_admissions SET updated_at = updated_at - 8 * 86400 \
         WHERE input_id = 's-2';",
    );
    runtime().block_on(async {
        let chat = gateway(home.path(), CLOSED);
        eventually("the prompt is settled", || {
            admission(home.path(), "s-2").0 == "failed"
        })
        .await;
        let (conn, _events) = canonical(2);
        let receipt = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
        assert_eq!(receipt["outcome"], "failed", "{receipt}");
        let error = receipt["error"].as_str().unwrap_or_default();
        assert!(error.contains("7 days"), "{receipt}");
    });
    assert_eq!(admission(home.path(), "s-2"), ("failed".into(), None));
}

/// A prompt left waiting whose images cannot be read back is not run without them after a
/// restart: it is recorded as failed, with no turn.
#[test]
fn a_recovered_prompt_whose_images_cannot_be_read_back_is_not_run() {
    let home = tempfile::tempdir().unwrap();
    crash_with_a_prompt_waiting(home.path());
    sql(
        home.path(),
        "UPDATE desktop_admissions SET images = 'garbled' WHERE input_id = 's-2';",
    );
    runtime().block_on(async {
        let _chat = gateway(home.path(), CLOSED);
        eventually("the prompt is settled", || {
            admission(home.path(), "s-2").0 == "failed"
        })
        .await;
    });
    assert_eq!(admission(home.path(), "s-2"), ("failed".into(), None));
}

/// A client that resends a prompt on a new connection, after a transport failure, sees its
/// turn's events there as the first connection does.
#[tokio::test]
async fn a_resend_on_a_new_connection_streams_its_turn() {
    let home = tempfile::tempdir().unwrap();
    let (model, api) = silent_model();
    let chat = gateway(home.path(), &api);
    let (conn, _events) = canonical(1);
    let session = create(&chat, &conn).await;
    let first = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let (again, mut resent) = canonical(2);
    let receipt = submit(&chat, &again, &session, "U1", "s-1").await.unwrap();
    assert_eq!(receipt["admission_id"], first["admission_id"], "{receipt}");
    drop(model);
    let complete = next_event(&mut resent, "message.complete").await;
    assert_eq!(
        complete["admission_id"], first["admission_id"],
        "{complete}"
    );
}

/// Two first sends of one submission at once: the prompt runs once and both get its receipt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_sends_of_one_submission_both_get_its_receipt() {
    let home = tempfile::tempdir().unwrap();
    let (_model, api) = silent_model();
    let chat = gateway(home.path(), &api);
    let (conn, _events) = canonical(1);
    let session = create(&chat, &conn).await;
    // The session's queue holds 16 prompts: 1 runs and 15 wait.
    for round in 0..16 {
        let id = format!("s-{round}");
        let sends = [1, 2].map(|n| {
            let (chat, session, id) = (Arc::clone(&chat), session.clone(), id.clone());
            tokio::spawn(async move {
                let (conn, _events) = canonical(round * 2 + n);
                submit(&chat, &conn, &session, "same", &id).await
            })
        });
        let [a, b] = sends;
        let (a, b) = (a.await.unwrap().unwrap(), b.await.unwrap().unwrap());
        assert_eq!(a["admission_id"], b["admission_id"], "{a} {b}");
    }
}

/// Once a prompt's turn has ended, its text is in no file of the store, before and after its
/// row is pruned.
#[tokio::test]
async fn a_settled_prompts_text_is_in_no_file() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    let secret = "SECRET-0123456789abcdef-SECRET";
    let in_a_file = || {
        std::fs::read_dir(home.path())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("desktop_admissions.db")
            })
            .any(|entry| {
                let bytes = std::fs::read(entry.path()).unwrap();
                bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes())
            })
    };
    submit(&chat, &conn, &session, secret, "s-1").await.unwrap();
    next_event(&mut events, "message.complete").await;
    eventually("the outcome is recorded", || settled(home.path())).await;
    assert!(!in_a_file(), "the settled prompt's text is kept");

    sql(
        home.path(),
        "UPDATE desktop_admissions SET updated_at = updated_at - 8 * 86400;",
    );
    submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    next_event(&mut events, "message.complete").await;
    eventually("the old receipt is pruned", || rows(home.path()).len() == 1).await;
    assert!(!in_a_file(), "the pruned prompt's text is kept");
}

/// The store's files are the owner's alone.
#[cfg(unix)]
#[tokio::test]
async fn the_store_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let _chat = gateway(home.path(), CLOSED);
    for name in ["desktop_admissions.db", "desktop_admissions.lock"] {
        let mode = std::fs::metadata(home.path().join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
}

/// A gateway started as the last one stops waits briefly for its lock, then records.
#[tokio::test]
async fn a_gateway_waits_briefly_for_the_last_ones_lock() {
    let home = tempfile::tempdir().unwrap();
    let lock = std::fs::File::create(home.path().join("desktop_admissions.lock")).unwrap();
    lock.lock().unwrap();
    let stopping = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(lock);
    });
    let chat = gateway(home.path(), CLOSED);
    stopping.join().unwrap();
    let (conn, _events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    assert_eq!(rows(home.path()).len(), 1);
}

/// A prompt whose admission was removed whilst it waited (its session deleted) is not run.
#[tokio::test]
async fn a_waiting_prompt_whose_admission_was_removed_is_not_run() {
    let home = tempfile::tempdir().unwrap();
    let (model, api) = silent_model();
    let chat = gateway(home.path(), &api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let second = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    sql(
        home.path(),
        "DELETE FROM desktop_admissions WHERE input_id = 's-2';",
    );
    drop(model);
    next_event(&mut events, "message.complete").await;
    let refused = next_event(&mut events, "message.complete").await;
    assert_eq!(refused["admission_id"], second["admission_id"], "{refused}");
    let error = refused["payload"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("not run"), "{refused}");
}

/// Pruning that fails is housekeeping: the prompt whose start it follows still runs.
#[tokio::test]
async fn a_prune_that_fails_does_not_stop_a_prompt() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U0", "s-0").await.unwrap();
    next_event(&mut events, "message.complete").await;
    eventually("the outcome is recorded", || settled(home.path())).await;
    sql(
        home.path(),
        "UPDATE desktop_admissions SET updated_at = updated_at - 8 * 86400;
         CREATE TRIGGER keep BEFORE DELETE ON desktop_admissions
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    let live = chat.lock_sessions().get(&session).cloned().unwrap();
    let hold = chat.hold(&session, &live).expect("an idle session");
    let queued = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    drop(hold);
    let start = next_event(&mut events, "message.start").await;
    assert_eq!(start["admission_id"], queued["admission_id"], "{start}");
}

/// An empty `submission_id` is no retry key: it is refused.
#[tokio::test]
async fn an_empty_submission_id_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, _events) = canonical(1);
    let session = create(&chat, &conn).await;
    let refused = submit(&chat, &conn, &session, "U1", "").await.unwrap_err();
    assert_eq!(refused.0, 4001, "{}", refused.1);
    assert!(refused.1.contains("submission_id"), "{}", refused.1);
}

/// 2 first sends of one submission, the second reaching the store whilst the first's write
/// waits: the second is refused by the store and answers the first's receipt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_that_loses_the_race_to_record_answers_the_winners_receipt() {
    let home = tempfile::tempdir().unwrap();
    let (_model, api) = silent_model();
    let chat = gateway(home.path(), &api);
    let (conn, _events) = canonical(1);
    let session = create(&chat, &conn).await;
    // Reads go on; the first send's insert waits for this write lock.
    let writer = Connection::open(home.path().join("desktop_admissions.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let sends = [1, 2].map(|n| {
        let (chat, session) = (Arc::clone(&chat), session.clone());
        tokio::spawn(async move {
            let (conn, _events) = canonical(10 + n);
            submit(&chat, &conn, &session, "same", "s-1").await
        })
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    writer.execute_batch("COMMIT;").unwrap();
    let [a, b] = sends;
    let (a, b) = (a.await.unwrap().unwrap(), b.await.unwrap().unwrap());
    assert_eq!(a["admission_id"], b["admission_id"], "{a} {b}");
    assert_eq!(rows(home.path()).len(), 1);
}

/// A model that the session's waiting prompts cannot be recorded to run on is not chosen.
#[tokio::test]
async fn a_model_its_waiting_prompts_cannot_record_is_not_chosen() {
    let home = tempfile::tempdir().unwrap();
    let (_model, api) = silent_model();
    let chat = gateway(home.path(), &api);
    let (conn, _events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    sql(
        home.path(),
        "CREATE TRIGGER no_model BEFORE UPDATE OF model ON desktop_admissions          BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    let refused = chat
        .call(
            &conn,
            "config.set",
            json!({"session_id": session, "key": "model", "value": "local:chosen"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.0, 5001, "{}", refused.1);
    assert!(!refused.1.contains("injected"), "{}", refused.1);
    let live = chat.lock_sessions().get(&session).cloned().unwrap();
    assert_eq!(live.model(), None);
}

/// Every write reaches the disk with its journal's removal, and what a write removes or
/// replaces is overwritten in the file.
#[test]
fn the_store_syncs_each_commit_and_overwrites_what_it_removes() {
    let home = tempfile::tempdir().unwrap();
    let store = admissions::Admissions::claim(home.path()).unwrap();
    let pragma = |name: &str| {
        store
            .with(|db| db.pragma_query_value(None, name, |row| row.get::<_, i64>(0)))
            .unwrap()
    };
    // EXTRA is 3.
    assert_eq!((pragma("synchronous"), pragma("secure_delete")), (3, 1));
}

/// A gateway that stops during recovery, after the started turn became `unknown` and before
/// anything ran, leaves what the next start recovers.
#[test]
fn a_crash_during_recovery_leaves_the_same_prompts_to_recover() {
    let home = tempfile::tempdir().unwrap();
    crash_with_a_prompt_waiting(home.path());
    let recovered = || -> Vec<(Option<String>, String)> {
        admissions::Admissions::claim(home.path())
            .unwrap()
            .recover()
            .unwrap()
            .into_iter()
            .map(|row| (row.input_id, row.status))
            .collect()
    };
    let first = recovered();
    assert_eq!(
        first,
        [
            (Some("s-1".into()), "unknown".into()),
            (Some("s-2".into()), "queued".into())
        ]
    );
    assert_eq!(recovered(), first);
}

/// A waiting prompt whose start cannot be recorded, nor its failure, stays waiting in the
/// store: its client is told it did not run, and it runs once after a restart.
#[test]
fn a_prompt_whose_start_and_failure_cannot_be_recorded_runs_after_a_restart() {
    let home = tempfile::tempdir().unwrap();
    runtime().block_on(async {
        let (model, api) = silent_model();
        let chat = gateway(home.path(), &api);
        let (conn, mut events) = canonical(1);
        let session = create(&chat, &conn).await;
        submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
        let second = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
        sql(
            home.path(),
            "CREATE TRIGGER frozen BEFORE UPDATE ON desktop_admissions              WHEN OLD.input_id = 's-2' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        );
        drop(model);
        next_event(&mut events, "message.complete").await;
        let refused = next_event(&mut events, "message.complete").await;
        assert_eq!(refused["admission_id"], second["admission_id"], "{refused}");
    });
    assert_eq!(admission(home.path(), "s-2"), ("queued".into(), None));
    sql(home.path(), "DROP TRIGGER frozen;");
    runtime().block_on(async {
        let _chat = gateway(home.path(), CLOSED);
        eventually("the prompt runs", || {
            admission(home.path(), "s-2").0 == "failed"
        })
        .await;
    });
    // The session's first turn settled before the restart as generation 1.
    assert_eq!(admission(home.path(), "s-2"), ("failed".into(), Some(2)));
}
