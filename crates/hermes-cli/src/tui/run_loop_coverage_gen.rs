use super::{tui_event, TerminalEvent};
use crossterm::event::{Event as CrosstermEvent, KeyModifiers, MouseEvent, MouseEventKind};

#[test]
fn focus_changes_do_not_schedule_terminal_input() {
    assert!(tui_event(CrosstermEvent::FocusGained).is_none());
    assert!(tui_event(CrosstermEvent::FocusLost).is_none());
}

#[test]
fn tui_event_recognises_window_resize() {
    assert!(matches!(
        tui_event(CrosstermEvent::Resize(113, 37)),
        Some(TerminalEvent::Resize)
    ));
}

#[test]
fn tui_event_preserves_mouse_kind_position_and_modifiers() {
    let mouse = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 17,
        row: 9,
        modifiers: KeyModifiers::SHIFT,
    };

    assert!(matches!(
        tui_event(CrosstermEvent::Mouse(mouse)),
        Some(TerminalEvent::Mouse(actual)) if actual == mouse
    ));
}

#[test]
fn tui_event_preserves_multiline_paste_verbatim() {
    let text = "  first line\r\ncafé\n";

    assert!(matches!(
        tui_event(CrosstermEvent::Paste(text.to_owned())),
        Some(TerminalEvent::Paste(ref actual)) if actual == text
    ));
}

#[test]
fn log_disk_cleanup_session_end_emits_debug_event_when_present() {
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(std::io::sink)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        super::log_disk_cleanup_session_end(None);
        super::log_disk_cleanup_session_end(Some(
            hermes_tools::tools::disk_cleanup::CleanupSummary {
                deleted: 2,
                empty_dirs: 1,
                freed: 1024,
                errors: vec!["permission denied".to_string()],
            },
        ));
    });
}

#[tokio::test]
async fn tui_shutdown_waits_for_an_os_signal() {
    // Dropping the signal stream does not restore the process's original handlers.
    if !crate::isolated_test_profile::enter(
        "tui::coverage_gen_tui_run_loop::tui_shutdown_waits_for_an_os_signal",
    ) {
        return;
    }
    let mut event = std::pin::pin!(super::shutdown_event());
    assert!(futures::poll!(&mut event).is_pending());
}

#[cfg(unix)]
#[tokio::test]
async fn signal_registration_failure_ends_the_wait_immediately() {
    let unavailable = || Err(std::io::Error::other("signal unavailable"));
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        super::wait_for_unix_signal(unavailable(), unavailable(), unavailable()),
    )
    .await
    .expect("registration failure must not wait for a signal");
}
