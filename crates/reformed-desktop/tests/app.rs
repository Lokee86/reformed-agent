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

#[test]
fn build_skips_bridge_for_first_frame_smoke_and_renders_status_strip_otherwise() {
    use egui_kittest::kittest::Queryable;

    let home = tempfile::tempdir().unwrap();
    let home_smoke = home.path().to_owned();
    let mut smoke = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| DesktopApp::build(&cc.egui_ctx, None, &home_smoke, true));
    smoke.step();
    assert!(closes_on_this_frame(&smoke));

    let home_live = home.path().to_owned();
    let mut live = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| DesktopApp::build(&cc.egui_ctx, None, &home_live, false));
    live.step();
    assert!(!closes_on_this_frame(&live));

    // Verify build_from with a live config deterministically invokes the repaint wake callback
    // and renders the Engine: Stopped status strip once the missing binary fails.
    let mut cfg = reformed_desktop::engine::Config::new(
        std::path::PathBuf::from("/nonexistent/reformed-bin"),
        home.path().to_owned(),
    );
    cfg.ready_deadline = std::time::Duration::from_secs(2);
    let cfg = std::cell::RefCell::new(Some(Ok(cfg)));
    let mut active = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            DesktopApp::build_from(&cc.egui_ctx, None, cfg.borrow_mut().take(), false)
        });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        active.step();
        if active.query_by_label_contains("Engine: Stopped").is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Engine: Stopped status strip never rendered"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!closes_on_this_frame(&active));
}
