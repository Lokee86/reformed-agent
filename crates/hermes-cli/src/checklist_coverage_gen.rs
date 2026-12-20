use super::*;

// The embedded picker flag is shared by all tests in this process.
static PICKER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn embedded_picker_guard_toggles_active_flag() {
    let _lock = PICKER_TEST_LOCK.lock().expect("picker test lock");
    assert!(!embedded_picker_active());
    assert!(tui_event_reader().is_some());
    {
        let _guard = EmbeddedPickerGuard::enter();
        assert!(embedded_picker_active());
        assert!(tui_event_reader().is_none());
    }
    assert!(!embedded_picker_active());
    assert!(tui_event_reader().is_some());
}

#[test]
fn embedded_picker_waits_for_a_tui_read_in_progress() {
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::{Duration, Instant};

    let _lock = PICKER_TEST_LOCK.lock().expect("picker test lock");
    std::thread::scope(|scope| {
        let reader = tui_event_reader().expect("TUI owns the terminal input");
        let (sent, received) = channel();
        scope.spawn(move || {
            let _ = sent.send(tui_event_reader().is_none());
        });
        assert_eq!(received.recv_timeout(Duration::from_secs(5)), Ok(true));

        let (entered, picker) = channel();
        scope.spawn(move || {
            let _guard = EmbeddedPickerGuard::enter();
            entered.send(()).unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !embedded_picker_active() {
            assert!(
                Instant::now() < deadline,
                "picker did not request terminal input"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            picker.recv_timeout(Duration::from_millis(20)),
            Err(RecvTimeoutError::Timeout),
        );
        drop(reader);
        picker.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    assert!(tui_event_reader().is_some());
}

#[test]
fn embedded_picker_guard_drop_resets_flag() {
    let _lock = PICKER_TEST_LOCK.lock().expect("picker test lock");
    let guard = EmbeddedPickerGuard::enter();
    assert!(embedded_picker_active());
    drop(guard);
    assert!(!embedded_picker_active());
}

#[test]
fn curses_select_embedded_empty_items_returns_unconfirmed() {
    let _lock = PICKER_TEST_LOCK.lock().expect("picker test lock");
    let result = curses_select_embedded("Pick", &[], 5);
    assert_eq!(result.index, 0);
    assert!(!result.confirmed);
    assert!(!embedded_picker_active());
}

#[test]
fn truncate_for_terminal_zero_width_is_empty() {
    assert_eq!(truncate_for_terminal("hello", 0), "");
}

#[test]
fn truncate_for_terminal_limits_chars() {
    assert_eq!(truncate_for_terminal("hello world", 5), "hello");
    assert_eq!(truncate_for_terminal("abc", 10), "abc");
    assert_eq!(truncate_for_terminal("✦✓❯xyz", 3), "✦✓❯");
    assert_eq!(truncate_for_terminal("", 4), "");
}

#[test]
fn sanitize_display_text_replaces_control_chars_and_collapses_spaces() {
    let raw = "  a\u{0007}b \u{001b}  c\n\n d  ";
    assert_eq!(sanitize_display_text(raw), "a b c d");
    assert_eq!(sanitize_display_text("\n\t\r"), "");
}

#[test]
fn select_result_and_checklist_result_are_cloneable() {
    let sel = SelectResult {
        index: 3,
        confirmed: true,
    };
    let copied = sel;
    assert_eq!(copied.index, 3);
    assert!(copied.confirmed);

    let mut set = HashSet::new();
    set.insert(1usize);
    let res = ChecklistResult {
        selected: set,
        confirmed: false,
    };
    let cloned = res.clone();
    assert!(cloned.selected.contains(&1));
    assert!(!cloned.confirmed);
    assert!(format!("{:?}", cloned).contains("ChecklistResult"));
}

#[test]
fn adjust_scroll_and_key_steppers_cover_all_branches() {
    let mut offset = 3;
    adjust_scroll(1, &mut offset, 4);
    assert_eq!(offset, 1);
    adjust_scroll(6, &mut offset, 4);
    assert_eq!(offset, 3);

    let initial = HashSet::from([0]);
    let mut chosen = initial.clone();
    let mut cursor = 1;
    assert!(step_checklist_key(None, 3, &mut cursor, &mut chosen, &initial).is_none());
    assert!(step_checklist_key(
        Some(KeyCode::Char('x')),
        3,
        &mut cursor,
        &mut chosen,
        &initial
    )
    .is_none());
    assert!(step_checklist_key(Some(KeyCode::Up), 3, &mut cursor, &mut chosen, &initial).is_none());
    assert_eq!(cursor, 0);
    assert!(step_checklist_key(Some(KeyCode::Up), 3, &mut cursor, &mut chosen, &initial).is_none());
    assert_eq!(cursor, 2);
    assert!(
        step_checklist_key(Some(KeyCode::Down), 3, &mut cursor, &mut chosen, &initial).is_none()
    );
    assert_eq!(cursor, 0);
    assert!(step_checklist_key(
        Some(KeyCode::Char(' ')),
        3,
        &mut cursor,
        &mut chosen,
        &initial
    )
    .is_none());
    assert!(chosen.is_empty());
    assert!(step_checklist_key(
        Some(KeyCode::Char(' ')),
        3,
        &mut cursor,
        &mut chosen,
        &initial
    )
    .is_none());
    assert!(chosen.contains(&0));
    assert!(
        step_checklist_key(Some(KeyCode::Enter), 3, &mut cursor, &mut chosen, &initial)
            .unwrap()
            .confirmed
    );
    assert!(
        !step_checklist_key(Some(KeyCode::Esc), 3, &mut cursor, &mut chosen, &initial)
            .unwrap()
            .confirmed
    );

    let mut sel_cursor = 1;
    assert!(step_select_key(None, 3, &mut sel_cursor, 0).is_none());
    assert!(step_select_key(Some(KeyCode::Char('x')), 3, &mut sel_cursor, 0).is_none());
    assert!(step_select_key(Some(KeyCode::Up), 3, &mut sel_cursor, 0).is_none());
    assert_eq!(sel_cursor, 0);
    assert!(step_select_key(Some(KeyCode::Up), 3, &mut sel_cursor, 0).is_none());
    assert_eq!(sel_cursor, 2);
    assert!(step_select_key(Some(KeyCode::Down), 3, &mut sel_cursor, 0).is_none());
    assert!(
        step_select_key(Some(KeyCode::Enter), 3, &mut sel_cursor, 0)
            .unwrap()
            .confirmed
    );
    assert!(
        !step_select_key(Some(KeyCode::Esc), 3, &mut sel_cursor, 0)
            .unwrap()
            .confirmed
    );
}

#[test]
fn poisoned_terminal_input_recovers_in_tui_event_reader() {
    let _lock = PICKER_TEST_LOCK.lock().expect("picker test lock");
    let _ = std::thread::spawn(|| {
        let _guard = TERMINAL_INPUT.lock();
        panic!("poison terminal input mutex");
    })
    .join();
    assert!(tui_event_reader().is_some());
}

#[test]
fn numbered_fallbacks_handle_empty_status_and_invalid_utf8_stdin() {
    if !crate::isolated_test_profile::enter_with_input(
        "checklist::coverage_gen_checklist::numbered_fallbacks_handle_empty_status_and_invalid_utf8_stdin",
        b"\xff\n\xff\n\xff\n",
    ) {
        return;
    }
    let items = ["Alpha".to_string(), "Beta".to_string()];
    let empty_status = |_: &HashSet<usize>| String::new();
    let cl = curses_checklist("Pick", &items, &HashSet::from([0]), Some(&empty_status));
    assert!(!cl.confirmed);
    assert_eq!(cl.selected, HashSet::from([0]));

    let cl_none = curses_checklist("Pick", &items, &HashSet::from([0]), None);
    assert!(!cl_none.confirmed);
    assert_eq!(cl_none.selected, HashSet::from([0]));

    let sel = curses_select("Pick", &items, 1);
    assert!(!sel.confirmed);
    assert_eq!(sel.index, 1);
}
