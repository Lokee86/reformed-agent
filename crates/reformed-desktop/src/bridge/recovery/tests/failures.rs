use super::*;
use crate::bridge::Bridge;
use crate::chat::SubmitRejected;
use crate::engine::GatewayOwnership;

fn ready_bridge(path: &Path) -> Bridge {
    let bridge = Bridge::stopped(String::new());
    let mut state = bridge.state.lock().unwrap();
    state.recovery_path = Some(path.to_owned());
    state.last_replay_epoch = Some("ep".into());
    let chat = &mut state.chat;
    let Some(ChatEffect::CreateSession { request_id, .. }) = chat.on_connected(1, "ep".into())
    else {
        panic!("expected an opening request")
    };
    assert!(chat.on_session_created(1, "ep", &request_id, Ok("original".into())));
    drop(state);
    bridge
}

#[test]
fn an_occupied_shared_marker_refuses_a_new_prompt_and_preserves_the_draft() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("pending");
    std::fs::write(&path, b"belongs to another window").unwrap();
    let bridge = ready_bridge(&path);
    bridge.state.lock().unwrap().ownership = GatewayOwnership::SharedPersistent;
    assert_eq!(bridge.submit_prompt("first"), Err(SubmitRejected::NotReady));
    {
        let state = bridge.state.lock().unwrap();
        assert!(matches!(
            state.chat.submit_state(),
            SubmitState::Failed { .. }
        ));
        assert_eq!(state.chat.composer(), "first");
        assert!(state.chat.transcript().is_empty());
        assert!(state.record.is_none());
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"belongs to another window");
    bridge.prepare_close().unwrap();
    assert_eq!(
        bridge.submit_prompt("second"),
        Err(SubmitRejected::NotReady)
    );
    assert_eq!(bridge.state.lock().unwrap().chat.composer(), "first");
}

#[test]
fn a_turn_is_not_restored_before_its_session_is_known() {
    let bridge = Bridge::stopped(String::new());
    let before = bridge.chat_snapshot().submit;
    let mut state = bridge.state.lock().unwrap();
    state
        .chat
        .restore_interruption("ours".into(), None, "prompt".into(), "unknown");
    assert!(state.chat.transcript().is_empty());
    drop(state);
    assert_eq!(bridge.chat_snapshot().submit, before);
}

#[test]
fn an_uncertain_turn_can_be_recorded_or_dismissed_before_close() {
    for dismiss in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pending");
        let bridge = ready_bridge(&path);
        bridge.state.lock().unwrap().chat.restore_interruption(
            "ours".into(),
            None,
            "prompt".into(),
            "unknown",
        );
        if dismiss {
            bridge.resolve_uncertainty();
            assert_eq!(bridge.chat_snapshot().submit, SubmitState::Idle);
        }
        bridge.prepare_close().unwrap();
        let saved = Interrupted::read(&path)
            .unwrap()
            .map(|(turn, _)| turn.input_id);
        assert_eq!(saved.as_deref(), (!dismiss).then_some("ours"));
    }
}

#[test]
fn only_an_explicit_close_can_discard_a_turn_after_the_record_write_fails() {
    use crate::app::DesktopApp;
    use eframe::egui::{ViewportCommand, ViewportEvent, ViewportId};
    use egui_kittest::{kittest::Queryable, Harness};

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("pending");
    std::fs::create_dir(&path).unwrap();
    let bridge = ready_bridge(&path);
    bridge.submit_prompt("draft").unwrap();
    let state = std::sync::Arc::clone(&bridge.state);
    let bridge = std::cell::RefCell::new(Some(bridge));
    let mut window = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            DesktopApp::new(crate::ui::setup(&cc.egui_ctx, None), false)
                .with_bridge(bridge.borrow_mut().take().unwrap())
        });
    window.step();
    window
        .input_mut()
        .viewports
        .entry(ViewportId::ROOT)
        .or_default()
        .events
        .push(ViewportEvent::Close);
    window.step();
    assert!(window.output().viewport_output[&ViewportId::ROOT]
        .commands
        .iter()
        .any(|c| matches!(c, ViewportCommand::CancelClose)));
    assert!(!state.lock().unwrap().shutting_down);
    window.run();
    window.get_by_label("Close without saving").click();
    window.run();
    assert!(state.lock().unwrap().shutting_down);
    std::fs::remove_dir(&path).unwrap();
    drop(window);
    assert!(!path.exists());
}
