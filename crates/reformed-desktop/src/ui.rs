//! The window's screens as plain functions over [`AppState`], so tests drive
//! them through the accessibility tree with no display.

use eframe::egui::{self, Event, FontDefinitions, Key, Theme, ThemePreference, Ui};

use crate::{bridge, fonts, palette};

pub const TITLE: &str = "Reformed Agent Desktop";
/// Shown on the About screen once 'semper' is typed there.
pub const MOTTO: &str = "Semper reformanda: always reforming.";
const MOTTO_KEY: &str = "semper";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Screen {
    #[default]
    Home,
    About,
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
    /// The screen changed; its first button takes keyboard focus.
    focus_pending: bool,
    typed: String,
}

/// Installs both themes, the spacing and `fonts` (when found) on `ctx`.
pub fn setup(ctx: &egui::Context, fonts: Option<FontDefinitions>) -> AppState {
    for theme in [Theme::Dark, Theme::Light] {
        ctx.set_visuals_of(theme, palette::visuals(theme));
    }
    ctx.all_styles_mut(|style| {
        style.spacing.button_padding = egui::vec2(12.0, 8.0);
        style.spacing.item_spacing = egui::vec2(8.0, 12.0);
        // Labels are not selectable, so About's text cannot be copied yet.
        // Text size follows the display scale factor, not the operating
        // system's text-size setting.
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
    egui::CentralPanel::default().show(ui, |ui| {
        if state.font_notice {
            ui.label(fonts::NO_FONT_MESSAGE);
        }
        match state.screen {
            Screen::Home => home(ui, state),
            Screen::About => about(ui, state),
        }
    });
}

fn home(ui: &mut Ui, state: &mut AppState) {
    ui.heading(TITLE);
    if let Some(status) = &state.engine_status {
        ui.label(format!("Engine: {} ({})", status.label(), status.detail()));
    }
    ui.label("Chat arrives in a later version. For now you can choose the colour theme and read about the app.");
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
fn button(ui: &mut Ui, label: impl Into<String>) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).color(palette::PLATINUM))
            .fill(palette::TYRIAN_PURPLE),
    )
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
