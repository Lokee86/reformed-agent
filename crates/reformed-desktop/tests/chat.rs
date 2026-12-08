//! Desktop D3b pure ChatState lifecycle, submission and replay invariant tests (1-9).

#[allow(dead_code)]
#[path = "support/chat_helpers.rs"]
mod chat_helpers;

use chat_helpers::{ev, ready_chat};
use reformed_desktop::chat::{
    ChatEffect, ChatState, GatewayEvent, GatewayEventKind, MessageStatus, ReplayBatch, Role,
    SessionLifecycle, SubmitReceipt, SubmitRejected, SubmitState,
};

/// 1. Initial connect -> exactly one session created.
#[test]
fn initial_connect_creates_exactly_one_session() {
    let mut chat = ChatState::new().with_id_prefix("p".into());
    assert_eq!(chat.lifecycle(), &SessionLifecycle::Disconnected);
    assert!(!chat.can_submit());
    assert_eq!(chat.session_id(), None);
    assert_eq!(chat.replay_epoch(), None);

    // Run 0 is ignored.
    assert_eq!(chat.on_connected(0, "ep-1".into()), None);

    let effect = chat.on_connected(1, "ep-1".into());
    let Some(ChatEffect::CreateSession {
        run: 1,
        epoch,
        request_id,
    }) = effect
    else {
        panic!("expected CreateSession, got {effect:?}");
    };
    assert_eq!(epoch, "ep-1");
    assert!(request_id.len() >= 16);
    assert!(chat.on_session_created(1, &epoch, &request_id, Ok("s-1".into())));
    assert_eq!(chat.session_id(), Some("s-1"));
    assert_eq!(chat.replay_epoch(), Some("ep-1"));
    assert!(chat.can_submit());

    // Error on session.create returns to Disconnected with last_error set.
    let mut failing = ChatState::new();
    let Some(ChatEffect::CreateSession {
        run,
        epoch,
        request_id,
    }) = failing.on_connected(1, "ep-1".into())
    else {
        panic!("expected CreateSession");
    };
    assert!(failing.on_session_created(run, &epoch, &request_id, Err("boom".into())));
    assert_eq!(failing.lifecycle(), &SessionLifecycle::Disconnected);
    assert_eq!(failing.last_error(), Some("boom"));
}

/// 2. Duplicate connect -> no duplicate session.
#[test]
fn duplicate_connect_does_not_create_duplicate_session() {
    let mut chat = ChatState::new();
    let Some(ChatEffect::CreateSession {
        run,
        epoch,
        request_id,
    }) = chat.on_connected(1, "ep-1".into())
    else {
        panic!("expected CreateSession");
    };
    // Duplicate while CreatingSession.
    assert_eq!(chat.on_connected(1, "ep-1".into()), None);
    assert!(chat.on_session_created(run, &epoch, &request_id, Ok("s-1".into())));
    // Duplicate while Ready.
    assert_eq!(chat.on_connected(1, "ep-1".into()), None);
    // Stale lower run also ignored.
    assert_eq!(chat.on_connected(0, "ep-1".into()), None);
}

/// 3. Submit -> correct session and prompt; empty / not-ready rejected.
#[test]
fn submit_targets_active_session_and_rejects_not_ready_or_empty() {
    let mut disconnected = ChatState::new();
    disconnected.set_composer("hi");
    assert_eq!(disconnected.submit(), Err(SubmitRejected::NotReady));

    let (mut chat, sid) = ready_chat();
    chat.set_composer("   ");
    assert_eq!(chat.submit(), Err(SubmitRejected::Empty));

    chat.set_composer("Hello agent");
    assert_eq!(chat.composer(), "Hello agent");
    let Ok(ChatEffect::SubmitPrompt {
        run,
        session_id,
        epoch,
        op_id,
        text,
    }) = chat.submit()
    else {
        panic!("expected SubmitPrompt");
    };
    assert_eq!(run, 1);
    assert_eq!(session_id, sid);
    assert_eq!(epoch, "ep-1");
    assert_eq!(text, "Hello agent");
    assert!(matches!(
        chat.submit_state(),
        SubmitState::Submitting { .. }
    ));

    // Confirmed receipt clears matching draft and records user message once.
    assert!(chat.on_submit_result(
        1,
        &sid,
        "ep-1",
        &op_id,
        Ok(SubmitReceipt {
            admission_id: None,
            terminal: false,
            failed: false,
            error: None,
        }),
    ));
    assert_eq!(chat.composer(), "");
    assert_eq!(chat.transcript().len(), 1);
    assert_eq!(chat.transcript()[0].role, Role::User);
    assert_eq!(chat.transcript()[0].content, "Hello agent");
}

/// 4. Double submit -> second submission rejected independently of UI.
#[test]
fn double_submit_is_rejected_in_state_model() {
    let (mut chat, sid) = ready_chat();
    chat.set_composer("First");
    let Ok(ChatEffect::SubmitPrompt { op_id, .. }) = chat.submit() else {
        panic!("expected SubmitPrompt");
    };
    chat.set_composer("Second");
    assert_eq!(chat.submit(), Err(SubmitRejected::InFlight));

    // Also rejected while Streaming.
    assert!(chat.on_submit_result(
        1,
        &sid,
        "ep-1",
        &op_id,
        Ok(SubmitReceipt {
            admission_id: None,
            terminal: false,
            failed: false,
            error: None,
        }),
    ));
    assert_eq!(chat.submit(), Err(SubmitRejected::InFlight));
}

/// 5. Same-epoch reconnect -> existing session recovered via replay, not recreated;
///    stale-run Submitting transitions to Uncertain even if Disconnected was skipped.
#[test]
fn same_epoch_reconnect_recovers_existing_session_and_unwedges_stale_submit() {
    let (mut chat, sid) = ready_chat();
    assert_eq!(
        chat.on_event(ev(
            1,
            &sid,
            1,
            GatewayEventKind::MessageStart {
                turn_id: Some("t1".into()),
                admission_id: Some("adm-1".into()),
            },
        )),
        None
    );
    assert_eq!(
        chat.on_event(ev(
            1,
            &sid,
            2,
            GatewayEventKind::MessageDelta {
                turn_id: Some("t1".into()),
                admission_id: Some("adm-1".into()),
                text: "Hello".into(),
            },
        )),
        None
    );
    assert_eq!(chat.last_seq(), 2);

    chat.on_disconnected(1, "socket closed".into());
    assert_eq!(chat.lifecycle(), &SessionLifecycle::Disconnected);
    assert_eq!(chat.transcript().len(), 1);

    let effect = chat.on_connected(2, "ep-1".into());
    let Some(ChatEffect::ReplayEvents {
        run: 2,
        session_id,
        epoch,
        last_seen: 2,
        request_id,
    }) = effect
    else {
        panic!("expected ReplayEvents, got {effect:?}");
    };
    assert_eq!(session_id, sid);
    assert_eq!(epoch, "ep-1");

    // Duplicate connect while Replaying is ignored.
    assert_eq!(chat.on_connected(2, "ep-1".into()), None);

    // Real gateway omits turn_id on message.complete and keys by admission_id.
    let follow_up = chat.on_replay_result(
        2,
        &sid,
        "ep-1",
        &request_id,
        Ok(ReplayBatch {
            events: vec![
                GatewayEvent {
                    run: 0,
                    session_id: None,
                    seq: Some(3),
                    replay_epoch: Some("ep-1".into()),
                    kind: GatewayEventKind::MessageDelta {
                        turn_id: Some("t1".into()),
                        admission_id: Some("adm-1".into()),
                        text: " world".into(),
                    },
                },
                ev(
                    2,
                    &sid,
                    4,
                    GatewayEventKind::MessageComplete {
                        turn_id: None,
                        admission_id: Some("adm-1".into()),
                        text: "Hello world".into(),
                        status: "complete".into(),
                        error: None,
                    },
                ),
            ],
            latest_seq: 4,
            truncated: false,
            epoch: Some("ep-1".into()),
        }),
    );
    assert_eq!(follow_up, None);
    assert_eq!(chat.last_seq(), 4);
    assert_eq!(chat.transcript().len(), 1);
    assert_eq!(chat.transcript()[0].content, "Hello world");
    assert_eq!(chat.transcript()[0].status, MessageStatus::Complete);

    // If a new run connects directly without Disconnected while Submitting, submit moves to Uncertain.
    chat.set_composer("In flight across run switch");
    assert!(chat.submit().is_ok());
    assert!(matches!(
        chat.submit_state(),
        SubmitState::Submitting { .. }
    ));
    let _ = chat.on_connected(3, "ep-1".into());
    assert!(matches!(chat.submit_state(), SubmitState::Uncertain { .. }));
}

/// 6. Changed epoch -> old session invalidated, cursor/transcript reset, fresh session created.
#[test]
fn changed_epoch_invalidates_old_session_and_creates_fresh_session() {
    let (mut chat, sid) = ready_chat();
    chat.on_event(ev(
        1,
        &sid,
        1,
        GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: Some("adm-old".into()),
            text: "old".into(),
            status: "complete".into(),
            error: None,
        },
    ));
    assert_eq!(chat.last_seq(), 1);
    assert_eq!(chat.transcript().len(), 1);

    chat.on_disconnected(1, "restarted".into());
    let effect = chat.on_connected(2, "ep-2".into());
    assert!(matches!(
        effect,
        Some(ChatEffect::CreateSession { run: 2, ref epoch, .. }) if epoch == "ep-2"
    ));
    assert_eq!(chat.session_id(), None);
    assert_eq!(chat.last_seq(), 0);
    assert!(chat.transcript().is_empty());
    assert_eq!(chat.submit_state(), &SubmitState::Idle);
}

/// 6b. Changed epoch reported mid-replay also invalidates and requests a fresh session.
#[test]
fn changed_epoch_in_replay_batch_invalidates_and_creates_fresh_session() {
    let (mut chat, sid) = ready_chat();
    chat.on_disconnected(1, "dropped".into());
    let Some(ChatEffect::ReplayEvents { request_id, .. }) = chat.on_connected(2, "ep-1".into())
    else {
        panic!("expected ReplayEvents");
    };
    let follow_up = chat.on_replay_result(
        2,
        &sid,
        "ep-1",
        &request_id,
        Ok(ReplayBatch {
            events: vec![],
            latest_seq: 0,
            truncated: false,
            epoch: Some("ep-new".into()),
        }),
    );
    assert!(matches!(
        follow_up,
        Some(ChatEffect::CreateSession { run: 2, ref epoch, .. }) if epoch == "ep-new"
    ));
    assert_eq!(chat.session_id(), None);
    assert_eq!(chat.last_seq(), 0);
}

/// 7. Duplicate event -> applied once, no duplicated content.
#[test]
fn duplicate_event_is_applied_only_once() {
    let (mut chat, sid) = ready_chat();
    let delta = ev(
        1,
        &sid,
        1,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "chunk".into(),
        },
    );
    assert_eq!(chat.on_event(delta.clone()), None);
    assert_eq!(chat.on_event(delta), None);
    assert_eq!(chat.last_seq(), 1);
    assert_eq!(chat.transcript().len(), 1);
    assert_eq!(chat.transcript()[0].content, "chunk");
}

/// 8. Out-of-order event -> no transcript corruption.
#[test]
fn out_of_order_event_does_not_corrupt_transcript() {
    let (mut chat, sid) = ready_chat();
    assert_eq!(
        chat.on_event(ev(
            1,
            &sid,
            1,
            GatewayEventKind::MessageDelta {
                turn_id: Some("t1".into()),
                admission_id: Some("adm-1".into()),
                text: "A".into(),
            },
        )),
        None
    );
    assert_eq!(
        chat.on_event(ev(
            1,
            &sid,
            2,
            GatewayEventKind::MessageDelta {
                turn_id: Some("t1".into()),
                admission_id: Some("adm-1".into()),
                text: "B".into(),
            },
        )),
        None
    );
    // Past out-of-order event is dropped.
    assert_eq!(
        chat.on_event(ev(
            1,
            &sid,
            1,
            GatewayEventKind::MessageDelta {
                turn_id: Some("t1".into()),
                admission_id: Some("adm-1".into()),
                text: "CORRUPT".into(),
            },
        )),
        None
    );
    // Non-transcript event still advances cursor.
    assert_eq!(chat.on_event(ev(1, &sid, 3, GatewayEventKind::Other)), None);
    assert_eq!(chat.last_seq(), 3);
    assert_eq!(chat.transcript()[0].content, "AB");
}

/// 9. Sequence gap -> replay requested from last contiguous cursor; unresolved replay gap fails
///    closed instead of silently skipping events.
#[test]
fn sequence_gap_requests_replay_and_unresolved_replay_gap_fails_closed() {
    let (mut chat, sid) = ready_chat();
    assert_eq!(chat.on_event(ev(1, &sid, 1, GatewayEventKind::Other)), None);
    assert_eq!(chat.on_event(ev(1, &sid, 2, GatewayEventKind::Other)), None);

    // Jump to seq 5 -> gap! Must NOT advance cursor or apply seq 5.
    let effect = chat.on_event(ev(
        1,
        &sid,
        5,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: None,
            text: "skipped".into(),
        },
    ));
    let Some(ChatEffect::ReplayEvents {
        run: 1,
        session_id,
        epoch,
        last_seen: 2,
        request_id,
    }) = effect
    else {
        panic!("expected ReplayEvents from last_seen=2, got {effect:?}");
    };
    assert_eq!(session_id, sid);
    assert_eq!(epoch, "ep-1");
    assert_eq!(chat.last_seq(), 2);
    assert!(chat.transcript().is_empty());

    // Another gap event while already replaying does not emit a second replay.
    assert_eq!(chat.on_event(ev(1, &sid, 6, GatewayEventKind::Other)), None);

    // Replay returns unsorted/truncated batch -> sorted and applied cleanly.
    let _ = chat.on_replay_result(
        1,
        &sid,
        "ep-1",
        &request_id,
        Ok(ReplayBatch {
            events: vec![
                ev(
                    1,
                    &sid,
                    5,
                    GatewayEventKind::MessageDelta {
                        turn_id: Some("t1".into()),
                        admission_id: None,
                        text: "ok".into(),
                    },
                ),
                ev(1, &sid, 4, GatewayEventKind::Other),
            ],
            latest_seq: 5,
            truncated: true,
            epoch: Some("ep-1".into()),
        }),
    );
    assert_eq!(chat.last_seq(), 5);
    assert_eq!(chat.transcript()[0].role, Role::System);
    assert_eq!(chat.transcript()[1].content, "ok");

    // Non-truncated replay batch with an internal gap must NOT mark Ready or advance past gap.
    chat.on_disconnected(1, "drop".into());
    let Some(ChatEffect::ReplayEvents {
        request_id: r_gap, ..
    }) = chat.on_connected(2, "ep-1".into())
    else {
        panic!("expected ReplayEvents");
    };
    assert_eq!(
        chat.on_replay_result(
            2,
            &sid,
            "ep-1",
            &r_gap,
            Ok(ReplayBatch {
                events: vec![
                    ev(2, &sid, 6, GatewayEventKind::Other),
                    ev(2, &sid, 8, GatewayEventKind::Other),
                ],
                latest_seq: 8,
                truncated: false,
                epoch: Some("ep-1".into()),
            }),
        ),
        None
    );
    assert_eq!(chat.last_seq(), 6);
    assert_eq!(chat.lifecycle(), &SessionLifecycle::Disconnected);
    assert!(chat
        .last_error()
        .is_some_and(|e| e.contains("Replay gap: expected event 7, got 8")));

    // Replay error transitions to Disconnected with last_error; empty truncated replay advances cursor.
    let (mut chat2, sid2) = ready_chat();
    chat2.on_disconnected(1, "drop".into());
    let Some(ChatEffect::ReplayEvents { request_id: r1, .. }) =
        chat2.on_connected(2, "ep-1".into())
    else {
        panic!("expected ReplayEvents");
    };
    assert_eq!(
        chat2.on_replay_result(2, &sid2, "ep-1", &r1, Err("rpc fail".into())),
        None
    );
    assert_eq!(chat2.lifecycle(), &SessionLifecycle::Disconnected);
    assert_eq!(chat2.last_error(), Some("rpc fail"));

    let Some(ChatEffect::ReplayEvents { request_id: r2, .. }) =
        chat2.on_connected(3, "ep-1".into())
    else {
        panic!("expected ReplayEvents");
    };
    assert_eq!(
        chat2.on_replay_result(
            3,
            &sid2,
            "ep-1",
            &r2,
            Ok(ReplayBatch {
                events: vec![],
                latest_seq: 9,
                truncated: true,
                epoch: Some("ep-1".into()),
            }),
        ),
        None
    );
    assert_eq!(chat2.last_seq(), 9);
}
