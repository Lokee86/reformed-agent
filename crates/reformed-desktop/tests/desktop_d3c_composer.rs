//! Desktop D3c autosizing composer layout, modifier and IME contract tests.

use eframe::egui::{Event as EguiEvent, ImeEvent, Key, Modifiers};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use reformed_desktop::chat::{ChatSnapshot, SessionLifecycle, SubmitState};
use reformed_desktop::composer::{
    clamped_composer_rows, visual_row_count, MAX_COMPOSER_ROWS, MIN_COMPOSER_ROWS,
};
use reformed_desktop::ui::{self, AppState, UiAction};

fn ready_chat() -> ChatSnapshot {
    ChatSnapshot {
        lifecycle: SessionLifecycle::Ready {
            run: 1,
            session_id: "s-comp".into(),
            epoch: "ep-1".into(),
        },
        submit: SubmitState::Idle,
        transcript: Vec::new(),
        last_seq: 0,
        last_error: None,
        confirmed_seq: 0,
        confirmed_prompt: None,
        defaults: Default::default(),
    }
}

#[test]
fn autosizing_composer_grows_shrinks_and_caps_rendered_height_at_six_rows() {
    assert_eq!(clamped_composer_rows(0), MIN_COMPOSER_ROWS);
    assert_eq!(clamped_composer_rows(3), 3);
    assert_eq!(clamped_composer_rows(12), MAX_COMPOSER_ROWS);

    let mut measured_empty = 0;
    let mut measured_wrapped = 0;
    let mut measured_tall = 0;
    let mut measure_harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(|ui| {
            measured_empty = visual_row_count(ui, "", 200.0);
            measured_wrapped = visual_row_count(
                ui,
                "This single paragraph has no newline characters but wraps across multiple visual rows inside a narrow composer.",
                120.0,
            );
            measured_tall = visual_row_count(ui, "1\n2\n3\n4\n5\n6\n7\n8\n9", 200.0);
        });
    measure_harness.run();
    drop(measure_harness);
    assert_eq!(measured_empty, 1);
    assert!(measured_wrapped >= 2, "wrapped rows={measured_wrapped}");
    assert!(
        measured_tall > MAX_COMPOSER_ROWS,
        "tall rows={measured_tall}"
    );

    let mut state = AppState::default();
    state.chat = Some(ready_chat());
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(ui::show, state);
    harness.run();
    let h1 = harness.get_by_label("Message").rect().height();

    harness.state_mut().composer = "line 1\nline 2\nline 3".into();
    harness.run();
    let h3 = harness.get_by_label("Message").rect().height();
    assert!(
        h3 > h1,
        "expected 3-line height ({h3}) > 1-line height ({h1})"
    );

    harness.state_mut().composer = "1\n2\n3\n4\n5\n6".into();
    harness.run();
    let send_y6 = harness.get_by_label("Send").rect().min.y;
    let h6 = harness.get_by_label("Message").rect().height();
    assert!(
        h6 > h3,
        "expected 6-line height ({h6}) > 3-line height ({h3})"
    );

    // Beyond 6 rows (7 and 12 lines), the Send button stays at the same Y because the
    // ScrollArea caps visible viewport height at 6 rows and scrolls internally.
    harness.state_mut().composer = "1\n2\n3\n4\n5\n6\n7".into();
    harness.run();
    let send_y7 = harness.get_by_label("Send").rect().min.y;
    assert!(
        (send_y7 - send_y6).abs() <= 1.0,
        "7-line composer must stay capped at 6-row viewport (y6={send_y6}, y7={send_y7})"
    );

    harness.state_mut().composer = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12".into();
    harness.run();
    let send_y12 = harness.get_by_label("Send").rect().min.y;
    assert!(
        (send_y12 - send_y6).abs() <= 1.0,
        "12-line composer must stay capped at 6-row viewport (y6={send_y6}, y12={send_y12})"
    );

    // Long single-line paragraph with NO newlines grows rendered height via wrapping.
    harness.state_mut().composer =
        "This single long paragraph has no newline characters anywhere in the text yet wraps across several visual rows inside the docked desktop composer viewport.".repeat(3);
    harness.run();
    let h_wrapped = harness.get_by_label("Message").rect().height();
    assert!(
        h_wrapped > h1,
        "wrapped single-line text ({h_wrapped}) must grow taller than 1-line height ({h1})"
    );

    // Deleting lines shrinks the composer back toward 1 row.
    harness.state_mut().composer = "short".into();
    harness.run();
    let h_shrunk = harness.get_by_label("Message").rect().height();
    assert!(
        h_shrunk < h3,
        "expected shrunk height ({h_shrunk}) < 3-line height ({h3})"
    );

    // Default show_composer wrapper delegates cleanly with no inline controls.
    let mut plain_draft = "hello".to_owned();
    let mut plain_focused = false;
    let mut plain_harness = Harness::builder().allow_missing_glyphs().build_ui(|ui| {
        let submitted = reformed_desktop::composer::show_composer(
            ui,
            &mut plain_draft,
            &mut plain_focused,
            false,
            false,
            true,
        );
        assert!(submitted.is_none());
    });
    plain_harness.run();
}

#[test]
fn composer_enforces_shift_enter_newline_modifier_suppression_ime_and_single_consumption() {
    let mut state = AppState::default();
    state.chat = Some(ready_chat());
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(ui::show, state);
    harness.run();

    // Focus composer.
    harness.get_by_label("Message").click();
    harness.run();

    // Empty / whitespace-only Enter does not submit.
    harness.state_mut().composer = "   ".into();
    harness.input_mut().events.push(EguiEvent::Key {
        key: Key::Enter,
        physical_key: Some(Key::Enter),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.run();
    assert!(harness.state_mut().take_actions().is_empty());

    // Shift+Enter inserts a newline and does not submit.
    harness.state_mut().composer = "Hello".into();
    harness.run();
    harness.input_mut().events.push(EguiEvent::Key {
        key: Key::Enter,
        physical_key: Some(Key::Enter),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::SHIFT,
    });
    harness.run();
    assert!(harness.state_mut().take_actions().is_empty());
    assert!(
        harness.state().composer.contains('\n'),
        "Shift+Enter must insert a newline: {:?}",
        harness.state().composer
    );

    // Ctrl+Enter, Alt+Enter, Command+Enter do not submit.
    harness.state_mut().composer = "Hello".into();
    for mods in [Modifiers::CTRL, Modifiers::ALT, Modifiers::COMMAND] {
        harness.input_mut().events.push(EguiEvent::Key {
            key: Key::Enter,
            physical_key: Some(Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: mods,
        });
        harness.run();
        assert!(
            harness.state_mut().take_actions().is_empty(),
            "modifiers {mods:?} must not submit"
        );
    }

    // IME preedit and same-frame IME commit suppress Enter submission.
    harness
        .input_mut()
        .events
        .push(EguiEvent::Ime(ImeEvent::Preedit {
            text: "に".into(),
            active_range_chars: None,
        }));
    harness.input_mut().events.push(EguiEvent::Key {
        key: Key::Enter,
        physical_key: Some(Key::Enter),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.run();
    assert!(harness.state_mut().take_actions().is_empty());

    harness
        .input_mut()
        .events
        .push(EguiEvent::Ime(ImeEvent::Commit("日本".into())));
    harness.input_mut().events.push(EguiEvent::Key {
        key: Key::Enter,
        physical_key: Some(Key::Enter),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.run();
    assert!(harness.state_mut().take_actions().is_empty());

    // Plain Enter submits once and consumes the Enter event without inserting a newline.
    harness.state_mut().composer = "Final message".into();
    harness.run();
    harness.input_mut().events.push(EguiEvent::Key {
        key: Key::Enter,
        physical_key: Some(Key::Enter),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.run();
    assert_eq!(
        harness.state_mut().take_actions(),
        vec![UiAction::Submit("Final message".into())]
    );
    assert_eq!(harness.state().composer, "Final message");
}
