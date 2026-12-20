use super::*;

mod failures;
use crate::chat::{ChatEffect, GatewayEvent, GatewayEventKind, SessionLifecycle};

fn pending(input: &str, status: &str) -> Admission {
    Admission {
        admission_id: format!("admission-{input}"),
        input_id: Some(input.into()),
        status: status.into(),
        text: "same request".into(),
        streamed_text: None,
        streamed_truncated: false,
    }
}

fn prepare(path: &Path) -> (ChatState, String, Recovery) {
    let mut chat = ChatState::new();
    let Some(ChatEffect::CreateSession { request_id, .. }) = chat.on_connected(1, "new".into())
    else {
        panic!("expected an opening request")
    };
    Interrupted {
        session_id: "original".into(),
        input_id: "ours".into(),
        gateway_epoch: None,
    }
    .save(path)
    .unwrap();
    let (saved, file) = Interrupted::read(path).unwrap().unwrap();
    let snapshot = Snapshot {
        session_id: "original".into(),
        replay_epoch: "new".into(),
        messages: vec![],
        pending: vec![pending("ours", "unknown")],
        last_sequence: 0,
        submission: None,
    };
    (
        chat,
        request_id,
        Recovery {
            path: path.to_path_buf(),
            saved,
            file,
            snapshot,
        },
    )
}

fn start_event(id: &str) -> GatewayEvent {
    GatewayEvent {
        run: 1,
        session_id: Some("original".into()),
        replay_epoch: Some("new".into()),
        seq: Some(1),
        kind: GatewayEventKind::MessageStart {
            turn_id: None,
            admission_id: Some(format!("admission-{id}")),
        },
    }
}

#[test]
fn a_late_or_wrong_reply_cannot_consume_the_saved_pair() {
    for case in ["run", "request", "epoch", "session", "duplicate"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pending");
        let (mut chat, mut request, mut recovered) = prepare(&path);
        match case {
            "run" => {
                chat.on_run_selected(2);
            }
            "request" => request.push_str("-stale"),
            "epoch" => recovered.snapshot.replay_epoch = "old".into(),
            "session" => recovered.snapshot.session_id = "foreign".into(),
            _ => recovered.snapshot.pending.push(pending("ours", "unknown")),
        }
        recovered.apply(&mut chat, 1, "new", &request);
        assert_eq!(chat.session_id(), None, "{case}");
        assert!(chat.transcript().is_empty());
        assert!(!chat.can_submit());
        assert!(path.exists());
    }
}

#[test]
fn only_the_matched_admission_can_resolve_an_uncertain_request() {
    for status in ["unknown", "queued", "started"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pending");
        let (mut chat, request, mut recovered) = prepare(&path);
        recovered.snapshot.pending = vec![pending("older", "unknown"), pending("ours", status)];
        recovered.snapshot.messages = vec![
            Message {
                role: "user".into(),
                content: "earlier".into(),
            },
            Message {
                role: "assistant".into(),
                content: "saved answer".into(),
            },
        ];
        recovered.apply(&mut chat, 1, "new", &request);
        assert!(path.exists());
        assert_eq!(chat.session_id(), Some("original"));
        assert!(chat
            .transcript()
            .iter()
            .any(|row| row.content == "saved answer"));
        assert!(
            matches!(chat.submit_state(),SubmitState::Uncertain {op_id,admission_id:Some(aid),..} if op_id=="ours" && aid=="admission-ours")
        );
        let SubmitState::Uncertain { reason, .. } = chat.submit_state() else {
            unreachable!()
        };
        assert!(
            reason.contains("A tool may already have run"),
            "{status}: {reason}"
        );
        assert!(!reason.contains("Wait for the result"));
        assert!(chat.submit().is_err());
        chat.on_event(start_event("older"));
        assert!(matches!(chat.submit_state(), SubmitState::Uncertain { .. }));
        let mut ours = start_event("ours");
        ours.seq = Some(2);
        chat.on_event(ours);
        assert_eq!(
            chat.transcript()
                .iter()
                .filter(|m| m.content == "same request")
                .count(),
            1
        );
        assert_eq!(chat.snapshot().confirmed_seq, 0);
    }
}

#[test]
fn a_missing_receipt_cannot_claim_another_requests_text_or_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut chat, request, mut recovered) = prepare(&tmp.path().join("pending"));
    recovered.snapshot.pending = vec![pending("different", "unknown")];
    recovered.apply(&mut chat, 1, "new", &request);
    assert!(chat.transcript().is_empty());
    chat.on_event(start_event("different"));
    assert!(
        matches!(chat.submit_state(),SubmitState::Uncertain {prompt,admission_id:None,..} if prompt.is_empty())
    );
    assert!(chat.composer().is_empty());
    assert!(!chat.can_submit());
}

#[test]
fn recovery_stays_in_its_profile_and_refuses_invalid_or_replaced_files() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let path = a.path().join("pending");
    let (mut chat, request, recovered) = prepare(&path);
    assert!(Interrupted::read(&b.path().join("pending"))
        .unwrap()
        .is_none());
    assert!(Interrupted::capture(&SubmitState::Idle).is_none());
    assert!(Interrupted::capture(&SubmitState::Failed {
        reason: "known".into()
    })
    .is_none());
    std::fs::rename(&path, a.path().join("moved")).unwrap();
    std::fs::write(&path, "replacement").unwrap();
    recovered.apply(&mut chat, 1, "new", &request);
    assert_eq!(chat.lifecycle(), &SessionLifecycle::Disconnected);
    assert_eq!(chat.session_id(), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
    for value in [
        "replacement",
        "{}",
        r#"{"session_id":"../wrong","input_id":"ok"}"#,
        &"a".repeat(513),
    ] {
        std::fs::write(&path, value).unwrap();
        assert!(Interrupted::read(&path).is_err());
    }
}

#[test]
fn close_while_opening_preserves_the_pointer_for_the_next_window() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("pending");
    let (chat, _, _reply) = prepare(&path);
    let bridge = crate::bridge::Bridge::stopped(String::new());
    {
        let mut state = bridge.state.lock().unwrap();
        state.chat = chat;
        state.recovery_path = Some(path.clone());
    }
    bridge.prepare_close().unwrap();
    // The dispatcher's reply fence must already be in effect before Drop.
    assert!(bridge.state.lock().unwrap().shutting_down);
    drop(bridge);
    let (saved, _) = Interrupted::read(&path).unwrap().unwrap();
    assert_eq!(saved.input_id, "ours");
}

fn shared_receipt(path: &Path, outcome: &str) -> (ChatState, String, Recovery) {
    let (chat, request, mut recovery) = prepare(path);
    std::fs::remove_file(path).unwrap();
    recovery.saved.gateway_epoch = Some("new".into());
    let record = recovery.saved.save(path).unwrap();
    recovery.file = record.file;
    recovery.saved = record.saved;
    recovery.snapshot.pending.clear();
    recovery.snapshot.last_sequence = 14;
    recovery.snapshot.submission = Some(Receipt {
        input_id: "ours".into(),
        admission_id: "admission-ours".into(),
        reference: SessionRef {
            session_id: "original".into(),
        },
        status: "terminal".into(),
        outcome: Some(outcome.into()),
        error: None,
        unsaved_reply: None,
    });
    (chat, request, recovery)
}

#[test]
fn an_unsaved_reply_is_shown_if_retained_and_always_warns() {
    for answer in [Some("retained reply"), None] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pending");
        let (mut chat, request, mut recovery) = shared_receipt(&path, "completed");
        let receipt = recovery.snapshot.submission.as_mut().unwrap();
        receipt.error = Some("reply_not_saved".into());
        receipt.unsaved_reply = answer.map(str::to_owned);
        recovery.apply(&mut chat, 1, "new", &request).unwrap();
        assert!(matches!(chat.submit_state(), SubmitState::Idle));
        assert_eq!(
            chat.transcript()
                .iter()
                .filter(|m| m.content == "retained reply")
                .count(),
            usize::from(answer.is_some())
        );
        let warning = chat.last_error().unwrap();
        assert!(warning.contains(if answer.is_some() {
            "Copy it"
        } else {
            "could not be recovered"
        }));
    }
}

#[test]
fn only_a_matching_terminal_receipt_can_retire_a_detached_turn() {
    for outcome in [
        "completed",
        "failed",
        "unrecognised",
        "incomplete",
        "missing",
        "wrong-input",
        "wrong-session",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pending");
        let (mut chat, request, mut recovery) = shared_receipt(&path, outcome);
        let receipt = recovery.snapshot.submission.as_mut().unwrap();
        match outcome {
            "incomplete" => receipt.status = "started".into(),
            "wrong-input" => receipt.input_id = "other".into(),
            "wrong-session" => receipt.reference.session_id = "other".into(),
            "missing" => recovery.snapshot.submission = None,
            _ => {}
        }
        let record = recovery.apply(&mut chat, 1, "new", &request);
        let bridge = crate::bridge::Bridge::stopped(String::new());
        let mut state = bridge.state.lock().unwrap();
        state.recovery_path = Some(path.clone());
        state.chat = chat;
        state.record = record;
        state.retire_if_settled();
        match outcome {
            "completed" => assert_eq!(state.chat.submit_state(), &SubmitState::Idle),
            "failed" => assert!(matches!(
                state.chat.submit_state(),
                SubmitState::Failed { .. }
            )),
            "wrong-input" | "wrong-session" => assert!(state.chat.session_id().is_none()),
            _ => assert!(matches!(
                state.chat.submit_state(),
                SubmitState::Uncertain { .. }
            )),
        }
        let settled = matches!(outcome, "completed" | "failed");
        assert_eq!(state.chat.can_submit(), settled);
        assert_eq!(path.exists(), !settled);
        if settled {
            assert_eq!(state.chat.last_seq(), 14);
        }
    }
}

#[test]
fn completed_windows_accept_prior_retirement_but_preserve_an_identical_replacement() {
    for replaced in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pending");
        let (mut chat, request, recovery) = shared_receipt(&path, "completed");
        let record = recovery.apply(&mut chat, 1, "new", &request).unwrap();
        let old = tmp.path().join("old");
        std::fs::rename(&path, &old).unwrap();
        if replaced {
            std::fs::copy(&old, &path).unwrap();
        }
        let bridge = crate::bridge::Bridge::stopped(String::new());
        let mut state = bridge.state.lock().unwrap();
        state.recovery_path = Some(path.clone());
        state.chat = chat;
        state.record = Some(record);
        state.retire_if_settled();
        assert_eq!(state.record.is_some(), replaced);
        assert_eq!(state.chat.can_submit(), !replaced);
        assert_eq!(path.exists(), replaced);
        drop(state);
        assert_eq!(bridge.prepare_close().is_err(), replaced);
    }
}

#[test]
fn completion_after_the_last_frame_keeps_the_turn_for_reopen() {
    use crate::client::{Event, Notification};

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("pending");
    let (mut chat, request, mut recovery) = shared_receipt(&path, "completed");
    recovery.snapshot.submission = None;
    recovery.snapshot.pending = vec![pending("ours", "started")];
    let record = recovery.apply(&mut chat, 1, "new", &request).unwrap();
    let bridge = crate::bridge::Bridge::stopped(String::new());
    {
        let mut state = bridge.state.lock().unwrap();
        state.active_run = 1;
        state.chat = chat;
        state.recovery_path = Some(path.clone());
        state.record = Some(record);
    }
    assert!(!bridge.chat_snapshot().can_submit());
    bridge.state.lock().unwrap().apply_event(Event::Gateway {
        run: 1,
        notification: Notification {
            kind: "message.complete".into(),
            session_id: Some("original".into()),
            replay_epoch: Some("new".into()),
            seq: Some(15),
            admission_id: Some("admission-ours".into()),
            payload: json!({"text":"finished once"}),
        },
    });
    assert!(bridge.chat_snapshot().can_submit());
    bridge.prepare_close().unwrap();
    drop(bridge);
    let (saved, _) = Interrupted::read(&path).unwrap().unwrap();
    assert_eq!(saved.session_id, "original");
    assert_eq!(saved.input_id, "ours");
}

#[test]
fn only_the_matching_live_admission_restores_a_prefix_at_the_snapshot_cursor() {
    for status in ["started", "queued", "unknown"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pending");
        let (mut chat, request, mut recovery) = shared_receipt(&path, "completed");
        recovery.snapshot.submission = None;
        let mut admission = pending("ours", status);
        admission.streamed_text = Some("prefix".into());
        let mut other = pending("other", "started");
        other.streamed_text = Some("unrelated".into());
        recovery.snapshot.pending = vec![other, admission];
        recovery.snapshot.messages.push(Message {
            role: "assistant".into(),
            content: "earlier answer".into(),
        });
        recovery.apply(&mut chat, 1, "new", &request).unwrap();
        assert_eq!(chat.last_seq(), 14);
        let count = |text| {
            chat.transcript()
                .iter()
                .filter(|m| m.content == text)
                .count()
        };
        assert_eq!(count("earlier answer"), 1);
        assert_eq!(count("unrelated"), 0);
        assert_eq!(count("prefix"), usize::from(status == "started"));
        if status == "started" {
            for (seq, text) in [(14, "prefix"), (15, " suffix")] {
                chat.on_event(GatewayEvent {
                    run: 1,
                    session_id: Some("original".into()),
                    replay_epoch: Some("new".into()),
                    seq: Some(seq),
                    kind: GatewayEventKind::MessageDelta {
                        admission_id: Some("admission-ours".into()),
                        turn_id: None,
                        text: text.into(),
                    },
                });
            }
            assert_eq!(chat.transcript().back().unwrap().content, "prefix suffix");
        }
    }
}

#[test]
fn a_clipped_live_prefix_never_skips_a_character_to_fit_a_later_delta() {
    for clipped_at_source in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (mut chat, request, mut recovery) =
            shared_receipt(&tmp.path().join("turn"), "completed");
        recovery.snapshot.submission = None;
        let prefix = "a".repeat(crate::chat::MAX_MESSAGE_BYTES - 1);
        recovery.snapshot.pending = vec![serde_json::from_value(json!({
            "admission_id": "admission-ours", "input_id": "ours", "status": "started",
            "text": "same request", "streamed_text": prefix, "streamed_truncated": clipped_at_source,
        })).unwrap()];
        recovery.apply(&mut chat, 1, "new", &request).unwrap();
        for (i, text) in [if clipped_at_source { "" } else { "💡" }, "x"]
            .into_iter()
            .enumerate()
        {
            chat.on_event(GatewayEvent {
                run: 1,
                session_id: Some("original".into()),
                replay_epoch: Some("new".into()),
                seq: Some(15 + i as u64),
                kind: GatewayEventKind::MessageDelta {
                    admission_id: Some("admission-ours".into()),
                    turn_id: None,
                    text: text.into(),
                },
            });
        }
        let shown = &chat.transcript().back().unwrap().content;
        assert_eq!(
            shown.len(),
            prefix.len(),
            "clipped at source: {clipped_at_source}"
        );
        assert!(shown == &prefix);
        assert_eq!(chat.last_seq(), 16);
    }
}

#[test]
fn a_missing_receipt_does_not_replay_history_already_in_the_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("pending");
    let (mut chat, request, mut recovery) = shared_receipt(&path, "completed");
    recovery.snapshot.submission = None;
    recovery.snapshot.messages.push(Message {
        role: "tool".into(),
        content: "internal".into(),
    });
    recovery.snapshot.messages.push(Message {
        role: "assistant".into(),
        content: "earlier answer".into(),
    });
    let record = recovery.apply(&mut chat, 1, "new", &request).unwrap();
    assert!(matches!(chat.submit_state(), SubmitState::Uncertain { .. }));
    assert!(matches!(
        chat.on_connected(2, "new".into()),
        Some(ChatEffect::ReplayEvents { last_seen: 14, .. })
    ));
    assert_eq!(chat.transcript().len(), 1);
    assert_eq!(chat.transcript()[0].content, "earlier answer");
    record.verify(&path).unwrap();
}

#[test]
fn starting_a_new_gateway_does_not_settle_the_old_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("pending");
    let (mut chat, request, recovery) = shared_receipt(&path, "completed");
    let record = recovery.apply(&mut chat, 1, "new", &request).unwrap();
    assert!(chat.on_connected(2, "next".into()).is_some());
    let bridge = crate::bridge::Bridge::stopped(String::new());
    let mut state = bridge.state.lock().unwrap();
    state.recovery_path = Some(path.clone());
    state.chat = chat;
    state.record = Some(record);
    state.retire_if_settled();
    assert!(state.record.is_some());
    assert!(path.exists());
}
