//! Shared helpers for Desktop D3b chat state and bridge integration tests.

use std::sync::Arc;
use std::time::{Duration, Instant};

use reformed_desktop::bridge::{Bridge, MAX_NOTIFICATIONS};
use reformed_desktop::chat::{ChatEffect, ChatState, GatewayEvent, GatewayEventKind};
use reformed_desktop::client::{Client, Events, Token};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

pub fn token() -> Token {
    Token::new("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into()).unwrap()
}

pub fn wait_until(desc: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {desc}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn event_frame(params: Value) -> Message {
    Message::text(json!({"jsonrpc": "2.0", "method": "event", "params": params}).to_string())
}

pub fn ready_with_epoch(epoch: &str) -> Message {
    event_frame(json!({
        "type": "gateway.ready",
        "payload": {"session_authority": true, "replay_epoch": epoch}
    }))
}

pub fn rpc_reply(id: &Value, result: Value) -> Message {
    Message::text(json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string())
}

pub fn rpc_error(id: &Value, code: i64, message: &str) -> Message {
    Message::text(
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            .to_string(),
    )
}

pub fn ready_chat() -> (ChatState, String) {
    let mut chat = ChatState::new();
    let Some(ChatEffect::CreateSession {
        run,
        epoch,
        request_id,
    }) = chat.on_connected(1, "ep-1".into())
    else {
        panic!("expected CreateSession");
    };
    assert!(chat.on_session_created(run, &epoch, &request_id, Ok("sess-1".into())));
    (chat, "sess-1".into())
}

pub fn ev(run: u64, session_id: &str, seq: u64, kind: GatewayEventKind) -> GatewayEvent {
    GatewayEvent {
        run,
        session_id: Some(session_id.to_owned()),
        seq: Some(seq),
        replay_epoch: Some("ep-1".to_owned()),
        kind,
    }
}

pub fn bridge_for(client: Client, events: Events) -> Bridge {
    Bridge::from_client(
        client,
        events,
        MAX_NOTIFICATIONS,
        Arc::new(|_| {}),
        Arc::new(|| {}),
    )
}
