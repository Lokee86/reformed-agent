//! Compact mid-reply Model and Reasoning Effort selector pills for the desktop composer bar.
//!
//! Pills stay interactive whilst a turn is streaming; selecting a new model or effort updates
//! session defaults for subsequent prompt admissions (`applies_from: "next_admission"`) without
//! interrupting the in-flight turn or clearing the composer draft.

use eframe::egui::{self, Ui};

use crate::palette;

/// Standard reasoning-effort choices surfaced in the effort selector pill.
pub const DEFAULT_REASONING_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Confirmed server session defaults and selector options for the active session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDefaultsState {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub settings_revision: u64,
    pub available_models: Vec<String>,
    pub available_efforts: Vec<String>,
    pub loaded: bool,
    pub updating: bool,
    pub last_error: Option<String>,
}

impl Default for SessionDefaultsState {
    fn default() -> Self {
        Self {
            model: None,
            reasoning_effort: None,
            settings_revision: 0,
            available_models: Vec::new(),
            available_efforts: DEFAULT_REASONING_EFFORTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            loaded: false,
            updating: false,
            last_error: None,
        }
    }
}

/// Partial-update patch sent to `session.defaults.update`.
///
/// `None` leaves the field unchanged (omitted on the wire), `Some(None)` clears the override
/// (`null` on the wire), and `Some(Some(val))` sets a new value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDefaultsPatch {
    pub model: Option<Option<String>>,
    pub reasoning_effort: Option<Option<String>>,
}

impl SessionDefaultsPatch {
    pub fn set_model(model: String) -> Self {
        Self {
            model: Some(Some(model)),
            reasoning_effort: None,
        }
    }

    pub fn clear_model() -> Self {
        Self {
            model: Some(None),
            reasoning_effort: None,
        }
    }

    pub fn set_effort(effort: Option<String>) -> Self {
        Self {
            model: None,
            reasoning_effort: Some(effort),
        }
    }
}

/// Server-confirmed defaults returned by `session.defaults.get` or `session.defaults.update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDefaultsReply {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub settings_revision: u64,
    pub supported_efforts: Option<Vec<String>>,
}

/// Renders compact Model and Reasoning Effort selector pills and optional inline option rows.
///
/// Returns `Some(patch)` when the user selects a new model or effort.
pub fn show_session_controls(
    ui: &mut Ui,
    defaults: &SessionDefaultsState,
    model_picker_open: &mut bool,
    effort_picker_open: &mut bool,
    interactive: bool,
    streaming: bool,
) -> Option<SessionDefaultsPatch> {
    let enabled = interactive && defaults.loaded && !defaults.updating;
    let mut patch = None;

    let model_label = defaults
        .model
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Default");
    let effort_label = defaults
        .reasoning_effort
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Auto");

    ui.horizontal_wrapped(|ui| {
        let model_btn = pill_button(format!("Model: {model_label}"));
        if ui
            .add_enabled(enabled && !defaults.available_models.is_empty(), model_btn)
            .clicked()
        {
            *model_picker_open = !*model_picker_open;
            if *model_picker_open {
                *effort_picker_open = false;
            }
        }

        let effort_btn = pill_button(format!("Effort: {effort_label}"));
        if ui
            .add_enabled(
                enabled && !defaults.available_efforts.is_empty(),
                effort_btn,
            )
            .clicked()
        {
            *effort_picker_open = !*effort_picker_open;
            if *effort_picker_open {
                *model_picker_open = false;
            }
        }

        if defaults.updating {
            ui.label("Saving...");
        } else if streaming {
            ui.label("Applies next turn");
        }
    });

    if *model_picker_open && enabled {
        ui.horizontal_wrapped(|ui| {
            if ui.add(pill_button("Default")).clicked() {
                *model_picker_open = false;
                patch = Some(SessionDefaultsPatch::clear_model());
            }
            for candidate in &defaults.available_models {
                if ui.add(pill_button(candidate.clone())).clicked() {
                    *model_picker_open = false;
                    patch = Some(SessionDefaultsPatch::set_model(candidate.clone()));
                }
            }
        });
    }

    if *effort_picker_open && enabled {
        ui.horizontal_wrapped(|ui| {
            if ui.add(pill_button("Auto")).clicked() {
                *effort_picker_open = false;
                patch = Some(SessionDefaultsPatch::set_effort(None));
            }
            for candidate in &defaults.available_efforts {
                if ui.add(pill_button(candidate.clone())).clicked() {
                    *effort_picker_open = false;
                    patch = Some(SessionDefaultsPatch::set_effort(Some(candidate.clone())));
                }
            }
        });
    }

    if let Some(err) = &defaults.last_error {
        ui.label(format!("Settings error: {err}"));
    }

    patch
}

fn pill_button(label: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(label.into()).color(palette::PLATINUM))
        .fill(palette::TYRIAN_PURPLE)
}
