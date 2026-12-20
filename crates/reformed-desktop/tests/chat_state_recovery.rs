//! Desktop D3b pure ChatState isolation, streaming, timeout, eviction and recovery tests (10-15, 17).

#[allow(dead_code)]
#[path = "support/chat_helpers.rs"]
mod chat_helpers;

use chat_helpers::{ev, ready_chat};
use reformed_desktop::chat::{
    ChatEffect, ChatState, GatewayEvent, GatewayEventKind, MessageStatus, ReplayBatch, Role,
    SessionLifecycle, SubmitError, SubmitReceipt, SubmitRejected, SubmitState,
};

/// 10. Stale run event -> discarded.
#[test]
fn stale_run_event_and_disconnect_are_discarded() {
    let (mut chat, sid) = ready_chat();
    chat.on_disconnected(1, "drop".into());
    let Some(ChatEffect::ReplayEvents { request_id, .. }) = chat.on_connected(2, "ep-1".into())
    else {
        panic!("expected ReplayEvents");
    };
    chat.on_replay_result(
        2,
        &sid,
        "ep-1",
        &request_id,
        Ok(ReplayBatch {
            events: vec![],
            latest_seq: 0,
            truncated: false,
            epoch: Some("ep-1".into()),
        }),
    );

    // Stale run 1 event and disconnect are ignored.
    assert_eq!(
        chat.on_event(ev(
            1,
            &sid,
            1,
            GatewayEventKind::MessageDelta {
                turn_id: Some("t1".into()),
                admission_id: None,
                text: "stale".into(),
            },
        )),
        None
    );
    chat.on_disconnected(1, "stale drop".into());
    assert_eq!(chat.last_seq(), 0);
    assert!(chat.transcript().is_empty());
    assert!(matches!(
        chat.lifecycle(),
        SessionLifecycle::Ready { run: 2, .. }
    ));
}

/// 11. Stale session response -> discarded (create, replay, submit, wrong session/epoch events).
#[test]
fn stale_session_responses_and_foreign_session_events_are_discarded() {
    let mut chat = ChatState::new();
    let Some(ChatEffect::CreateSession {
        run,
        epoch,
        request_id,
    }) = chat.on_connected(1, "ep-1".into())
    else {
        panic!("expected CreateSession");
    };
    // Wrong request_id / run / epoch discarded.
    assert!(!chat.on_session_created(1, "ep-1", "wrong-req", Ok("bad".into())));
    assert!(!chat.on_session_created(2, "ep-1", &request_id, Ok("bad".into())));
    assert!(!chat.on_session_created(1, "ep-2", &request_id, Ok("bad".into())));
    assert!(chat.on_session_created(run, &epoch, &request_id, Ok("sess-1".into())));

    // Event for another session or another epoch is discarded.
    assert_eq!(
        chat.on_event(ev(
            1,
            "sess-other",
            1,
            GatewayEventKind::MessageDelta {
                turn_id: Some("t".into()),
                admission_id: None,
                text: "nope".into(),
            },
        )),
        None
    );
    assert_eq!(
        chat.on_event(GatewayEvent {
            run: 1,
            session_id: Some("sess-1".into()),
            seq: Some(1),
            replay_epoch: Some("ep-other".into()),
            kind: GatewayEventKind::MessageDelta {
                turn_id: Some("t".into()),
                admission_id: None,
                text: "nope".into(),
            },
        }),
        None
    );
    assert!(chat.transcript().is_empty());

    // Stale replay and submit responses discarded.
    assert_eq!(
        chat.on_replay_result(1, "sess-1", "ep-1", "stale-rpl", Err("err".into())),
        None
    );
    assert!(!chat.on_submit_result(
        1,
        "sess-1",
        "ep-1",
        "stale-op",
        Err(SubmitError::Rejected("nope".into())),
    ));
}

/// 12. Streaming assistant -> single message updated across start, deltas and complete (keyed by
///     admission_id when turn_id is absent on message.complete), plus error & prior-admission guard.
#[test]
fn streaming_assistant_updates_single_message_and_guards_completed_admissions() {
    let (mut chat, sid) = ready_chat();
    chat.on_event(ev(
        1,
        &sid,
        1,
        GatewayEventKind::MessageStart {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
        },
    ));
    chat.on_event(ev(
        1,
        &sid,
        2,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "Hel".into(),
        },
    ));
    chat.on_event(ev(
        1,
        &sid,
        3,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-1".into()),
            text: "lo!".into(),
        },
    ));
    assert_eq!(chat.transcript().len(), 1);
    assert_eq!(chat.transcript()[0].status, MessageStatus::Streaming);

    // Real gateway omits turn_id on message.complete and sends admission_id.
    chat.on_event(ev(
        1,
        &sid,
        4,
        GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: Some("adm-1".into()),
            text: "Hello!".into(),
            status: "complete".into(),
            error: None,
        },
    ));
    assert_eq!(chat.transcript().len(), 1);
    assert_eq!(chat.transcript()[0].content, "Hello!");
    assert_eq!(chat.transcript()[0].status, MessageStatus::Complete);
    assert_eq!(chat.submit_state(), &SubmitState::Idle);

    // Trailing event carrying already-completed admission_id must NOT falsely confirm an Uncertain submit.
    chat.set_composer("New uncertain prompt");
    let Ok(ChatEffect::SubmitPrompt { op_id, .. }) = chat.submit() else {
        panic!("expected SubmitPrompt");
    };
    chat.on_submit_result(
        1,
        &sid,
        "ep-1",
        &op_id,
        Err(SubmitError::Timeout("timeout".into())),
    );
    assert!(matches!(chat.submit_state(), SubmitState::Uncertain { .. }));
    chat.on_event(ev(
        1,
        &sid,
        5,
        GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: Some("adm-1".into()),
            text: "Hello!".into(),
            status: "complete".into(),
            error: None,
        },
    ));
    assert!(matches!(chat.submit_state(), SubmitState::Uncertain { .. }));
    assert_eq!(chat.composer(), "New uncertain prompt");
    chat.resolve_uncertainty();

    // Failed turn marks assistant message Failed and adds Error entry (including fallback message).
    chat.on_event(ev(
        1,
        &sid,
        6,
        GatewayEventKind::MessageStart {
            turn_id: None,
            admission_id: None,
        },
    ));
    chat.on_event(ev(
        1,
        &sid,
        7,
        GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: None,
            text: "partial".into(),
            status: "error".into(),
            error: None,
        },
    ));
    assert_eq!(chat.transcript()[1].status, MessageStatus::Failed);
    assert_eq!(chat.transcript()[1].content, "partial");
    assert_eq!(chat.transcript()[2].role, Role::Error);
    assert!(chat.transcript()[2].content.contains("error"));
    assert!(matches!(chat.submit_state(), SubmitState::Failed { .. }));
}

#[path = "chat_state_recovery/terminal.rs"]
mod terminal;

/// 13. Submission timeout -> draft and uncertainty preserved; fresh submit blocked until resolved.
#[test]
fn submission_timeout_preserves_draft_and_uncertainty() {
    let (mut chat, sid) = ready_chat();
    chat.set_composer("Keep my draft");
    let Ok(ChatEffect::SubmitPrompt { op_id, .. }) = chat.submit() else {
        panic!("expected SubmitPrompt");
    };
    assert!(chat.on_submit_result(
        1,
        &sid,
        "ep-1",
        &op_id,
        Err(SubmitError::Timeout("timed out".into())),
    ));
    assert!(matches!(chat.submit_state(), SubmitState::Uncertain { .. }));
    assert_eq!(chat.composer(), "Keep my draft");
    assert_eq!(chat.last_error(), Some("timed out"));
    assert_eq!(chat.submit(), Err(SubmitRejected::UncertainOutcome));

    // Explicit resolution allows resubmission whilst keeping draft.
    chat.resolve_uncertainty();
    assert_eq!(chat.submit_state(), &SubmitState::Idle);
    assert_eq!(chat.composer(), "Keep my draft");
    assert!(chat.submit().is_ok());

    // Rejected submission also preserves draft.
    let (mut chat2, sid2) = ready_chat();
    chat2.set_composer("Draft stays");
    let Ok(ChatEffect::SubmitPrompt { op_id: op2, .. }) = chat2.submit() else {
        panic!("expected SubmitPrompt");
    };
    assert!(chat2.on_submit_result(
        1,
        &sid2,
        "ep-1",
        &op2,
        Err(SubmitError::Rejected("invalid".into())),
    ));
    assert_eq!(chat2.composer(), "Draft stays");
    assert!(matches!(chat2.submit_state(), SubmitState::Failed { .. }));

    // Terminal submit receipts (both completed and failed) and transport errors.
    let (mut chat3, sid3) = ready_chat();
    chat3.set_composer("Already done");
    let Ok(ChatEffect::SubmitPrompt { op_id: op3, .. }) = chat3.submit() else {
        panic!("expected SubmitPrompt");
    };
    assert!(chat3.on_submit_result(
        1,
        &sid3,
        "ep-1",
        &op3,
        Ok(SubmitReceipt {
            admission_id: None,
            terminal: true,
            failed: false,
            error: None,
        }),
    ));
    assert_eq!(chat3.submit_state(), &SubmitState::Idle);

    chat3.set_composer("Terminal fail");
    let Ok(ChatEffect::SubmitPrompt { op_id: op4, .. }) = chat3.submit() else {
        panic!("expected SubmitPrompt");
    };
    assert!(chat3.on_submit_result(
        1,
        &sid3,
        "ep-1",
        &op4,
        Ok(SubmitReceipt {
            admission_id: None,
            terminal: true,
            failed: true,
            error: None,
        }),
    ));
    assert!(matches!(chat3.submit_state(), SubmitState::Failed { .. }));

    chat3.set_composer("Transport fail");
    let Ok(ChatEffect::SubmitPrompt { op_id: op5, .. }) = chat3.submit() else {
        panic!("expected SubmitPrompt");
    };
    assert!(chat3.on_submit_result(
        1,
        &sid3,
        "ep-1",
        &op5,
        Err(SubmitError::Transport("closed".into())),
    ));
    assert!(matches!(
        chat3.submit_state(),
        SubmitState::Uncertain { .. }
    ));
}

/// 14. Transcript eviction -> oldest messages evicted whilst replay cursor remains exact.
#[test]
fn transcript_eviction_does_not_affect_replay_cursor() {
    let mut chat = ChatState::with_max_messages(2);
    let Some(ChatEffect::CreateSession {
        run,
        epoch,
        request_id,
    }) = chat.on_connected(1, "ep-1".into())
    else {
        panic!("expected CreateSession");
    };
    assert!(chat.on_session_created(run, &epoch, &request_id, Ok("s1".into())));

    for seq in 1..=5 {
        chat.on_event(ev(
            1,
            "s1",
            seq,
            GatewayEventKind::MessageComplete {
                turn_id: None,
                admission_id: Some(format!("adm-{seq}")),
                text: format!("msg {seq}"),
                status: "complete".into(),
                error: None,
            },
        ));
    }
    assert_eq!(chat.transcript().len(), 2);
    assert_eq!(chat.transcript()[0].content, "msg 4");
    assert_eq!(chat.transcript()[1].content, "msg 5");
    assert_eq!(chat.last_seq(), 5);
}

/// 15. Disconnect during streaming -> recoverable state on same-epoch reconnect.
#[test]
fn disconnect_during_streaming_recovers_on_same_epoch_reconnect() {
    let (mut chat, sid) = ready_chat();
    chat.set_composer("Stream me");
    let Ok(ChatEffect::SubmitPrompt { op_id, .. }) = chat.submit() else {
        panic!("expected SubmitPrompt");
    };
    chat.on_submit_result(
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
    );
    chat.on_event(ev(
        1,
        &sid,
        1,
        GatewayEventKind::MessageStart {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-s".into()),
        },
    ));
    chat.on_event(ev(
        1,
        &sid,
        2,
        GatewayEventKind::MessageDelta {
            turn_id: Some("t1".into()),
            admission_id: Some("adm-s".into()),
            text: "Part 1".into(),
        },
    ));

    // Disconnect mid-stream.
    chat.on_disconnected(1, "network drop".into());
    assert!(matches!(chat.submit_state(), SubmitState::Uncertain { .. }));
    assert_eq!(chat.transcript().len(), 2);
    assert_eq!(chat.transcript()[1].content, "Part 1");

    // Same-epoch reconnect replays seq 3..=4 and completes the assistant message.
    let Some(ChatEffect::ReplayEvents {
        last_seen: 2,
        request_id,
        ..
    }) = chat.on_connected(2, "ep-1".into())
    else {
        panic!("expected ReplayEvents");
    };
    chat.on_replay_result(
        2,
        &sid,
        "ep-1",
        &request_id,
        Ok(ReplayBatch {
            events: vec![
                ev(
                    2,
                    &sid,
                    3,
                    GatewayEventKind::MessageDelta {
                        turn_id: Some("t1".into()),
                        admission_id: Some("adm-s".into()),
                        text: " + Part 2".into(),
                    },
                ),
                ev(
                    2,
                    &sid,
                    4,
                    GatewayEventKind::MessageComplete {
                        turn_id: None,
                        admission_id: Some("adm-s".into()),
                        text: "Part 1 + Part 2".into(),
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
    assert_eq!(chat.submit_state(), &SubmitState::Idle);
    assert_eq!(chat.transcript().len(), 2);
    assert_eq!(chat.transcript()[1].content, "Part 1 + Part 2");
    assert_eq!(chat.transcript()[1].status, MessageStatus::Complete);
}
