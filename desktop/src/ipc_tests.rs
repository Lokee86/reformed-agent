//! Headless Tauri v2 `mock_builder()` tests covering all Phase 1 and Phase 2 IPC commands.

use std::fs;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;
use tauri::Listener;
use tauri::Manager;
use tauri::Url;
use tauri::WebviewWindowBuilder;
use tauri::ipc::CallbackFn;
use tauri::ipc::InvokeBody;
use tauri::ipc::InvokeResponseBody;
use tauri::test::INVOKE_KEY;
use tauri::test::MockRuntime;
use tauri::test::get_ipc_response;
use tauri::test::mock_builder;
use tauri::test::mock_context;
use tauri::test::noop_assets;
use tauri::webview::InvokeRequest;
use tempfile::TempDir;

use crate::gateway::GatewayMode;
use crate::gateway::GatewayStatus;
use crate::gateway::ValidatedGatewayUrl;
use crate::markdown::MAX_INPUT_BYTES;
use crate::markdown::RenderedMarkdown;
use crate::onboarding::OnboardingStatus;
use crate::rpc::GatewayNotification;
use crate::rpc::RpcEvent;
use crate::rpc::TOKEN_FILE_NAME;
use crate::rpc::mock_server::BlockingMockGateway;
use crate::rpc::mock_server::MockFaults;
use crate::rpc::mock_server::SetupMode;
use crate::sessions::CHAT_STREAM_EVENT;
use crate::sessions::CancelTurnAck;
use crate::sessions::ConnectOutcome;
use crate::sessions::SendMessageAck;
use crate::sessions::SessionHistory;
use crate::sessions::SessionListPage;
use crate::sessions::StreamAccumulator;
use crate::sessions::StreamEvent;
use crate::state::AppInfo;
use crate::state::AppState;
use crate::state::FirstFrameAck;
use crate::state::ThemePreference;

use super::configure_builder;
use super::forward_rpc_event;

fn build_mock_webview(state: AppState) -> tauri::WebviewWindow<MockRuntime> {
    let app = configure_builder(mock_builder(), state)
        .build(mock_context(noop_assets()))
        .expect("mock tauri app should build");
    WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
        .build()
        .expect("mock main webview should build")
}

fn invoke_with_url(
    webview: &tauri::WebviewWindow<MockRuntime>,
    cmd: &str,
    body: Value,
    url: Url,
) -> Result<InvokeResponseBody, Value> {
    let request = InvokeRequest {
        cmd: cmd.to_owned(),
        callback: CallbackFn(0),
        error: CallbackFn(1),
        url,
        body: InvokeBody::Json(body),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_owned(),
    };
    get_ipc_response(webview, request)
}

fn invoke_raw(
    webview: &tauri::WebviewWindow<MockRuntime>,
    cmd: &str,
    body: Value,
) -> Result<InvokeResponseBody, Value> {
    let url = webview.url().expect("mock webview should expose its url");
    invoke_with_url(webview, cmd, body, url)
}

fn invoke_ok<T: DeserializeOwned>(
    webview: &tauri::WebviewWindow<MockRuntime>,
    cmd: &str,
    body: Value,
) -> T {
    invoke_raw(webview, cmd, body)
        .expect("ipc command should succeed")
        .deserialize()
        .expect("ipc JSON response should deserialize")
}

fn wait_for_events(captured: &Arc<Mutex<Vec<StreamEvent>>>, min_count: usize) -> Vec<StreamEvent> {
    for _ in 0..80 {
        let current = captured.lock().expect("test mutex should lock").clone();
        if current.len() >= min_count {
            return current;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    captured.lock().expect("test mutex should lock").clone()
}

fn listen_stream(webview: &tauri::WebviewWindow<MockRuntime>) -> Arc<Mutex<Vec<StreamEvent>>> {
    let captured = Arc::new(Mutex::new(Vec::<StreamEvent>::new()));
    let sink = Arc::clone(&captured);
    webview.app_handle().listen(CHAT_STREAM_EVENT, move |evt| {
        if let Ok(parsed) = serde_json::from_str::<StreamEvent>(evt.payload()) {
            sink.lock().expect("test mutex").push(parsed);
        }
    });
    captured
}

#[test]
fn mock_builder_dispatches_all_core_ipc_commands() {
    let webview = build_mock_webview(AppState::new(
        true,
        false,
        Some("ws://127.0.0.1:9120/ws".to_owned()),
    ));

    let info: AppInfo = invoke_ok(&webview, "app_info", json!({}));
    assert_eq!(info.binary, "reformed-desktop");
    assert_eq!(info.theme, ThemePreference::System);
    assert!(info.attach_gateway);

    let updated: ThemePreference = invoke_ok(&webview, "set_theme", json!({ "theme": "dark" }));
    assert_eq!(updated, ThemePreference::Dark);

    let status: GatewayStatus = invoke_ok(&webview, "gateway_status", json!({}));
    assert_eq!(status.mode, GatewayMode::Attached);
    assert!(status.loopback_only);
    assert_eq!(status.endpoint.as_deref(), Some("ws://127.0.0.1:9120/ws"));

    let validated: ValidatedGatewayUrl = invoke_ok(
        &webview,
        "validate_gateway_url",
        json!({ "url": "http://[::1]:9120/api/health" }),
    );
    assert_eq!(validated.host, "[::1]");
    assert_eq!(validated.port, 9120);

    let rejected = invoke_raw(
        &webview,
        "validate_gateway_url",
        json!({ "url": "https://example.com" }),
    )
    .expect_err("non-loopback url must fail");
    assert!(rejected.to_string().contains("loopback"));
}

#[test]
fn mock_builder_renders_markdown_and_enforces_size_limit() {
    let webview = build_mock_webview(AppState::new(false, false, None));

    let rendered: RenderedMarkdown = invoke_ok(
        &webview,
        "render_markdown",
        json!({ "input": "# Hi\n\n[x](javascript:alert(1)) <script>bad</script>" }),
    );
    assert!(rendered.html.contains("<h1>Hi</h1>"));
    assert!(!rendered.html.contains("javascript:"));
    assert!(!rendered.html.contains("<script>"));

    let oversized = "a".repeat(MAX_INPUT_BYTES + 1);
    let err = invoke_raw(&webview, "render_markdown", json!({ "input": oversized }))
        .expect_err("oversized markdown must fail");
    assert!(err.to_string().contains("byte limit"));
}

#[test]
fn mock_builder_handles_first_frame_ready_and_remote_origin_acl() {
    let normal = build_mock_webview(AppState::new(false, false, None));
    let ack_normal: FirstFrameAck = invoke_ok(&normal, "first_frame_ready", json!({}));
    assert!(ack_normal.acknowledged);
    assert!(!ack_normal.will_exit);

    let smoke = build_mock_webview(AppState::new(false, true, None));
    let ack_first: FirstFrameAck = invoke_ok(&smoke, "first_frame_ready", json!({}));
    assert!(ack_first.will_exit);
    let ack_second: FirstFrameAck = invoke_ok(&smoke, "first_frame_ready", json!({}));
    assert!(!ack_second.will_exit);

    let remote_url = "https://example.com"
        .parse()
        .expect("remote test url should parse");
    let err = invoke_with_url(&normal, "app_info", json!({}), remote_url)
        .expect_err("remote origin must be rejected by Tauri ACL");
    assert!(err.to_string().contains("not allowed"));
}

#[test]
fn mock_builder_exposes_non_blocking_onboarding_and_dismissal() {
    let temp = TempDir::new().expect("tempdir");
    let webview = build_mock_webview(AppState::with_home(
        false,
        false,
        None,
        Some(temp.path().to_path_buf()),
    ));

    let initial: OnboardingStatus = invoke_ok(&webview, "onboarding_status", json!({}));
    assert!(initial.needs_setup);
    assert!(initial.visible);
    assert!(!initial.blocking, "onboarding must never block navigation");

    let dismissed: OnboardingStatus = invoke_ok(&webview, "dismiss_onboarding", json!({}));
    assert!(dismissed.dismissed);
    assert!(!dismissed.visible);
    assert!(!dismissed.blocking);
}

#[test]
fn mock_builder_connects_and_loads_imported_history() {
    let token = "0123456789abcdef0123456789abcdef".to_owned();
    let temp = TempDir::new().expect("tempdir");
    fs::write(temp.path().join(TOKEN_FILE_NAME), &token).expect("write token file");
    let server =
        BlockingMockGateway::start(Some(token), SetupMode::Ready, MockFaults::default(), true);
    let webview = build_mock_webview(AppState::with_home(
        true,
        false,
        Some(server.url.clone()),
        Some(temp.path().to_path_buf()),
    ));

    let outcome: ConnectOutcome = invoke_ok(&webview, "connect_gateway", json!({}));
    assert_eq!(outcome.status.state, "connected");
    assert_eq!(outcome.replay_epoch, "epoch-mock-1");
    assert_eq!(outcome.sessions.len(), 1);
    assert!(!outcome.onboarding.visible);
    let active = outcome
        .active_session
        .expect("reopen should auto-load imported session history");
    assert_eq!(active.session_id, "20261218_100000_cedar01");
    assert_eq!(active.messages.len(), 2);

    let page: SessionListPage = invoke_ok(
        &webview,
        "list_sessions",
        json!({ "limit": 20, "offset": 0 }),
    );
    assert_eq!(page.sessions[0].id, "20261218_100000_cedar01");

    let loaded: SessionHistory = invoke_ok(
        &webview,
        "load_session_history",
        json!({ "sessionId": "20261218_100000_cedar01" }),
    );
    assert_eq!(loaded.messages[0].content, "Cedar prompt 4242");
}

#[test]
fn mock_builder_streams_deltas_cancels_turn_and_emits_disconnect() {
    let server = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), false);
    let webview = build_mock_webview(AppState::new(true, false, Some(server.url.clone())));
    let captured = listen_stream(&webview);

    let _: ConnectOutcome = invoke_ok(&webview, "connect_gateway", json!({}));
    let sent: SendMessageAck = invoke_ok(
        &webview,
        "send_message",
        json!({ "sessionId": null, "text": "Hello Tauri" }),
    );
    assert_eq!(sent.status, "started");
    assert!(sent.session_id.starts_with("session-created-"));

    let cancel: CancelTurnAck = invoke_ok(
        &webview,
        "cancel_turn",
        json!({ "sessionId": sent.session_id }),
    );
    assert!(cancel.cancelled);

    let events = wait_for_events(&captured, 5);
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, StreamEvent::MessageDelta { blocks, .. } if !blocks.is_empty()))
    );
    assert!(events.iter().any(|ev| matches!(
        ev,
        StreamEvent::MessageComplete {
            status: crate::sessions::MessageStatus::Interrupted,
            ..
        }
    )));

    drop(server);
    let after_drop = wait_for_events(&captured, 6);
    assert!(
        after_drop
            .iter()
            .any(|ev| matches!(ev, StreamEvent::GatewayDisconnected { .. }))
    );
    let status: GatewayStatus = invoke_ok(&webview, "gateway_status", json!({}));
    assert_eq!(status.state, "disconnected");
    assert!(
        invoke_raw(&webview, "list_sessions", json!({})).is_err(),
        "genuine disconnect must clear live_client"
    );
}

#[test]
fn mock_builder_validates_disconnected_and_malformed_ipc_inputs() {
    let webview = build_mock_webview(AppState::new(false, false, None));
    let invalid_calls = [
        ("connect_gateway", json!({})),
        ("connect_gateway", json!({ "url": "https://example.com" })),
        ("list_sessions", json!({})),
        ("load_session_history", json!({ "sessionId": "  " })),
        ("load_session_history", json!({ "sessionId": "s1" })),
        ("load_session_history", json!({})),
        ("send_message", json!({ "text": "   " })),
        (
            "send_message",
            json!({ "text": "x".repeat(MAX_INPUT_BYTES + 1) }),
        ),
        ("send_message", json!({ "text": "hi" })),
        ("cancel_turn", json!({ "sessionId": "" })),
        ("cancel_turn", json!({ "sessionId": "s1" })),
    ];
    for (cmd, body) in invalid_calls {
        assert!(invoke_raw(&webview, cmd, body).is_err(), "{cmd} must fail");
    }

    let raw_req = InvokeRequest {
        cmd: "list_sessions".to_owned(),
        callback: CallbackFn(0),
        error: CallbackFn(1),
        url: webview.url().expect("mock webview url"),
        body: InvokeBody::Raw(vec![1, 2, 3]),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_owned(),
    };
    assert!(get_ipc_response(&webview, raw_req).is_err());
}

fn inject_stale_generation_events(webview: &tauri::WebviewWindow<MockRuntime>, stale_gen: u64) {
    let stale_note = GatewayNotification {
        kind: "message.delta".to_owned(),
        session_id: Some("stale".to_owned()),
        seq: Some(1),
        replay_epoch: None,
        admission_id: Some("stale-msg".to_owned()),
        payload: json!({ "text": "must be ignored" }),
    };
    let mut acc = StreamAccumulator::default();
    let app = webview.app_handle();
    tauri::async_runtime::block_on(async {
        forward_rpc_event(app, stale_gen, &mut acc, RpcEvent::Notification(stale_note)).await;
        forward_rpc_event(
            app,
            stale_gen,
            &mut acc,
            RpcEvent::Disconnected {
                reason: "stale close".to_owned(),
            },
        )
        .await;
    });
}

#[test]
fn mock_builder_ignores_stale_disconnect_and_notifications_after_reconnect() {
    let server =
        BlockingMockGateway::start(None, SetupMode::Unconfigured, MockFaults::default(), false);
    let webview = build_mock_webview(AppState::new(false, false, None));
    let captured = listen_stream(&webview);

    let first: ConnectOutcome =
        invoke_ok(&webview, "connect_gateway", json!({ "url": server.url }));
    assert!(first.active_session.is_none());
    assert!(first.onboarding.needs_setup);
    assert_eq!(first.onboarding.reason, "no_key");

    let second: ConnectOutcome =
        invoke_ok(&webview, "connect_gateway", json!({ "url": server.url }));
    assert_eq!(second.status.state, "connected");

    // Allow the superseded socket's io_loop and stream forwarder to finish closing.
    std::thread::sleep(Duration::from_millis(120));
    inject_stale_generation_events(&webview, 1);

    let live_status: GatewayStatus = invoke_ok(&webview, "gateway_status", json!({}));
    assert_eq!(live_status.state, "connected");
    assert!(
        captured.lock().expect("test mutex").is_empty(),
        "superseded generation must emit neither GatewayDisconnected nor stale notifications"
    );
}

#[test]
fn mock_builder_handles_rpc_error_paths() {
    let server =
        BlockingMockGateway::start(None, SetupMode::Unconfigured, MockFaults::default(), false);
    let webview = build_mock_webview(AppState::new(false, false, None));
    let _: ConnectOutcome = invoke_ok(&webview, "connect_gateway", json!({ "url": server.url }));

    let sent_existing: SendMessageAck = invoke_ok(
        &webview,
        "send_message",
        json!({ "sessionId": "custom-sess-1", "text": "ping" }),
    );
    assert_eq!(sent_existing.session_id, "custom-sess-1");

    assert!(invoke_raw(&webview, "list_sessions", json!({ "offset": 9999 })).is_err());
    assert!(
        invoke_raw(
            &webview,
            "load_session_history",
            json!({ "sessionId": "missing" })
        )
        .is_err()
    );
    assert!(
        invoke_raw(
            &webview,
            "send_message",
            json!({ "sessionId": "s1", "text": "__fail_submit__" })
        )
        .is_err()
    );
    assert!(
        invoke_raw(
            &webview,
            "cancel_turn",
            json!({ "sessionId": "fail-cancel" })
        )
        .is_err()
    );
}

#[test]
fn mock_builder_handles_token_and_auth_connect_faults() {
    let bad_home = TempDir::new().expect("tempdir");
    fs::write(bad_home.path().join(TOKEN_FILE_NAME), "short").expect("write invalid token");
    let bad_tok_wv = build_mock_webview(AppState::with_home(
        false,
        false,
        Some("ws://127.0.0.1:9120/api/ws".to_owned()),
        Some(bad_home.path().to_path_buf()),
    ));
    assert!(invoke_raw(&bad_tok_wv, "connect_gateway", json!({})).is_err());

    let auth_srv = BlockingMockGateway::start(
        Some("0123456789abcdef0123456789abcdef".to_owned()),
        SetupMode::Ready,
        MockFaults::default(),
        false,
    );
    let no_tok_wv = build_mock_webview(AppState::new(false, false, Some(auth_srv.url.clone())));
    assert!(invoke_raw(&no_tok_wv, "connect_gateway", json!({})).is_err());
}

#[test]
fn mock_builder_handles_setup_and_session_create_faults() {
    let malformed_setup = BlockingMockGateway::start(
        None,
        SetupMode::Malformed,
        MockFaults {
            fail_create: true,
            empty_create_id: false,
            ghost_listed_session: true,
            drop_on_resume: false,
        },
        false,
    );
    let wv1 = build_mock_webview(AppState::new(
        false,
        false,
        Some(malformed_setup.url.clone()),
    ));
    let out1: ConnectOutcome = invoke_ok(&wv1, "connect_gateway", json!({}));
    assert!(out1.active_session.is_none());
    assert!(invoke_raw(&wv1, "send_message", json!({ "text": "hi" })).is_err());

    let unsup_setup = BlockingMockGateway::start(
        None,
        SetupMode::Unsupported,
        MockFaults {
            fail_create: false,
            empty_create_id: true,
            ghost_listed_session: false,
            drop_on_resume: false,
        },
        false,
    );
    let wv2 = build_mock_webview(AppState::new(false, false, Some(unsup_setup.url.clone())));
    let _: ConnectOutcome = invoke_ok(&wv2, "connect_gateway", json!({}));
    assert!(invoke_raw(&wv2, "send_message", json!({ "text": "hi" })).is_err());
}
