//! The window's screens as plain functions over [`AppState`], so tests drive
//! them through the accessibility tree with no display.
//!
//! No network or gateway operations occur during painting; user intents are
//! queued in [`AppState::actions`] for the application shell to execute off-paint.

use eframe::egui::{self, Event, FontDefinitions, ImeEvent, Key, Theme, ThemePreference, Ui};

use crate::chat::{ChatSnapshot, MessageStatus, Role, SessionLifecycle, SubmitState};
use crate::onboarding::{OnboardingFlow, ProviderVerificationInput};
use crate::session_controls::SessionDefaultsPatch;
use crate::{bridge, composer, fonts, palette, session_controls};

pub const TITLE: &str = "Reformed Agent Desktop";
/// Shown on the About screen once 'semper' is typed there.
pub const MOTTO: &str = "Semper reformanda: always reforming.";
const MOTTO_KEY: &str = "semper";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Screen {
    #[default]
    Home,
    About,
    Proposals,
}

/// User action emitted during UI painting and executed off-paint by the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    Submit(String),
    ResolveUncertainty,
    Reconnect,
    RestartEngine,
    VerifyProvider(ProviderVerificationInput),
    RefreshProposals,
    ProposalReview(crate::proposal_review::ProposalReviewAction),
    UpdateSessionDefaults(SessionDefaultsPatch),
}

#[derive(Debug, Default)]
pub struct AppState {
    pub screen: Screen,
    pub theme: ThemePreference,
    /// No system font was found.
    pub font_notice: bool,
    pub motto_shown: bool,
    /// Optional read-only engine status strip supplied by the bridge.
    pub engine_status: Option<bridge::Status>,
    /// Optional read-only chat snapshot supplied by the bridge.
    pub chat: Option<ChatSnapshot>,
    /// Live composer draft, preserved across repaints and failed/uncertain submissions.
    pub composer: String,
    /// First-run provider onboarding modal state machine (Desktop D3c).
    pub onboarding: OnboardingFlow,
    /// Pending skill proposal review panel state (PR M2).
    pub proposals: crate::proposal_review::ProposalReviewState,
    /// Off-paint actions requested by the user on the current frame.
    pub actions: Vec<UiAction>,
    /// The screen changed; its first button takes keyboard focus.
    focus_pending: bool,
    /// Tracks whether the composer had focus on the previous frame for Enter-to-send.
    composer_focused: bool,
    /// True whilst an IME composition is active, suppressing Enter-to-send.
    ime_composing: bool,
    /// True on any frame that started or saw IME composition, suppressing same-frame Enter-to-send.
    ime_active_this_frame: bool,
    model_picker_open: bool,
    effort_picker_open: bool,
    typed: String,
}

impl AppState {
    pub fn take_actions(&mut self) -> Vec<UiAction> {
        std::mem::take(&mut self.actions)
    }
}

/// Installs both themes, the spacing and `fonts` (when found) on `ctx`.
pub fn setup(ctx: &egui::Context, fonts: Option<FontDefinitions>) -> AppState {
    for theme in [Theme::Dark, Theme::Light] {
        ctx.set_visuals_of(theme, palette::visuals(theme));
    }
    ctx.all_styles_mut(|style| {
        style.spacing.button_padding = egui::vec2(12.0, 8.0);
        style.spacing.item_spacing = egui::vec2(8.0, 12.0);
        style.interaction.selectable_labels = false;
    });
    let font_notice = fonts.is_none();
    if let Some(fonts) = fonts {
        ctx.set_fonts(fonts);
    }
    AppState {
        font_notice,
        ..AppState::default()
    }
}

/// One frame of the whole window.
pub fn show(ui: &mut Ui, state: &mut AppState) {
    if ui.ctx().options(|o| o.theme_preference) != state.theme {
        ui.ctx().set_theme(state.theme);
    }
    update_ime_state(ui, state);
    egui::CentralPanel::default().show(ui, |ui| {
        if state.font_notice {
            ui.label(fonts::NO_FONT_MESSAGE);
        }
        match state.screen {
            Screen::Home => home(ui, state),
            Screen::About => about(ui, state),
            Screen::Proposals => proposals(ui, state),
        }
    });
}

fn home(ui: &mut Ui, state: &mut AppState) {
    ui.horizontal(|ui| {
        ui.heading(TITLE);
        if button(ui, "Proposals").clicked() {
            go(state, Screen::Proposals);
            state.actions.push(UiAction::RefreshProposals);
        }
    });
    ui.horizontal_wrapped(|ui| {
        let (name, next) = match state.theme {
            ThemePreference::System => ("Match system", ThemePreference::Light),
            ThemePreference::Light => ("Light", ThemePreference::Dark),
            ThemePreference::Dark => ("Dark", ThemePreference::System),
        };
        if button(ui, format!("Colour theme: {name}")).clicked() {
            state.theme = next;
        }
        let about = button(ui, "About");
        focus_once(state, &about);
        if about.clicked() {
            go(state, Screen::About);
        }
        if let Some(status) = &state.engine_status {
            ui.label(format!("Engine: {} ({})", status.label(), status.detail()));
            let session_disconnected = state
                .chat
                .as_ref()
                .is_some_and(|c| matches!(c.lifecycle, SessionLifecycle::Disconnected));
            let needs_recovery = matches!(
                status,
                bridge::Status::Starting | bridge::Status::Restarting { .. }
            ) || (matches!(status, bridge::Status::Connected { .. })
                && session_disconnected);
            if needs_recovery {
                if button(ui, "Reconnect").clicked() {
                    state.actions.push(UiAction::Reconnect);
                }
                if button(ui, "Restart engine").clicked() {
                    state.actions.push(UiAction::RestartEngine);
                }
            }
        }
    });

    ui.separator();
    let modal_open = state.onboarding.is_active();
    ui.add_enabled_ui(!modal_open, |ui| {
        chat_status_banner(ui, state);
        transcript_pane(ui, state);
        ui.separator();
        composer_pane(ui, state);
    });
    if let Some(verify_req) = state.onboarding.show(ui) {
        state.actions.push(UiAction::VerifyProvider(verify_req));
    }
}

fn chat_status_banner(ui: &mut Ui, state: &mut AppState) {
    let Some(chat) = &state.chat else {
        return;
    };
    let lifecycle_note = match &chat.lifecycle {
        SessionLifecycle::Disconnected => Some("Session disconnected"),
        SessionLifecycle::CreatingSession { .. } => Some("Creating session..."),
        SessionLifecycle::Replaying { .. } => Some("Recovering session events..."),
        SessionLifecycle::Ready { .. } => None,
    };
    if let Some(note) = lifecycle_note {
        ui.label(note);
    }
    match &chat.submit {
        SubmitState::Uncertain { reason, .. } => {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "Outcome unknown. {reason} Dismiss only after checking the result."
                ));
                if button(ui, "Dismiss").clicked() {
                    state.actions.push(UiAction::ResolveUncertainty);
                }
            });
        }
        SubmitState::Failed { reason } => {
            ui.label(format!("Submission failed: {reason}"));
        }
        _ => {
            if let Some(err) = &chat.last_error {
                ui.label(format!("Error: {err}"));
            }
        }
    }
}

fn transcript_pane(ui: &mut Ui, state: &AppState) {
    let wrap_width = (ui.available_width() - 16.0).max(40.0);
    let visible_rows = composer::clamped_composer_rows(composer::visual_row_count(
        ui,
        &state.composer,
        wrap_width,
    ));
    let row_height = ui.text_style_height(&egui::TextStyle::Body);
    let reserved_composer_height = 84.0 + (visible_rows as f32) * row_height;
    let available = (ui.available_height() - reserved_composer_height).max(40.0);
    egui::ScrollArea::vertical()
        .max_height(available)
        .stick_to_bottom(true)
        .show(ui, |ui| {
            let messages = state
                .chat
                .as_ref()
                .map(|c| c.transcript.as_slice())
                .unwrap_or(&[]);
            if messages.is_empty() {
                ui.label("No messages yet.");
                return;
            }
            for msg in messages {
                let speaker = match msg.role {
                    Role::User => "You",
                    Role::Assistant => "Assistant",
                    Role::System => "System",
                    Role::Error => "Error",
                };
                let suffix = match msg.status {
                    MessageStatus::Streaming => " ...",
                    MessageStatus::Complete => "",
                    MessageStatus::Failed => " (failed)",
                };
                ui.label(format!("{speaker}: {}{suffix}", msg.content));
            }
        });
}

fn composer_pane(ui: &mut Ui, state: &mut AppState) {
    let chat_ready =
        !state.onboarding.is_active() && state.chat.as_ref().is_some_and(ChatSnapshot::can_submit);
    let mut defaults_patch = None;
    let controls_state = state.chat.as_ref().map(|chat| {
        let interactive = !state.onboarding.is_active()
            && matches!(chat.lifecycle, SessionLifecycle::Ready { .. });
        let streaming = matches!(chat.submit, SubmitState::Streaming { .. })
            || chat
                .transcript
                .iter()
                .any(|m| m.status == MessageStatus::Streaming);
        (&chat.defaults, interactive, streaming)
    });
    let submitted = composer::show_composer_with_controls(
        ui,
        &mut state.composer,
        &mut state.composer_focused,
        state.ime_composing,
        state.ime_active_this_frame,
        chat_ready,
        |ui| {
            if let Some((defaults, interactive, streaming)) = controls_state {
                defaults_patch = session_controls::show_session_controls(
                    ui,
                    defaults,
                    &mut state.model_picker_open,
                    &mut state.effort_picker_open,
                    interactive,
                    streaming,
                );
            }
        },
    );
    if let Some(patch) = defaults_patch {
        state.actions.push(UiAction::UpdateSessionDefaults(patch));
    }
    if let Some(text) = submitted {
        state.actions.push(UiAction::Submit(text));
    }
}

fn proposals(ui: &mut Ui, state: &mut AppState) {
    ui.horizontal(|ui| {
        let back = button(ui, "Back");
        focus_once(state, &back);
        if back.clicked() {
            go(state, Screen::Home);
        }
        if button(ui, "Refresh").clicked() {
            state.actions.push(UiAction::RefreshProposals);
        }
    });
    if let Some(action) = crate::proposal_review::show_proposal_review_panel(ui, &state.proposals) {
        state.actions.push(UiAction::ProposalReview(action));
    }
}

fn about(ui: &mut Ui, state: &mut AppState) {
    ui.heading(format!("About {TITLE}"));
    ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
    ui.label(format!("Licence: {}", env!("CARGO_PKG_LICENSE")));
    ui.label(format!("Source code: {}", env!("CARGO_PKG_REPOSITORY")));
    listen_for_motto(ui, state);
    if state.motto_shown {
        ui.label(MOTTO);
    }
    let back = button(ui, "Back");
    focus_once(state, &back);
    if back.clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
        go(state, Screen::Home);
    }
}

/// A button whose text is PLATINUM on its purple fill in every theme.
fn styled_button(label: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(label).color(palette::PLATINUM))
        .fill(palette::TYRIAN_PURPLE)
}

fn button(ui: &mut Ui, label: impl Into<String>) -> egui::Response {
    ui.add(styled_button(label))
}

fn go(state: &mut AppState, screen: Screen) {
    state.screen = screen;
    state.focus_pending = true;
}

fn focus_once(state: &mut AppState, button: &egui::Response) {
    if std::mem::take(&mut state.focus_pending) {
        button.request_focus();
    }
}

fn update_ime_state(ui: &Ui, state: &mut AppState) {
    state.ime_active_this_frame = state.ime_composing;
    ui.input(|input| {
        for event in &input.events {
            if let Event::Ime(ime) = event {
                state.ime_active_this_frame = true;
                #[allow(deprecated)]
                match ime {
                    ImeEvent::Preedit { text, .. } => state.ime_composing = !text.is_empty(),
                    ImeEvent::Commit(_) | ImeEvent::Disabled => state.ime_composing = false,
                    _ => {}
                }
            }
        }
    });
}

/// Keeps the last few characters typed on the About screen.
fn listen_for_motto(ui: &Ui, state: &mut AppState) {
    ui.input(|input| {
        for event in &input.events {
            if let Event::Text(text) = event {
                state.typed.push_str(text);
            }
        }
    });
    let keep_from = state
        .typed
        .char_indices()
        .rev()
        .nth(MOTTO_KEY.len() - 1)
        .map_or(0, |(at, _)| at);
    state.typed.drain(..keep_from);
    state.motto_shown |= state.typed.eq_ignore_ascii_case(MOTTO_KEY);
}
