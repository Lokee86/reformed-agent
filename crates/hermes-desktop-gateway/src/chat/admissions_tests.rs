//! Prompts recorded before they are accepted, and what a gateway that starts again does with
//! them: a crash is the runtime dropped with its tasks, no shutdown path run, then a new
//! gateway over the same home.

use std::path::Path;

use rusqlite::Connection;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use super::*;

/// A prompt whose turn panics once it has started (`Turn::run`).
pub(super) const PANIC_TURN: &str = "PANIC-TURN";

/// A model on a closed local port: a turn fails fast.
pub(super) const CLOSED: &str = "http://127.0.0.1:9/v1";

/// A gateway over `home` whose model is at `api`, owning the home's admissions.
pub(super) fn gateway(home: &Path, api: &str) -> Arc<Chat> {
    let chat = unclaimed_gateway(home, api);
    chat.claim_admissions();
    chat
}

/// [`gateway`] before it claims the home's admissions.
pub(super) fn unclaimed_gateway(home: &Path, api: &str) -> Arc<Chat> {
    // The scripted model replies never use the workspace index.
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "model:\n  default: m\n  provider: local\nproviders:\n  local:\n    api: {api}\n    \
             name: Local\n    api_mode: chat_completions\nagent:\n  code_index_enabled: false\n"
        ),
    )
    .unwrap();
    Arc::new(Chat::new(
        hermes_config::load_config(home.to_str()).unwrap(),
    ))
}

/// A model that never answers: its listener accepts nothing, so a turn waits until it closes.
pub(super) fn silent_model() -> (std::net::TcpListener, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}/v1", listener.local_addr().unwrap());
    (listener, api)
}

pub(super) fn canonical(id: u64) -> (Conn, UnboundedReceiver<Outgoing>) {
    let (outbox, events) = unbounded_channel();
    (Conn::new(id, outbox, true), events)
}

pub(super) async fn create(chat: &Arc<Chat>, conn: &Conn) -> String {
    let snapshot = chat
        .call(
            conn,
            "session.create",
            json!({"request_id": uuid::Uuid::new_v4().to_string()}),
        )
        .await
        .unwrap();
    snapshot["session_id"].as_str().unwrap().to_string()
}

pub(super) async fn submit(
    chat: &Arc<Chat>,
    conn: &Conn,
    session: &str,
    text: &str,
    submission: &str,
) -> Result<Value, RpcError> {
    chat.call(
        conn,
        "prompt.submit",
        json!({"session_id": session, "text": text, "submission_id": submission}),
    )
    .await
}

/// The next event of type `kind`, skipping others.
pub(super) async fn next_event(events: &mut UnboundedReceiver<Outgoing>, kind: &str) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .unwrap_or_else(|_| panic!("a {kind} event within 10 s"))
            .expect("the session streams");
        let params = serde_json::from_str::<Value>(&frame.text).unwrap()["params"].clone();
        if params["type"] == kind {
            return params;
        }
    }
}

/// Each recorded admission's submission id, status and generation, in admission order.
pub(super) fn rows(home: &Path) -> Vec<(String, String, Option<i64>)> {
    let db = Connection::open(home.join("desktop_admissions.db")).unwrap();
    let mut rows = db
        .prepare(
            "SELECT input_id, status, generation FROM desktop_admissions \
             ORDER BY session_id, sequence",
        )
        .unwrap();
    rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

pub(super) fn sql(home: &Path, statement: &str) {
    Connection::open(home.join("desktop_admissions.db"))
        .unwrap()
        .execute_batch(statement)
        .unwrap();
}

/// Waits until `done` holds, for up to 10 seconds.
pub(super) async fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what} within 10 s");
}

pub(super) fn settled(home: &Path) -> bool {
    rows(home)
        .iter()
        .all(|(_, status, _)| status != "queued" && status != "started")
}

#[tokio::test]
async fn a_failure_before_dispatch_publishes_its_receipt_with_the_final_cursor() {
    let home = tempfile::tempdir().unwrap();
    let chat = Arc::new(Chat::new(GatewayConfig {
        home_dir: Some(home.path().display().to_string()),
        model: None,
        ..GatewayConfig::default()
    }));
    chat.claim_admissions();
    let (conn, mut events) = canonical(1);
    let id = create(&chat, &conn).await;
    let session = chat.lock_sessions()[&id].clone();
    let reading = session.publication.lock().await;

    let first = submit(&chat, &conn, &id, "U1", "s-1").await.unwrap();
    let started = next_event(&mut events, "message.start").await;
    assert_eq!(started["admission_id"], first["admission_id"]);
    assert_eq!(
        rows(home.path()),
        [("s-1".into(), "started".into(), Some(1))]
    );
    let before = session.events_since(0);
    assert!(before
        .events
        .iter()
        .all(|e| e["type"] != "message.complete"));
    drop(reading);

    let complete = next_event(&mut events, "message.complete").await;
    assert_eq!(complete["admission_id"], first["admission_id"]);
    assert_eq!(complete["payload"]["status"], "error");
    let snapshot = chat
        .call(
            &conn,
            "session.resume",
            json!({"session_id": id, "submission_id": "s-1"}),
        )
        .await
        .unwrap();
    assert_eq!(
        snapshot["submission"]["admission_id"],
        first["admission_id"]
    );
    assert_eq!(snapshot["submission"]["outcome"], "failed");
    assert_eq!(snapshot["pending"], json!([]));
    assert_eq!(
        rows(home.path()),
        [("s-1".into(), "failed".into(), Some(1))]
    );
    let after = session.events_since(before.latest_seq);
    assert_eq!(snapshot["last_sequence"], after.latest_seq);
    assert_eq!(after.events[0], complete);
}

/// The stock desktop resends a prompt with the same `submission_id` after a transport failure:
/// it gets the first receipt back, as the admission now stands, and the prompt runs once.
#[tokio::test]
async fn a_retried_submission_gets_its_receipt_and_runs_once() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    let first = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let again = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    assert_eq!(again["admission_id"], first["admission_id"], "{again}");
    assert_eq!(again["sequence"], first["sequence"], "{again}");
    assert_eq!(again["ref"]["session_id"], session.as_str(), "{again}");

    next_event(&mut events, "message.complete").await;
    eventually("the outcome is recorded", || settled(home.path())).await;
    let late = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    assert_eq!(late["admission_id"], first["admission_id"], "{late}");
    assert_eq!(late["status"], "terminal");
    assert_eq!(late["outcome"], "failed");
    assert_eq!(late["execution_generation"], 1);

    let resume = |input: &str| {
        chat.call(
            &conn,
            "session.resume",
            json!({"session_id": session, "submission_id": input}),
        )
    };
    let resumed = resume("s-1").await.unwrap();
    assert_eq!(resumed["submission"]["admission_id"], first["admission_id"]);
    assert_eq!(resumed["submission"]["input_id"], "s-1");
    assert_eq!(resumed["submission"]["outcome"], "failed");
    assert_eq!(resumed["pending"], json!([]));
    let absent = resume("new-id").await.unwrap();
    assert!(absent.get("submission").is_none());
    let other = submit(&chat, &conn, &session, "different", "s-1").await;
    assert!(
        other
            .as_ref()
            .is_err_and(|(_, m)| m.contains("submission_id")),
        "{other:?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let starts = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|frame| frame.text.contains("message.start"))
        .count();
    assert_eq!(starts, 0, "no second run");
    assert_eq!(rows(home.path()).len(), 1);
}

/// A prompt whose admission cannot be written is refused, so the client never holds an
/// acceptance the gateway would lose; the session stays idle for the next one.
#[tokio::test]
async fn a_prompt_the_store_cannot_record_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let (_model, api) = silent_model();
    let chat = gateway(home.path(), &api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON desktop_admissions \
                  BEGIN SELECT RAISE(ABORT, 'disk full'); END;";
    sql(home.path(), refuse);
    let refused = submit(&chat, &conn, &session, "U1", "s-1")
        .await
        .unwrap_err();
    assert_eq!(refused.0, 5001, "{}", refused.1);
    // The store's own message, which can name a path, stays in the gateway's log.
    assert!(!refused.1.contains("disk full"), "{}", refused.1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(events.try_recv().is_err(), "nothing ran");

    sql(home.path(), "DROP TRIGGER refuse;");
    let taken = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    assert_eq!(taken["status"], "started", "{taken}");

    // Behind the running turn, too, a prompt that cannot be recorded is not queued.
    sql(home.path(), refuse);
    let refused = submit(&chat, &conn, &session, "U2", "s-2")
        .await
        .unwrap_err();
    assert_eq!(refused.0, 5001, "{}", refused.1);
    sql(home.path(), "DROP TRIGGER refuse;");
    let queued = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    assert_eq!(
        (&queued["status"], &queued["sequence"]),
        (&json!("queued"), &json!(2))
    );
}

/// A queued prompt whose start cannot be written is not run: its client gets an error, it is
/// recorded as failed, and the prompt behind it runs.
#[tokio::test]
async fn a_prompt_whose_start_cannot_be_recorded_is_not_run_and_the_next_runs() {
    let home = tempfile::tempdir().unwrap();
    let (model, api) = silent_model();
    let chat = gateway(home.path(), &api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let second = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    let third = submit(&chat, &conn, &session, "U3", "s-3").await.unwrap();
    assert_eq!(second["status"], "queued", "{second}");
    sql(
        home.path(),
        "CREATE TRIGGER no_start BEFORE UPDATE ON desktop_admissions \
         WHEN NEW.status = 'started' AND OLD.text = 'U2' \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    drop(model);

    next_event(&mut events, "message.complete").await;
    let refused = next_event(&mut events, "message.complete").await;
    assert_eq!(refused["admission_id"], second["admission_id"], "{refused}");
    assert_eq!(refused["payload"]["status"], "error", "{refused}");
    let error = refused["payload"]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("not run") && !error.contains("injected"),
        "{refused}"
    );
    let started = next_event(&mut events, "message.start").await;
    assert_eq!(started["admission_id"], third["admission_id"], "{started}");

    eventually("every outcome is recorded", || settled(home.path())).await;
    let recorded = rows(home.path());
    assert_eq!(recorded[1], ("s-2".into(), "failed".into(), None));
    assert_eq!(recorded[2].1, "failed");
    assert_eq!(recorded[2].2, Some(3), "{recorded:?}");
}

/// A turn whose outcome cannot be written still answers its client; its admission stays
/// `started`, so a gateway that starts again reports it `unknown` rather than running it again.
#[tokio::test]
async fn a_turn_whose_outcome_cannot_be_recorded_is_unknown_after_a_restart() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    sql(
        home.path(),
        "CREATE TRIGGER no_outcome BEFORE UPDATE ON desktop_admissions \
         WHEN NEW.status IN ('completed', 'failed') \
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    let first = submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let complete = next_event(&mut events, "message.complete").await;
    assert_eq!(complete["payload"]["status"], "error", "{complete}");
    eventually("the runner ends", || Arc::strong_count(&chat) == 1).await;
    assert_eq!(rows(home.path())[0].1, "started");
    drop(chat);

    let chat = gateway(home.path(), CLOSED);
    let (conn, _events) = canonical(2);
    let snapshot = chat
        .call(&conn, "session.resume", json!({"session_id": session}))
        .await
        .unwrap();
    let pending = &snapshot["pending"][0];
    assert_eq!(pending["admission_id"], first["admission_id"], "{snapshot}");
    assert_eq!(pending["status"], "unknown", "{snapshot}");
    assert_eq!(pending["execution_generation"], 1, "{snapshot}");
    assert_eq!(rows(home.path())[0].1, "unknown");
}

/// A crash with a turn mid-flight and prompts queued behind it: the started turn is reported
/// `unknown` and never run again, and the queued prompts run once each, in order, after the
/// gateway starts again.
#[test]
fn after_a_crash_queued_prompts_run_in_order_and_the_started_turn_is_unknown() {
    let home = tempfile::tempdir().unwrap();
    let (model, api) = silent_model();
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let crashed = runtime();
    let (session, receipts) = crashed.block_on(async {
        let chat = gateway(home.path(), &api);
        let (conn, _events) = canonical(1);
        let session = create(&chat, &conn).await;
        let mut receipts = Vec::new();
        for n in 1..=3 {
            if n == 3 {
                // The last prompt takes an image, which must come back with it.
                use base64::Engine as _;
                let png = [
                    &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..],
                    b"image",
                ]
                .concat();
                let png = base64::engine::general_purpose::STANDARD.encode(png);
                chat.call(
                    &conn,
                    "image.attach_bytes",
                    json!({"session_id": session, "content_base64": png}),
                )
                .await
                .unwrap();
            }
            let text = format!("U{n}");
            let submission = format!("s-{n}");
            receipts.push(
                submit(&chat, &conn, &session, &text, &submission)
                    .await
                    .unwrap(),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        (session, receipts)
    });
    drop(crashed);
    drop(model);

    // The store, reopened, holds what the client was told.
    let started = |n: i64| ("s-1".to_string(), "started".to_string(), Some(n));
    let queued = |id: &str| (id.to_string(), "queued".to_string(), None);
    assert_eq!(
        rows(home.path()),
        [started(1), queued("s-2"), queued("s-3")]
    );

    runtime().block_on(async {
        let chat = gateway(home.path(), CLOSED);
        let (conn, mut events) = canonical(2);
        let snapshot = chat
            .call(&conn, "session.resume", json!({"session_id": session}))
            .await
            .unwrap();
        let pending: Vec<(&Value, &Value)> = snapshot["pending"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (&row["admission_id"], &row["status"]))
            .collect();
        assert_eq!(
            pending,
            [
                (&receipts[0]["admission_id"], &json!("unknown")),
                (&receipts[1]["admission_id"], &json!("queued")),
                (&receipts[2]["admission_id"], &json!("queued")),
            ],
            "{snapshot}"
        );
        for receipt in &receipts[1..] {
            let start = next_event(&mut events, "message.start").await;
            assert_eq!(start["admission_id"], receipt["admission_id"], "{start}");
            next_event(&mut events, "message.complete").await;
        }
        eventually("every outcome is recorded", || {
            rows(home.path())
                .iter()
                .all(|(_, s, _)| s != "queued" && s != "started")
        })
        .await;
        let retried = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
        assert_eq!(
            retried["admission_id"], receipts[1]["admission_id"],
            "{retried}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok())
                .any(|frame| frame.text.contains("message.start")),
            "nothing ran again"
        );
        let saved = chat.history(&session).unwrap().unwrap();
        assert!(
            saved.iter().any(|row| {
                row["content"].as_str().is_some_and(|text| {
                    text.starts_with("U3") && text.contains("[Image attached at:")
                })
            }),
            "{saved:?}"
        );
    });
    let unknown = ("s-1".to_string(), "unknown".to_string(), Some(1));
    let failed = |id: &str, n| (id.to_string(), "failed".to_string(), Some(n));
    assert_eq!(
        rows(home.path()),
        [unknown, failed("s-2", 2), failed("s-3", 3)]
    );
}

/// A turn that panics records its outcome and answers its client with an error, and the
/// prompt queued behind it still runs.
#[tokio::test]
async fn a_turn_that_panics_records_its_outcome_and_the_next_prompt_runs() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    let live = chat.lock_sessions().get(&session).cloned().unwrap();
    let hold = chat.hold(&session, &live).expect("an idle session");
    let panics = submit(&chat, &conn, &session, PANIC_TURN, "s-1")
        .await
        .unwrap();
    let next = submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    drop(hold);

    let complete = next_event(&mut events, "message.complete").await;
    assert_eq!(
        complete["admission_id"], panics["admission_id"],
        "{complete}"
    );
    assert_eq!(complete["payload"]["status"], "error", "{complete}");
    let start = next_event(&mut events, "message.start").await;
    assert_eq!(start["admission_id"], next["admission_id"], "{start}");
    next_event(&mut events, "message.complete").await;
    eventually("every outcome is recorded", || settled(home.path())).await;
    assert_eq!(
        rows(home.path()),
        [
            ("s-1".to_string(), "failed".to_string(), Some(1)),
            ("s-2".to_string(), "failed".to_string(), Some(2)),
        ]
    );
}

/// The test clock of [`settled_receipts_are_kept_7_days_and_at_most_1024`].
static NOW: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1_800_000_000);

fn test_now() -> i64 {
    NOW.load(std::sync::atomic::Ordering::SeqCst)
}

/// Settled admissions are kept for 7 days and at most 1,024 of them; waiting ones are kept.
#[test]
fn settled_receipts_are_kept_7_days_and_at_most_1024() {
    let home = tempfile::tempdir().unwrap();
    let mut store = admissions::Admissions::claim(home.path()).unwrap();
    store.now = test_now;
    let advance = |seconds| NOW.fetch_add(seconds, std::sync::atomic::Ordering::SeqCst);
    let prompt = |n: u64| Queued {
        owner: 0,
        allow_workspace_instructions: false,
        text: format!("U{n}"),
        images: Vec::new(),
        admission: None,
        receipt: format!("a{n}"),
        turn_config: Box::default(),
    };
    let ids = || -> Vec<String> {
        store
            .with(|db| {
                db.prepare("SELECT admission_id FROM desktop_admissions ORDER BY rowid")?
                    .query_map([], |row| row.get(0))?
                    .collect()
            })
            .unwrap()
    };
    let cfg = super::defaults::TurnModelConfig::default();
    store.insert("s", &prompt(1), 1, Some(1), &cfg).unwrap();
    store.set("a1", "completed", None, None).unwrap();
    store.insert("s", &prompt(2), 2, None, &cfg).unwrap();
    advance(admissions::KEEP_SECONDS);
    store.prune().unwrap();
    assert_eq!(ids(), ["a1", "a2"], "kept for exactly 7 days");
    advance(1);
    store.prune().unwrap();
    assert_eq!(ids(), ["a2"], "pruned after 7 days; a waiting one is kept");

    let mut seed = String::from("BEGIN;");
    for n in 3..=admissions::KEEP_RECEIPTS + 3 {
        seed.push_str(&format!(
            "INSERT INTO desktop_admissions (admission_id, session_id, canonical, sequence,              text, images, status, updated_at, digest)              VALUES ('a{n}', 's', 0, {n}, '', '[]', 'failed', {}, '');",
            test_now()
        ));
    }
    seed.push_str("COMMIT;");
    store.with(|db| db.execute_batch(&seed)).unwrap();
    store.prune().unwrap();
    let kept = ids();
    assert_eq!(kept.len(), admissions::KEEP_RECEIPTS as usize + 1);
    assert_eq!(&kept[..2], ["a2", "a4"], "the oldest receipt goes first");
}

/// Only one gateway records a home's prompts: a second one on the same home, or one that
/// cannot open the lock, keeps its prompts in memory and touches no row.
#[tokio::test]
async fn a_gateway_that_does_not_own_the_home_records_nothing() {
    let home = tempfile::tempdir().unwrap();
    let first = gateway(home.path(), CLOSED);
    let second = gateway(home.path(), CLOSED);
    let (conn, _events) = canonical(1);
    let session = create(&first, &conn).await;
    submit(&first, &conn, &session, "U1", "s-1").await.unwrap();
    let session = create(&second, &conn).await;
    submit(&second, &conn, &session, "U2", "s-2").await.unwrap();
    let texts: Vec<String> = rows(home.path()).into_iter().map(|r| r.0).collect();
    assert_eq!(texts, ["s-1"]);

    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::create_dir(elsewhere.path().join("desktop_admissions.lock")).unwrap();
    let third = gateway(elsewhere.path(), CLOSED);
    let session = create(&third, &conn).await;
    submit(&third, &conn, &session, "U3", "s-3").await.unwrap();
}

/// A store that cannot be read at start-up is not used for this run: the gateway, which still
/// owns the home, keeps its prompts in memory, as one that does not own the home does.
#[tokio::test]
async fn a_store_unreadable_at_start_up_keeps_prompts_in_memory() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("desktop_admissions.db")).unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (outbox, _events) = unbounded_channel();
    let legacy = Conn::new(1, outbox, false);
    let session = chat.create(&legacy)["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    chat.call(
        &legacy,
        "prompt.submit",
        json!({"session_id": session, "text": "U1"}),
    )
    .await
    .unwrap();
    let (conn, _events) = canonical(2);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
}

#[test]
fn remove_session_and_schema_upgrade_propagate_non_ignored_sqlite_errors() {
    // 1. Non-"no such table" failure deleting from desktop_session_defaults propagates.
    let home = tempfile::tempdir().unwrap();
    let store = admissions::Admissions::claim(home.path()).unwrap();
    store
        .with(|db| {
            db.execute_batch(
                "CREATE TRIGGER block_defaults_delete \
                 BEFORE DELETE ON desktop_session_defaults \
                 BEGIN SELECT RAISE(ABORT, 'delete blocked'); END;",
            )?;
            db.execute(
                "INSERT INTO desktop_session_defaults (session_id, model, reasoning_effort, settings_revision, updated_at) \
                 VALUES ('s-blocked', 'openai:gpt-5.4', NULL, 1, 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);
    let err = crate::chat::forget_admissions(home.path(), "s-blocked").unwrap_err();
    assert!(err.contains("delete blocked"), "unexpected error: {err}");

    // 2. Non-"duplicate column name" failure during ALTER TABLE migration propagates:
    //    pre-M1 schema (no reasoning_effort column) on a read-only database lets SCHEMA's
    //    IF NOT EXISTS statements pass as no-ops, then fails ALTER TABLE with readonly error.
    let ro_home = tempfile::tempdir().unwrap();
    let db_path = ro_home.path().join("desktop_admissions.db");
    {
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE desktop_admissions (
                admission_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, input_id TEXT,
                canonical INTEGER NOT NULL, sequence INTEGER NOT NULL, text TEXT NOT NULL,
                images TEXT NOT NULL, status TEXT NOT NULL, generation INTEGER,
                updated_at INTEGER NOT NULL, digest TEXT NOT NULL, model TEXT, error TEXT
            );
            CREATE UNIQUE INDEX desktop_admissions_input
                ON desktop_admissions (session_id, input_id);
            CREATE TABLE desktop_session_defaults (
                session_id TEXT PRIMARY KEY,
                model TEXT,
                reasoning_effort TEXT,
                settings_revision INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            );",
        )
        .unwrap();
    }
    let bad_store = admissions::Admissions::claim(ro_home.path()).unwrap();
    let orig_perms = std::fs::metadata(&db_path).unwrap().permissions();
    let mut ro_perms = orig_perms.clone();
    ro_perms.set_readonly(true);
    std::fs::set_permissions(&db_path, ro_perms).unwrap();
    let err = bad_store.with(|_| Ok(())).unwrap_err();
    std::fs::set_permissions(&db_path, orig_perms).unwrap();
    assert!(
        err.contains("readonly"),
        "unexpected migration error: {err}"
    );
    // Once writable again, the same pre-M1 database upgrades cleanly via ALTER TABLE.
    bad_store.with(|_| Ok(())).unwrap();
}
