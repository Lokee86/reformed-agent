use std::sync::Arc;

use serde_json::{json, Value};

use super::*;
use crate::chat::{Chat, Conn};

fn test_chat_with_home(home: &std::path::Path, model: Option<&str>) -> Arc<Chat> {
    let mut cfg = hermes_config::load_config(home.to_str()).unwrap();
    cfg.model = model.map(str::to_owned);
    let chat = Arc::new(Chat::new(cfg));
    chat.claim_admissions();
    chat
}

fn new_conn() -> Conn {
    let (outbox, _rx) = tokio::sync::mpsc::unbounded_channel();
    Conn::new(1, outbox, false)
}

#[tokio::test]
async fn session_defaults_update_validates_atomically_and_enforces_revisions() {
    let home = tempfile::tempdir().unwrap();
    let chat = test_chat_with_home(home.path(), Some("openai:gpt-5.4"));
    let conn = new_conn();

    let created = chat.call(&conn, "session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();

    // Initial defaults reflect revision 0 and gateway fallback model.
    let initial = chat
        .call(&conn, "session.defaults.get", json!({ "session_id": sid }))
        .await
        .unwrap();
    assert_eq!(initial["settings_revision"], 0);
    assert_eq!(initial["effective"]["model"], "openai:gpt-5.4");
    assert_eq!(initial["effective"]["reasoning_effort"], Value::Null);
    assert_eq!(initial["applies_from"], "next_admission");

    // Atomic update of both model and reasoning_effort succeeds and increments revision.
    let updated = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "expected_revision": 0,
                "model": "anthropic:claude-opus-4-6",
                "reasoning_effort": "high"
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["settings_revision"], 1);
    assert_eq!(updated["effective"]["model"], "anthropic:claude-opus-4-6");
    assert_eq!(updated["effective"]["reasoning_effort"], "high");
    assert_eq!(updated["applies_from"], "next_admission");

    // Partial update: omit model, change only reasoning_effort.
    let partial = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "expected_revision": 1,
                "reasoning_effort": "max"
            }),
        )
        .await
        .unwrap();
    assert_eq!(partial["settings_revision"], 2);
    assert_eq!(partial["effective"]["model"], "anthropic:claude-opus-4-6");
    assert_eq!(partial["effective"]["reasoning_effort"], "max");

    // Stale expected_revision is rejected with REVISION_CONFLICT and does not mutate state.
    let conflict = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "expected_revision": 1,
                "reasoning_effort": "low"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(conflict.0, REVISION_CONFLICT);

    // Invalid reasoning_effort for candidate model rejects the ENTIRE update atomically
    // (GPT-5.4 does not support "max", so model must NOT change to openai:gpt-5.4).
    let atomic_err = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "expected_revision": 2,
                "model": "openai:gpt-5.4",
                "reasoning_effort": "max"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(atomic_err.0, INVALID_MODEL_CONFIG);

    // Verify state is completely unchanged after conflict + validation rejection.
    let after = chat
        .call(&conn, "session.defaults.get", json!({ "session_id": sid }))
        .await
        .unwrap();
    assert_eq!(after["settings_revision"], 2);
    assert_eq!(after["effective"]["model"], "anthropic:claude-opus-4-6");
    assert_eq!(after["effective"]["reasoning_effort"], "max");

    // Explicit null clears override (both effort and model), and unqualified model canonicalizes.
    let cleared = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "expected_revision": 2,
                "model": null,
                "reasoning_effort": null
            }),
        )
        .await
        .unwrap();
    assert_eq!(cleared["settings_revision"], 3);
    assert_eq!(cleared["effective"]["model"], "openai:gpt-5.4");
    assert_eq!(cleared["effective"]["reasoning_effort"], Value::Null);

    let unqualified = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "expected_revision": null,
                "model": "gpt-5.4"
            }),
        )
        .await
        .unwrap();
    assert_eq!(unqualified["settings_revision"], 4);

    // Simulate SQLite write failure: corrupt desktop_admissions.db -> STORAGE_UNAVAILABLE
    // and in-memory defaults remain unchanged at revision 4.
    std::fs::write(
        home.path().join("desktop_admissions.db"),
        b"not-a-sqlite-db",
    )
    .unwrap();
    let io_err = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "expected_revision": 4,
                "reasoning_effort": "high"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(io_err.0, STORAGE_UNAVAILABLE);
    let still = chat
        .call(&conn, "session.defaults.get", json!({ "session_id": sid }))
        .await
        .unwrap();
    assert_eq!(still["settings_revision"], 4);
    assert_eq!(still["effective"]["reasoning_effort"], Value::Null);
}

#[tokio::test]
async fn session_defaults_fail_closed_when_store_unavailable_or_write_fails() {
    let home = tempfile::tempdir().unwrap();
    // Without claim_admissions(), store is unavailable -> fail closed.
    let cfg = hermes_config::load_config(home.path().to_str()).unwrap();
    let chat = Arc::new(Chat::new(cfg));
    let conn = new_conn();
    let created = chat.call(&conn, "session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let err = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "model": "openai:gpt-5.4"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.0, STORAGE_UNAVAILABLE);
    let current = chat
        .call(&conn, "session.defaults.get", json!({ "session_id": sid }))
        .await
        .unwrap();
    assert_eq!(current["settings_revision"], 0);
    assert_eq!(current["override"]["model"], Value::Null);
}

#[tokio::test]
async fn session_defaults_persist_for_idle_session_across_gateway_restart() {
    let home = tempfile::tempdir().unwrap();
    let sid = {
        let chat = test_chat_with_home(home.path(), Some("openai:gpt-5.4"));
        let conn = new_conn();
        let created = chat.call(&conn, "session.create", json!({})).await.unwrap();
        let sid = created["session_id"].as_str().unwrap().to_owned();
        // Persist a minimal transcript row so session.resume finds the session after restart.
        let store = hermes_agent::SessionPersistence::new(home.path());
        store
            .persist_session(
                &sid,
                &[hermes_core::Message::user("hello")],
                Some("openai:gpt-5.4"),
                Some("desktop"),
                None,
                None,
            )
            .unwrap();
        chat.call(
            &conn,
            "session.defaults.update",
            json!({
                "session_id": sid,
                "expected_revision": 0,
                "model": "openai:gpt-5.4",
                "reasoning_effort": "xhigh"
            }),
        )
        .await
        .unwrap();
        sid
    };

    // Simulate gateway restart: new Chat instance claims admissions and resumes the idle session.
    let restarted = test_chat_with_home(home.path(), Some("openai:gpt-5.4"));
    let conn = new_conn();
    restarted
        .call(&conn, "session.resume", json!({ "session_id": sid }))
        .await
        .unwrap();
    let restored = restarted
        .call(&conn, "session.defaults.get", json!({ "session_id": sid }))
        .await
        .unwrap();
    assert_eq!(restored["settings_revision"], 1);
    assert_eq!(restored["effective"]["model"], "openai:gpt-5.4");
    assert_eq!(restored["effective"]["reasoning_effort"], "xhigh");
}

#[tokio::test]
async fn admission_captures_immutable_turn_model_config_isolated_from_later_updates() {
    let home = tempfile::tempdir().unwrap();
    let chat = test_chat_with_home(home.path(), Some("openai:gpt-5.4"));
    let conn = new_conn();
    let created = chat.call(&conn, "session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();

    // Set initial defaults: rev 1, gpt-5.4 + low.
    chat.call(
        &conn,
        "session.defaults.update",
        json!({
            "session_id": sid,
            "expected_revision": 0,
            "model": "openai:gpt-5.4",
            "reasoning_effort": "low"
        }),
    )
    .await
    .unwrap();

    let session = chat.lock_sessions().get(&sid).cloned().unwrap();
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let take_slot = || Arc::clone(&slots).try_acquire_owned().ok();

    let p1 = super::super::session::Queued {
        owner: 1,
        text: "first".into(),
        images: Vec::new(),
        admission: None,
        receipt: "r1".into(),
        turn_config: Box::default(),
        allow_workspace_instructions: false,
    };
    let admitted1 = session
        .admit(take_slot, p1, |q, seq, gen| {
            chat.admissions
                .get()
                .unwrap()
                .insert(&sid, q, seq, gen, &q.turn_config)
        })
        .ok()
        .unwrap();
    let started1 = match admitted1 {
        super::super::session::Admitted::Start { prompt, .. } => prompt,
        _ => panic!("expected first prompt to start"),
    };
    assert_eq!(
        started1.turn_config.model.as_deref(),
        Some("openai:gpt-5.4")
    );
    assert_eq!(
        started1.turn_config.reasoning_effort.as_deref(),
        Some("low")
    );
    assert_eq!(started1.turn_config.settings_revision, 1);

    // Queue a second prompt BEFORE updating defaults -> captures rev 1.
    let p2 = super::super::session::Queued {
        owner: 1,
        text: "second".into(),
        images: Vec::new(),
        admission: None,
        receipt: "r2".into(),
        turn_config: Box::default(),
        allow_workspace_instructions: false,
    };
    assert!(matches!(
        session.admit(take_slot, p2, |q, seq, gen| {
            chat.admissions
                .get()
                .unwrap()
                .insert(&sid, q, seq, gen, &q.turn_config)
        }),
        Ok(super::super::session::Admitted::Queued { .. })
    ));

    // Mid-reply defaults update to rev 2 (anthropic:claude-opus-4-6 + high).
    chat.call(
        &conn,
        "session.defaults.update",
        json!({
            "session_id": sid,
            "expected_revision": 1,
            "model": "anthropic:claude-opus-4-6",
            "reasoning_effort": "high"
        }),
    )
    .await
    .unwrap();

    // Queue a third prompt AFTER updating defaults -> captures rev 2.
    let p3 = super::super::session::Queued {
        owner: 1,
        text: "third".into(),
        images: Vec::new(),
        admission: None,
        receipt: "r3".into(),
        turn_config: Box::default(),
        allow_workspace_instructions: false,
    };
    assert!(matches!(
        session.admit(take_slot, p3, |q, seq, gen| {
            chat.admissions
                .get()
                .unwrap()
                .insert(&sid, q, seq, gen, &q.turn_config)
        }),
        Ok(super::super::session::Admitted::Queued { .. })
    ));

    // Drain p2 and p3: p2 must still have rev 1 (gpt-5.4 / low), p3 must have rev 2 (claude / high).
    let mut permit = Some(Arc::clone(&slots).try_acquire_owned().unwrap_or_else(|_| {
        // Release p1's permit by using a fresh semaphore for next().
        Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .unwrap()
    }));
    let next2 = match session.next(&mut permit) {
        super::super::session::Next::Run(q, _) => q,
        _ => panic!("expected p2"),
    };
    assert_eq!(next2.text, "second");
    assert_eq!(next2.turn_config.model.as_deref(), Some("openai:gpt-5.4"));
    assert_eq!(next2.turn_config.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(next2.turn_config.settings_revision, 1);

    let mut permit2 = Some(
        Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .unwrap(),
    );
    let next3 = match session.next(&mut permit2) {
        super::super::session::Next::Run(q, _) => q,
        _ => panic!("expected p3"),
    };
    assert_eq!(next3.text, "third");
    assert_eq!(
        next3.turn_config.model.as_deref(),
        Some("anthropic:claude-opus-4-6")
    );
    assert_eq!(next3.turn_config.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(next3.turn_config.settings_revision, 2);
}

#[tokio::test]
async fn session_defaults_rejects_bad_params_unknown_session_and_forgets_on_delete() {
    let home = tempfile::tempdir().unwrap();
    let chat = test_chat_with_home(home.path(), None);
    let conn = new_conn();
    let created = chat.call(&conn, "session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();

    // Unknown session rejected on get & update.
    assert_eq!(
        chat.call(
            &conn,
            "session.defaults.get",
            json!({ "session_id": "missing" })
        )
        .await
        .unwrap_err()
        .0,
        SESSION_NOT_FOUND
    );
    assert_eq!(
        chat.call(
            &conn,
            "session.defaults.update",
            json!({ "session_id": "missing", "model": "openai:gpt-5.4" })
        )
        .await
        .unwrap_err()
        .0,
        SESSION_NOT_FOUND
    );

    // Invalid params: bad expected_revision, blank/non-string model/effort, unknown flag.
    for bad_params in [
        json!({ "session_id": sid, "expected_revision": -1 }),
        json!({ "session_id": sid, "expected_revision": "nope" }),
        json!({ "session_id": sid, "model": "   " }),
        json!({ "session_id": sid, "model": 42 }),
        json!({ "session_id": sid, "reasoning_effort": "" }),
        json!({ "session_id": sid, "reasoning_effort": true }),
    ] {
        assert_eq!(
            chat.call(&conn, "session.defaults.update", bad_params)
                .await
                .unwrap_err()
                .0,
            INVALID_PARAMS
        );
    }

    // Unsupported model switch flag & effort without any configured/selected model.
    assert_eq!(
        chat.call(
            &conn,
            "session.defaults.update",
            json!({ "session_id": sid, "model": "gpt-5.4 --bogus" })
        )
        .await
        .unwrap_err()
        .0,
        INVALID_MODEL_CONFIG
    );
    assert_eq!(
        chat.call(
            &conn,
            "session.defaults.update",
            json!({ "session_id": sid, "reasoning_effort": "high" })
        )
        .await
        .unwrap_err()
        .0,
        INVALID_MODEL_CONFIG
    );

    // Persist a default, then verify forget_admissions removes it from SQLite.
    chat.call(
        &conn,
        "session.defaults.update",
        json!({ "session_id": sid, "model": "openai:gpt-5.4", "reasoning_effort": "high" }),
    )
    .await
    .unwrap();
    assert!(chat
        .admissions
        .get()
        .unwrap()
        .load_session_defaults(&sid)
        .unwrap()
        .is_some());
    crate::chat::forget_admissions(home.path(), &sid).unwrap();
    assert!(chat
        .admissions
        .get()
        .unwrap()
        .load_session_defaults(&sid)
        .unwrap()
        .is_none());

    // Direct parser edge branches.
    assert!(parse_session_id(&Map::new()).is_err());
    let mut padded = Map::new();
    padded.insert("session_id".into(), json!(" padded "));
    assert!(parse_session_id(&padded).is_err());

    // Explicit `--provider` switch flag canonicalises to `provider:model`.
    assert_eq!(
        canonicalize_model_patch(FieldPatch::Set("gpt-5.4 --provider openai".into())).unwrap(),
        FieldPatch::Set("openai:gpt-5.4".into())
    );
}

#[tokio::test]
async fn effort_only_update_on_gateway_default_and_corrupt_defaults_restore_warn() {
    let home = tempfile::tempdir().unwrap();
    let chat = test_chat_with_home(home.path(), Some("openai:gpt-5.4"));
    let conn = new_conn();
    let sid = chat.call(&conn, "session.create", json!({})).await.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Effort-only update with no session model override keeps model unset in SQLite.
    let updated = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({ "session_id": sid, "expected_revision": 0, "reasoning_effort": "high" }),
        )
        .await
        .unwrap();
    assert_eq!(updated["effective"]["reasoning_effort"], "high");
    assert!(updated["override"]["model"].is_null());

    // Corrupt persisted revision triggers the warning branch on new_session_for without panicking.
    chat.admissions
        .get()
        .unwrap()
        .with(|db| {
            db.execute(
                "INSERT INTO desktop_session_defaults (session_id, model, reasoning_effort, settings_revision, updated_at) \
                 VALUES ('s-corrupt', NULL, NULL, 'not-an-int', 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let restored = chat.new_session_for("s-corrupt");
    assert_eq!(restored.defaults().settings_revision, 0);
}
