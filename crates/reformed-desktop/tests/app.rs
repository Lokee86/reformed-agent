//! The eframe application with and without `--exit-after-first-frame`, driven
//! frame by frame with no window. The back-end report needs a real window and
//! is checked by the binary test in `cli.rs`.

use eframe::egui::{self, ViewportCommand};
use egui_kittest::Harness;
use reformed_desktop::app::{native_options, DesktopApp};
use reformed_desktop::ui;

fn closes_on_this_frame(harness: &Harness<'_, DesktopApp>) -> bool {
    harness.output().viewport_output[&egui::ViewportId::ROOT]
        .commands
        .iter()
        .any(|command| matches!(command, ViewportCommand::Close))
}

fn harness(exit_after_first_frame: bool) -> Harness<'static, DesktopApp> {
    Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            DesktopApp::new(ui::setup(&cc.egui_ctx, None), exit_after_first_frame)
        })
}

#[test]
fn the_window_stays_open_by_default() {
    let mut harness = harness(false);
    for _ in 0..3 {
        harness.step();
        assert!(!closes_on_this_frame(&harness));
    }
}

#[test]
fn the_window_asks_to_close_on_the_first_frame_when_told_to() {
    let mut harness = harness(true);
    for _ in 0..3 {
        harness.step();
        assert!(closes_on_this_frame(&harness));
    }
}

#[test]
fn the_window_is_titled_and_sized_and_linux_forces_x11() {
    let options = native_options();
    assert_eq!(options.viewport.title.as_deref(), Some(ui::TITLE));
    assert_eq!(options.viewport.inner_size, Some(egui::vec2(720.0, 480.0)));
    assert_eq!(
        options.event_loop_builder.is_some(),
        cfg!(target_os = "linux")
    );
}
