//! Headless Tauri v2 IPC integration tests using `tauri::test::mock_builder()` and a real
//! in-process loopback `hermes-gateway-v1` WebSocket server.

use std::fs;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;

use futures_util::SinkExt;
use futures_util::StreamExt;
use serde_json::Value;
use serde_json::json;
use tauri::Listener;
use tauri::Manager;
use tauri::WebviewWindow;
use tauri::WebviewWindowBuilder;
use tauri::ipc::CallbackFn;
use tauri::ipc::InvokeBody;
use tauri::test::INVOKE_KEY;
use tauri::test::MockRuntime;
use tauri::test::get_ipc_response;
use tauri::test::mock_builder;
use tauri::test::mock_context;
use tauri::test::noop_assets;
use tauri::webview::InvokeRequest;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::ErrorResponse;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::handshake::server::Response;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::StatusCode;

use reformed_desktop_tauri::gateway::GATEWAY_PROTOCOL;
use reformed_desktop_tauri::gateway::ValidatedGatewayUrl;
use reformed_desktop_tauri::ipc;
use reformed_desktop_tauri::markdown::RenderedMarkdown;
use reformed_desktop_tauri::onboarding::OnboardingStatus;
use reformed_desktop_tauri::rpc::TOKEN_FILE_NAME;
use reformed_desktop_tauri::sessions::CHAT_STREAM_EVENT;
use reformed_desktop_tauri::sessions::CancelTurnAck;
use reformed_desktop_tauri::sessions::ConnectOutcome;
use reformed_desktop_tauri::sessions::SendMessageAck;
use reformed_desktop_tauri::sessions::SessionHistory;
use reformed_desktop_tauri::sessions::SessionListPage;
use reformed_desktop_tauri::sessions::StreamEvent;
use reformed_desktop_tauri::state::AppInfo;
use reformed_desktop_tauri::state::AppState;

fn make_request(webview: &WebviewWindow<MockRuntime>, cmd: &str, body: Value) -> InvokeRequest {
    InvokeRequest {
        cmd: cmd.to_owned(),
        callback: CallbackFn(0),
        error: CallbackFn(1),
        url: webview.url().expect("mock webview should expose its url"),
        body: InvokeBody::Json(body),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_owned(),
    }
}

struct LoopbackTestGateway {
    url: String,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl LoopbackTestGateway {
    fn start(token: String) -> Self {
        let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);
        let (stop_tx, stop_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("integration mock runtime should build");
            rt.block_on(run_test_gateway(token, addr_tx, stop_rx));
        });
        let url = addr_rx.recv().expect("gateway url should arrive");
        Self {
            url,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }
}

impl Drop for LoopbackTestGateway {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

async fn run_test_gateway(
    expected_token: String,
    addr_tx: std::sync::mpsc::SyncSender<String>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener should bind");
    let addr = listener.local_addr().expect("listener addr");
    let _ = addr_tx.send(format!("ws://{addr}/api/ws"));

    loop {
        tokio::select! {
            _ = &mut stop_rx => return,
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    let tok = expected_token.clone();
                    tokio::spawn(serve_test_socket(stream, tok));
                }
            }
        }
    }
}

async fn serve_test_socket(stream: tokio::net::TcpStream, token: String) {
    let expected_bearer = format!("Bearer {token}");
    let cb = move |req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
        let ok = req
            .headers()
            .get("Authorization")
            .and_then(|v| v.to_str().ok())
            == Some(expected_bearer.as_str());
        if !ok {
            let mut denied = ErrorResponse::new(None);
            *denied.status_mut() = StatusCode::UNAUTHORIZED;
            return Err(denied);
        }
        resp.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_static(GATEWAY_PROTOCOL),
        );
        Ok(resp)
    };
    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, cb).await else {
        return;
    };
    let ready = json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": {
            "type": "gateway.ready",
            "payload": { "session_authority": true, "replay_epoch": "e2e-epoch" }
        }
    });
    if ws.send(Message::text(ready.to_string())).await.is_err() {
        return;
    }
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let Ok(req) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        let id = req["id"].as_u64().unwrap_or(0);
        let method = req["method"].as_str().unwrap_or_default();
        dispatch_test_method(&mut ws, id, method, &req["params"]).await;
    }
}

async fn dispatch_test_method(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    id: u64,
    method: &str,
    params: &Value,
) {
    if method == "prompt.submit" {
        emit_test_turn_stream(ws, id, params).await;
        return;
    }
    let reply = build_test_reply(id, method);
    let _ = ws.send(Message::text(reply.to_string())).await;
}

fn build_test_reply(id: u64, method: &str) -> Value {
    match method {
        "setup.status" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "ready": false, "reason": "no_key", "provider_configured": false }
        }),
        "session.list" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {
                "sessions": [{
                    "id": "20261218_100000_cedar01",
                    "title": "Imported Cedar Session",
                    "preview": "Cedar prompt 4242",
                    "started_at": 1_766_052_000_i64,
                    "updated_at": 1_766_052_060_i64,
                    "message_count": 2,
                    "source": "hermes-import"
                }],
                "next_offset": null
            }
        }),
        "session.resume" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {
                "session_id": "20261218_100000_cedar01",
                "messages": [
                    { "role": "user", "content": "Cedar prompt 4242" },
                    { "role": "assistant", "content": "Cedar reply 4242 <img src=x onerror=alert(1)>" }
                ],
                "message_count": 2,
                "running": false
            }
        }),
        "session.interrupt" => json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } }),
        _ => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "unknown" } })
        }
    }
}

async fn emit_test_turn_stream(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    id: u64,
    params: &Value,
) {
    let sid = params["session_id"]
        .as_str()
        .unwrap_or("20261218_100000_cedar01");
    let frames = [
        json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "admission_id": "adm-e2e", "status": "started" }
        }),
        json!({
            "jsonrpc": "2.0", "method": "event",
            "params": {
                "type": "message.delta",
                "session_id": sid,
                "seq": 1,
                "admission_id": "adm-e2e",
                "payload": { "text": "Hello **safe** <script>bad()</script>" }
            }
        }),
        json!({
            "jsonrpc": "2.0", "method": "event",
            "params": {
                "type": "message.complete",
                "session_id": sid,
                "seq": 2,
                "admission_id": "adm-e2e",
                "payload": { "text": "Hello **safe** <script>bad()</script>", "status": "complete" }
            }
        }),
    ];
    for frame in frames {
        let _ = ws.send(Message::text(frame.to_string())).await;
    }
}

#[test]
fn ipc_round_trip_enforces_markdown_sanitisation_and_loopback_pinning() {
    let app = ipc::configure_builder(mock_builder(), AppState::new(false, false, None))
        .build(mock_context(noop_assets()))
        .expect("mock tauri app should build");
    let webview = WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
        .build()
        .expect("mock webview should build");

    let info: AppInfo = get_ipc_response(&webview, make_request(&webview, "app_info", json!({})))
        .expect("app_info must succeed")
        .deserialize()
        .expect("valid AppInfo");
    assert_eq!(info.license, "MIT");
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));

    let rendered: RenderedMarkdown = get_ipc_response(
        &webview,
        make_request(
            &webview,
            "render_markdown",
            json!({ "input": "[bad](vbscript:msgbox(1)) [ok](https://example.test)" }),
        ),
    )
    .expect("render_markdown must succeed")
    .deserialize()
    .expect("valid RenderedMarkdown");
    assert!(!rendered.html.contains("vbscript:"));
    assert!(rendered.html.contains("https://example.test"));

    let validated: ValidatedGatewayUrl = get_ipc_response(
        &webview,
        make_request(
            &webview,
            "validate_gateway_url",
            json!({ "url": "ws://localhost:9120/ws" }),
        ),
    )
    .expect("loopback localhost url must pass")
    .deserialize()
    .expect("valid ValidatedGatewayUrl");
    assert_eq!(validated.host, "localhost");
    assert_eq!(validated.port, 9120);
}

fn invoke_ok<T: serde::de::DeserializeOwned>(
    webview: &WebviewWindow<MockRuntime>,
    cmd: &str,
    body: Value,
) -> T {
    get_ipc_response(webview, make_request(webview, cmd, body))
        .expect("ipc command must succeed")
        .deserialize()
        .expect("valid IPC response")
}

fn setup_e2e_webview() -> (
    TempDir,
    LoopbackTestGateway,
    WebviewWindow<MockRuntime>,
    Arc<Mutex<Vec<StreamEvent>>>,
) {
    let token = "fedcba9876543210fedcba9876543210".to_owned();
    let temp = TempDir::new().expect("tempdir");
    fs::write(temp.path().join(TOKEN_FILE_NAME), &token).expect("write loopback token");
    let server = LoopbackTestGateway::start(token);
    let state = AppState::with_home(
        true,
        false,
        Some(server.url.clone()),
        Some(temp.path().to_path_buf()),
    );
    let app = ipc::configure_builder(mock_builder(), state)
        .build(mock_context(noop_assets()))
        .expect("mock app should build");
    let webview = WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
        .build()
        .expect("mock webview should build");
    let received = Arc::new(Mutex::new(Vec::<StreamEvent>::new()));
    let sink = Arc::clone(&received);
    webview.app_handle().listen(CHAT_STREAM_EVENT, move |evt| {
        if let Ok(parsed) = serde_json::from_str::<StreamEvent>(evt.payload()) {
            sink.lock().expect("test mutex").push(parsed);
        }
    });
    (temp, server, webview, received)
}

#[test]
fn ipc_phase2_connect_onboarding_and_imported_history() {
    let (_temp, _server, webview, _received) = setup_e2e_webview();

    let outcome: ConnectOutcome = invoke_ok(&webview, "connect_gateway", json!({}));
    assert_eq!(outcome.status.state, "connected");
    assert!(!outcome.onboarding.blocking);
    assert!(outcome.onboarding.visible);
    assert_eq!(outcome.sessions.len(), 1);
    let active = outcome
        .active_session
        .expect("imported history must auto-load");
    assert_eq!(active.messages.len(), 2);

    let dismissed: OnboardingStatus = invoke_ok(&webview, "dismiss_onboarding", json!({}));
    assert!(!dismissed.visible);
    assert!(!dismissed.blocking);

    let page: SessionListPage = invoke_ok(&webview, "list_sessions", json!({}));
    assert_eq!(page.sessions[0].id, "20261218_100000_cedar01");

    let history: SessionHistory = invoke_ok(
        &webview,
        "load_session_history",
        json!({ "sessionId": "20261218_100000_cedar01" }),
    );
    assert_eq!(history.messages[0].content, "Cedar prompt 4242");
}

#[test]
fn ipc_phase2_streaming_send_and_cancel_turn() {
    let (_temp, _server, webview, received) = setup_e2e_webview();
    let _: ConnectOutcome = invoke_ok(&webview, "connect_gateway", json!({}));

    let ack: SendMessageAck = invoke_ok(
        &webview,
        "send_message",
        json!({ "sessionId": "20261218_100000_cedar01", "text": "Verify stream" }),
    );
    assert_eq!(ack.admission_id.as_deref(), Some("adm-e2e"));

    let cancel: CancelTurnAck = invoke_ok(
        &webview,
        "cancel_turn",
        json!({ "sessionId": "20261218_100000_cedar01" }),
    );
    assert!(cancel.cancelled);

    for _ in 0..80 {
        if received.lock().expect("lock").len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let events = received.lock().expect("lock").clone();
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, StreamEvent::MessageDelta { blocks, .. } if !blocks.is_empty())),
        "expected streamed Markdown AST delta event"
    );
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, StreamEvent::MessageComplete { .. })),
        "expected streamed completion event"
    );
}
