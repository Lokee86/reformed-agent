//! Headless Tauri v2 tests for owned child gateway startup, auto-connect, disconnect-restart,
//! mid-handshake shutdown, and graceful exit reaping.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use futures_util::SinkExt;
use futures_util::StreamExt;
use serde_json::Value;
use serde_json::json;
use tauri::Listener;
use tauri::Manager;
use tauri::WebviewWindowBuilder;
use tauri::test::MockRuntime;
use tauri::test::mock_builder;
use tauri::test::mock_context;
use tauri::test::noop_assets;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::ErrorResponse;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::handshake::server::Response;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::engine::Clock;
use crate::engine::EngineState;
use crate::engine::Supervisor;
use crate::engine::launch_tests::FastClock;
use crate::engine::launch_tests::fake_engine_config;
use crate::gateway::GATEWAY_PROTOCOL;
use crate::gateway::GatewayStatus;
use crate::ipc;
use crate::rpc::GatewayToken;
use crate::rpc::mock_server::BlockingMockGateway;
use crate::rpc::mock_server::MockBehavior;
use crate::rpc::mock_server::MockFaults;
use crate::rpc::mock_server::SetupMode;
use crate::sessions::ConnectOutcome;
use crate::state::AppState;

use super::GATEWAY_CONNECTED_EVENT;
use super::GATEWAY_STATUS_EVENT;
use super::OwnedGateway;
use super::connect_owned_run;
use super::handle_engine_state;
use super::notify_connection_lost;
use super::record_active_run;
use super::shutdown;
use super::start_owned_for_app;
use super::start_owned_with_clock;
use super::start_owned_with_config;
use super::start_owned_with_discovery;
use super::try_claim_run_generation;

type StatusLog = Arc<Mutex<Vec<GatewayStatus>>>;
type OutcomeLog = Arc<Mutex<Vec<ConnectOutcome>>>;

pub(super) fn build_app(state: AppState) -> tauri::App<MockRuntime> {
    let app = ipc::configure_builder(mock_builder(), state)
        .build(mock_context(noop_assets()))
        .expect("mock tauri app should build");
    let _ = WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
        .build()
        .expect("mock webview should build");
    app
}

fn port_from_ws_url(url: &str) -> u16 {
    url::Url::parse(url)
        .expect("valid ws url")
        .port()
        .expect("port must exist")
}

fn collect_owned_events(app: &tauri::App<MockRuntime>) -> (StatusLog, OutcomeLog) {
    let statuses = Arc::new(Mutex::new(Vec::<GatewayStatus>::new()));
    let status_sink = Arc::clone(&statuses);
    app.handle().listen(GATEWAY_STATUS_EVENT, move |evt| {
        if let Ok(parsed) = serde_json::from_str::<GatewayStatus>(evt.payload()) {
            status_sink.lock().expect("status lock").push(parsed);
        }
    });
    let connected = Arc::new(Mutex::new(Vec::<ConnectOutcome>::new()));
    let conn_sink = Arc::clone(&connected);
    app.handle().listen(GATEWAY_CONNECTED_EVENT, move |evt| {
        if let Ok(parsed) = serde_json::from_str::<ConnectOutcome>(evt.payload()) {
            conn_sink.lock().expect("conn lock").push(parsed);
        }
    });
    (statuses, connected)
}

fn wait_for_connect_count(connected: &OutcomeLog, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while connected.lock().expect("conn lock").len() < count && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(connected.lock().expect("conn lock").len(), count);
}

fn wait_until_status(app: &tauri::App<MockRuntime>, pred: impl Fn(&GatewayStatus) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !pred(&app.state::<AppState>().gateway_status()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(pred(&app.state::<AppState>().gateway_status()));
}

#[test]
fn start_owned_for_app_skips_attached_explicit_endpoint_and_missing_home() {
    let temp = TempDir::new().expect("tempdir");
    let attached = build_app(AppState::with_home(
        true,
        false,
        None,
        Some(temp.path().to_path_buf()),
    ));
    start_owned_for_app(attached.handle());
    assert_eq!(
        attached.state::<AppState>().gateway_status().state,
        "standby"
    );

    let explicit = build_app(AppState::with_home(
        false,
        false,
        Some("ws://127.0.0.1:9120/api/ws".to_owned()),
        Some(temp.path().to_path_buf()),
    ));
    start_owned_for_app(explicit.handle());
    assert_eq!(
        explicit.state::<AppState>().gateway_status().state,
        "standby"
    );

    let no_home = build_app(AppState::new(false, false, None));
    start_owned_for_app(no_home.handle());
    assert_eq!(
        no_home.state::<AppState>().gateway_status().state,
        "standby"
    );
}

#[test]
fn start_owned_for_app_runs_discovery_and_reports_missing_engine() {
    let temp = TempDir::new().expect("tempdir");
    let discover_app = build_app(AppState::with_home(
        false,
        false,
        None,
        Some(temp.path().to_path_buf()),
    ));
    start_owned_for_app(discover_app.handle());
    assert_ne!(
        discover_app.state::<AppState>().gateway_status().state,
        "standby"
    );
    shutdown(discover_app.handle());

    let missing = build_app(AppState::with_home(
        false,
        false,
        None,
        Some(temp.path().to_path_buf()),
    ));
    start_owned_with_discovery(missing.handle(), &mut |_| {
        Err("engine binary missing".to_owned())
    });
    let st = missing.state::<AppState>().gateway_status();
    assert_eq!(st.state, "stopped");
    assert_eq!(st.detail.as_deref(), Some("engine binary missing"));
    assert!(
        OwnedGateway::default()
            .inner
            .lock()
            .expect("lock")
            .supervisor
            .is_none()
    );
}

pub(super) fn with_owned_slot<R>(
    app: &tauri::App<MockRuntime>,
    f: impl FnOnce(&mut super::OwnedSlot) -> R,
) -> R {
    let owned = app.state::<OwnedGateway>();
    let mut slot = owned.inner.lock().expect("lock");
    f(&mut slot)
}

fn assert_seen_states(statuses: &StatusLog, expected: &[&str]) {
    let seen: Vec<String> = statuses
        .lock()
        .expect("lock")
        .iter()
        .map(|s| s.state.clone())
        .collect();
    for want in expected {
        assert!(seen.iter().any(|s| s == want));
    }
}

#[test]
fn owned_lifecycle_auto_connects_restarts_on_disconnect_and_shuts_down_cleanly() {
    let temp = TempDir::new().expect("tempdir");
    let server = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), true);
    let port = port_from_ws_url(&server.url);
    let app = build_app(AppState::with_home(
        false,
        false,
        None,
        Some(temp.path().to_path_buf()),
    ));
    let (statuses, connected) = collect_owned_events(&app);
    let log = Arc::new(Mutex::new(Vec::new()));
    let ver = env!("CARGO_PKG_VERSION");

    let mut cfg = Some(fake_engine_config(
        temp.path(),
        "ready",
        port,
        ver,
        &[],
        Arc::clone(&log),
    ));
    start_owned_with_discovery(app.handle(), &mut |_| {
        Ok(cfg.take().expect("discover once"))
    });
    wait_for_connect_count(&connected, 1);
    assert_eq!(
        connected.lock().expect("conn lock")[0].status.protocol,
        GATEWAY_PROTOCOL
    );

    let restart_cfg = fake_engine_config(temp.path(), "ready", port, ver, &[], log);
    start_owned_with_clock(
        app.handle(),
        restart_cfg,
        Some(Arc::new(FastClock::default())),
    );
    wait_for_connect_count(&connected, 2);
    app.state::<AppState>().close_active_client_now();
    wait_for_connect_count(&connected, 3);
    shutdown(app.handle());
    handle_engine_state(app.handle(), &EngineState::Starting);
    assert_ne!(app.state::<AppState>().gateway_status().state, "starting");
    assert!(with_owned_slot(&app, |s| s.stopped && s.supervisor.is_none()));
    assert_seen_states(
        &statuses,
        &["starting", "connecting", "restarting", "connected"],
    );
}

#[test]
fn notify_connection_lost_guards_stopped_zero_and_mismatched_generations() {
    let temp = TempDir::new().expect("tempdir");
    let app = build_app(AppState::with_home(
        false,
        false,
        None,
        Some(temp.path().to_path_buf()),
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    let cfg = fake_engine_config(
        temp.path(),
        "ready",
        43219,
        env!("CARGO_PKG_VERSION"),
        &[],
        Arc::new(Mutex::new(Vec::new())),
    );
    let sup = Supervisor::start(
        cfg,
        Arc::new(move |s: &EngineState| {
            let _ = tx.send(s.clone());
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if matches!(
            rx.recv_timeout(Duration::from_secs(4)).expect("state"),
            EngineState::Running(_)
        ) {
            break;
        }
    }
    with_owned_slot(&app, |s| {
        s.supervisor = Some(sup);
        s.active_run = 1;
        s.connected_gen = 0;
        s.stopped = false;
    });
    notify_connection_lost(app.handle(), 0);
    with_owned_slot(&app, |s| s.connected_gen = 5);
    notify_connection_lost(app.handle(), 4);
    with_owned_slot(&app, |s| s.stopped = true);
    notify_connection_lost(app.handle(), 5);
    assert!(rx.recv_timeout(Duration::from_millis(120)).is_err());
    shutdown(app.handle());
}

#[test]
fn owned_handles_connect_failure_and_fatal_engine_stop() {
    let temp = TempDir::new().expect("tempdir");
    let app = build_app(AppState::with_home(
        false,
        false,
        None,
        Some(temp.path().to_path_buf()),
    ));
    let log = Arc::new(Mutex::new(Vec::new()));
    let rejecting = BlockingMockGateway::start_with_behavior(
        MockBehavior::CloseImmediately,
        None,
        SetupMode::Ready,
        MockFaults::default(),
        false,
    );
    let reject_port = port_from_ws_url(&rejecting.url);

    let bad_port_cfg = fake_engine_config(
        temp.path(),
        "ready",
        reject_port,
        env!("CARGO_PKG_VERSION"),
        &[],
        Arc::clone(&log),
    );
    let clock: Arc<dyn Clock> = Arc::new(FastClock::default());
    start_owned_with_clock(app.handle(), bad_port_cfg, Some(clock));
    wait_until_status(&app, |st| {
        st.state == "stopped" && st.detail.as_deref().is_some_and(|d| d.contains("7 times"))
    });

    let bad_ver = fake_engine_config(temp.path(), "ready", reject_port, "9.9.9", &[], log);
    start_owned_with_config(app.handle(), bad_ver);
    wait_until_status(&app, |st| {
        st.detail.as_deref().is_some_and(|d| d.contains("9.9.9"))
    });
    shutdown(app.handle());
}

pub(super) async fn start_paused_owned_gateway(
    entered: Arc<Notify>,
    resume: Arc<Notify>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("paused listener bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("paused accept");
        let cb = |_req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
            resp.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(GATEWAY_PROTOCOL),
            );
            Ok(resp)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, cb)
            .await
            .expect("paused ws accept");
        let ready = json!({
            "jsonrpc": "2.0", "method": "event",
            "params": {
                "type": "gateway.ready",
                "payload": { "session_authority": true, "replay_epoch": "owned-pause" }
            }
        });
        let _ = ws.send(Message::text(ready.to_string())).await;
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(text.as_str()).expect("json rpc request");
            let id = req["id"].as_u64().unwrap_or(0);
            let reply = if req["method"].as_str() == Some("setup.status") {
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "ready": true, "reason": "ready", "provider_configured": true }
                })
            } else {
                entered.notify_one();
                resume.notified().await;
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "sessions": [], "next_offset": null }
                })
            };
            let _ = ws.send(Message::text(reply.to_string())).await;
        }
    });
    format!("ws://{addr}/api/ws")
}

#[test]
fn connect_owned_run_ignores_stale_runs_and_closes_client_when_shutdown_races_handshake() {
    let app = build_app(AppState::new(false, false, None));
    let tok = GatewayToken::bearer("0123456789abcdef0123456789abcdef".to_owned())
        .expect("valid test token");

    tauri::async_runtime::block_on(async {
        connect_owned_run(
            app.handle().clone(),
            "ws://127.0.0.1:1/api/ws".to_owned(),
            tok.clone(),
            7,
        )
        .await;
        assert_eq!(app.state::<AppState>().gateway_status().state, "standby");

        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let url = start_paused_owned_gateway(Arc::clone(&entered), Arc::clone(&resume)).await;
        record_active_run(app.handle(), 1);
        let connect_fut = connect_owned_run(app.handle().clone(), url, tok, 1);
        let stop_fut = async {
            tokio::time::timeout(Duration::from_secs(3), entered.notified())
                .await
                .expect("paused gateway must be reached");
            app.state::<OwnedGateway>().shutdown_supervisor();
            resume.notify_one();
        };
        tokio::join!(connect_fut, stop_fut);
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.state::<AppState>().active_client().await.is_ok() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(app.state::<AppState>().active_client().await.is_err());

        with_owned_slot(&app, |s| {
            s.stopped = true;
            s.active_run = 3;
        });
        assert!(!try_claim_run_generation(app.handle(), 3, 10));
        with_owned_slot(&app, |s| {
            s.stopped = false;
            s.active_run = 4;
        });
        assert!(!try_claim_run_generation(app.handle(), 3, 10));
    });
}
