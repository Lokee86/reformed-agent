//! Regression tests for Alcuin PR #1057 review findings:
//! - P1-1: `config.set model` followed by effort-only `session.defaults.update` preserves model.
//! - P1-2: `Conn::authorize` preserves upstream wire codes for null/empty `session_id`.
//! - P2-1: explicitly cleared `model: null` is not resurrected from legacy queued admissions.
//! - P2-4: `supported_efforts` is returned by `session.defaults.get` and `session.defaults.update`.

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Map};

use crate::chat::{Chat, Conn};

fn chat_with_home(home: &Path, model: Option<&str>) -> Arc<Chat> {
    let mut config = hermes_config::load_config(home.to_str()).unwrap();
    config.model = model.map(str::to_owned);
    let chat = Arc::new(Chat::new(config));
    chat.claim_admissions();
    chat
}

fn legacy_conn() -> Conn {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    Conn::new(1, tx, false)
}

#[tokio::test]
async fn config_set_model_is_preserved_by_effort_only_defaults_update() {
    let home = tempfile::tempdir().unwrap();
    let chat = chat_with_home(home.path(), Some("openai:gpt-5.4"));
    let conn = legacy_conn();
    let created = chat.call(&conn, "session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    hermes_agent::SessionPersistence::new(home.path())
        .persist_session(
            &sid,
            &[hermes_core::Message::user("hello")],
            Some("openai:gpt-5.4"),
            Some("desktop"),
            None,
            None,
        )
        .unwrap();

    // Legacy `config.set model` updates in-memory session model without writing desktop_session_defaults.
    chat.call(
        &conn,
        "config.set",
        json!({ "session_id": sid, "key": "model", "value": "anthropic:claude-opus-4-6" }),
    )
    .await
    .unwrap();

    // Effort-only update must preserve the legacy-selected model and persist it to SQLite.
    let updated = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({ "session_id": sid, "expected_revision": 0, "reasoning_effort": "high" }),
        )
        .await
        .unwrap();
    assert_eq!(updated["effective"]["model"], "anthropic:claude-opus-4-6");
    assert_eq!(updated["effective"]["reasoning_effort"], "high");
    assert!(updated["supported_efforts"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|v| v == "high")));

    // A subsequent legacy `config.set model` clears session reasoning_effort so future
    // admissions cannot pair the new model with an incompatible effort override.
    chat.call(
        &conn,
        "config.set",
        json!({ "session_id": sid, "key": "model", "value": "openai:gpt-5.4" }),
    )
    .await
    .unwrap();
    let after_switch = chat
        .call(&conn, "session.defaults.get", json!({ "session_id": sid }))
        .await
        .unwrap();
    assert_eq!(after_switch["effective"]["model"], "openai:gpt-5.4");
    assert!(after_switch["effective"]["reasoning_effort"].is_null());
    assert_eq!(after_switch["settings_revision"], 2);

    // A stale expected_revision from before `config.set model` must be rejected.
    let stale_err = chat
        .call(
            &conn,
            "session.defaults.update",
            json!({ "session_id": sid, "expected_revision": 1, "reasoning_effort": "high" }),
        )
        .await
        .unwrap_err();
    assert_eq!(stale_err.0, crate::chat::defaults::REVISION_CONFLICT);

    // Gateway restart after `config.set model` must restore the cleared reasoning_effort.
    drop(chat);
    let restarted = chat_with_home(home.path(), Some("openai:gpt-5.4"));
    restarted
        .call(&conn, "session.resume", json!({ "session_id": sid }))
        .await
        .unwrap();
    let after_restart = restarted
        .call(&conn, "session.defaults.get", json!({ "session_id": sid }))
        .await
        .unwrap();
    assert_eq!(after_restart["effective"]["model"], "openai:gpt-5.4");
    assert!(after_restart["effective"]["reasoning_effort"].is_null());
    assert_eq!(after_restart["settings_revision"], 2);

    // A subsequent model-only `session.defaults.update` (FieldPatch::Keep for effort)
    // must not resurrect the old persisted effort from desktop_session_defaults.
    let after_model_only = restarted
        .call(
            &conn,
            "session.defaults.update",
            json!({ "session_id": sid, "model": "anthropic:claude-opus-4-6" }),
        )
        .await
        .unwrap();
    assert_eq!(
        after_model_only["effective"]["model"],
        "anthropic:claude-opus-4-6"
    );
    assert!(after_model_only["effective"]["reasoning_effort"].is_null());
}

#[test]
fn conn_authorize_preserves_upstream_wire_codes_for_null_and_empty_session_id() {
    let conn = legacy_conn();
    for method in ["session.resume", "session.title"] {
        for val in [json!(null), json!("")] {
            let mut params = Map::new();
            params.insert("session_id".into(), val);
            let err = conn.authorize(method, &params).unwrap_err();
            assert_eq!(err.0, 4006, "{method} should keep 4006: {err:?}");
        }
    }
    for val in [json!(null), json!("")] {
        let mut params = Map::new();
        params.insert("session_id".into(), val);
        let err = conn.authorize("session.status", &params).unwrap_err();
        assert_eq!(err.0, 4001, "session.status should keep 4001: {err:?}");
    }
}

#[tokio::test]
async fn explicitly_cleared_model_default_is_not_resurrected_after_restart() {
    let home = tempfile::tempdir().unwrap();
    let sid = {
        let chat = chat_with_home(home.path(), Some("openai:gpt-5.4"));
        let conn = legacy_conn();
        let created = chat.call(&conn, "session.create", json!({})).await.unwrap();
        let sid = created["session_id"].as_str().unwrap().to_owned();
        chat.call(
            &conn,
            "session.defaults.update",
            json!({ "session_id": sid, "expected_revision": 0, "model": "anthropic:claude-opus-4-6" }),
        )
        .await
        .unwrap();
        // Explicitly clear model back to gateway default (rev 2, model = NULL).
        let cleared = chat
            .call(
                &conn,
                "session.defaults.update",
                json!({ "session_id": sid, "expected_revision": 1, "model": null }),
            )
            .await
            .unwrap();
        assert_eq!(cleared["settings_revision"], 2);
        assert_eq!(cleared["effective"]["model"], "openai:gpt-5.4");
        sid
    };

    // Simulate a leftover queued admission with the old model before restart.
    let db = rusqlite::Connection::open(home.path().join("desktop_admissions.db")).unwrap();
    db.execute(
        "INSERT INTO desktop_admissions
         (admission_id, session_id, input_id, canonical, sequence, text, images, status, generation, updated_at, digest, model, error, reasoning_effort, settings_revision)
         VALUES ('adm-old', ?1, 'in-1', 1, 1, 'hello', '[]', 'queued', NULL, 4102444800, 'abc', 'anthropic:claude-opus-4-6', NULL, NULL, 1)",
        [&sid],
    )
    .unwrap();
    drop(db);

    let restarted = chat_with_home(home.path(), Some("openai:gpt-5.4"));
    let conn = legacy_conn();
    let got = restarted
        .call(&conn, "session.defaults.get", json!({ "session_id": sid }))
        .await
        .unwrap();
    assert_eq!(got["settings_revision"], 2);
    assert!(got["override"]["model"].is_null());
    assert_eq!(got["effective"]["model"], "openai:gpt-5.4");
}
