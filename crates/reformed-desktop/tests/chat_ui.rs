//! Desktop D3b egui composer, transcript, IME, and status banner tests.

use std::time::Duration;

use eframe::egui::{Event as EguiEvent, ImeEvent, Key, Modifiers};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use reformed_desktop::bridge::Status;
use reformed_desktop::chat::{
    ChatMessage, ChatSnapshot, MessageStatus, Role, SessionLifecycle, SubmitState,
};
use reformed_desktop::ui::{self, AppState, UiAction};

// ---------------------------------------------------------------------------
// egui D3b UI invariants + real DesktopApp integration
// ---------------------------------------------------------------------------

#[test]
fn ui_composer_respects_ready_state_ime_and_enter_vs_shift_enter() {
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(ui::show, AppState::default());
    harness.run();

    // Without a ready session, Send is disabled and no Submit action is emitted.
    harness.state_mut().composer = "Draft".into();
    harness.run();
    assert!(harness.state().actions.is_empty());

    // Stopped engine hides Reconnect / Restart engine buttons.
    harness.state_mut().engine_status = Some(Status::Stopped {
        reason: "offline".into(),
    });
    harness.run();
    assert!(harness.query_by_label("Reconnect").is_none());
    assert!(harness.query_by_label("Restart engine").is_none());

    // Restarting engine shows distinct Reconnect and Restart engine buttons; transcript renders all roles/statuses.
    harness.state_mut().engine_status = Some(Status::Restarting {
        retry_in: Duration::from_secs(2),
        reason: "lost".into(),
    });
    harness.state_mut().chat = Some(ChatSnapshot {
        lifecycle: SessionLifecycle::Ready {
            run: 1,
            session_id: "s1".into(),
            epoch: "ep-1".into(),
        },
        submit: SubmitState::Idle,
        transcript: vec![
            ChatMessage {
                id: "u1".into(),
                role: Role::User,
                content: "Hi".into(),
                status: MessageStatus::Complete,
            },
            ChatMessage {
                id: "a1".into(),
                role: Role::Assistant,
                content: "Working".into(),
                status: MessageStatus::Streaming,
            },
            ChatMessage {
                id: "s1".into(),
                role: Role::System,
                content: "Reconnected".into(),
                status: MessageStatus::Complete,
            },
            ChatMessage {
                id: "e1".into(),
                role: Role::Error,
                content: "Failed turn".into(),
                status: MessageStatus::Failed,
            },
        ],
        last_seq: 2,
        last_error: None,
        confirmed_seq: 0,
        confirmed_prompt: None,
        defaults: Default::default(),
    });
    harness.run();
    harness.get_by_label("You: Hi");
    harness.get_by_label("Assistant: Working ...");
    harness.get_by_label("System: Reconnected");
    harness.get_by_label("Error: Failed turn (failed)");

    // Reconnect and Restart engine are separate buttons emitting distinct actions.
    harness.get_by_label("Reconnect").click();
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::Reconnect]
    );
    harness.get_by_label("Restart engine").click();
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::RestartEngine]
    );

    // Focus composer, start IME composition -> Enter must NOT submit.
    harness
        .get_by_role(eframe::egui::accesskit::Role::MultilineTextInput)
        .click();
    harness.run();
    harness.event(EguiEvent::Ime(ImeEvent::Preedit {
        text: "ni".into(),
        active_range_chars: None,
    }));
    harness.key_press(Key::Enter);
    harness.run();
    assert!(harness.state_mut().take_actions().is_empty());

    // Same-frame IME Commit + Enter must NOT submit.
    harness
        .input_mut()
        .events
        .push(EguiEvent::Ime(ImeEvent::Commit("".into())));
    harness.input_mut().events.push(EguiEvent::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.step();
    assert!(harness.state_mut().take_actions().is_empty());

    // S6: Enter during composition followed by Preedit("") or Disabled in the same frame must not submit.
    harness.event(EguiEvent::Ime(ImeEvent::Preedit {
        text: "ka".into(),
        active_range_chars: None,
    }));
    harness.step();
    harness.event(EguiEvent::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.event(EguiEvent::Ime(ImeEvent::Preedit {
        text: String::new(),
        active_range_chars: None,
    }));
    harness.step();
    assert!(harness.state_mut().take_actions().is_empty());

    harness.event(EguiEvent::Ime(ImeEvent::Preedit {
        text: "ki".into(),
        active_range_chars: None,
    }));
    harness.step();
    harness.event(EguiEvent::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    #[allow(deprecated)]
    harness.event(EguiEvent::Ime(ImeEvent::Disabled));
    harness.step();
    assert!(harness.state_mut().take_actions().is_empty());

    // Shift+Enter inserts newline and does NOT submit; Ctrl/Alt/Command+Enter do not submit.
    #[allow(deprecated)]
    harness.event(EguiEvent::Ime(ImeEvent::Enabled));
    harness.step();
    let before_shift = harness.state().composer.clone();
    harness.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
    harness.run();
    assert!(harness.state_mut().take_actions().is_empty());
    assert!(
        harness.state().composer.contains('\n') && harness.state().composer != before_shift,
        "Shift+Enter must insert a newline"
    );
    for mods in [Modifiers::CTRL, Modifiers::ALT, Modifiers::COMMAND] {
        harness.key_press_modifiers(mods, Key::Enter);
        harness.run();
        assert!(harness.state_mut().take_actions().is_empty());
    }

    // S7: Typing into an empty focused composer and pressing plain Enter in the same frame submits.
    harness.state_mut().composer.clear();
    harness.step();
    harness.event(EguiEvent::Text("same-frame".into()));
    harness.event(EguiEvent::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.step();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::Submit("same-frame".into())]
    );

    // Plain Enter on a non-IME frame submits!
    harness.key_press(Key::Enter);
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::Submit(harness.state().composer.clone())]
    );

    // Send button click also submits.
    harness.get_by_label("Send").click();
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::Submit(harness.state().composer.clone())]
    );
}

#[test]
fn ui_chat_banners_and_uncertain_dismiss() {
    let mut state = AppState::default();
    state.chat = Some(ChatSnapshot {
        lifecycle: SessionLifecycle::Disconnected,
        submit: SubmitState::Idle,
        transcript: Vec::new(),
        last_seq: 0,
        last_error: Some("offline".into()),
        confirmed_seq: 0,
        confirmed_prompt: None,
        defaults: Default::default(),
    });
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(ui::show, state);

    // Exercise banner states (Disconnected, CreatingSession, Replaying, Failed, Uncertain, last_error).
    for (lifecycle, submit, last_error) in [
        (
            SessionLifecycle::Disconnected,
            SubmitState::Idle,
            Some("offline".to_owned()),
        ),
        (
            SessionLifecycle::CreatingSession {
                run: 1,
                epoch: "ep-1".into(),
                request_id: "r1".into(),
            },
            SubmitState::Idle,
            None,
        ),
        (
            SessionLifecycle::Replaying {
                run: 1,
                session_id: "s1".into(),
                epoch: "ep-1".into(),
                request_id: "r2".into(),
            },
            SubmitState::Failed {
                reason: "rejected".into(),
            },
            None,
        ),
    ] {
        let chat = harness.state_mut().chat.as_mut().unwrap();
        chat.lifecycle = lifecycle;
        chat.submit = submit;
        chat.last_error = last_error;
        harness.run();
    }

    // Uncertain state renders Dismiss button and disables Send.
    harness.state_mut().chat.as_mut().unwrap().submit = SubmitState::Uncertain {
        op_id: "op-1".into(),
        session_id: "s1".into(),
        epoch: "ep-1".into(),
        prompt: "Draft".into(),
        admission_id: None,
        reason: "timeout".into(),
    };
    harness.run();
    harness.get_by_label("Dismiss").click();
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::ResolveUncertainty]
    );

    // S5: Connected transport with Disconnected chat still shows Reconnect button.
    harness.state_mut().engine_status = Some(reformed_desktop::bridge::Status::Connected {
        run: 1,
        version: "0.22.0".into(),
    });
    harness.state_mut().chat.as_mut().unwrap().lifecycle = SessionLifecycle::Disconnected;
    harness.run();
    harness.get_by_label("Reconnect").click();
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::Reconnect]
    );
}
