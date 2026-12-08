//! Targeted patch coverage tests for remaining edge branches in reformed-desktop.

use reformed_desktop::chat::{
    ChatEffect, ChatState, GatewayEvent, GatewayEventKind, ReplayBatch, SubmitError, SubmitReceipt,
    SubmitState,
};

#[test]
fn chat_state_covers_run_noop_replay_gap_uncertain_completion_and_empty_delta() {
    let mut chat = ChatState::new();
    // chat.rs:224 — on_run_selected(0) and duplicate active_run are no-ops.
    chat.on_run_selected(0);
    chat.on_run_selected(1);
    chat.on_run_selected(1);

    let Some(ChatEffect::CreateSession { request_id, .. }) = chat.on_connected(1, "ep-1".into())
    else {
        panic!("expected CreateSession");
    };
    let sid = "s-cov".to_owned();
    chat.on_session_created(1, "ep-1", &request_id, Ok(sid.clone()));

    // events.rs:468 — append_bounded early return on empty delta chunk.
    chat.on_event(GatewayEvent {
        run: 1,
        session_id: Some(sid.clone()),
        seq: Some(1),
        replay_epoch: Some("ep-1".into()),
        kind: GatewayEventKind::MessageDelta {
            turn_id: None,
            admission_id: Some("a0".into()),
            text: String::new(),
        },
    });

    // events.rs:187 — replay batch containing a sequence gap (allow_gap_replay = false) ignores gap.
    let Some(ChatEffect::ReplayEvents {
        request_id: rpl_id, ..
    }) = chat.on_event(GatewayEvent {
        run: 1,
        session_id: Some(sid.clone()),
        seq: Some(3),
        replay_epoch: Some("ep-1".into()),
        kind: GatewayEventKind::Other,
    })
    else {
        panic!("expected ReplayEvents");
    };
    let _ = chat.on_replay_result(
        1,
        &sid,
        "ep-1",
        &rpl_id,
        Ok(ReplayBatch {
            events: vec![GatewayEvent {
                run: 1,
                session_id: Some(sid.clone()),
                seq: Some(5),
                replay_epoch: Some("ep-1".into()),
                kind: GatewayEventKind::Other,
            }],
            latest_seq: 5,
            truncated: false,
            epoch: Some("ep-1".into()),
        }),
    );

    // Re-connect cleanly to exercise Submitting and Uncertain completions.
    let mut c2 = ChatState::new();
    let Some(ChatEffect::CreateSession { request_id: r2, .. }) = c2.on_connected(1, "ep-1".into())
    else {
        panic!("expected CreateSession");
    };
    c2.on_session_created(1, "ep-1", &r2, Ok(sid.clone()));
    c2.set_composer("hi");
    let Ok(ChatEffect::SubmitPrompt { .. }) = c2.submit() else {
        panic!("expected SubmitPrompt");
    };
    // events.rs:345 — MessageComplete while SubmitState::Submitting (promoted == true).
    c2.on_event(GatewayEvent {
        run: 1,
        session_id: Some(sid.clone()),
        seq: Some(1),
        replay_epoch: Some("ep-1".into()),
        kind: GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: Some("a-sub".into()),
            text: "ok".into(),
            status: "complete".into(),
            error: None,
        },
    });
    assert_eq!(c2.submit_state(), &SubmitState::Idle);

    // events.rs:336, 380 — Uncertain with bound admission_id promoted & settled by matching admission.
    c2.set_composer("hi2");
    let Ok(ChatEffect::SubmitPrompt { op_id: op2, .. }) = c2.submit() else {
        panic!("expected SubmitPrompt");
    };
    c2.on_submit_result(
        1,
        &sid,
        "ep-1",
        &op2,
        Ok(SubmitReceipt {
            admission_id: Some("a-bound".into()),
            terminal: false,
            failed: false,
            error: None,
        }),
    );
    c2.on_disconnected(1, "drop".into());
    let Some(ChatEffect::ReplayEvents { request_id: rr, .. }) = c2.on_connected(2, "ep-1".into())
    else {
        panic!("expected ReplayEvents");
    };
    let _ = c2.on_replay_result(
        2,
        &sid,
        "ep-1",
        &rr,
        Ok(ReplayBatch {
            events: vec![GatewayEvent {
                run: 2,
                session_id: Some(sid.clone()),
                seq: Some(2),
                replay_epoch: Some("ep-1".into()),
                kind: GatewayEventKind::MessageComplete {
                    turn_id: None,
                    admission_id: Some("a-bound".into()),
                    text: "done".into(),
                    status: "complete".into(),
                    error: None,
                },
            }],
            latest_seq: 2,
            truncated: false,
            epoch: Some("ep-1".into()),
        }),
    );
    assert_eq!(c2.submit_state(), &SubmitState::Idle);

    // events.rs:344 — Uncertain with admission_id: None settled by fresh admission.
    c2.set_composer("hi3");
    let Ok(ChatEffect::SubmitPrompt { op_id: op3, .. }) = c2.submit() else {
        panic!("expected SubmitPrompt");
    };
    c2.on_submit_result(2, &sid, "ep-1", &op3, Err(SubmitError::Timeout("t".into())));
    c2.on_event(GatewayEvent {
        run: 2,
        session_id: Some(sid.clone()),
        seq: Some(3),
        replay_epoch: Some("ep-1".into()),
        kind: GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: Some("a-unbound".into()),
            text: "ok3".into(),
            status: "complete".into(),
            error: None,
        },
    });
    assert_eq!(c2.submit_state(), &SubmitState::Idle);

    // events.rs:330 — Streaming with admission_id: None settled by fresh admission.
    c2.set_composer("hi4");
    let Ok(ChatEffect::SubmitPrompt { op_id: op4, .. }) = c2.submit() else {
        panic!("expected SubmitPrompt");
    };
    c2.on_submit_result(
        2,
        &sid,
        "ep-1",
        &op4,
        Ok(SubmitReceipt {
            admission_id: None,
            terminal: false,
            failed: false,
            error: None,
        }),
    );
    c2.on_event(GatewayEvent {
        run: 2,
        session_id: Some(sid),
        seq: Some(4),
        replay_epoch: Some("ep-1".into()),
        kind: GatewayEventKind::MessageComplete {
            turn_id: None,
            admission_id: Some("a-stream-unbound".into()),
            text: "ok4".into(),
            status: "complete".into(),
            error: None,
        },
    });
    assert_eq!(c2.submit_state(), &SubmitState::Idle);
}
