//! Regression tests for Desktop D3b review findings S1-S5, S8 and Evidence Gaps 1-2.

#[allow(dead_code)]
#[path = "support/chat_helpers.rs"]
mod chat_helpers;
#[allow(dead_code)]
#[path = "support/fake.rs"]
mod fake;

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chat_helpers::{ev, ready_chat, ready_with_epoch, rpc_error, rpc_reply, token, wait_until};
use fake::{Behaviour, Fake, Log, Ws};
use futures::{SinkExt, StreamExt};
use reformed_desktop::bridge::{Bridge, Status, MAX_NOTIFICATIONS};
use reformed_desktop::chat::{
    ChatEffect, ChatState, GatewayEventKind, MessageStatus, ReplayBatch, SessionLifecycle,
    SubmitError, SubmitReceipt, SubmitState,
};
use reformed_desktop::client::{Client, Options};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message as WsMsg;

static S4_S5_CREATES: AtomicUsize = AtomicUsize::new(0);
static S4_S5_GATE: OnceLock<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>> = OnceLock::new();

fn s4_s5_script(mut ws: Ws, _log: Log, _conn: usize) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        let _ = ws.send(ready_with_epoch("ep-1")).await;
        while let Some(Ok(WsMsg::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = &req["id"];
            let method = req["method"].as_str().unwrap_or("");
            if method == "session.create" {
                let n = S4_S5_CREATES.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let _ = ws.send(rpc_error(id, -32000, "temporary fail")).await;
                } else {
                    let _ = ws.send(rpc_reply(id, json!({"session_id": "s-ok"}))).await;
                }
            } else if method == "prompt.submit" {
                let rx = S4_S5_GATE.get().and_then(|m| m.lock().unwrap().take());
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                let _ = ws
                    .send(rpc_reply(
                        id,
                        json!({"status": "started", "admission_id": "adm-stale"}),
                    ))
                    .await;
            }
        }
    })
}

/// S1: Live event arriving beyond replay snapshot triggers follow-up replay until caught up;
/// repeated zero-progress stall disconnects cleanly.
#[test]
fn s1_live_event_during_replay_triggers_follow_up_replay_and_handles_stall() {
    let (mut chat, sid) = ready_chat();
    assert_eq!(
        chat.on_event(ev(
            1,
            &sid,
            1,
            GatewayEventKind::MessageDelta {
                turn_id: Some("t1".into()),
                admission_id: Some("adm-1".into()),
                text: "one".into(),
            },
        )),
        None
    );

    // Gap at seq 4 starts replay from last_seq=1.
    let Some(ChatEffect::ReplayEvents {
        request_id: r1,
        last_seen: 1,
        ..
    }) = chat.on_event(ev(
        1,
        &sid,
        4,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "four".into(),
        },
    ))
    else {
        panic!("expected initial ReplayEvents");
    };

    // Live event 6 arrives whilst replay is in flight -> recorded as replay_target_seq=6.
    assert_eq!(
        chat.on_event(ev(
            1,
            &sid,
            6,
            GatewayEventKind::MessageComplete {
                turn_id: Some("t1".into()),
                admission_id: Some("adm-1".into()),
                text: "done".into(),
                status: "complete".into(),
                error: None,
            },
        )),
        None
    );

    // First replay batch ends at 5 -> must NOT become Ready; must emit follow-up replay from 5.
    let batch1 = ReplayBatch {
        events: (2..=5)
            .map(|s| {
                ev(
                    1,
                    &sid,
                    s,
                    GatewayEventKind::MessageDelta {
                        turn_id: Some("t1".into()),
                        admission_id: Some("adm-1".into()),
                        text: format!("-{s}"),
                    },
                )
            })
            .collect(),
        latest_seq: 5,
        truncated: false,
        epoch: Some("ep-1".into()),
    };
    let Some(ChatEffect::ReplayEvents {
        request_id: r2,
        last_seen: 5,
        ..
    }) = chat.on_replay_result(1, &sid, "ep-1", &r1, Ok(batch1))
    else {
        panic!("expected follow-up ReplayEvents from 5");
    };
    assert!(matches!(
        chat.lifecycle(),
        SessionLifecycle::Replaying { .. }
    ));

    // Zero-progress batch retries once, then stalls to Disconnected if still empty.
    let empty = ReplayBatch {
        events: Vec::new(),
        latest_seq: 5,
        truncated: false,
        epoch: Some("ep-1".into()),
    };
    let Some(ChatEffect::ReplayEvents {
        request_id: r3,
        last_seen: 5,
        ..
    }) = chat.on_replay_result(1, &sid, "ep-1", &r2, Ok(empty.clone()))
    else {
        panic!("expected one zero-progress retry");
    };
    assert_eq!(chat.on_replay_result(1, &sid, "ep-1", &r3, Ok(empty)), None);
    assert_eq!(chat.lifecycle(), &SessionLifecycle::Disconnected);
    assert!(chat.last_error().unwrap_or_default().contains("stalled"));

    // Recover and deliver event 6 -> becomes Ready with complete content.
    let Some(ChatEffect::ReplayEvents {
        request_id: r4,
        last_seen: 5,
        ..
    }) = chat.on_connected(1, "ep-1".into())
    else {
        panic!("expected recovery ReplayEvents");
    };
    let batch2 = ReplayBatch {
        events: vec![ev(
            1,
            &sid,
            6,
            GatewayEventKind::MessageComplete {
                turn_id: Some("t1".into()),
                admission_id: Some("adm-1".into()),
                text: "complete-6".into(),
                status: "complete".into(),
                error: None,
            },
        )],
        latest_seq: 6,
        truncated: false,
        epoch: Some("ep-1".into()),
    };
    assert_eq!(
        chat.on_replay_result(1, &sid, "ep-1", &r4, Ok(batch2)),
        None
    );
    assert!(matches!(chat.lifecycle(), SessionLifecycle::Ready { .. }));
    assert_eq!(chat.last_seq(), 6);
    assert_eq!(chat.transcript().back().unwrap().content, "complete-6");
}

/// S2: Authoritative terminal content replaces partial delta content (complete and failed).
#[test]
fn s2_authoritative_terminal_content_replaces_partial_deltas() {
    let (mut chat, sid) = ready_chat();
    chat.on_event(ev(
        1,
        &sid,
        1,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "A".into(),
        },
    ));
    chat.on_event(ev(
        1,
        &sid,
        2,
        GatewayEventKind::MessageComplete {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "AB".into(),
            status: "complete".into(),
            error: None,
        },
    ));
    assert_eq!(chat.transcript()[0].content, "AB");
    assert_eq!(chat.transcript()[0].status, MessageStatus::Complete);

    // Same for failed terminal turn with authoritative partial text.
    chat.on_event(ev(
        1,
        &sid,
        3,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t2".into()),
            admission_id: Some("adm-2".into()),
            text: "X".into(),
        },
    ));
    chat.on_event(ev(
        1,
        &sid,
        4,
        GatewayEventKind::MessageComplete {
            turn_id: Some("t2".into()),
            admission_id: Some("adm-2".into()),
            text: "XY".into(),
            status: "error".into(),
            error: Some("failed".into()),
        },
    ));
    assert_eq!(chat.transcript()[1].content, "XY");
    assert_eq!(chat.transcript()[1].status, MessageStatus::Failed);
}

/// S3: Late delta/completion from a previously admitted turn cannot falsely confirm a newer prompt.
#[test]
fn s3_prior_admission_events_do_not_falsely_confirm_new_submission() {
    let (mut chat, sid) = ready_chat();
    chat.set_composer("First prompt");
    let ChatEffect::SubmitPrompt { op_id: op1, .. } = chat.submit().unwrap() else {
        panic!("expected SubmitPrompt");
    };
    // adm-1 emits a delta (confirming op1 and binding adm-1), then a late transport error hits op1.
    chat.on_event(ev(
        1,
        &sid,
        1,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "part1".into(),
        },
    ));
    assert!(chat.on_submit_result(
        1,
        &sid,
        "ep-1",
        &op1,
        Err(SubmitError::Transport("late drop".into())),
    ));
    assert!(matches!(
        chat.submit_state(),
        SubmitState::Uncertain {
            admission_id: Some(ref aid),
            ..
        } if aid == "adm-1"
    ));

    // User dismisses uncertainty and submits a second prompt.
    chat.resolve_uncertainty();
    chat.set_composer("Second prompt");
    let ChatEffect::SubmitPrompt { op_id: op2, .. } = chat.submit().unwrap() else {
        panic!("expected SubmitPrompt 2");
    };

    // Late delta + complete for adm-1 arrive whilst op2 is Submitting -> op2 MUST stay Submitting.
    chat.on_event(ev(
        1,
        &sid,
        2,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "-part2".into(),
        },
    ));
    chat.on_event(ev(
        1,
        &sid,
        3,
        GatewayEventKind::MessageComplete {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "part1-part2".into(),
            status: "complete".into(),
            error: None,
        },
    ));
    assert!(matches!(
        chat.submit_state(),
        SubmitState::Submitting { ref op_id, .. } if op_id == &op2
    ));
    assert_eq!(chat.composer(), "Second prompt");

    // Now adm-2 confirms and completes op2 cleanly.
    chat.on_event(ev(
        1,
        &sid,
        4,
        GatewayEventKind::MessageComplete {
            turn_id: Some("t2".into()),
            admission_id: Some("adm-2".into()),
            text: "answer-2".into(),
            status: "complete".into(),
            error: None,
        },
    ));
    assert_eq!(chat.submit_state(), &SubmitState::Idle);
    assert_eq!(chat.composer(), "");
}

/// S8: Early event confirmation followed by delayed RPC receipt increments confirmed_seq once
/// and preserves an identical draft retyped in between.
#[test]
fn s8_confirmation_is_idempotent_and_preserves_retyped_identical_draft() {
    let (mut chat, sid) = ready_chat();
    chat.set_composer("ping");
    let ChatEffect::SubmitPrompt { op_id, .. } = chat.submit().unwrap() else {
        panic!("expected SubmitPrompt");
    };
    // Early delta confirms op_id -> confirmed_seq = 1, composer cleared.
    chat.on_event(ev(
        1,
        &sid,
        1,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "pong".into(),
        },
    ));
    assert_eq!(chat.snapshot().confirmed_seq, 1);
    assert_eq!(chat.composer(), "");

    // User retypes the exact same draft before the delayed RPC receipt arrives.
    chat.set_composer("ping");
    assert!(chat.on_submit_result(
        1,
        &sid,
        "ep-1",
        &op_id,
        Ok(SubmitReceipt {
            admission_id: Some("adm-1".into()),
            terminal: false,
            failed: false,
            error: None,
        }),
    ));
    assert_eq!(chat.snapshot().confirmed_seq, 1);
    assert_eq!(chat.composer(), "ping");
}

/// Evidence Gaps 1 & 2: Lost session.create reply reuses the same request_id on reconnect;
/// per-message byte bound truncates safely at UTF-8 boundaries.
#[test]
fn evidence_gaps_create_request_id_reused_and_message_bytes_bounded() {
    let mut chat = ChatState::with_limits(10, 6);
    let Some(ChatEffect::CreateSession { request_id: r1, .. }) =
        chat.on_connected(1, "ep-1".into())
    else {
        panic!("expected CreateSession");
    };
    chat.on_disconnected(1, "lost reply".into());
    let Some(ChatEffect::CreateSession { request_id: r2, .. }) =
        chat.on_connected(2, "ep-1".into())
    else {
        panic!("expected retry CreateSession");
    };
    assert_eq!(r1, r2, "same epoch retry must reuse request_id");
    assert!(chat.on_session_created(2, "ep-1", &r2, Ok("sess-1".into())));

    // UTF-8 safe byte cap (6 bytes): "café" is 5 bytes, adding "!!" keeps only "café!".
    chat.on_event(ev(
        2,
        "sess-1",
        1,
        GatewayEventKind::MessageDelta {
            turn_id: None,
            admission_id: Some("a1".into()),
            text: "café".into(),
        },
    ));
    chat.on_event(ev(
        2,
        "sess-1",
        2,
        GatewayEventKind::MessageDelta {
            turn_id: None,
            admission_id: Some("a1".into()),
            text: "!!extra".into(),
        },
    ));
    assert_eq!(chat.transcript()[0].content, "café!");
    chat.on_event(ev(
        2,
        "sess-1",
        3,
        GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: Some("a1".into()),
            text: "1234567890".into(),
            status: "complete".into(),
            error: None,
        },
    ));
    assert_eq!(chat.transcript()[0].content, "123456");
}

/// S4 & S5: Selecting a new run invalidates ChatState immediately and drops delayed run-1 replies;
/// create RPC rejection keeps transport Connected whilst allowing Bridge::reconnect() recovery.
#[test]
fn s4_and_s5_run_selection_invalidation_and_session_recovery_over_connected_transport() {
    S4_S5_CREATES.store(0, Ordering::SeqCst);
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    *S4_S5_GATE.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(gate_rx);

    let server = Fake::start(Behaviour::default(), s4_s5_script);

    let (client, events) = Client::with_options(Options::default(), || {});
    let bridge = Bridge::from_client(
        client,
        events,
        MAX_NOTIFICATIONS,
        Arc::new(|_| {}),
        Arc::new(|| {}),
    );
    bridge.select_run(1);
    bridge.connect(server.addr, token(), 1);

    // S5: Transport Connected, chat Disconnected due to create RPC rejection.
    wait_until("create failure", || {
        matches!(bridge.status(), Status::Connected { run: 1, .. })
            && matches!(
                bridge.chat_snapshot().lifecycle,
                SessionLifecycle::Disconnected
            )
    });
    assert!(
        bridge.reconnect(),
        "S5: reconnect must retry session over live transport"
    );
    wait_until("recovered session ready", || {
        matches!(
            bridge.chat_snapshot().lifecycle,
            SessionLifecycle::Ready { .. }
        )
    });
    assert!(!bridge.reconnect(), "reconnect while Ready returns false");

    // S4: Submit on run 1, select run 2 before reply arrives -> immediate Disconnected & stale reply ignored.
    bridge.submit_prompt("stale-run-msg").unwrap();
    bridge.select_run(2);
    assert_eq!(
        bridge.chat_snapshot().lifecycle,
        SessionLifecycle::Disconnected
    );
    let _ = gate_tx.send(());
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        bridge.chat_snapshot().lifecycle,
        SessionLifecycle::Disconnected
    );
    assert_eq!(bridge.chat_snapshot().confirmed_seq, 0);
}
