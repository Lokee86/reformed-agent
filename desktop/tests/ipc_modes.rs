//! End-to-end Tauri IPC integration tests verifying both ordinary shared token-mode gateways
//! (no subprotocol, omitted `session_authority`, `submission_id` refused) and ticket-mode
//! canonical gateways (`hermes-gateway-v1` + `hermes-gateway-ticket.*`).

use std::fs;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;

use futures_util::SinkExt;
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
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
use reformed_desktop_tauri::gateway::SHARED_GATEWAY_PROTOCOL;
use reformed_desktop_tauri::ipc;
use reformed_desktop_tauri::rpc::GatewayToken;
use reformed_desktop_tauri::rpc::TOKEN_FILE_NAME;
use reformed_desktop_tauri::sessions::CHAT_STREAM_EVENT;
use reformed_desktop_tauri::sessions::ConnectOutcome;
use reformed_desktop_tauri::sessions::SendMessageAck;
use reformed_desktop_tauri::sessions::SessionListPage;
use reformed_desktop_tauri::sessions::StreamEvent;
use reformed_desktop_tauri::state::AppState;

#[derive(Clone, Copy, PartialEq, Eq)]
enum GatewayAuthMode {
    SharedToken,
    TicketCanonical,
}

struct ModeGateway {
    url: String,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl ModeGateway {
    fn start(mode: GatewayAuthMode, secret: String) -> Self {
        let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);
        let (stop_tx, stop_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("integration runtime");
            rt.block_on(run_mode_gateway(mode, secret, addr_tx, stop_rx));
        });
        let url = addr_rx.recv().expect("gateway url");
        Self {
            url,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }
}

impl Drop for ModeGateway {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

async fn run_mode_gateway(
    mode: GatewayAuthMode,
    secret: String,
    addr_tx: std::sync::mpsc::SyncSender<String>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("addr");
    let _ = addr_tx.send(format!("ws://{addr}/api/ws"));
    loop {
        tokio::select! {
            _ = &mut stop_rx => return,
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    let secret_clone = secret.clone();
                    tokio::spawn(serve_mode_socket(stream, mode, secret_clone));
                }
            }
        }
    }
}

fn check_mode_auth(req: &Request, mode: GatewayAuthMode, secret: &str) -> bool {
    let proto_hdr = req
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let protos: Vec<&str> = proto_hdr.split(',').map(str::trim).collect();
    match mode {
        GatewayAuthMode::SharedToken => {
            let has_ticket_proto = protos
                .iter()
                .any(|p| p.starts_with("hermes-gateway-ticket."));
            let has_query_token = req.uri().query().is_some_and(|q| {
                url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| k == "token" && v == secret)
            });
            !has_ticket_proto && has_query_token
        }
        GatewayAuthMode::TicketCanonical => {
            let expected_ticket = format!("hermes-gateway-ticket.{secret}");
            let has_query_token = req
                .uri()
                .query()
                .is_some_and(|q| q.split('&').any(|part| part.starts_with("token=")));
            !has_query_token
                && protos.contains(&GATEWAY_PROTOCOL)
                && protos.contains(&expected_ticket.as_str())
        }
    }
}

async fn serve_mode_socket(stream: tokio::net::TcpStream, mode: GatewayAuthMode, secret: String) {
    let cb = move |req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
        if !check_mode_auth(req, mode, &secret) {
            let mut denied = ErrorResponse::new(None);
            *denied.status_mut() = StatusCode::UNAUTHORIZED;
            return Err(denied);
        }
        if mode == GatewayAuthMode::TicketCanonical {
            resp.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(GATEWAY_PROTOCOL),
            );
        }
        Ok(resp)
    };
    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, cb).await else {
        return;
    };
    let ready = ready_frame_for(mode);
    if ws.send(Message::text(ready.to_string())).await.is_err() {
        return;
    }
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let Ok(req) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        let id = req["id"].as_u64().unwrap_or(0);
        let method = req["method"].as_str().unwrap_or_default();
        handle_mode_rpc(&mut ws, mode, id, method, &req["params"]).await;
    }
}

fn ready_frame_for(mode: GatewayAuthMode) -> Value {
    let mut payload = json!({
        "skin": {},
        "change_events": false,
        "replay_epoch": "e2e-mode-epoch",
        "supported_methods": [
            "setup.status",
            "session.list",
            "session.create",
            "session.resume",
            "prompt.submit",
            "session.interrupt"
        ]
    });
    if mode == GatewayAuthMode::TicketCanonical {
        payload["session_authority"] = Value::Bool(true);
    }
    json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": { "type": "gateway.ready", "payload": payload }
    })
}

async fn handle_mode_rpc(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    mode: GatewayAuthMode,
    id: u64,
    method: &str,
    params: &Value,
) {
    if method == "prompt.submit" {
        handle_mode_submit(ws, mode, id, params).await;
        return;
    }
    let reply = match method {
        "setup.status" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "ready": true, "reason": "ready", "provider_configured": true }
        }),
        "session.list" => mode_session_list_reply(id, params["offset"].as_u64().unwrap_or(0)),
        "session.resume" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {
                "session_id": params["session_id"].as_str().unwrap_or("sess-page-1"),
                "messages": [{ "role": "user", "content": "Hello" }],
                "message_count": 1,
                "running": false
            }
        }),
        "session.create" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "session_id": "sess-new-1", "messages": [], "message_count": 0 }
        }),
        _ => json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": -32601, "message": "unknown" }
        }),
    };
    let _ = ws.send(Message::text(reply.to_string())).await;
}

fn mode_session_list_reply(id: u64, offset: u64) -> Value {
    let (sid, title, preview, next) = if offset == 0 {
        ("sess-page-1", "Page One Session", "First", Some(1))
    } else {
        ("sess-page-2", "Page Two Session", "Second", None)
    };
    json!({
        "jsonrpc": "2.0", "id": id,
        "result": {
            "sessions": [{
                "id": sid,
                "title": title,
                "preview": preview,
                "started_at": 1_766_052_000_i64,
                "updated_at": 1_766_052_060_i64,
                "message_count": 1,
                "source": "desktop"
            }],
            "next_offset": next
        }
    })
}

async fn handle_mode_submit(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    mode: GatewayAuthMode,
    id: u64,
    params: &Value,
) {
    let sid = params["session_id"].as_str().unwrap_or("sess-new-1");
    if mode == GatewayAuthMode::SharedToken && params.get("submission_id").is_some() {
        let err = json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": 4000, "message": "submission_id is not accepted by this backend" }
        });
        let _ = ws.send(Message::text(err.to_string())).await;
        return;
    }
    if mode == GatewayAuthMode::TicketCanonical && params.get("submission_id").is_none() {
        let err = json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": 4001, "message": "submission_id required" }
        });
        let _ = ws.send(Message::text(err.to_string())).await;
        return;
    }
    let receipt = if mode == GatewayAuthMode::SharedToken {
        json!({ "jsonrpc": "2.0", "id": id, "result": { "status": "streaming" } })
    } else {
        json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "admission_id": "adm-ticket-1", "status": "started" }
        })
    };
    let _ = ws.send(Message::text(receipt.to_string())).await;
    let complete = json!({
        "jsonrpc": "2.0", "method": "event",
        "params": {
            "type": "message.complete",
            "session_id": sid,
            "seq": 1,
            "payload": {
                "text": "Reply text",
                "status": "complete",
                "warning": "The reply was not saved: readonly db",
                "reply_saved": false
            }
        }
    });
    let _ = ws.send(Message::text(complete.to_string())).await;
}

fn invoke_ok<T: DeserializeOwned>(
    webview: &WebviewWindow<MockRuntime>,
    cmd: &str,
    body: Value,
) -> T {
    let req = InvokeRequest {
        cmd: cmd.to_owned(),
        callback: CallbackFn(0),
        error: CallbackFn(1),
        url: webview.url().expect("url"),
        body: InvokeBody::Json(body),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_owned(),
    };
    get_ipc_response(webview, req)
        .expect("ipc command should succeed")
        .deserialize()
        .expect("valid JSON response")
}

fn build_e2e_webview(
    state: AppState,
) -> (WebviewWindow<MockRuntime>, Arc<Mutex<Vec<StreamEvent>>>) {
    let app = ipc::configure_builder(mock_builder(), state)
        .build(mock_context(noop_assets()))
        .expect("mock app");
    let webview = WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
        .build()
        .expect("mock webview");
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    webview.app_handle().listen(CHAT_STREAM_EVENT, move |evt| {
        if let Ok(parsed) = serde_json::from_str::<StreamEvent>(evt.payload()) {
            sink.lock().expect("lock").push(parsed);
        }
    });
    (webview, events)
}

#[test]
fn e2e_shared_token_mode_gateway_connects_paginates_and_preserves_warning() {
    let token = "11112222333344445555666677778888=".to_owned();
    let temp = TempDir::new().expect("tempdir");
    fs::write(temp.path().join(TOKEN_FILE_NAME), &token).expect("write token");
    let server = ModeGateway::start(GatewayAuthMode::SharedToken, token);
    let state = AppState::with_home(
        true,
        false,
        Some(server.url.clone()),
        Some(temp.path().to_path_buf()),
    );
    let (webview, events) = build_e2e_webview(state);

    let outcome: ConnectOutcome = invoke_ok(&webview, "connect_gateway", json!({}));
    assert_eq!(outcome.status.state, "connected");
    assert_eq!(outcome.status.protocol, SHARED_GATEWAY_PROTOCOL);
    assert_eq!(outcome.next_offset, Some(1));

    let page2: SessionListPage = invoke_ok(&webview, "list_sessions", json!({ "offset": 1 }));
    assert_eq!(page2.sessions[0].id, "sess-page-2");
    assert_eq!(page2.next_offset, None);

    let ack: SendMessageAck = invoke_ok(
        &webview,
        "send_message",
        json!({ "sessionId": null, "text": "Test shared token submit" }),
    );
    assert_eq!(ack.status, "streaming");
    assert!(ack.admission_id.is_none());

    for _ in 0..80 {
        if !events.lock().expect("lock").is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let received = events.lock().expect("lock").clone();
    assert!(received.iter().any(|ev| matches!(
        ev,
        StreamEvent::MessageComplete {
            warning: Some(warn),
            reply_saved: false,
            ..
        } if warn.contains("readonly db")
    )));
}

#[test]
fn e2e_ticket_mode_gateway_connects_and_uses_canonical_submission_id() {
    let ticket_raw = "aaaabbbbccccddddeeeeffff00001111".to_owned();
    let server = ModeGateway::start(GatewayAuthMode::TicketCanonical, ticket_raw.clone());
    let state = AppState::new(true, false, Some(server.url.clone()));
    tauri::async_runtime::block_on(
        state.set_pending_ticket(GatewayToken::ticket(ticket_raw).expect("valid ticket")),
    );
    let (webview, _events) = build_e2e_webview(state);

    let outcome: ConnectOutcome = invoke_ok(&webview, "connect_gateway", json!({}));
    assert_eq!(outcome.status.state, "connected");
    assert_eq!(outcome.status.protocol, GATEWAY_PROTOCOL);

    let ack: SendMessageAck = invoke_ok(
        &webview,
        "send_message",
        json!({ "sessionId": "sess-page-1", "text": "Test ticket canonical submit" }),
    );
    assert_eq!(ack.status, "started");
    assert_eq!(ack.admission_id.as_deref(), Some("adm-ticket-1"));
}
