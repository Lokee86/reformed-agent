//! Concurrency and generation-guard regression tests for owned child gateway transitions.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc::channel;
use std::time::Duration;
use std::time::Instant;

use futures_util::SinkExt;
use futures_util::StreamExt;
use serde_json::json;
use tauri::Listener;
use tauri::Manager;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::ErrorResponse;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::handshake::server::Response;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::engine::Endpoint;
use crate::engine::EngineState;
use crate::engine::Supervisor;
use crate::engine::Token;
use crate::engine::launch_tests::FastClock;
use crate::engine::launch_tests::fake_engine_config;
use crate::gateway::GATEWAY_PROTOCOL;
use crate::ipc;
use crate::rpc::GatewayToken;
use crate::rpc::mock_server::BlockingMockGateway;
use crate::rpc::mock_server::MockFaults;
use crate::rpc::mock_server::SetupMode;
use crate::state::AppState;

use super::GATEWAY_CONNECTED_EVENT;
use super::GATEWAY_STATUS_EVENT;
use super::OwnedGateway;
use super::connect_owned_run;
use super::finalize_owned_connect;
use super::handle_connect_failure;
use super::handle_engine_state;
use super::is_active_connected_run;
use super::is_active_run;
use super::publish_if_active;
use super::record_active_run;
use super::start_owned_with_clock;
use super::tests::build_app;
use super::tests::start_paused_owned_gateway;
use super::tests::with_owned_slot;
use super::try_claim_run_generation;

fn test_token() -> GatewayToken {
    GatewayToken::bearer("0123456789abcdef0123456789abcdef".to_owned()).expect("valid token")
}

#[test]
fn stale_connect_error_does_not_clobber_newer_connected_run() {
    let app = build_app(AppState::new(false, false, None));
    let live = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), true);
    let live_url = live.url.clone();
    let tok = test_token();

    tauri::async_runtime::block_on(async {
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let paused_url =
            start_paused_owned_gateway(Arc::clone(&entered), Arc::clone(&resume)).await;
        record_active_run(app.handle(), 1);
        assert!(is_active_run(app.handle(), 1));
        assert!(!is_active_run(app.handle(), 2));

        let run1 = connect_owned_run(app.handle().clone(), paused_url, tok.clone(), 1);
        let run2 = async {
            tokio::time::timeout(Duration::from_secs(3), entered.notified())
                .await
                .expect("run 1 should reach paused gateway");
            record_active_run(app.handle(), 2);
            connect_owned_run(app.handle().clone(), live_url.clone(), tok.clone(), 2).await;
            resume.notify_one();
        };
        tokio::join!(run1, run2);

        let st = app.state::<AppState>().gateway_status();
        assert_eq!(st.state, "connected");
        assert_eq!(st.endpoint.as_deref(), Some(live_url.as_str()));
        assert!(
            ipc::list_sessions(app.handle().clone(), None, None)
                .await
                .is_ok()
        );
    });
}

#[test]
fn handle_connect_failure_and_is_active_run_enforce_stopped_and_run_guards() {
    let app = build_app(AppState::new(false, false, None));
    record_active_run(app.handle(), 5);
    assert!(is_active_run(app.handle(), 5));

    handle_connect_failure(app.handle(), 4, "stale mismatch".to_owned());
    assert_eq!(app.state::<AppState>().gateway_status().state, "standby");

    with_owned_slot(&app, |s| s.stopped = true);
    assert!(!is_active_run(app.handle(), 5));
    handle_connect_failure(app.handle(), 5, "stopped app".to_owned());
    assert_eq!(app.state::<AppState>().gateway_status().state, "standby");

    with_owned_slot(&app, |s| s.stopped = false);
    handle_connect_failure(app.handle(), 5, "active failure".to_owned());
    let st = app.state::<AppState>().gateway_status();
    assert_eq!(st.state, "disconnected");
    assert_eq!(st.detail.as_deref(), Some("active failure"));
}

#[test]
fn stale_connect_ok_preserves_newer_generation_and_generation_close_only_closes_match() {
    let app = build_app(AppState::new(false, false, None));
    let live = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), true);
    let tok = test_token();

    tauri::async_runtime::block_on(async {
        assert!(!app.state::<AppState>().close_client_for_generation(1).await);

        let (gen1, outcome1) = ipc::connect_gateway_with_credential(
            app.handle().clone(),
            Some(live.url.clone()),
            Some(tok.clone()),
        )
        .await
        .expect("gen 1 connect");
        record_active_run(app.handle(), 2);
        let (gen2, _) = ipc::connect_gateway_with_credential(
            app.handle().clone(),
            Some(live.url.clone()),
            Some(tok),
        )
        .await
        .expect("gen 2 connect");
        assert_ne!(gen1, gen2);

        finalize_owned_connect(app.handle(), 1, gen1, outcome1).await;
        assert_eq!(app.state::<AppState>().gateway_status().state, "connected");
        assert!(
            ipc::list_sessions(app.handle().clone(), None, None)
                .await
                .is_ok()
        );

        assert!(
            !app.state::<AppState>()
                .close_client_for_generation(gen1)
                .await
        );
        assert!(app.state::<AppState>().active_client().await.is_ok());
        assert!(
            app.state::<AppState>()
                .close_client_for_generation(gen2)
                .await
        );
        assert!(app.state::<AppState>().active_client().await.is_err());
    });
}

#[test]
fn install_supervisor_stops_newly_started_supervisor_when_already_stopped() {
    let temp = TempDir::new().expect("tempdir");
    let log = Arc::new(Mutex::new(Vec::new()));
    let ver = env!("CARGO_PKG_VERSION");
    let cfg = fake_engine_config(temp.path(), "ready", 43221, ver, &[], Arc::clone(&log));
    let (tx, rx) = channel();
    let sup = Supervisor::start(cfg, Arc::new(move |s: &EngineState| _ = tx.send(s.clone())));

    let stopped_slot = OwnedGateway::new();
    stopped_slot.shutdown_supervisor();
    assert!(!stopped_slot.install_supervisor(sup));
    let has_stopped_sup = stopped_slot
        .inner
        .lock()
        .expect("lock")
        .supervisor
        .is_some();
    assert!(!has_stopped_sup);

    let events: Vec<EngineState> = rx.try_iter().collect();
    assert!(
        events
            .iter()
            .any(|s| matches!(s, EngineState::Stopped { .. }))
    );

    let cfg2 = fake_engine_config(temp.path(), "ready", 43222, ver, &[], log);
    let active_slot = OwnedGateway::new();
    let sup2 = Supervisor::start(cfg2, Arc::new(|_: &EngineState| {}));
    assert!(active_slot.install_supervisor(sup2));
    assert!(active_slot.inner.lock().expect("lock").supervisor.is_some());
    active_slot.shutdown_supervisor();
}

async fn start_handshake_paused_gateway(
    accepted: Arc<Notify>,
    release: Arc<Notify>,
    closed: Arc<AtomicBool>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind handshake paused listener");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let cb = |_req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
            resp.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(GATEWAY_PROTOCOL),
            );
            Ok(resp)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, cb)
            .await
            .expect("ws accept");
        accepted.notify_one();
        release.notified().await;
        let ready = json!({
            "jsonrpc": "2.0", "method": "event",
            "params": {
                "type": "gateway.ready",
                "payload": { "session_authority": true, "replay_epoch": "stale-run-1" }
            }
        });
        let _ = ws.send(Message::text(ready.to_string())).await;
        while let Some(Ok(frame)) = ws.next().await {
            match frame {
                Message::Close(_) => break,
                Message::Text(_) => {
                    let _ = ws.close(None).await;
                    break;
                }
                _ => {}
            }
        }
        closed.store(true, Ordering::Release);
    });
    format!("ws://{addr}/api/ws")
}

#[test]
fn stale_run_resuming_after_handshake_never_replaces_or_closes_newer_run() {
    let app = build_app(AppState::new(false, false, None));
    let live2 = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), true);
    let live2_url = live2.url.clone();
    let tok = test_token();
    let connected_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&connected_events);
    app.handle().listen(GATEWAY_CONNECTED_EVENT, move |evt| {
        sink.lock().expect("lock").push(evt.payload().to_owned());
    });

    tauri::async_runtime::block_on(async {
        let accepted = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let stale_closed = Arc::new(AtomicBool::new(false));
        let stale_url = start_handshake_paused_gateway(
            Arc::clone(&accepted),
            Arc::clone(&release),
            Arc::clone(&stale_closed),
        )
        .await;

        record_active_run(app.handle(), 1);
        let run1 = connect_owned_run(app.handle().clone(), stale_url, tok.clone(), 1);
        let run2 = async {
            tokio::time::timeout(Duration::from_secs(3), accepted.notified())
                .await
                .expect("run 1 should reach handshake pause");
            record_active_run(app.handle(), 2);
            connect_owned_run(app.handle().clone(), live2_url.clone(), tok.clone(), 2).await;
            release.notify_one();
        };
        tokio::join!(run1, run2);

        let st = app.state::<AppState>().gateway_status();
        assert_eq!(st.state, "connected");
        assert_eq!(st.endpoint.as_deref(), Some(live2_url.as_str()));
        assert!(
            ipc::list_sessions(app.handle().clone(), None, None)
                .await
                .is_ok()
        );
        assert_eq!(connected_events.lock().expect("lock").len(), 1);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !stale_closed.load(Ordering::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(stale_closed.load(Ordering::Acquire));
    });
}

#[test]
fn finalize_owned_connect_suppresses_events_when_generation_no_longer_installed() {
    let app = build_app(AppState::new(false, false, None));
    let live = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), true);
    let tok = test_token();
    let emitted = Arc::new(Mutex::new(0_usize));
    let sink_s = Arc::clone(&emitted);
    app.handle().listen(GATEWAY_STATUS_EVENT, move |_| {
        *sink_s.lock().expect("lock") += 1;
    });
    let sink_c = Arc::clone(&emitted);
    app.handle().listen(GATEWAY_CONNECTED_EVENT, move |_| {
        *sink_c.lock().expect("lock") += 1;
    });

    tauri::async_runtime::block_on(async {
        let (gen1, outcome1) = ipc::connect_gateway_with_credential(
            app.handle().clone(),
            Some(live.url.clone()),
            Some(tok),
        )
        .await
        .expect("connect");
        with_owned_slot(&app, |s| {
            s.stopped = false;
            s.active_run = 1;
            s.connected_gen = gen1;
        });
        assert!(is_active_connected_run(app.handle(), 1, gen1));
        assert!(!is_active_connected_run(app.handle(), 2, gen1));
        assert!(!is_active_connected_run(app.handle(), 1, gen1 + 1));
        with_owned_slot(&app, |s| s.stopped = true);
        assert!(!is_active_connected_run(app.handle(), 1, gen1));
        with_owned_slot(&app, |s| s.stopped = false);
        assert!(
            app.state::<AppState>()
                .close_client_for_generation(gen1)
                .await
        );
        finalize_owned_connect(app.handle(), 1, gen1, outcome1).await;
        assert_eq!(*emitted.lock().expect("lock"), 0);
        assert!(try_claim_run_generation(app.handle(), 1, gen1 + 1));
    });
}

fn start_connected_owned_app(
    home: &std::path::Path,
    owned_url: &str,
) -> (tauri::App<tauri::test::MockRuntime>, Arc<Mutex<usize>>) {
    let owned_port = url::Url::parse(owned_url)
        .expect("owned url")
        .port()
        .expect("port");
    let app = build_app(AppState::with_home(
        false,
        false,
        None,
        Some(home.to_path_buf()),
    ));
    let connected = Arc::new(Mutex::new(0_usize));
    let sink = Arc::clone(&connected);
    app.handle().listen(GATEWAY_CONNECTED_EVENT, move |_| {
        *sink.lock().expect("lock") += 1;
    });
    let cfg = fake_engine_config(
        home,
        "ready",
        owned_port,
        env!("CARGO_PKG_VERSION"),
        &[],
        Arc::new(Mutex::new(Vec::new())),
    );
    start_owned_with_clock(app.handle(), cfg, Some(Arc::new(FastClock::default())));
    let deadline = Instant::now() + Duration::from_secs(2);
    while *connected.lock().expect("lock") < 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(*connected.lock().expect("lock"), 1);
    (app, connected)
}

#[test]
fn explicit_connect_preserves_owned_on_dial_or_hydration_failure_and_retires_on_commit() {
    let temp = TempDir::new().expect("tempdir");
    let owned_srv = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), true);
    let broken_srv = BlockingMockGateway::start(
        None,
        SetupMode::Unconfigured,
        MockFaults {
            drop_on_resume: true,
            ..MockFaults::default()
        },
        true,
    );
    let explicit_srv =
        BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), false);
    let (app, connected) = start_connected_owned_app(temp.path(), &owned_srv.url);

    tauri::async_runtime::block_on(async {
        for bad_url in ["ws://127.0.0.1:1/api/ws", broken_srv.url.as_str()] {
            assert!(
                ipc::connect_gateway(app.handle().clone(), Some(bad_url.to_owned()))
                    .await
                    .is_err()
            );
            assert!(with_owned_slot(&app, |s| !s.stopped && s.supervisor.is_some()));
            let kept = app.state::<AppState>().gateway_status();
            assert_eq!(kept.state, "connected");
            assert_eq!(kept.endpoint.as_deref(), Some(owned_srv.url.as_str()));
            assert!(!app.state::<AppState>().onboarding_status().needs_setup);
        }
        assert!(
            ipc::list_sessions(app.handle().clone(), None, None)
                .await
                .is_ok()
        );

        let switched = ipc::connect_gateway(app.handle().clone(), Some(explicit_srv.url.clone()))
            .await
            .expect("explicit connect should succeed");
        assert_eq!(
            switched.status.endpoint.as_deref(),
            Some(explicit_srv.url.as_str())
        );
        assert!(with_owned_slot(&app, |s| s.stopped && s.supervisor.is_none()));
        assert_eq!(*connected.lock().expect("lock"), 1);
    });
}

#[test]
fn retired_owned_callbacks_never_overwrite_explicit_gateway_status_or_endpoint() {
    let temp = TempDir::new().expect("tempdir");
    let owned_srv = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), true);
    let explicit_srv =
        BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), false);
    let (app, _) = start_connected_owned_app(temp.path(), &owned_srv.url);

    tauri::async_runtime::block_on(async {
        ipc::connect_gateway(app.handle().clone(), Some(explicit_srv.url.clone()))
            .await
            .expect("explicit connect should succeed");

        let status_events = Arc::new(Mutex::new(0_usize));
        let status_sink = Arc::clone(&status_events);
        app.handle().listen(GATEWAY_STATUS_EVENT, move |_| {
            *status_sink.lock().expect("lock") += 1;
        });
        for retired_state in [
            EngineState::Starting,
            EngineState::Running(Endpoint {
                addr: "127.0.0.1:45123".parse().expect("loopback"),
                token: Token::from_bytes(&[0x33_u8; 32]),
                run: 9,
            }),
            EngineState::Restarting {
                retry_in: Duration::from_secs(2),
                reason: "late".to_owned(),
            },
            EngineState::Stopped {
                reason: "retired".to_owned(),
            },
        ] {
            handle_engine_state(app.handle(), &retired_state);
        }
        publish_if_active(app.handle(), "stopped", None, Some("late".to_owned()));
        handle_connect_failure(app.handle(), 1, "late failure".to_owned());

        assert_eq!(*status_events.lock().expect("lock"), 0);
        assert!(with_owned_slot(&app, |s| s.active_run == 0));
        let current = app.state::<AppState>().gateway_status();
        assert_eq!(current.state, "connected");
        assert_eq!(current.endpoint.as_deref(), Some(explicit_srv.url.as_str()));
        assert!(
            ipc::list_sessions(app.handle().clone(), None, None)
                .await
                .is_ok()
        );
    });
}
