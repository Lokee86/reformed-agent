use super::*;
use crate::bridge::{Bridge, BridgeState, Status};
use crate::chat::SubmitState;
use crate::client::{Client, Event, Events, Options, Token};
use crate::engine::GatewayOwnership;

/// A private gateway in this process with no saved session, and a client on it.
struct Gateway {
    client: Client,
    _events: Events,
    _runtime: tokio::runtime::Runtime,
    home: tempfile::TempDir,
    epoch: String,
}

impl Gateway {
    fn start() -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let home = tempfile::tempdir().unwrap();
        let secret = "gt".repeat(20);
        let addr = runtime.block_on(async {
            let config = hermes_config::load_config(home.path().to_str()).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let chat = hermes_desktop_gateway::Chat::new(config);
            tokio::spawn(hermes_desktop_gateway::serve_private(
                listener,
                secret.clone(),
                chat,
            ));
            addr
        });
        let (client, mut events) = Client::new(|| {});
        client.connect(addr, Token::new(secret).unwrap(), 1);
        let Some(Event::Connected { replay_epoch, .. }) = events.recv() else {
            panic!("expected a connection");
        };
        Self {
            client,
            _events: events,
            _runtime: runtime,
            home,
            epoch: replay_epoch,
        }
    }
}

fn shared_bridge(path: &std::path::Path) -> Bridge {
    let bridge = Bridge::stopped(String::new());
    let mut state = bridge.state.lock().unwrap();
    state.active_run = 1;
    state.recovery_path = Some(path.to_owned());
    state.ownership = GatewayOwnership::SharedPersistent;
    state.last_replay_epoch = Some("ep".into());
    drop(state);
    bridge
}

/// Opens a session on `epoch` as a window does, sending only what opening sends.
fn open(bridge: &Bridge, client: Client, epoch: &str) {
    let dispatcher = Dispatcher {
        state: Arc::clone(&bridge.state),
        client: Arc::new(Mutex::new(None)),
        wake: Arc::new(|| {}),
        waiters: Arc::new(Mutex::new(Vec::new())),
    };
    let opening = bridge
        .state
        .lock()
        .unwrap()
        .chat
        .on_connected(1, epoch.into());
    let Some(ChatEffect::CreateSession { request_id, .. }) = opening else {
        panic!("expected an opening request");
    };
    dispatcher
        .spawn_create_session(client, 1, epoch.into(), request_id)
        .join()
        .unwrap();
}

#[test]
fn a_session_the_gateway_no_longer_has_waits_for_dismissal_then_opens_anew() {
    let gateway = Gateway::start();
    let path = gateway.home.path().join("desktop-detached.json");
    let saved = r#"{"session_id":"lost-session","input_id":"ours","gateway_epoch":"old"}"#;
    std::fs::write(&path, saved).unwrap();
    let bridge = shared_bridge(&path);
    open(&bridge, gateway.client.clone(), &gateway.epoch);
    let session = {
        let mut state = bridge.state.lock().unwrap();
        let SubmitState::Uncertain { prompt, reason, .. } = state.chat.submit_state() else {
            panic!("expected an unknown outcome");
        };
        assert!(prompt.is_empty() && reason.contains("A tool may already have run"));
        // A late frame of the lost session is not taken as its reply.
        state.chat.on_event(GatewayEvent {
            run: 1,
            session_id: Some("lost-session".into()),
            replay_epoch: Some(gateway.epoch.clone()),
            seq: Some(1),
            kind: GatewayEventKind::MessageComplete {
                turn_id: None,
                admission_id: None,
                text: "late".into(),
                status: "complete".into(),
                error: None,
            },
        });
        assert!(state.chat.transcript().is_empty());
        assert!(!state.chat.can_submit());
        // A normal close keeps the record for the next window.
        state.save_turn().unwrap();
        state.chat.session_id().unwrap().to_owned()
    };
    assert_ne!(session, "lost-session");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    bridge.resolve_uncertainty();
    assert!(!path.exists());
    bridge.submit_prompt("next").unwrap();
    assert!(std::fs::read_to_string(&path).unwrap().contains(&session));
    // Another window retires that record. Reopening on a new gateway then
    // keeps no stale handle that would refuse every save and close.
    std::fs::remove_file(&path).unwrap();
    open(&bridge, gateway.client.clone(), "next");
    assert!(bridge.state.lock().unwrap().record.is_none());
    bridge.prepare_close().unwrap();
}

#[test]
fn an_unreadable_record_is_kept_until_the_user_dismisses_its_warning() {
    let gateway = Gateway::start();
    let path = gateway.home.path().join("desktop-detached.json");
    std::fs::write(&path, "not a record").unwrap();
    let bridge = shared_bridge(&path);
    open(&bridge, gateway.client.clone(), &gateway.epoch);
    let chat = bridge.chat_snapshot();
    assert!(matches!(chat.submit, SubmitState::Uncertain { .. }));
    assert!(!chat.can_submit());
    bridge.state.lock().unwrap().save_turn().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a record");
    bridge.resolve_uncertainty();
    assert!(!path.exists());
    bridge.submit_prompt("next").unwrap();
    assert!(path.exists());
}

#[test]
fn a_live_session_without_the_prompt_resumes_as_unknown() {
    let gateway = Gateway::start();
    let created: CreateReply = gateway
        .client
        .request(
            "session.create",
            json!({"request_id": "r".repeat(36), "source": "gui"}),
        )
        .wait()
        .unwrap();
    let path = gateway.home.path().join("desktop-detached.json");
    let saved = json!({"session_id": &created.session_id, "input_id": "ours"});
    std::fs::write(&path, saved.to_string()).unwrap();
    let bridge = shared_bridge(&path);
    open(&bridge, gateway.client.clone(), &gateway.epoch);
    {
        let state = bridge.state.lock().unwrap();
        assert_eq!(state.chat.session_id(), Some(created.session_id.as_str()));
        assert!(matches!(
            state.chat.submit_state(),
            SubmitState::Uncertain { op_id, .. } if op_id == "ours"
        ));
        assert!(state.chat.transcript().is_empty());
        assert!(state.record.is_some());
    }
    // The gateway has no admission for the prompt: opening sent none.
    let resumed: serde_json::Value = gateway
        .client
        .request(
            "session.resume",
            json!({"session_id": &created.session_id, "submission_id": "ours"}),
        )
        .wait()
        .unwrap();
    assert!(resumed["submission"].is_null(), "{resumed}");
    assert_eq!(resumed["pending"], json!([]));
    assert!(path.exists());
}

#[test]
fn an_unreachable_gateway_keeps_the_record_and_opens_nothing() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("desktop-detached.json");
    let saved = r#"{"session_id":"original","input_id":"ours"}"#;
    std::fs::write(&path, saved).unwrap();
    let bridge = shared_bridge(&path);
    let (client, _events) = Client::with_options(Options::default(), || {});
    open(&bridge, client, "ep");
    let state = bridge.state.lock().unwrap();
    assert_eq!(state.chat.lifecycle(), &SessionLifecycle::Disconnected);
    // A failed session.create would report the closed connection instead.
    let reason = state.chat.last_error().unwrap();
    assert!(reason.ends_with("Reconnect to check again."), "{reason}");
    assert!(state.chat.session_id().is_none());
    assert!(state.record.is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
}

#[test]
fn extract_model_options_handles_missing_providers_and_missing_models() {
    assert!(extract_model_options(&json!({})).is_empty());
    assert_eq!(
        extract_model_options(&json!({
            "providers": [
                { "slug": "openai" },
                { "slug": "", "models": ["raw-model"] }
            ]
        })),
        vec!["raw-model"]
    );
}

#[test]
fn unreadable_recovery_blocks_opening_and_ignores_a_late_creation() {
    let home = tempfile::tempdir().unwrap();
    let mut state = BridgeState::new(Status::Starting, 4);
    state.active_run = 1;
    state.recovery_path = Some(home.path().to_owned());
    let Some(ChatEffect::CreateSession { request_id, .. }) =
        state.chat.on_connected(1, "ep".into())
    else {
        panic!("expected an opening request");
    };
    let dispatcher = Dispatcher {
        state: Arc::new(Mutex::new(state)),
        client: Arc::new(Mutex::new(None)),
        wake: Arc::new(|| {}),
        waiters: Arc::new(Mutex::new(Vec::new())),
    };
    let (client, _events) = Client::with_options(Options::default(), || {});
    dispatcher
        .spawn_create_session(client, 1, "ep".into(), request_id.clone())
        .join()
        .unwrap();
    let mut state = dispatcher.state.lock().unwrap();
    assert!(matches!(
        state.chat.lifecycle(),
        SessionLifecycle::Disconnected
    ));
    assert!(state
        .chat
        .last_error()
        .unwrap()
        .contains("A tool may already have run"));
    assert!(state
        .finish_open(
            Ok(Open::Created("late".into(), None)),
            1,
            "ep".into(),
            &request_id
        )
        .is_none());
    assert!(state.chat.session_id().is_none());
}

#[test]
fn defaults_update_waiter_exits_quietly_when_shutting_down() {
    let state = Arc::new(Mutex::new(BridgeState::new(Status::Starting, 4)));
    state.lock().unwrap().shutting_down = true;
    let dispatcher = Dispatcher {
        state,
        client: Arc::new(Mutex::new(None)),
        wake: Arc::new(|| {}),
        waiters: Arc::new(Mutex::new(Vec::new())),
    };
    let (client, _events) = Client::with_options(Options::default(), || {});
    dispatcher
        .spawn_update_defaults(
            client,
            1,
            "s-1".into(),
            0,
            SessionDefaultsPatch::set_effort(None),
        )
        .join()
        .unwrap();
}
