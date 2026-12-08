//! Targeted coverage tests for Desktop D3b chat state transitions, replay edge cases,
//! and bridge shutdown/timeout/reconnect guard paths.

#[allow(dead_code)]
#[path = "support/chat_helpers.rs"]
mod chat_helpers;
#[allow(dead_code)]
#[path = "support/fake.rs"]
mod fake;

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use chat_helpers::{
    bridge_for, event_frame, ready_chat, ready_with_epoch, rpc_reply, token, wait_until,
};
use fake::{Behaviour, Fake, Log, Ws};
use futures::{SinkExt, StreamExt};
use reformed_desktop::bridge::{Bridge, Status};
use reformed_desktop::chat::{
    ChatEffect, GatewayEvent, GatewayEventKind, MessageStatus, ReplayBatch, Role, SessionLifecycle,
    SubmitError, SubmitReceipt, SubmitState,
};
use reformed_desktop::client::{Client, Options};
use reformed_desktop::engine;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

fn replay_drop_script(
    mut ws: Ws,
    log: Log,
    _conn: usize,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(ready_with_epoch("ep-drop")).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(text.as_str()).unwrap();
            let id = &req["id"];
            match req["method"].as_str().unwrap() {
                "session.create" => {
                    ws.send(rpc_reply(id, json!({"session_id": "sess-drop"})))
                        .await
                        .unwrap();
                }
                "trigger.gap" => {
                    ws.send(rpc_reply(id, json!({}))).await.unwrap();
                    ws.send(event_frame(json!({
                        "type": "session.info",
                        "session_id": "sess-drop",
                        "seq": 5,
                        "replay_epoch": "ep-drop",
                        "payload": {}
                    })))
                    .await
                    .unwrap();
                }
                "session.events.since" => {
                    log.push("replay.seen");
                    while ws.next().await.is_some() {}
                    return;
                }
                _ => {}
            }
        }
    })
}

fn submit_drop_script(
    mut ws: Ws,
    log: Log,
    _conn: usize,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(ready_with_epoch("ep-sub")).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(text.as_str()).unwrap();
            let id = &req["id"];
            match req["method"].as_str().unwrap() {
                "session.create" => {
                    ws.send(rpc_reply(id, json!({"session_id": "sess-sub"})))
                        .await
                        .unwrap();
                }
                "prompt.submit" => {
                    log.push("submit.seen");
                    while ws.next().await.is_some() {}
                    return;
                }
                _ => {}
            }
        }
    })
}

fn write_timeout_script(
    mut ws: Ws,
    log: Log,
    _conn: usize,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(ready_with_epoch("ep-to")).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(text.as_str()).unwrap();
            let id = &req["id"];
            if req["method"].as_str() == Some("session.create") {
                ws.send(rpc_reply(id, json!({"session_id": "sess-to"})))
                    .await
                    .unwrap();
                log.push("reading.stopped");
                // Stop reading the socket so client writes back up and hit write timeout.
                futures::future::pending::<()>().await;
            }
        }
    })
}

#[test]
fn chat_submit_guards_early_promotion_and_streaming_receipt() {
    let (mut chat, sid) = ready_chat();
    chat.set_composer("Hello");
    let ChatEffect::SubmitPrompt { op_id, .. } = chat.submit().unwrap() else {
        panic!("expected SubmitPrompt");
    };

    // Wrong run (0 and stale) and wrong session/epoch are rejected before matching submit state.
    let ok = || {
        Ok(SubmitReceipt {
            admission_id: None,
            terminal: false,
            failed: false,
            error: None,
        })
    };
    assert!(!chat.on_submit_result(0, &sid, "ep-1", &op_id, ok()));
    assert!(!chat.on_submit_result(2, &sid, "ep-1", &op_id, ok()));
    assert!(!chat.on_submit_result(1, "sess-other", "ep-1", &op_id, ok()));
    assert!(!chat.on_submit_result(1, &sid, "ep-other", &op_id, ok()));

    // Event arrives whilst still in Submitting -> promotes via Submitting arm to Streaming,
    // exercising matching replay_epoch and seq: None paths as well.
    let effect = chat.on_event(GatewayEvent {
        run: 1,
        session_id: Some(sid.clone()),
        seq: None,
        replay_epoch: Some("ep-1".into()),
        kind: GatewayEventKind::MessageStart {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
        },
    });
    assert!(effect.is_none());
    assert!(matches!(
        chat.snapshot().submit,
        SubmitState::Streaming { .. }
    ));

    // Late RPC receipt arrives whilst already Streaming -> hits Streaming arm in on_submit_result.
    assert!(chat.on_submit_result(1, &sid, "ep-1", &op_id, ok()));
    assert!(matches!(
        chat.snapshot().submit,
        SubmitState::Streaming { .. }
    ));

    // Timeout marks submission Uncertain, then a late receipt resolves the Uncertain arm.
    assert!(chat.on_submit_result(
        1,
        &sid,
        "ep-1",
        &op_id,
        Err(SubmitError::Timeout("slow".into())),
    ));
    assert!(matches!(
        chat.snapshot().submit,
        SubmitState::Uncertain { .. }
    ));
    assert!(chat.on_submit_result(1, &sid, "ep-1", &op_id, ok()));
    assert!(matches!(
        chat.snapshot().submit,
        SubmitState::Streaming { .. }
    ));

    // Events with missing or empty replay_epoch bypass the epoch-mismatch guard.
    for replay_epoch in [None, Some(String::new())] {
        assert!(chat
            .on_event(GatewayEvent {
                run: 1,
                session_id: Some(sid.clone()),
                seq: None,
                replay_epoch,
                kind: GatewayEventKind::Other,
            })
            .is_none());
    }
}

#[test]
fn chat_replay_same_epoch_unsequenced_failed_orphan_and_admission_eviction() {
    let (mut chat, sid) = ready_chat();

    // Trigger replay via a sequence gap.
    let Some(ChatEffect::ReplayEvents { request_id, .. }) = chat.on_event(GatewayEvent {
        run: 1,
        session_id: Some(sid.clone()),
        seq: Some(3),
        replay_epoch: Some("ep-1".into()),
        kind: GatewayEventKind::Other,
    }) else {
        panic!("expected ReplayEvents");
    };

    // Replay returns matching epoch and an event with seq: None alongside a contiguous event.
    let next = chat.on_replay_result(
        1,
        &sid,
        "ep-1",
        &request_id,
        Ok(ReplayBatch {
            events: vec![
                GatewayEvent {
                    run: 1,
                    session_id: Some(sid.clone()),
                    seq: None,
                    replay_epoch: Some("ep-1".into()),
                    kind: GatewayEventKind::Other,
                },
                GatewayEvent {
                    run: 1,
                    session_id: Some(sid.clone()),
                    seq: Some(1),
                    replay_epoch: Some("ep-1".into()),
                    kind: GatewayEventKind::Other,
                },
                GatewayEvent {
                    run: 1,
                    session_id: Some(sid.clone()),
                    seq: Some(2),
                    replay_epoch: Some("ep-1".into()),
                    kind: GatewayEventKind::Other,
                },
                GatewayEvent {
                    run: 1,
                    session_id: Some(sid.clone()),
                    seq: Some(3),
                    replay_epoch: Some("ep-1".into()),
                    kind: GatewayEventKind::Other,
                },
            ],
            latest_seq: 3,
            truncated: false,
            epoch: Some("ep-1".into()),
        }),
    );
    assert!(next.is_none());
    assert!(matches!(
        chat.snapshot().lifecycle,
        SessionLifecycle::Ready { .. }
    ));

    // Failed MessageComplete for an admission with no existing assistant message in transcript.
    chat.on_event(GatewayEvent {
        run: 1,
        session_id: Some(sid.clone()),
        seq: Some(4),
        replay_epoch: Some("ep-1".into()),
        kind: GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: Some("adm-orphan".into()),
            text: String::new(),
            status: "failed".into(),
            error: Some("boom".into()),
        },
    });
    assert!(chat.snapshot().transcript.iter().any(|m| {
        m.role == Role::Error && m.content == "boom" && m.status == MessageStatus::Failed
    }));

    // Complete > MAX_COMPLETED_ADMISSIONS (32) distinct admissions to exercise eviction.
    for i in 0..34u64 {
        chat.on_event(GatewayEvent {
            run: 1,
            session_id: Some(sid.clone()),
            seq: Some(3 + i),
            replay_epoch: Some("ep-1".into()),
            kind: GatewayEventKind::MessageComplete {
                turn_id: None,
                admission_id: Some(format!("adm-evict-{i}")),
                text: format!("ok-{i}"),
                status: "complete".into(),
                error: None,
            },
        });
    }
    assert_eq!(chat.snapshot().last_seq, 36);

    // Replay response with missing/empty epoch bypasses epoch-rotation check.
    for epoch in [None, Some(String::new())] {
        let gap_seq = chat.snapshot().last_seq + 2;
        let Some(ChatEffect::ReplayEvents { request_id, .. }) = chat.on_event(GatewayEvent {
            run: 1,
            session_id: Some(sid.clone()),
            seq: Some(gap_seq),
            replay_epoch: None,
            kind: GatewayEventKind::Other,
        }) else {
            panic!("expected ReplayEvents");
        };
        let cur = chat.snapshot().last_seq;
        assert!(chat
            .on_replay_result(
                1,
                &sid,
                "ep-1",
                &request_id,
                Ok(ReplayBatch {
                    events: vec![
                        GatewayEvent {
                            run: 1,
                            session_id: Some(sid.clone()),
                            seq: Some(cur + 1),
                            replay_epoch: None,
                            kind: GatewayEventKind::Other,
                        },
                        GatewayEvent {
                            run: 1,
                            session_id: Some(sid.clone()),
                            seq: Some(gap_seq),
                            replay_epoch: None,
                            kind: GatewayEventKind::Other,
                        },
                    ],
                    latest_seq: gap_seq,
                    truncated: false,
                    epoch,
                }),
            )
            .is_none());
    }
}

#[test]
fn bridge_reconnect_and_restart_guard_paths() {
    let (client, events) = Client::new(|| {});
    let bridge = bridge_for(client, events);
    bridge.select_run(1);
    // active_run != 0 and not Connected, but last_endpoint is None -> false.
    assert!(!bridge.reconnect());

    let stopped = Bridge::stopped("unavailable".into());
    stopped.select_run(1);
    let addr: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    stopped.set_reconnect_target(addr, engine::Token::generate().unwrap());
    // client is None -> reconnect returns false; on_lost is None -> restart_engine returns false.
    assert!(!stopped.reconnect());
    assert!(!stopped.restart_engine());
}

#[test]
fn bridge_drop_whilst_replay_and_submit_inflight_exits_cleanly() {
    // 1. In-flight replay waiter observes shutting_down = true when Bridge is dropped.
    let fake_replay = Fake::start(Behaviour::default(), replay_drop_script);
    let (client, events) = Client::new(|| {});
    let bridge = bridge_for(client, events);
    bridge.select_run(1);
    bridge.connect(fake_replay.addr, token(), 1);
    wait_until("session ready for replay drop", || {
        matches!(
            bridge.chat_snapshot().lifecycle,
            SessionLifecycle::Ready { .. }
        )
    });
    let _gap = bridge.request::<Value>("trigger.gap", json!({}));
    fake_replay.log.wait_for("replay.seen");
    drop(bridge);

    // 2. In-flight submit waiter observes shutting_down = true when Bridge is dropped.
    let fake_submit = Fake::start(Behaviour::default(), submit_drop_script);
    let (client, events) = Client::new(|| {});
    let bridge = bridge_for(client, events);
    bridge.select_run(1);
    bridge.connect(fake_submit.addr, token(), 1);
    wait_until("session ready for submit drop", || {
        matches!(
            bridge.chat_snapshot().lifecycle,
            SessionLifecycle::Ready { .. }
        )
    });
    bridge.submit_prompt("hold me").unwrap();
    fake_submit.log.wait_for("submit.seen");
    drop(bridge);
}

#[test]
fn bridge_submit_write_timeout_marks_uncertain_with_timeout_reason() {
    let fake = Fake::start(Behaviour::default(), write_timeout_script);
    let opts = Options {
        write: Duration::from_millis(50),
        close: Duration::from_millis(50),
        max_pending: 64,
        ..Options::default()
    };
    let (client, events) = Client::with_options(opts, || {});
    let bridge = bridge_for(client, events);
    bridge.select_run(1);
    bridge.connect(fake.addr, token(), 1);
    fake.log.wait_for("reading.stopped");
    wait_until("session ready before write stall", || {
        matches!(
            bridge.chat_snapshot().lifecycle,
            SessionLifecycle::Ready { .. }
        )
    });

    bridge.submit_prompt("will time out").unwrap();
    // Fill the loopback send buffer so a write stalls past `opts.write` and settles pending replies
    // with `client::Error::Timeout`.
    let pad = "x".repeat(512 * 1024);
    let mut replies = Vec::new();
    for _ in 0..32 {
        if !matches!(bridge.status(), Status::Connected { .. }) {
            break;
        }
        if let Some(r) = bridge.request::<Value>("pad", json!({ "d": pad })) {
            replies.push(r);
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    wait_until("submit transitions to Uncertain on write timeout", || {
        matches!(
            bridge.chat_snapshot().submit,
            SubmitState::Uncertain { ref reason, .. } if reason.contains("too long")
        )
    });
    drop(replies);
}
