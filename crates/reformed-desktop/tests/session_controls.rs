#[allow(dead_code)]
#[path = "support/chat_helpers.rs"]
mod chat_helpers;
#[allow(dead_code)]
#[path = "support/fake.rs"]
mod fake;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chat_helpers::{ready_with_epoch, rpc_error, rpc_reply, token, wait_until};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use fake::{Behaviour, Fake, Log, Ws};
use futures::{SinkExt, StreamExt};
use reformed_desktop::bridge::{Bridge, MAX_NOTIFICATIONS};
use reformed_desktop::chat::{
    ChatEffect, ChatMessage, ChatSnapshot, ChatState, MessageStatus, Role, SessionLifecycle,
    SubmitReceipt, SubmitState,
};
use reformed_desktop::client::{Client, Options};
use reformed_desktop::session_controls::{
    SessionDefaultsPatch, SessionDefaultsReply, SessionDefaultsState,
};
use reformed_desktop::ui::{self, AppState, UiAction};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

fn streaming_snapshot() -> ChatSnapshot {
    ChatSnapshot {
        lifecycle: SessionLifecycle::Ready {
            run: 1,
            session_id: "sess-stream".into(),
            epoch: "ep-1".into(),
        },
        submit: SubmitState::Streaming {
            op_id: "op-1".into(),
            run: 1,
            session_id: "sess-stream".into(),
            epoch: "ep-1".into(),
            prompt: "hello".into(),
            admission_id: Some("adm-1".into()),
        },
        transcript: vec![ChatMessage {
            id: "a1".into(),
            role: Role::Assistant,
            content: "Working on it".into(),
            status: MessageStatus::Streaming,
        }],
        last_seq: 1,
        last_error: None,
        confirmed_seq: 1,
        confirmed_prompt: Some("hello".into()),
        defaults: SessionDefaultsState {
            model: Some("openai:gpt-5.4".into()),
            reasoning_effort: Some("low".into()),
            settings_revision: 3,
            available_models: vec!["openai:gpt-5.4".into(), "anthropic:claude-opus-4-6".into()],
            available_efforts: vec!["low".into(), "medium".into(), "high".into()],
            loaded: true,
            updating: false,
            last_error: None,
        },
    }
}

#[test]
fn model_and_effort_pills_stay_interactive_while_streaming_without_clearing_draft() {
    let mut state = AppState::default();
    state.chat = Some(streaming_snapshot());
    state.composer = "next prompt draft".into();

    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(ui::show, state);
    harness.run();

    // Streaming badge is visible, pills are interactive even while streaming.
    assert!(harness.query_by_label("Applies next turn").is_some());
    harness.get_by_label("Model: openai:gpt-5.4").click();
    harness.run();
    harness.get_by_label("anthropic:claude-opus-4-6").click();
    harness.run();

    let actions = harness.state_mut().take_actions();
    assert_eq!(
        actions,
        vec![UiAction::UpdateSessionDefaults(
            SessionDefaultsPatch::set_model("anthropic:claude-opus-4-6".into())
        )]
    );
    assert_eq!(harness.state().composer, "next prompt draft");

    // Model picker also supports resetting back to gateway Default (`model: null`).
    harness.get_by_label("Model: openai:gpt-5.4").click();
    harness.run();
    harness.get_by_label("Default").click();
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::UpdateSessionDefaults(
            SessionDefaultsPatch::clear_model()
        )]
    );

    // Effort pill stays interactive too and supports selecting an effort or clearing to Auto.
    harness.get_by_label("Effort: low").click();
    harness.run();
    harness.get_by_label("high").click();
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::UpdateSessionDefaults(
            SessionDefaultsPatch::set_effort(Some("high".into()))
        )]
    );

    harness.get_by_label("Effort: low").click();
    harness.run();
    harness.get_by_label("Auto").click();
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::UpdateSessionDefaults(
            SessionDefaultsPatch::set_effort(None)
        )]
    );
    assert_eq!(harness.state().composer, "next prompt draft");
}

#[test]
fn pills_render_saving_and_error_states_and_disable_when_disconnected() {
    let mut snap = streaming_snapshot();
    snap.lifecycle = SessionLifecycle::Disconnected;
    snap.defaults.updating = true;
    snap.defaults.last_error = Some("revision conflict".into());
    let mut state = AppState::default();
    state.chat = Some(snap);

    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(ui::show, state);
    harness.run();

    assert!(harness.query_by_label("Saving...").is_some());
    assert!(harness
        .query_by_label("Settings error: revision conflict")
        .is_some());
    assert!(harness.state().actions.is_empty());
}

#[test]
fn chat_state_defaults_transitions_work_during_streaming_and_filter_stale_runs() {
    let mut chat = ChatState::new();
    // Before Ready, defaults update is ignored.
    assert!(chat
        .request_defaults_update(SessionDefaultsPatch::set_effort(Some("high".into())))
        .is_none());
    let create = chat.on_connected(1, "ep-1".into()).unwrap();
    let req_id = match create {
        ChatEffect::CreateSession { request_id, .. } => request_id,
        other => panic!("unexpected effect: {other:?}"),
    };
    chat.on_session_created(1, "ep-1", &req_id, Ok("s-1".into()));

    chat.on_model_options_loaded(1, vec!["openai:gpt-5.4".into()]);
    chat.on_model_options_loaded(99, vec!["stale".into()]);
    assert_eq!(chat.defaults().available_models, vec!["openai:gpt-5.4"]);

    // Stale run and error load paths.
    chat.on_session_defaults_loaded(99, "s-1", Err("stale".into()));
    assert!(chat.defaults().last_error.is_none());
    chat.on_session_defaults_loaded(1, "s-1", Err("load failed".into()));
    assert_eq!(chat.defaults().last_error.as_deref(), Some("load failed"));

    // Before defaults hydration completes, updates are disabled.
    assert!(chat
        .request_defaults_update(SessionDefaultsPatch::set_effort(Some("high".into())))
        .is_none());

    chat.on_session_defaults_loaded(
        1,
        "s-1",
        Ok(SessionDefaultsReply {
            model: Some("openai:gpt-5.4".into()),
            reasoning_effort: None,
            settings_revision: 1,
            supported_efforts: Some(vec!["low".into(), "high".into()]),
        }),
    );
    assert!(chat.defaults().loaded);
    assert_eq!(chat.defaults().settings_revision, 1);
    assert_eq!(chat.defaults().available_efforts, vec!["low", "high"]);

    // Start a streaming turn, then request a defaults update mid-reply.
    chat.set_composer("first turn");
    let submit = chat.submit().unwrap();
    let op_id = match submit {
        ChatEffect::SubmitPrompt { op_id, .. } => op_id,
        other => panic!("unexpected effect: {other:?}"),
    };
    chat.on_submit_result(
        1,
        "s-1",
        "ep-1",
        &op_id,
        Ok(SubmitReceipt {
            admission_id: Some("adm-1".into()),
            terminal: false,
            failed: false,
            error: None,
        }),
    );
    assert!(matches!(chat.submit_state(), SubmitState::Streaming { .. }));

    let effect = chat
        .request_defaults_update(SessionDefaultsPatch::set_effort(Some("high".into())))
        .expect("defaults update permitted during streaming");
    assert_eq!(effect.run(), 1);
    assert!(chat.defaults().updating);
    // Duplicate request while updating is ignored.
    assert!(chat
        .request_defaults_update(SessionDefaultsPatch::set_effort(Some("low".into())))
        .is_none());

    // Stale run / wrong session replies are ignored.
    chat.on_session_defaults_updated(
        2,
        "s-1",
        Ok(SessionDefaultsReply {
            model: None,
            reasoning_effort: Some("low".into()),
            settings_revision: 9,
            supported_efforts: None,
        }),
    );
    assert!(chat.defaults().updating);

    // Error reply clears updating and keeps prior confirmed defaults.
    chat.on_session_defaults_updated(1, "s-1", Err("unsupported effort".into()));
    assert!(!chat.defaults().updating);
    assert_eq!(chat.defaults().settings_revision, 1);
    assert_eq!(
        chat.defaults().last_error.as_deref(),
        Some("unsupported effort")
    );

    // Retry succeeds and advances revision.
    let _ = chat
        .request_defaults_update(SessionDefaultsPatch::set_effort(Some("high".into())))
        .unwrap();
    chat.on_session_defaults_updated(
        1,
        "s-1",
        Ok(SessionDefaultsReply {
            model: Some("openai:gpt-5.4".into()),
            reasoning_effort: Some("high".into()),
            settings_revision: 2,
            supported_efforts: Some(vec!["low".into(), "medium".into(), "high".into()]),
        }),
    );
    assert!(!chat.defaults().updating);
    assert_eq!(chat.defaults().settings_revision, 2);
    assert_eq!(chat.defaults().reasoning_effort.as_deref(), Some("high"));
    assert!(chat.defaults().last_error.is_none());

    // A stale load response arriving after revision 2 must not overwrite confirmed state.
    chat.on_session_defaults_loaded(
        1,
        "s-1",
        Ok(SessionDefaultsReply {
            model: Some("openai:gpt-5.4".into()),
            reasoning_effort: None,
            settings_revision: 1,
            supported_efforts: Some(vec!["low".into()]),
        }),
    );
    assert_eq!(chat.defaults().settings_revision, 2);
    assert_eq!(chat.defaults().reasoning_effort.as_deref(), Some("high"));

    // Loaded defaults cannot dispatch an update once disconnected from a Ready session.
    chat.on_disconnected(1, "gone".into());
    assert!(chat
        .request_defaults_update(SessionDefaultsPatch::set_effort(Some("low".into())))
        .is_none());
}

fn defaults_bridge_script(
    mut ws: Ws,
    log: Log,
    _conn_num: usize,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(ready_with_epoch("ep-def")).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(text.as_str()).unwrap();
            let id = &req["id"];
            let method = req["method"].as_str().unwrap();
            log.push(method.to_owned());
            match method {
                "session.create" => {
                    ws.send(rpc_reply(id, json!({"session_id": "s-def"})))
                        .await
                        .unwrap();
                }
                "session.defaults.get" => {
                    ws.send(rpc_reply(
                        id,
                        json!({
                            "session_id": "s-def",
                            "settings_revision": 1,
                            "effective": { "model": "openai:gpt-5.4", "reasoning_effort": "low" }
                        }),
                    ))
                    .await
                    .unwrap();
                }
                "model.options" => {
                    ws.send(rpc_reply(
                        id,
                        json!({
                            "providers": [
                                { "slug": "openai", "models": ["gpt-5.4", "openai:gpt-5.4"] },
                                { "slug": "anthropic", "models": ["claude-opus-4-6"] }
                            ]
                        }),
                    ))
                    .await
                    .unwrap();
                }
                "session.defaults.update" => {
                    if req["params"]["reasoning_effort"].as_str() == Some("bad") {
                        ws.send(rpc_error(id, 4002, "unsupported effort"))
                            .await
                            .unwrap();
                    } else {
                        let model = req["params"]
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("openai:gpt-5.4");
                        let effort = match req["params"].get("reasoning_effort") {
                            Some(Value::Null) => Value::Null,
                            Some(Value::String(s)) => Value::String(s.clone()),
                            _ => json!("low"),
                        };
                        ws.send(rpc_reply(
                            id,
                            json!({
                                "session_id": "s-def",
                                "settings_revision": 2,
                                "effective": { "model": model, "reasoning_effort": effort }
                            }),
                        ))
                        .await
                        .unwrap();
                    }
                }
                _ => {
                    ws.send(rpc_reply(id, json!({}))).await.unwrap();
                }
            }
        }
    })
}

#[test]
fn bridge_hydrates_and_updates_session_defaults_off_paint() {
    let stopped = Bridge::stopped("offline".into());
    assert!(!stopped.update_session_defaults(SessionDefaultsPatch::set_effort(Some("high".into()))));

    let fake = Fake::start(Behaviour::default(), defaults_bridge_script);
    let (client, events) = Client::with_options(Options::default(), || {});
    let bridge = Bridge::from_client(
        client,
        events,
        MAX_NOTIFICATIONS,
        Arc::new(|_| {}),
        Arc::new(|| {}),
    );
    bridge.select_run(1);
    bridge.connect(fake.addr, token(), 1);

    wait_until("defaults hydrated", || {
        let d = bridge.chat_snapshot().defaults;
        d.settings_revision == 1 && d.available_models.len() == 2
    });
    let snap = bridge.chat_snapshot();
    assert_eq!(snap.defaults.model.as_deref(), Some("openai:gpt-5.4"));
    assert_eq!(snap.defaults.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(
        snap.defaults.available_models,
        vec!["openai:gpt-5.4", "anthropic:claude-opus-4-6"]
    );

    // Valid update advances revision and updates effective defaults.
    assert!(bridge.update_session_defaults(SessionDefaultsPatch {
        model: Some(Some("anthropic:claude-opus-4-6".into())),
        reasoning_effort: Some(None),
    }));
    wait_until("defaults updated", || {
        let d = bridge.chat_snapshot().defaults;
        !d.updating && d.settings_revision == 2
    });
    let after_ok = bridge.chat_snapshot();
    assert_eq!(
        after_ok.defaults.model.as_deref(),
        Some("anthropic:claude-opus-4-6")
    );
    assert_eq!(after_ok.defaults.reasoning_effort, None);

    // Rejected update records last_error without clobbering confirmed defaults.
    assert!(bridge.update_session_defaults(SessionDefaultsPatch::set_effort(Some("bad".into()))));
    wait_until("defaults error recorded", || {
        let d = bridge.chat_snapshot().defaults;
        !d.updating && d.last_error.is_some()
    });
    let after_err = bridge.chat_snapshot();
    assert_eq!(after_err.defaults.settings_revision, 2);
    assert!(after_err
        .defaults
        .last_error
        .as_deref()
        .unwrap_or("")
        .contains("unsupported effort"));
}
