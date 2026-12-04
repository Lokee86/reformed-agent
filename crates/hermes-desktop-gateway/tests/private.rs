//! A private launch (`serve_private`): the gateway as one local client's child. The client's
//! dial with the token may select the canonical wire, a legacy dial still works, refusals happen
//! before the one socket is taken, a second socket is refused whilst the first is open, and the
//! gateway stops when the first ends.

use std::net::SocketAddr;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, Message};

const TOKEN: &str = "0123456789abcdef0123456789abcdef-private-token";

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A private gateway on a free port, and its serving task, which ends when the gateway stops.
async fn start() -> (SocketAddr, JoinHandle<std::io::Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // These tests make no turns, so the chat needs no model.
    let chat = hermes_desktop_gateway::Chat::new(hermes_config::GatewayConfig::default());
    let served = tokio::spawn(hermes_desktop_gateway::serve_private(
        listener,
        TOKEN.to_string(),
        chat,
    ));
    (addr, served)
}

fn dial(addr: SocketAddr, token: &str) -> tungstenite::handshake::client::Request {
    format!("ws://{addr}/api/ws?token={token}")
        .into_client_request()
        .unwrap()
}

fn canonical(addr: SocketAddr) -> tungstenite::handshake::client::Request {
    let mut request = dial(addr, TOKEN);
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        "hermes-gateway-v1".parse().unwrap(),
    );
    request
}

async fn refused_status(request: tungstenite::handshake::client::Request) -> u16 {
    match tokio_tungstenite::connect_async(request).await {
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        Err(other) => panic!("expected an HTTP refusal, got {other}"),
        Ok(_) => panic!("the upgrade was accepted"),
    }
}

async fn next_json(socket: &mut Socket) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("a frame within 10 s")
            .expect("the socket is open")
            .unwrap();
        if let Message::Text(text) = frame {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

/// Waits for the gateway to stop, failing after 2 seconds.
async fn stopped(served: JoinHandle<std::io::Result<()>>) {
    tokio::time::timeout(Duration::from_secs(2), served)
        .await
        .expect("the gateway stops within 2 s")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn the_launchers_dial_selects_the_canonical_wire_and_a_stale_approval_is_refused() {
    let (addr, served) = start().await;
    let (mut socket, response) = tokio_tungstenite::connect_async(canonical(addr))
        .await
        .unwrap();
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        "hermes-gateway-v1"
    );
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready", "{ready}");
    assert_eq!(ready["params"]["payload"]["session_authority"], true);
    // No turn has run, so every generation is stale; the answer must not be accepted.
    let respond = json!({"jsonrpc": "2.0", "id": 1, "method": "approval.respond", "params": {
        "session_id": "s1", "execution_generation": 7, "prompt_id": "p1", "choice": "once",
    }});
    socket
        .send(Message::text(respond.to_string()))
        .await
        .unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(reply["id"], 1, "{reply}");
    assert!(reply["error"]["code"].is_i64(), "{reply}");
    assert!(reply.get("result").is_none(), "{reply}");
    drop(socket);
    stopped(served).await;
}

#[tokio::test]
async fn a_legacy_dial_still_connects_to_a_private_launch() {
    let (addr, served) = start().await;
    let (mut socket, response) = tokio_tungstenite::connect_async(dial(addr, TOKEN))
        .await
        .unwrap();
    assert!(response.headers().get("sec-websocket-protocol").is_none());
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready", "{ready}");
    assert!(ready["params"]["payload"]
        .get("session_authority")
        .is_none());
    drop(socket);
    stopped(served).await;
}

#[tokio::test]
async fn refusals_leave_the_socket_free_a_second_is_refused_and_the_first_ending_stops_it() {
    let (addr, served) = start().await;
    let other_port = format!("127.0.0.1:{}", addr.port().wrapping_add(1));
    for (header, value) in [
        ("origin", "https://attacker.example"),
        ("origin", "null"),
        ("host", "attacker.example"),
        ("host", other_port.as_str()),
    ] {
        let mut request = dial(addr, TOKEN);
        request.headers_mut().insert(header, value.parse().unwrap());
        assert_eq!(refused_status(request).await, 403, "{header}: {value}");
    }
    let wrong = format!("{}x", &TOKEN[1..]);
    for token in ["", "wrong", wrong.as_str()] {
        assert_eq!(refused_status(dial(addr, token)).await, 401, "{token}");
    }
    let (mut first, _) = tokio_tungstenite::connect_async(canonical(addr))
        .await
        .unwrap();
    next_json(&mut first).await;
    assert_eq!(refused_status(canonical(addr)).await, 409);
    assert_eq!(refused_status(dial(addr, TOKEN)).await, 409);
    // The refused dial changed nothing: the first socket still answers.
    first
        .send(Message::text(
            json!({"jsonrpc": "2.0", "id": 2, "method": "wake.status"}).to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(next_json(&mut first).await["id"], 2);
    assert!(!served.is_finished());
    first.close(None).await.unwrap();
    stopped(served).await;
}

/// Other modes are unchanged: a token gateway that is neither a child nor a private launch
/// does not select the canonical wire for a dial that offers it.
#[tokio::test]
async fn a_shared_token_gateway_still_does_not_select_the_canonical_wire() {
    use tungstenite::error::{ProtocolError, SubProtocolError};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let chat = hermes_desktop_gateway::Chat::new(hermes_config::GatewayConfig::default());
    tokio::spawn(hermes_desktop_gateway::serve(
        listener,
        TOKEN.to_string(),
        chat,
    ));
    let error = tokio_tungstenite::connect_async(canonical(addr))
        .await
        .expect_err("the canonical wire is not selected");
    assert!(
        matches!(
            error,
            tungstenite::Error::Protocol(ProtocolError::SecWebSocketSubProtocolError(
                SubProtocolError::NoSubProtocol
            ))
        ),
        "{error}"
    );
}

/// A dial for a profile the gateway does not serve is refused before the socket is taken, so the
/// next valid dial still gets in.
#[tokio::test]
async fn a_refused_profile_does_not_take_the_socket() {
    let (addr, served) = start().await;
    let request = format!("ws://{addr}/api/ws?token={TOKEN}&profile=nope")
        .into_client_request()
        .unwrap();
    assert_eq!(refused_status(request).await, 404);
    let (mut socket, _) = tokio_tungstenite::connect_async(dial(addr, TOKEN))
        .await
        .unwrap();
    assert_eq!(
        next_json(&mut socket).await["params"]["type"],
        "gateway.ready"
    );
    assert!(!served.is_finished());
    drop(socket);
    stopped(served).await;
}

/// The private launch grants host file reads, so a listener that is not loopback is refused
/// before anything is served.
#[tokio::test]
async fn a_listener_that_is_not_loopback_is_refused() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let chat = hermes_desktop_gateway::Chat::new(hermes_config::GatewayConfig::default());
    let served = hermes_desktop_gateway::serve_private(listener, TOKEN.to_string(), chat);
    let error = tokio::time::timeout(Duration::from_secs(2), served)
        .await
        .expect("a refusal within 2 s, not a gateway that serves")
        .expect_err("a non-loopback listener is refused");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
}

/// A direct caller that skips the standard input reader cannot start a gateway whose token is
/// empty, short or not visible ASCII, and the refusal does not repeat the token.
#[tokio::test]
async fn a_token_that_is_empty_short_or_not_visible_ascii_is_refused() {
    let refused = [
        String::new(),
        TOKEN[..31].to_string(),
        "\u{e9}".repeat(32),
        format!("{} {}", &TOKEN[..16], &TOKEN[16..]),
        format!("{}\n{}", &TOKEN[..16], &TOKEN[16..]),
    ];
    for token in refused {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chat = hermes_desktop_gateway::Chat::new(hermes_config::GatewayConfig::default());
        let served = hermes_desktop_gateway::serve_private(listener, token.clone(), chat);
        let error = tokio::time::timeout(Duration::from_secs(2), served)
            .await
            .unwrap_or_else(|_| {
                panic!("{token:?}: a refusal within 2 s, not a gateway that serves")
            })
            .expect_err("an unusable token is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
        assert!(
            token.is_empty() || !error.to_string().contains(&token),
            "{error}"
        );
    }
}
