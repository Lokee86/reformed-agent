//! Safe desktop terminal pane renderer with mandatory OSC 52 clipboard sequence stripping (PR M4).

use std::borrow::Cow;

use eframe::egui::{self, RichText, Ui};

use crate::palette;

/// Maximum retained output bytes in [`TerminalPaneState::output`] (matches the 256 KiB PTY ring).
pub const TERMINAL_PANE_MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Strips all OSC 52 clipboard escape sequences (`ESC ] 52 ; ... BEL` or `ESC ] 52 ; ... ESC \`,
/// including unterminated OSC 52 tails) so untrusted terminal output can never read or write the
/// host clipboard. Returns a borrowed slice when no OSC 52 prefix is present.
#[must_use]
pub fn strip_osc52_sequences(input: &str) -> Cow<'_, str> {
    if !input.contains("\x1b]52;") {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 4 < bytes.len()
            && bytes[i] == 0x1b
            && bytes[i + 1] == b']'
            && bytes[i + 2] == b'5'
            && bytes[i + 3] == b'2'
            && bytes[i + 4] == b';'
        {
            i += 5;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    i += 1;
                    break;
                }
                if i + 1 < bytes.len() && bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// View state for the embedded desktop terminal pane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalPaneState {
    pub pty_id: Option<String>,
    pub attachment_generation: u64,
    output: String,
    pub truncated: bool,
    pub input_line: String,
    pub unsupported_reason: Option<String>,
}

impl TerminalPaneState {
    /// Returns the currently retained terminal output.
    #[must_use]
    pub fn output(&self) -> &str {
        &self.output
    }

    /// Appends `chunk` to `output` whilst bounding retained text to
    /// [`TERMINAL_PANE_MAX_OUTPUT_BYTES`] on a valid UTF-8 boundary.
    pub fn append_output(&mut self, chunk: &str) {
        self.output.push_str(chunk);
        if self.output.len() > TERMINAL_PANE_MAX_OUTPUT_BYTES {
            let mut cut = self.output.len() - TERMINAL_PANE_MAX_OUTPUT_BYTES;
            while cut < self.output.len() && !self.output.is_char_boundary(cut) {
                cut += 1;
            }
            self.output.drain(..cut);
            self.truncated = true;
        }
    }

    /// Clears all retained terminal output and resets the truncation flag.
    pub fn clear_output(&mut self) {
        self.output.clear();
        self.truncated = false;
    }
}

/// Actions emitted by [`show_terminal_pane`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalPaneAction {
    SendInput(String),
    Detach,
    Close,
}

/// Renders the OSC 52-sanitised monospace terminal pane and returns at most one emitted action.
pub fn show_terminal_pane(
    ui: &mut Ui,
    state: &mut TerminalPaneState,
) -> Option<TerminalPaneAction> {
    let mut action = None;
    ui.heading("Terminal");

    if let Some(reason) = &state.unsupported_reason {
        ui.label(format!("Terminal unavailable: {reason}"));
        return None;
    }

    if state.truncated {
        ui.label("Earlier terminal output was truncated by the 256 KiB ring buffer.");
    }

    let safe_output = strip_osc52_sequences(&state.output);
    egui::ScrollArea::vertical()
        .id_salt("desktop_pty_output")
        .max_height(220.0)
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(safe_output.as_ref()).monospace()).selectable(true),
            );
        });

    ui.horizontal(|ui| {
        let lbl = ui.label("Command");
        ui.text_edit_singleline(&mut state.input_line)
            .labelled_by(lbl.id);
        let send_btn = egui::Button::new(RichText::new("Send").color(palette::PLATINUM))
            .fill(palette::TYRIAN_PURPLE);
        if ui.add(send_btn).clicked() && !state.input_line.is_empty() {
            let line = std::mem::take(&mut state.input_line);
            action = Some(TerminalPaneAction::SendInput(format!("{line}\n")));
        }
        if ui.button("Detach").clicked() {
            action = Some(TerminalPaneAction::Detach);
        }
        if ui.button("Close").clicked() {
            action = Some(TerminalPaneAction::Close);
        }
    });

    action
}

#[cfg(test)]
mod utf8_truncation_tests {
    use super::*;

    #[test]
    fn append_output_advances_cut_past_multibyte_utf8_boundary() {
        let mut state = TerminalPaneState::default();
        let mut payload = String::from("a");
        payload.push_str(&"é".repeat(TERMINAL_PANE_MAX_OUTPUT_BYTES / 2 + 4));
        payload.push('b');
        state.append_output(&payload);
        assert!(state.truncated);
        assert!(state.output().len() < TERMINAL_PANE_MAX_OUTPUT_BYTES);
        assert!(state.output().ends_with("éb"));
    }
}
