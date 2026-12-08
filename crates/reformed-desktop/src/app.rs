//! The eframe application: the screens in [`ui`], and the `--exit-after-first-frame`
//! hook used by start-up smoke tests.

use std::path::Path;
use std::sync::Arc;

use eframe::egui;

use crate::ui::UiAction;
use crate::{bridge, ui};

pub struct DesktopApp {
    state: ui::AppState,
    bridge: Option<bridge::Bridge>,
    last_confirmed_seq: u64,
    exit_after_first_frame: bool,
    reported: bool,
}

/// The window's size, title and event loop.
pub fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(ui::TITLE)
            .with_inner_size([720.0, 480.0])
            .with_min_inner_size([360.0, 240.0])
            // No icon of our own yet; an empty one keeps the toolkit's off the window.
            .with_icon(std::sync::Arc::new(egui::IconData::default())),
        // winit prefers Wayland whenever WAYLAND_DISPLAY is set, and a
        // dependency links the Wayland back end in; this app runs on X11
        // (XWayland on a Wayland desktop) until native Wayland is tested.
        #[cfg(target_os = "linux")]
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::x11::EventLoopBuilderExtX11;
            builder.with_x11();
        })),
        ..Default::default()
    }
}

impl DesktopApp {
    pub fn new(state: ui::AppState, exit_after_first_frame: bool) -> Self {
        Self {
            state,
            bridge: None,
            last_confirmed_seq: 0,
            exit_after_first_frame,
            reported: false,
        }
    }

    /// Attaches a live [`bridge::Bridge`] after UI construction, keeping unit tests and
    /// `--exit-after-first-frame` decoupled from engine startup.
    pub fn with_bridge(mut self, bridge: bridge::Bridge) -> Self {
        self.state.engine_status = Some(bridge.status());
        self.state.chat = Some(bridge.chat_snapshot());
        self.bridge = Some(bridge);
        self
    }

    /// Builds the desktop app for production or smoke-test startup. When
    /// `exit_after_first_frame` is true, no engine bridge is started.
    pub fn build(
        ctx: &egui::Context,
        fonts: Option<egui::FontDefinitions>,
        home: &Path,
        exit_after_first_frame: bool,
    ) -> Self {
        let config = (!exit_after_first_frame).then(|| crate::engine::Config::discover(home));
        Self::build_from(ctx, fonts, config, exit_after_first_frame)
    }

    /// Builds the desktop app from an optional resolved engine config.
    pub fn build_from(
        ctx: &egui::Context,
        fonts: Option<egui::FontDefinitions>,
        config: Option<Result<crate::engine::Config, String>>,
        exit_after_first_frame: bool,
    ) -> Self {
        let app = Self::new(ui::setup(ctx, fonts), exit_after_first_frame);
        let Some(config) = config else {
            return app;
        };
        let wake_ctx = ctx.clone();
        let wake = Arc::new(move || wake_ctx.request_repaint());
        app.with_bridge(bridge::Bridge::start_from(config, wake))
    }

    /// Mutable access to the UI state for deterministic integration tests.
    pub fn state_mut(&mut self) -> &mut ui::AppState {
        &mut self.state
    }

    fn sync_from_bridge(&mut self) {
        let Some(bridge) = &self.bridge else {
            return;
        };
        self.state.engine_status = Some(bridge.status());
        let snap = bridge.chat_snapshot();
        if snap.confirmed_seq > self.last_confirmed_seq {
            self.last_confirmed_seq = snap.confirmed_seq;
            if snap.confirmed_prompt.as_deref() == Some(self.state.composer.as_str()) {
                self.state.composer.clear();
            }
        }
        self.state.chat = Some(snap);
    }

    fn dispatch_actions(&mut self) {
        let actions = self.state.take_actions();
        let Some(bridge) = &self.bridge else {
            return;
        };
        for action in actions {
            match action {
                UiAction::Submit(text) => {
                    let _ = bridge.submit_prompt(&text);
                }
                UiAction::ResolveUncertainty => bridge.resolve_uncertainty(),
                UiAction::Reconnect => {
                    let _ = bridge.reconnect();
                }
                UiAction::RestartEngine => {
                    let _ = bridge.restart_engine();
                }
            }
        }
    }
}

impl eframe::App for DesktopApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.sync_from_bridge();
        ui::show(ui, &mut self.state);
        self.dispatch_actions();
        if self.exit_after_first_frame {
            // The window may draw again, or the pass be repeated, before the
            // close takes effect: ask every time, report once.
            if !std::mem::replace(&mut self.reported, true) {
                report_back_end(frame);
            }
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

fn report_back_end(frame: &eframe::Frame) {
    if let Some(render) = frame.wgpu_render_state() {
        let adapter = render.adapter.get_info();
        eprintln!("wgpu back end: {:?} ({})", adapter.backend, adapter.name);
    }
}
