//! Mock JSON-RPC method handlers for the in-process loopback `hermes-gateway-v1` test server.

use std::time::Duration;

use futures_util::SinkExt;
use serde_json::Value;
use serde_json::json;
use tokio::net::TcpStream;
use tokio::time;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use super::MockBehavior;
use super::MockSession;
use super::ServerState;
use super::SetupMode;

pub(super) async fn handle_rpc_call(
    ws: &mut WebSocketStream<TcpStream>,
    state: &ServerState,
    id: u64,
    method: &str,
    params: &Value,
) -> bool {
    match method {
        "setup.status" => reply_setup_status(ws, state.setup_mode, id).await,
        "session.list" => reply_session_list(ws, state, id, params).await,
        "session.create" => reply_session_create(ws, state, id).await,
        "session.resume" => return reply_session_resume(ws, state, id, params).await,
        "prompt.submit" => reply_prompt_submit(ws, state, id, params).await,
        "session.interrupt" => reply_interrupt(ws, id, params).await,
        _ => return handle_special_test_method(ws, id, method).await,
    }
    false
}

async fn reply_setup_status(ws: &mut WebSocketStream<TcpStream>, mode: SetupMode, id: u64) {
    let reply = match mode {
        SetupMode::Ready => json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "ready": true, "reason": "ready", "provider_configured": true }
        }),
        SetupMode::Unconfigured => json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "ready": false, "reason": "no_key", "provider_configured": false }
        }),
        SetupMode::Malformed => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {}
        }),
        SetupMode::Unsupported => json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": -32601, "message": "setup.status unsupported" }
        }),
    };
    let _ = ws.send(Message::text(reply.to_string())).await;
}

async fn handle_special_test_method(
    ws: &mut WebSocketStream<TcpStream>,
    id: u64,
    method: &str,
) -> bool {
    match method {
        "test.ping" => {
            let _ = ws.send(Message::Ping(vec![9].into())).await;
            let _ = ws.send(Message::Pong(vec![9].into())).await;
            let stray = json!({"jsonrpc": "2.0", "id": 999_999, "result": {}});
            let _ = ws.send(Message::text(stray.to_string())).await;
            let ok = json!({"jsonrpc": "2.0", "id": id, "result": {"pong": true}});
            let _ = ws.send(Message::text(ok.to_string())).await;
            false
        }
        "test.slow" => {
            time::sleep(Duration::from_millis(80)).await;
            false
        }
        "test.binary" => {
            let _ = ws.send(Message::Binary(vec![7, 8].into())).await;
            true
        }
        "test.close_frame" => {
            let _ = ws.send(Message::Close(None)).await;
            true
        }
        "test.drop" => true,
        _ => {
            let err = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("unknown method: {method}")}
            });
            let _ = ws.send(Message::text(err.to_string())).await;
            false
        }
    }
}

async fn reply_session_list(
    ws: &mut WebSocketStream<TcpStream>,
    state: &ServerState,
    id: u64,
    params: &Value,
) {
    let limit = params["limit"].as_u64().unwrap_or(50) as usize;
    let offset = params["offset"].as_u64().unwrap_or(0) as usize;
    if offset == 9999 {
        let err = json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": 5000, "message": "sessions store unavailable" }
        });
        let _ = ws.send(Message::text(err.to_string())).await;
        return;
    }
    let guard = state.sessions.lock().await;
    let mut slice: Vec<Value> = guard
        .iter()
        .skip(offset)
        .take(limit)
        .map(session_summary_json)
        .collect();
    if state.faults.ghost_listed_session {
        slice.insert(
            0,
            json!({
                "id": "ghost-session-404",
                "title": "Ghost",
                "preview": "",
                "started_at": 1,
                "updated_at": 1,
                "message_count": 0,
                "source": "desktop"
            }),
        );
    }
    let next_offset = (offset + slice.len() < guard.len()).then_some(offset + slice.len());
    let reply = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "sessions": slice, "next_offset": next_offset }
    });
    let _ = ws.send(Message::text(reply.to_string())).await;
}

fn session_summary_json(sess: &MockSession) -> Value {
    let preview = sess
        .messages
        .first()
        .map_or_else(String::new, |(_, text)| text.clone());
    json!({
        "id": sess.id,
        "title": sess.title,
        "preview": preview,
        "started_at": 1_766_052_000_i64,
        "updated_at": 1_766_052_060_i64,
        "message_count": sess.messages.len(),
        "source": "desktop",
    })
}

async fn reply_session_create(ws: &mut WebSocketStream<TcpStream>, state: &ServerState, id: u64) {
    if state.faults.fail_create {
        let err = json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": 5001, "message": "create failed" }
        });
        let _ = ws.send(Message::text(err.to_string())).await;
        return;
    }
    if state.faults.empty_create_id {
        let bad = json!({ "jsonrpc": "2.0", "id": id, "result": { "session_id": "" } });
        let _ = ws.send(Message::text(bad.to_string())).await;
        return;
    }
    let mut guard = state.sessions.lock().await;
    let sid = format!("session-created-{}", guard.len() + 1);
    guard.push(MockSession {
        id: sid.clone(),
        title: String::new(),
        messages: Vec::new(),
    });
    let reply = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "session_id": sid,
            "stored_session_id": sid,
            "messages": [],
            "message_count": 0,
            "running": false,
            "replay_epoch": "epoch-mock-1"
        }
    });
    let _ = ws.send(Message::text(reply.to_string())).await;
}

async fn reply_session_resume(
    ws: &mut WebSocketStream<TcpStream>,
    state: &ServerState,
    id: u64,
    params: &Value,
) -> bool {
    if state.faults.drop_on_resume {
        let _ = ws.send(Message::Close(None)).await;
        return true;
    }
    let target_id = params["session_id"].as_str().unwrap_or_default();
    let guard = state.sessions.lock().await;
    let reply = match guard.iter().find(|sess| sess.id == target_id) {
        Some(sess) => {
            let messages: Vec<Value> = sess
                .messages
                .iter()
                .map(|(role, content)| json!({ "role": role, "content": content }))
                .collect();
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "session_id": sess.id,
                    "messages": messages,
                    "message_count": sess.messages.len(),
                    "running": false
                }
            })
        }
        None => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": 4001, "message": "session_not_found" }
        }),
    };
    let _ = ws.send(Message::text(reply.to_string())).await;
    false
}

async fn reply_prompt_submit(
    ws: &mut WebSocketStream<TcpStream>,
    state: &ServerState,
    id: u64,
    params: &Value,
) {
    let sid = params["session_id"].as_str().unwrap_or_default().to_owned();
    let text = params["text"].as_str().unwrap_or_default().to_owned();
    if let Some(err) = submit_error_reply(state.behavior, id, params, &text) {
        let _ = ws.send(Message::text(err.to_string())).await;
        return;
    }
    let adm = format!("adm-{id}");
    let reply_text = format!("Echo: **{text}**");
    record_mock_turn(state, &sid, &text, &reply_text).await;
    emit_submit_turn(ws, state.behavior, id, &sid, &adm, &text, &reply_text).await;
}

fn submit_error_reply(
    behavior: MockBehavior,
    id: u64,
    params: &Value,
    text: &str,
) -> Option<Value> {
    if behavior == MockBehavior::SharedToken && params.get("submission_id").is_some() {
        return Some(json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": 4000, "message": "submission_id is not accepted by this backend" }
        }));
    }
    if text == "__fail_submit__" {
        return Some(json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": 4009, "message": "session busy" }
        }));
    }
    None
}

async fn record_mock_turn(state: &ServerState, sid: &str, text: &str, reply_text: &str) {
    let mut guard = state.sessions.lock().await;
    if let Some(sess) = guard.iter_mut().find(|s| s.id == sid) {
        sess.messages.push(("user".to_owned(), text.to_owned()));
        sess.messages
            .push(("assistant".to_owned(), reply_text.to_owned()));
    }
}

async fn emit_submit_turn(
    ws: &mut WebSocketStream<TcpStream>,
    behavior: MockBehavior,
    id: u64,
    sid: &str,
    adm: &str,
    text: &str,
    reply_text: &str,
) {
    if behavior == MockBehavior::SharedToken {
        let receipt = json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "status": "streaming" }
        });
        let _ = ws.send(Message::text(receipt.to_string())).await;
        for frame in shared_turn_frames(sid, adm, text, reply_text) {
            let _ = ws.send(Message::text(frame.to_string())).await;
        }
        return;
    }
    let receipt = json!({
        "jsonrpc": "2.0", "id": id,
        "result": { "admission_id": adm, "status": "started", "outcome": null, "sequence": id }
    });
    let _ = ws.send(Message::text(receipt.to_string())).await;
    for frame in stream_turn_frames(sid, adm, text, reply_text) {
        let _ = ws.send(Message::text(frame.to_string())).await;
    }
}

fn shared_turn_frames(sid: &str, turn_id: &str, text: &str, reply_text: &str) -> [Value; 4] {
    let event = |kind: &str, seq: u64, payload: Value| {
        json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "type": kind,
                "session_id": sid,
                "seq": seq,
                "payload": payload
            }
        })
    };
    [
        event("message.start", 1, json!({ "turn_id": turn_id })),
        event(
            "message.delta",
            2,
            json!({ "turn_id": turn_id, "text": "Echo: " }),
        ),
        event(
            "message.delta",
            3,
            json!({ "turn_id": turn_id, "text": format!("**{text}**") }),
        ),
        event(
            "message.complete",
            4,
            json!({ "text": reply_text, "status": "complete" }),
        ),
    ]
}

fn stream_turn_frames(sid: &str, adm: &str, text: &str, reply_text: &str) -> [Value; 5] {
    let event = |kind: &str, seq: u64, payload: Value| {
        json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "type": kind,
                "session_id": sid,
                "seq": seq,
                "replay_epoch": "epoch-mock-1",
                "admission_id": adm,
                "payload": payload
            }
        })
    };
    [
        event("session.info", 0, json!({ "running": true })),
        event("message.start", 1, json!({ "turn_id": adm })),
        event(
            "message.delta",
            2,
            json!({ "turn_id": adm, "text": "Echo: " }),
        ),
        event(
            "message.delta",
            3,
            json!({ "turn_id": adm, "text": format!("**{text}**") }),
        ),
        event(
            "message.complete",
            4,
            json!({ "turn_id": adm, "text": reply_text, "status": "complete" }),
        ),
    ]
}

async fn reply_interrupt(ws: &mut WebSocketStream<TcpStream>, id: u64, params: &Value) {
    let sid = params["session_id"].as_str().unwrap_or_default().to_owned();
    if sid == "fail-cancel" {
        let err = json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": 4001, "message": "session not found" }
        });
        let _ = ws.send(Message::text(err.to_string())).await;
        return;
    }
    let ok = json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}});
    let _ = ws.send(Message::text(ok.to_string())).await;
    let interrupted = json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": {
            "type": "message.complete",
            "session_id": sid,
            "seq": 99,
            "replay_epoch": "epoch-mock-1",
            "admission_id": "adm-cancelled",
            "payload": {
                "text": "Partial reply",
                "status": "interrupted"
            }
        }
    });
    let _ = ws.send(Message::text(interrupted.to_string())).await;
}
