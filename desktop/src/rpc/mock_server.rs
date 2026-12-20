//! In-process loopback `hermes-gateway-v1` WebSocket JSON-RPC mock server for tests.

#[path = "mock_replies.rs"]
mod replies;

use std::net::SocketAddr;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use futures_util::SinkExt;
use futures_util::StreamExt;
use serde_json::Value;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::time;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::ErrorResponse;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::handshake::server::Response;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::StatusCode;

use crate::gateway::GATEWAY_PROTOCOL;

/// Handshake and framing scenario served by the loopback test server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MockBehavior {
    Standard,
    SharedToken,
    Ticket,
    NoSubprotocol,
    WrongSubprotocol,
    SharedFalseAuthority,
    WrongReady,
    BinaryReady,
    CloseImmediately,
    SlowReady,
    OversizedFrame,
}

/// How `setup.status` replies for onboarding coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupMode {
    Ready,
    Unconfigured,
    Malformed,
    Unsupported,
}

/// Optional fault injection flags for IPC error-path coverage.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MockFaults {
    pub(crate) fail_create: bool,
    pub(crate) empty_create_id: bool,
    pub(crate) ghost_listed_session: bool,
    pub(crate) drop_on_resume: bool,
}

#[derive(Clone)]
pub(super) struct ServerState {
    pub(super) behavior: MockBehavior,
    pub(super) expected_token: Option<String>,
    pub(super) setup_mode: SetupMode,
    pub(super) faults: MockFaults,
    pub(super) sessions: Arc<Mutex<Vec<MockSession>>>,
}

#[derive(Clone)]
pub(super) struct MockSession {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) messages: Vec<(String, String)>,
}

/// Async loopback mock gateway running on an ephemeral `127.0.0.1` port.
pub(crate) struct MockGateway {
    pub(crate) url: String,
    shutdown: Arc<Notify>,
}

impl MockGateway {
    pub(crate) async fn start(
        behavior: MockBehavior,
        expected_token: Option<String>,
        setup_mode: SetupMode,
        seed_imported: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback mock listener should bind");
        let addr = listener.local_addr().expect("listener should have addr");
        let state = build_state(
            behavior,
            expected_token,
            setup_mode,
            MockFaults::default(),
            seed_imported,
        );
        let shutdown = Arc::new(Notify::new());
        tokio::spawn(accept_loop(listener, state, Arc::clone(&shutdown)));
        Self {
            url: format!("ws://{addr}/api/ws"),
            shutdown,
        }
    }
}

impl Drop for MockGateway {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
    }
}

/// Thread-isolated loopback mock gateway for synchronous `tauri::test` IPC tests.
pub(crate) struct BlockingMockGateway {
    pub(crate) url: String,
    shutdown: Arc<Notify>,
    thread: Option<JoinHandle<()>>,
}

impl BlockingMockGateway {
    pub(crate) fn start(
        expected_token: Option<String>,
        setup_mode: SetupMode,
        faults: MockFaults,
        seed_imported: bool,
    ) -> Self {
        Self::start_with_behavior(
            MockBehavior::Standard,
            expected_token,
            setup_mode,
            faults,
            seed_imported,
        )
    }

    pub(crate) fn start_with_behavior(
        behavior: MockBehavior,
        expected_token: Option<String>,
        setup_mode: SetupMode,
        faults: MockFaults,
        seed_imported: bool,
    ) -> Self {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let shutdown = Arc::new(Notify::new());
        let stop_signal = Arc::clone(&shutdown);
        let state = build_state(behavior, expected_token, setup_mode, faults, seed_imported);
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("mock server runtime should build");
            rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("loopback mock listener should bind");
                let addr: SocketAddr = listener.local_addr().expect("listener local_addr");
                let _ = ready_tx.send(format!("ws://{addr}/api/ws"));
                accept_loop(listener, state, stop_signal).await;
            });
        });
        let url = ready_rx.recv().expect("mock gateway should announce url");
        Self {
            url,
            shutdown,
            thread: Some(thread),
        }
    }
}

impl Drop for BlockingMockGateway {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
        let handle = self.thread.take().expect("mock thread handle must exist");
        let _ = handle.join();
    }
}

fn build_state(
    behavior: MockBehavior,
    expected_token: Option<String>,
    setup_mode: SetupMode,
    faults: MockFaults,
    seed_imported: bool,
) -> ServerState {
    let mut sessions = Vec::new();
    if seed_imported {
        sessions.push(MockSession {
            id: "20261218_100000_cedar01".to_owned(),
            title: "Imported Cedar Chat".to_owned(),
            messages: vec![
                ("user".to_owned(), "Cedar prompt 4242".to_owned()),
                (
                    "assistant".to_owned(),
                    "Cedar **reply** 4242 <script>alert(1)</script>".to_owned(),
                ),
            ],
        });
    }
    ServerState {
        behavior,
        expected_token,
        setup_mode,
        faults,
        sessions: Arc::new(Mutex::new(sessions)),
    }
}

async fn accept_loop(listener: TcpListener, state: ServerState, shutdown: Arc<Notify>) {
    loop {
        tokio::select! {
            () = shutdown.notified() => return,
            accepted = listener.accept() => {
                let (stream, _) = accepted.expect("loopback accept should succeed");
                let conn_state = state.clone();
                tokio::spawn(handle_connection(stream, conn_state));
            }
        }
    }
}

fn authorize_handshake(
    req: &Request,
    behavior: MockBehavior,
    expected_token: Option<&str>,
) -> bool {
    let Some(token) = expected_token else {
        return true;
    };
    if behavior == MockBehavior::Ticket {
        return authorize_ticket(req, token);
    }
    let query_ok = req.uri().query().is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| k == "token" && v == token)
    });
    if behavior == MockBehavior::SharedToken {
        return query_ok;
    }
    let expected_auth = format!("Bearer {token}");
    let auth_ok = req
        .headers()
        .get("Authorization")
        .and_then(|val| val.to_str().ok())
        == Some(expected_auth.as_str());
    auth_ok && query_ok
}

fn authorize_ticket(req: &Request, expected_ticket: &str) -> bool {
    let has_token_query = req
        .uri()
        .query()
        .is_some_and(|q| q.split('&').any(|part| part.starts_with("token=")));
    if has_token_query {
        return false;
    }
    let offered = req
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|val| val.to_str().ok())
        .unwrap_or_default();
    let parts: Vec<&str> = offered.split(',').map(str::trim).collect();
    let expected_proto = format!("hermes-gateway-ticket.{expected_ticket}");
    parts.contains(&GATEWAY_PROTOCOL) && parts.contains(&expected_proto.as_str())
}

async fn handle_connection(stream: TcpStream, state: ServerState) {
    let behavior = state.behavior;
    let expected = state.expected_token.clone();
    let callback = move |req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
        if !authorize_handshake(req, behavior, expected.as_deref()) {
            let mut denied = ErrorResponse::new(None);
            *denied.status_mut() = StatusCode::UNAUTHORIZED;
            return Err(denied);
        }
        apply_response_subprotocol(behavior, &mut resp);
        Ok(resp)
    };
    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
        return;
    };
    if send_initial_frame(&mut ws, behavior).await {
        serve_text_requests(&mut ws, &state).await;
    }
}

fn apply_response_subprotocol(behavior: MockBehavior, resp: &mut Response) {
    match behavior {
        MockBehavior::NoSubprotocol
        | MockBehavior::SharedToken
        | MockBehavior::SharedFalseAuthority => {}
        MockBehavior::WrongSubprotocol => {
            resp.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static("wrong-protocol-v9"),
            );
        }
        _ => {
            resp.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(GATEWAY_PROTOCOL),
            );
        }
    }
}

async fn serve_text_requests(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    state: &ServerState,
) {
    while let Some(Ok(msg)) = ws.next().await {
        let Message::Text(text) = msg else {
            continue;
        };
        let req: Value = serde_json::from_str(text.as_str()).expect("valid JSON-RPC request");
        let id = req["id"].as_u64().unwrap_or(0);
        let method = req["method"].as_str().unwrap_or_default();
        if replies::handle_rpc_call(ws, state, id, method, &req["params"]).await {
            break;
        }
    }
}

fn canonical_ready_frame() -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": {
            "type": "gateway.ready",
            "payload": { "session_authority": true, "replay_epoch": "epoch-mock-1" }
        }
    })
}

fn shared_ready_frame() -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": {
            "type": "gateway.ready",
            "payload": {
                "skin": {},
                "change_events": false,
                "replay_epoch": "epoch-shared-1",
                "supported_methods": [
                    "setup.status",
                    "session.list",
                    "session.create",
                    "session.resume",
                    "prompt.submit",
                    "session.interrupt"
                ]
            }
        }
    })
}

async fn send_initial_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    behavior: MockBehavior,
) -> bool {
    let ready = canonical_ready_frame();
    match behavior {
        MockBehavior::CloseImmediately => false,
        MockBehavior::SlowReady => {
            time::sleep(Duration::from_millis(25)).await;
            false
        }
        MockBehavior::WrongReady => {
            let _ = ws
                .send(Message::text(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#))
                .await;
            false
        }
        MockBehavior::BinaryReady => {
            let _ = ws.send(Message::Binary(vec![1, 2, 3].into())).await;
            false
        }
        MockBehavior::OversizedFrame => {
            let _ = ws.send(Message::text(ready.to_string())).await;
            let _ = ws.send(Message::text("x".repeat(4096))).await;
            false
        }
        MockBehavior::SharedToken => ws
            .send(Message::text(shared_ready_frame().to_string()))
            .await
            .is_ok(),
        MockBehavior::SharedFalseAuthority => {
            let bad = r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"session_authority":false,"replay_epoch":"epoch-bad"}}}"#;
            let _ = ws.send(Message::text(bad)).await;
            false
        }
        MockBehavior::Standard
        | MockBehavior::Ticket
        | MockBehavior::NoSubprotocol
        | MockBehavior::WrongSubprotocol => ws.send(Message::text(ready.to_string())).await.is_ok(),
    }
}
