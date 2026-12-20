use std::borrow::Cow;

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use reformed_desktop::terminal_pane::{
    show_terminal_pane, strip_osc52_sequences, TerminalPaneAction, TerminalPaneState,
    TERMINAL_PANE_MAX_OUTPUT_BYTES,
};

#[test]
fn strip_osc52_removes_bel_st_and_unterminated_sequences() {
    let bel = "before\x1b]52;c;SGVsbG8=\x07after";
    assert_eq!(strip_osc52_sequences(bel), "beforeafter");

    let st = "one\x1b]52;p;?\x1b\\two";
    assert_eq!(strip_osc52_sequences(st), "onetwo");

    let unterminated = "safe\x1b]52;c;poisoned_clipboard_payload";
    assert_eq!(strip_osc52_sequences(unterminated), "safe");

    let plain = "plain text without osc52";
    let fast = strip_osc52_sequences(plain);
    assert!(matches!(fast, Cow::Borrowed(_)));
    assert_eq!(fast, plain);
}

#[test]
fn append_output_bounds_retained_text_to_max_bytes() {
    let mut state = TerminalPaneState::default();
    let chunk = "a".repeat(TERMINAL_PANE_MAX_OUTPUT_BYTES + 128);
    state.append_output(&chunk);
    assert!(state.truncated);
    assert_eq!(state.output().len(), TERMINAL_PANE_MAX_OUTPUT_BYTES);
    state.clear_output();
    assert!(!state.truncated);
    assert!(state.output().is_empty());

    // Multi-byte UTF-8 boundary adjustment (2-byte 'é' forces cut to advance to char boundary).
    let utf8_chunk = format!("x{}", "é".repeat(TERMINAL_PANE_MAX_OUTPUT_BYTES / 2 + 4));
    state.append_output(&utf8_chunk);
    assert!(state.truncated);
    assert!(state.output().len() <= TERMINAL_PANE_MAX_OUTPUT_BYTES);
}

#[test]
fn terminal_pane_renders_unsupported_and_truncated_states_and_emits_actions() {
    let mut unsupported = TerminalPaneState::default();
    unsupported.unsupported_reason = Some("Windows PTY not supported yet".into());
    let mut harness = Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, state: &mut TerminalPaneState| {
            let act = show_terminal_pane(ui, state);
            assert!(act.is_none());
        },
        unsupported.clone(),
    );
    harness.run();

    let mut active = TerminalPaneState::default();
    active.truncated = true;
    active.append_output("hello\x1b]52;c;SECRET\x07 world");
    active.input_line = "pwd".into();
    let mut harness = Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, (state, actions): &mut (TerminalPaneState, Vec<TerminalPaneAction>)| {
            if let Some(act) = show_terminal_pane(ui, state) {
                actions.push(act);
            }
        },
        (active, Vec::new()),
    );
    harness.run();
    harness.get_by_label("Send").click();
    harness.step();
    harness.get_by_label("Detach").click();
    harness.step();
    harness.get_by_label("Close").click();
    harness.step();
    assert_eq!(
        harness.state().1,
        vec![
            TerminalPaneAction::SendInput("pwd\n".into()),
            TerminalPaneAction::Detach,
            TerminalPaneAction::Close,
        ]
    );
}
