//! Terminal frames can be the first or the last copy of a reply.
use super::{ev, ready_chat, GatewayEventKind, MessageStatus, Role, SubmitState};

fn terminal(admission: &str, text: &str, status: &str) -> GatewayEventKind {
    GatewayEventKind::MessageComplete {
        turn_id: None,
        admission_id: Some(admission.into()),
        text: text.into(),
        status: status.into(),
        error: None,
    }
}

#[test]
fn a_failed_final_event_can_be_the_first_copy_of_the_partial_reply() {
    let (mut chat, sid) = ready_chat();
    chat.set_composer("question");
    chat.submit().unwrap();
    chat.on_event(ev(1, &sid, 1, terminal("a", "partial", "error")));
    let rows = chat.transcript();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].role, Role::User);
    assert_eq!(rows[1].role, Role::Assistant);
    assert_eq!(rows[1].content, "partial");
    assert_eq!(rows[1].status, MessageStatus::Failed);
    assert_eq!(rows[2].role, Role::Error);
    assert!(matches!(chat.submit_state(), SubmitState::Failed { .. }));
    chat.on_event(ev(1, &sid, 2, terminal("a", "partial", "error")));
    assert_eq!(chat.transcript().len(), 3);
    assert_eq!(chat.last_seq(), 2);
}

#[test]
fn a_late_turn_only_frame_cannot_claim_the_next_prompt_after_many_replies() {
    let (mut chat, sid) = ready_chat();
    let first = GatewayEventKind::MessageComplete {
        turn_id: Some("original".into()),
        admission_id: None,
        text: "answer".into(),
        status: "complete".into(),
        error: None,
    };
    chat.on_event(ev(1, &sid, 1, first));
    for seq in 2..=40 {
        chat.on_event(ev(
            1,
            &sid,
            seq,
            terminal(&format!("other-{seq}"), "later", "complete"),
        ));
    }
    chat.set_composer("new question");
    chat.submit().unwrap();
    for (seq, kind) in [
        (
            41,
            GatewayEventKind::MessageStart {
                turn_id: Some("original".into()),
                admission_id: None,
            },
        ),
        (
            42,
            GatewayEventKind::MessageDelta {
                turn_id: Some("original".into()),
                admission_id: None,
                text: "late".into(),
            },
        ),
    ] {
        chat.on_event(ev(1, &sid, seq, kind));
    }
    assert_eq!(chat.composer(), "new question");
    assert!(matches!(
        chat.submit_state(),
        SubmitState::Submitting { .. }
    ));
    assert_eq!(chat.transcript().len(), 40);
    assert_eq!(chat.transcript()[0].content, "answer");
    assert_eq!(chat.last_seq(), 42);
}

#[test]
fn late_events_cannot_rewrite_a_finished_reply_or_claim_the_next_prompt() {
    let (mut chat, sid) = ready_chat();
    chat.on_event(ev(1, &sid, 1, terminal("a", "answer", "complete")));
    chat.set_composer("second");
    chat.submit().unwrap();
    let start = GatewayEventKind::MessageStart {
        turn_id: None,
        admission_id: Some("a".into()),
    };
    let delta = GatewayEventKind::MessageDelta {
        turn_id: None,
        admission_id: Some("a".into()),
        text: "late".into(),
    };
    chat.on_event(ev(1, &sid, 2, start));
    chat.on_event(ev(1, &sid, 3, delta));
    chat.on_event(ev(1, &sid, 4, terminal("a", "wrong", "error")));
    assert!(matches!(
        chat.submit_state(),
        SubmitState::Submitting { .. }
    ));
    assert_eq!(chat.composer(), "second");
    assert_eq!(chat.transcript().len(), 1);
    assert_eq!(chat.transcript()[0].content, "answer");
    assert_eq!(chat.transcript()[0].status, MessageStatus::Complete);
    assert_eq!(chat.last_seq(), 4);
    chat.on_event(ev(1, &sid, 5, terminal("b", "second answer", "complete")));
    assert_eq!(chat.submit_state(), &SubmitState::Idle);
    assert_eq!(chat.transcript()[2].content, "second answer");
}
