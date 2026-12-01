#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env_lock;
    use clap::Parser;
    use hermes_core::Message;
    use std::path::Path;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn tui_events_skip_key_releases() {
        let key = |kind| {
            CrosstermEvent::Key(KeyEvent::new_with_kind(
                crossterm::event::KeyCode::Up,
                crossterm::event::KeyModifiers::NONE,
                kind,
            ))
        };
        assert!(matches!(
            tui_event(key(KeyEventKind::Press)),
            Some(TerminalEvent::Key(_))
        ));
        assert!(tui_event(key(KeyEventKind::Release)).is_none());
    }

    fn env_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
        test_env_lock::lock()
    }

    struct ReasoningFullGuard;

    impl ReasoningFullGuard {
        fn set(enabled: bool) -> Self {
            crate::commands::set_reasoning_full(enabled);
            Self
        }
    }

    impl Drop for ReasoningFullGuard {
        fn drop(&mut self) {
            crate::commands::set_reasoning_full(false);
        }
    }

    fn build_test_app(home: &Path) -> App {
        let config_dir = home.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        let cli = crate::cli::Cli::try_parse_from(vec![
            "hermes".to_string(),
            "-C".to_string(),
            config_dir.display().to_string(),
            "--ignore-user-config".to_string(),
            "--ignore-rules".to_string(),
        ])
        .expect("parse cli");
        tokio::runtime::Runtime::new()
            .expect("tokio runtime")
            .block_on(App::new(cli))
            .expect("build app")
    }

    #[test]
    fn test_input_mode_display() {
        assert_eq!(InputMode::Normal.to_string(), "NORMAL");
        assert_eq!(InputMode::Insert.to_string(), "INSERT");
        assert_eq!(InputMode::Command.to_string(), "COMMAND");
    }

    #[test]
    fn normal_mode_keys_scroll_history_and_control_input() {
        use crossterm::event::{KeyCode, KeyModifiers};

        if !crate::isolated_test_profile::enter(
            "tui::tests::normal_mode_keys_scroll_history_and_control_input",
        ) {
            return;
        }
        let mut app = build_test_app(&hermes_config::hermes_home());
        let mut state = TuiState {
            mode: InputMode::Normal,
            ..TuiState::default()
        };
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        for (code, offset, follow) in [
            (KeyCode::PageUp, 8, false),
            (KeyCode::PageUp, 16, false),
            (KeyCode::PageDown, 8, false),
            (KeyCode::PageDown, 0, true),
            (KeyCode::Home, usize::MAX, false),
            (KeyCode::End, 0, true),
            (KeyCode::F(2), 0, true),
        ] {
            assert!(!state.handle_key(key(code), &mut app), "{code:?}");
            assert_eq!(state.scroll_offset, offset, "{code:?}");
            assert_eq!(state.auto_follow_transcript, follow, "{code:?}");
            assert_eq!(state.mode, InputMode::Normal, "{code:?}");
        }

        assert!(!state.handle_key(key(KeyCode::Char('i')), &mut app));
        assert_eq!(state.mode, InputMode::Insert);
        state.input = "draft".into();
        state.cursor_position = state.input.len();
        for (code, modifiers, offset) in [
            (KeyCode::Up, KeyModifiers::CONTROL, 1),
            (KeyCode::Up, KeyModifiers::ALT, 2),
            (KeyCode::Down, KeyModifiers::CONTROL, 1),
            (KeyCode::Down, KeyModifiers::SHIFT, 0),
            (KeyCode::Home, KeyModifiers::NONE, usize::MAX),
            (KeyCode::End, KeyModifiers::CONTROL, 0),
            (KeyCode::Up, KeyModifiers::SHIFT, 1),
        ] {
            assert!(!state.handle_key(KeyEvent::new(code, modifiers), &mut app));
            assert_eq!(state.scroll_offset, offset, "{code:?} {modifiers:?}");
            assert_eq!(state.auto_follow_transcript, offset == 0);
        }

        app.messages = vec![
            Message::user("earlier prompt"),
            Message::user("  current prompt  "),
            Message::assistant("reply"),
        ];
        state.refresh_sticky_prompt(&app);
        assert_eq!(state.sticky_prompt, "current prompt");
        state.transcript_cache.lines.push(Line::raw("cached line"));
        let refresh = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(!state.handle_key(refresh, &mut app));
        assert!(state.auto_follow_transcript);
        assert_eq!(state.scroll_offset, 0);
        assert!(state.transcript_cache.lines.is_empty());
        state.refresh_sticky_prompt(&app);
        assert!(state.sticky_prompt.is_empty());
        assert_eq!(state.mode, InputMode::Insert);
        assert_eq!(state.input, "draft");
        assert_eq!(state.cursor_position, "draft".len());

        state.mode = InputMode::Normal;
        assert!(!state.handle_key(key(KeyCode::Char(':')), &mut app));
        assert_eq!(state.mode, InputMode::Command);
        assert!(state.input.is_empty());
        assert_eq!(state.cursor_position, 0);
        assert!(!state.handle_key(key(KeyCode::Esc), &mut app));
        assert_eq!(state.mode, InputMode::Insert);

        state.mode = InputMode::Normal;
        assert!(state.handle_key(key(KeyCode::Char('q')), &mut app));
        assert!(state.handle_key(key(KeyCode::Esc), &mut app));
    }

    #[test]
    fn test_tui_state_default() {
        let state = TuiState::default();
        assert_eq!(state.mode, InputMode::Insert);
        assert!(state.input.is_empty());
        assert_eq!(state.cursor_position, 0);
        assert!(state.completions.is_empty());
        assert!(!state.processing);
        assert_eq!(state.active_subagents_running, 0);
        assert!(state.selection_anchor.is_none());
        assert!(!state.history_search_active);
    }

    #[test]
    fn keyboard_picker_pages_filters_and_returns_actions() {
        use crossterm::event::{KeyCode, KeyModifiers};

        let mut state = TuiState::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(matches!(
            state.handle_modal_key(key(KeyCode::Up)),
            ModalAction::None
        ));
        let items = (1..=12)
            .map(|index| PickerItem {
                label: format!("Provider {index}"),
                detail: String::new(),
                value: index.to_string(),
            })
            .collect();
        let mut modal = PickerModal::new(PickerKind::ModelProvider, "Fixture provider", items);
        modal.page_size = 3;
        state.open_modal(modal);

        for (code, selected) in [
            (KeyCode::End, 11),
            (KeyCode::Down, 0),
            (KeyCode::Up, 11),
            (KeyCode::PageDown, 2),
            (KeyCode::PageUp, 11),
            (KeyCode::Home, 0),
        ] {
            assert!(matches!(
                state.handle_modal_key(key(code)),
                ModalAction::None
            ));
            assert_eq!(state.modal.as_ref().unwrap().selected_filtered, selected);
        }
        assert!(matches!(
            state.handle_modal_key(key(KeyCode::Char('0'))),
            ModalAction::Confirm
        ));
        assert_eq!(
            state.modal.as_ref().unwrap().selected_item().unwrap().value,
            "10"
        );
        assert!(matches!(
            state.handle_modal_key(key(KeyCode::Char('d'))),
            ModalAction::DisconnectProvider
        ));

        for character in "provider 12".chars().filter(|c| *c != ' ') {
            assert!(matches!(
                state.handle_modal_key(key(KeyCode::Char(character))),
                ModalAction::None
            ));
        }
        let filtered = state.modal.as_ref().unwrap();
        assert_eq!(filtered.query, "provider12");
        assert_eq!(filtered.filtered_indices.len(), 1);
        assert_eq!(filtered.selected_item().unwrap().value, "12");
        assert!(matches!(
            state.handle_modal_key(key(KeyCode::Backspace)),
            ModalAction::None
        ));
        assert!(state.modal.as_ref().unwrap().filtered_indices.len() > 1);

        for code in [KeyCode::Char('z'), KeyCode::End] {
            assert!(matches!(
                state.handle_modal_key(key(code)),
                ModalAction::None
            ));
            assert!(state.modal.as_ref().unwrap().selected_item().is_none());
        }

        let clear = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(matches!(state.handle_modal_key(clear), ModalAction::None));
        let reset = state.modal.as_ref().unwrap();
        assert_eq!(reset.filtered_indices.len(), 12);
        assert!(reset.query.is_empty());
        assert!(matches!(
            state.handle_modal_key(key(KeyCode::Esc)),
            ModalAction::Close
        ));
    }

    #[test]
    fn test_reformation_skin_renders_black_canvas() {
        use ratatui::backend::TestBackend;

        let _guard = env_test_lock();
        let temp = tempfile::tempdir().expect("tempdir");
        let app = build_test_app(temp.path());
        let theme = crate::skin_engine::resolve_theme("unrecognised");
        assert_eq!(crate::skin_engine::resolve_theme("reformation"), theme);

        for (width, height) in [(24, 8), (96, 24)] {
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height))
                .expect("create terminal");
            let mut state = TuiState::default();
            terminal
                .draw(|frame| render(frame, &app, &mut state, &theme))
                .expect("draw TUI");
            let cells = terminal.backend().buffer().content();
            assert!(cells.iter().all(|cell| cell.bg == Color::Rgb(0, 0, 0)));
            let header: String = cells[..width as usize].iter().map(|cell| cell.symbol()).collect();
            assert!(header.contains("Reformed Agent"), "header: {header}");
        }
    }

    fn rendered_frame(
        width: u16,
        height: u16,
        draw: impl FnOnce(&mut Frame<'_>, &crate::theme::RatatuiColors),
    ) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        let colors = Theme::default_theme().colors.to_ratatui_colors();
        terminal
            .draw(|frame| draw(frame, &colors))
            .expect("draw test frame");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn completions_popup_stays_inside_history_at_the_right_edge() {
        let width = 80;
        let messages = Rect::new(10, 0, 60, 17);
        let input = Rect::new(66, 17, 4, 3);
        let rendered = rendered_frame(width, 20, |frame, colors| {
            render_completions_popup(
                frame,
                &["/fixture-status".to_string()],
                Some(0),
                messages,
                input,
                colors,
            );
        });
        assert!(rendered.contains("Slash Commands"));
        assert!(rendered.contains("/fixture-status"));
        let cells: Vec<_> = rendered.chars().collect();
        for row in cells.chunks_exact(usize::from(width)) {
            assert!(row[..usize::from(messages.x)].iter().all(|&c| c == ' '));
            assert!(row[usize::from(messages.right())..]
                .iter()
                .all(|&c| c == ' '));
        }
    }

    #[test]
    fn input_box_renders_editing_modes_and_history_search() {
        let area = Rect::new(0, 0, 84, 5);
        let mut state = TuiState {
            mode: InputMode::Insert,
            ..TuiState::default()
        };
        let mut cursor = None;
        let empty = rendered_frame(area.width, area.height, |frame, colors| {
            cursor = render_input(frame, &state, area, colors);
        });
        assert!(empty.contains("INSERT"));
        assert!(empty.contains("Type a message"));
        assert_eq!(cursor, Some(Position { x: 1, y: 1 }));

        state.mode = InputMode::Command;
        state.input = "/help\ncafé".into();
        state.cursor_position = state.input.len();
        state.history_search_active = true;
        state.history_search_query = "café".into();
        let searching = rendered_frame(area.width, area.height, |frame, colors| {
            cursor = render_input(frame, &state, area, colors);
        });
        assert!(searching.contains("COMMAND"));
        assert!(searching.contains("L2"));
        assert!(searching.contains("/help"));
        assert!(searching.contains("reverse-i-search: `café`"));
        assert_eq!(cursor, Some(Position { x: 5, y: 2 }));

        state.mode = InputMode::Normal;
        let normal = rendered_frame(area.width, area.height, |frame, colors| {
            cursor = render_input(frame, &state, area, colors);
        });
        assert!(normal.contains("NORMAL"));
        assert_eq!(cursor, None);
    }

    #[test]
    fn status_bar_renders_active_jobs_and_docks_the_pet() {
        if !crate::isolated_test_profile::enter(
            "tui::tests::status_bar_renders_active_jobs_and_docks_the_pet",
        ) {
            return;
        }
        let mut app = build_test_app(&hermes_config::hermes_home());
        app.set_mouse_enabled(false);
        app.pet_settings = crate::app::PetSettings {
            enabled: true,
            species: "bytecat".into(),
            mood: "hyped".into(),
            dock: crate::app::PetDock::Left,
            ..crate::app::PetSettings::default()
        };
        let mut state = TuiState {
            processing: true,
            show_timestamps: true,
            activity_lane_mode: ActivityLaneMode::Cockpit,
            background_jobs_running: 2,
            active_subagents_running: 3,
            scroll_offset: 4,
            sticky_prompt: "Keep the summary short".into(),
            status_message: "Warning: fixture busy".into(),
            ..TuiState::default()
        };
        let status = |app: &App, state: &TuiState| {
            let area = Rect::new(0, 0, 240, 1);
            rendered_frame(area.width, area.height, |frame, colors| {
                render_status(frame, app, state, area, colors);
            })
        };
        let active = status(&app, &state);
        assert!(active.starts_with("=^x^= |"));
        for text in [
            "PROCESSING",
            "ts:on",
            "(cockpit)",
            "bg:2",
            "⛓:3",
            "mouse:off",
            "Keep the summary short",
            "Warning: fixture busy (history +4)",
        ] {
            assert!(active.contains(text), "missing {text:?} from {active}");
        }

        state.processing = false;
        app.pet_settings.dock = crate::app::PetDock::Right;
        let idle = status(&app, &state);
        assert!(idle.starts_with("✓"));
        assert!(idle.trim_end().ends_with("| =^o^=!"));
    }

    fn rendered_activity_lane(state: &TuiState, area: Rect) -> String {
        rendered_frame(80, 16, |frame, colors| {
            render_live_details(frame, "fixture-model", state, area, colors);
        })
    }

    #[test]
    fn activity_lane_shows_processing_fallback_usage_and_recent_events() {
        let _guard = env_test_lock();
        let _reasoning = ReasoningFullGuard::set(false);
        let area = Rect::new(0, 0, 80, 16);
        let mut state = TuiState {
            processing: true,
            processing_degraded: true,
            degraded_notes: vec!["using alternate provider".into()],
            processing_phase: "route".into(),
            processing_phase_progress: 35,
            stream_chunk_count: 3,
            stream_char_count: 25,
            last_usage: Some((10, 5, 15)),
            recent_activity: (0..20).map(|n| format!("activity-{n:02}")).collect(),
            ..TuiState::default()
        };
        let waiting = rendered_activity_lane(&state, area);
        for text in [
            "Activity Lane",
            "chunks:3 chars:25 phase:35% route",
            "fallback active: using alternate provider",
            "tools: awaiting tool events",
            "usage: in=10 out=5 total=15",
            "activity-19",
        ] {
            assert!(waiting.contains(text), "missing {text:?} from {waiting}");
        }
        assert!(!waiting.contains("activity-00"));
        state.live_thinking = format!(
            "Beginning of preview {} full-thinking-marker",
            "x ".repeat(75)
        );
        let preview = rendered_activity_lane(&state, area);
        assert!(preview.contains("Beginning of preview"));
        assert!(!preview.contains("full-thinking-marker"));

        state.active_tools = vec!["file_read".into(), "search".into()];
        state.processing_phase_label = "routing fixture".into();
        crate::commands::set_reasoning_full(true);
        let active = rendered_activity_lane(&state, area);
        assert!(active.contains("tools: file_read, search"));
        assert!(active.contains("phase:35% routing fixture"));
        assert!(active.contains("full-thinking-marker"));
    }

    #[test]
    fn activity_lane_cockpit_shows_model_status_and_usage() {
        let area = Rect::new(0, 0, 80, 16);
        let mut state = TuiState {
            activity_lane_mode: ActivityLaneMode::Cockpit,
            ..TuiState::default()
        };
        let idle = rendered_activity_lane(&state, area);
        for text in [
            "Ops Cockpit",
            "mode: idle",
            "model: fixture-model",
            "policy:",
            "Ctrl+O live lane",
        ] {
            assert!(idle.contains(text), "missing {text:?} from {idle}");
        }

        state.processing = true;
        state.last_usage = Some((7, 2, 9));
        let active = rendered_activity_lane(&state, area);
        assert!(active.contains("mode: processing"));
        assert!(active.contains("usage: in=7 out=2 total=9"));

        let empty = TuiState::default();
        assert!(rendered_activity_lane(&empty, area).contains("waiting for activity"));
        let collapsed = rendered_activity_lane(&empty, Rect::new(0, 0, 0, 16));
        assert!(collapsed.trim().is_empty());
    }

    #[test]
    fn picker_renders_search_results_and_multi_selection() {
        let mut modal = PickerModal::new(
            PickerKind::ModelProvider,
            "Select fixture provider",
            vec![
                PickerItem {
                    label: "Fixture One".into(),
                    detail: "Local model".into(),
                    value: "one".into(),
                },
                PickerItem {
                    label: "Fixture Two".into(),
                    detail: String::new(),
                    value: "two".into(),
                },
            ],
        );
        let render = |modal: &PickerModal| {
            rendered_frame(92, 20, |frame, colors| {
                render_picker_modal(frame, modal, colors);
            })
        };
        let initial = render(&modal);
        for text in [
            "Select fixture provider",
            "Fixture One",
            "Local model",
            "Fixture Two",
            "Search: (type to filter)",
            "d disconnect",
        ] {
            assert!(initial.contains(text), "missing {text:?}: {initial}");
        }

        modal.allow_multi = true;
        modal.toggle_selected();
        modal.move_selection(1);
        let multi = render(&modal);
        assert!(multi.contains("■ Fixture One"));
        assert!(multi.contains("□ Fixture Two"));
        assert!(multi.contains("Space toggle"));

        modal.query = "missing fixture".into();
        modal.refresh_filter();
        let empty = render(&modal);
        assert!(empty.contains("No matches for current search query."));
        assert!(empty.contains("Search: missing fixture"));
        assert!(!empty.contains("Fixture Two"));
    }

    #[test]
    fn picker_renders_question_prompt_and_respects_small_terminal() {
        let mut modal = PickerModal::new(
            PickerKind::InteractiveQuestion {
                prompt: "Which fixture is ready?".into(),
            },
            "Fixture question",
            vec![PickerItem {
                label: "First fixture".into(),
                detail: String::new(),
                value: "first".into(),
            }],
        );
        let text = rendered_frame(80, 16, |frame, colors| {
            render_picker_modal(frame, &modal, colors);
        });
        assert!(text.contains("Question: Which fixture is ready?"));
        assert!(text.contains("Enter insert answer"));
        assert!(text.contains("First fixture"));

        modal.kind = PickerKind::Skin;
        let text = rendered_frame(80, 16, |frame, colors| {
            render_picker_modal(frame, &modal, colors);
        });
        assert!(text.contains("quick-pick"));
        let narrow = rendered_frame(16, 7, |frame, colors| {
            render_picker_modal(frame, &modal, colors);
        });
        assert!(narrow.trim().is_empty());
    }

    #[test]
    fn completions_popup_scrolls_to_the_current_match() {
        let commands = (0..12)
            .map(|n| format!("/fixture-{n:02}"))
            .collect::<Vec<_>>();
        let render = |commands: &[String], selected| {
            rendered_frame(92, 23, |frame, colors| {
                render_completions_popup(
                    frame,
                    commands,
                    selected,
                    Rect::new(0, 0, 92, 20),
                    Rect::new(0, 19, 92, 3),
                    colors,
                );
            })
        };
        assert!(render(&[], None).trim().is_empty());
        let single = render(&["/help".into()], Some(0));
        assert!(single.contains("Slash Commands"));
        assert!(single.contains("/help"));

        let scrolled = render(&commands, Some(11));
        assert!(scrolled.contains("Slash Commands (12/12)"));
        assert!(scrolled.contains("/fixture-02"));
        assert!(scrolled.contains("/fixture-11"));
        assert!(!scrolled.contains("/fixture-00"));
    }

    #[test]
    fn test_spinner_char() {
        let mut state = TuiState::default();
        let c1 = state.spinner_char();
        state.tick_spinner();
        let c2 = state.spinner_char();
        assert_ne!(c1, c2);
    }

    #[test]
    fn test_tool_output_section() {
        let section = ToolOutputSection::new(
            "test_tool".to_string(),
            "line1\nline2\nline3\nline4\nline5".to_string(),
        );
        assert!(!section.is_expanded);
        let display = section.display_text();
        assert!(display.contains("line1"));
        assert!(display.contains("more lines"));
    }

    #[test]
    fn test_tui_state_completions_update() {
        let mut state = TuiState {
            input: "/mod".to_string(),
            ..Default::default()
        };
        state.update_completions();
        assert!(state.completions.contains(&"/model".to_string()));
    }

    #[test]
    fn test_completion_popup_hidden_when_slash_deleted() {
        let mut state = TuiState {
            input: "/model".to_string(),
            ..Default::default()
        };
        state.update_completions();
        assert!(should_render_completions_popup(&state));

        state.input.clear();
        state.refresh_completions();
        assert!(!should_render_completions_popup(&state));
        assert!(state.completions.is_empty());
    }

    #[test]
    fn test_completion_popup_hidden_when_modal_or_processing_active() {
        let mut state = TuiState {
            input: "/model".to_string(),
            ..Default::default()
        };
        state.update_completions();
        assert!(should_render_completions_popup(&state));

        state.processing = true;
        assert!(!should_render_completions_popup(&state));
        state.processing = false;

        state.modal = Some(PickerModal::new(
            PickerKind::Personality,
            "personality",
            vec![PickerItem {
                label: "default".to_string(),
                detail: String::new(),
                value: "default".to_string(),
            }],
        ));
        assert!(!should_render_completions_popup(&state));
    }

    #[test]
    fn test_submit_shortcut_accepts_raw_cr_lf_fallbacks() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let raw_cr = KeyEvent::new(KeyCode::Char('\r'), KeyModifiers::empty());
        let raw_lf = KeyEvent::new(KeyCode::Char('\n'), KeyModifiers::empty());

        assert!(is_submit_shortcut(&raw_cr, "/quit"));
        assert!(is_submit_shortcut(&raw_lf, "/quit"));
    }

    #[test]
    fn test_ctrl_c_accepts_raw_etx_fallback() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let raw_etx = KeyEvent::new(KeyCode::Char('\u{3}'), KeyModifiers::empty());
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        assert!(is_ctrl_c(&raw_etx));
        assert!(is_ctrl_c(&ctrl_c));
    }

    #[test]
    fn test_managed_route_when_quorum_armed() {
        let messages: Vec<Message> = Vec::new();
        assert!(should_route_prompt_via_managed_agent(true, &messages));
    }

    #[test]
    fn test_managed_route_when_quorum_hint_present() {
        let messages = vec![Message::system(
            "[QUORUM_MODE] Quorum reasoning is enabled for multi-voter fanout",
        )];
        assert!(should_route_prompt_via_managed_agent(false, &messages));
    }

    #[test]
    fn test_background_route_without_quorum_state() {
        let messages = vec![Message::system("normal system message")];
        assert!(!should_route_prompt_via_managed_agent(false, &messages));
    }

    #[test]
    fn test_background_completion_events_clear_task_handle() {
        let event = Event::AgentRunComplete {
            result: Err("stopped".to_string()),
            elapsed_secs: 1.0,
        };
        assert!(stream_event_completes_background_task(&event));
    }

    #[test]
    fn test_open_skin_modal_populates_builtin_skin_items() {
        let mut state = TuiState::default();
        open_skin_modal(&mut state);
        let modal = state.modal.as_ref().expect("skin modal");
        assert!(matches!(modal.kind, PickerKind::Skin));
        assert!(modal.items.iter().any(|item| item.value == "ultra-neon"));
        assert!(modal.items.iter().any(|item| item.value == "neon-glow"));
        assert!(modal
            .items
            .iter()
            .any(|item| item.value == "hyper-ultra-hyper-saturated"));
    }

    #[test]
    fn test_event_debug() {
        let event = Event::Message("hello".to_string());
        let debug_str = format!("{:?}", event);
        assert!(debug_str.contains("hello"));
    }

    #[test]
    fn test_activity_ring_buffer_caps_size() {
        let mut state = TuiState::default();
        for i in 0..30 {
            state.push_activity(format!("event-{i}"));
        }
        assert_eq!(state.recent_activity.len(), 16);
        assert!(state
            .recent_activity
            .first()
            .is_some_and(|line| line.ends_with("event-14")));
        assert!(state
            .recent_activity
            .last()
            .is_some_and(|line| line.ends_with("event-29")));
    }

    #[test]
    fn test_fit_status_line_pads_and_respects_display_width() {
        let fitted = fit_status_line("ok", 6);
        assert_eq!(UnicodeWidthStr::width(fitted.as_str()), 6);
        assert!(fitted.starts_with("ok"));

        let wide = fit_status_line("界abc", 4);
        assert_eq!(UnicodeWidthStr::width(wide.as_str()), 4);
        assert!(wide.starts_with('界'));
    }

    #[test]
    fn test_append_live_thinking_is_capped() {
        let _guard = env_test_lock();
        let _reasoning_guard = ReasoningFullGuard::set(false);
        let mut state = TuiState::default();
        let long = "x".repeat(400);
        state.append_live_thinking(&long);
        assert!(state.live_thinking.chars().count() <= 260);
        assert!(state.live_thinking.starts_with('…'));
    }

    #[test]
    fn test_append_live_thinking_keeps_full_when_reasoning_full_enabled() {
        let _guard = env_test_lock();
        let _reasoning_guard = ReasoningFullGuard::set(true);
        let mut state = TuiState::default();
        let long = "x".repeat(400);
        state.append_live_thinking(&long);
        assert_eq!(state.live_thinking, long);
    }

    #[test]
    fn test_processing_cycle_tracks_and_resets_stats() {
        // begin_processing_cycle yields the process-wide credits notice.
        let _guard = env_test_lock();
        let mut state = TuiState::default();
        state.begin_processing_cycle("nous:test-model");
        assert!(state.processing);
        assert_eq!(state.stream_chunk_count, 0);
        assert_eq!(state.stream_char_count, 0);
        assert!(state.processing_started_at.is_some());
        assert!(state
            .recent_activity
            .last()
            .is_some_and(|line| line.contains("dispatching request")));

        state.stream_chunk_count = 7;
        state.stream_char_count = 1234;
        state.finish_processing_cycle("✔ completed in");

        assert!(!state.processing);
        assert_eq!(state.stream_chunk_count, 0);
        assert_eq!(state.stream_char_count, 0);
        assert!(state.processing_started_at.is_none());
        assert!(state
            .recent_activity
            .last()
            .is_some_and(|line| line.contains("✔ completed in")));
    }

    #[test]
    fn test_processing_cycle_yields_flash_credit_notice() {
        // The credits state is process-wide: the usage command tests clear it and
        // every begin_processing_cycle test yields its notice, all under this lock.
        let _guard = env_test_lock();
        hermes_core::credits::clear_last_nous_credits_state();
        hermes_core::credits::capture_nous_credits_from_pairs([
            ("x-nous-credits-version", "1"),
            ("x-nous-credits-remaining-micros", "12000000"),
            ("x-nous-credits-remaining-usd", "12.00"),
            ("x-nous-credits-subscription-micros", "5000000"),
            ("x-nous-credits-subscription-usd", "5.00"),
            ("x-nous-credits-subscription-limit-micros", "10000000"),
            ("x-nous-credits-subscription-limit-usd", "10.00"),
            ("x-nous-credits-rollover-micros", "0"),
            ("x-nous-credits-purchased-micros", "7000000"),
            ("x-nous-credits-purchased-usd", "7.00"),
            ("x-nous-credits-denominator-kind", "subscription_cap"),
            ("x-nous-credits-paid-access", "true"),
            ("x-nous-credits-as-of-ms", "1710000000000"),
        ])
        .expect("credits captured");
        assert_eq!(
            hermes_core::credits::last_nous_credits_notice_line().as_deref(),
            Some("credits: 50% used - run /usage")
        );

        let mut state = TuiState::default();
        state.begin_processing_cycle("nous:test-model");

        assert_eq!(hermes_core::credits::last_nous_credits_notice_line(), None);
        hermes_core::credits::clear_last_nous_credits_state();
    }

    #[test]
    fn test_progress_pulse_emits_activity_row() {
        // begin_processing_cycle yields the process-wide credits notice.
        let _guard = env_test_lock();
        let mut state = TuiState::default();
        state.begin_processing_cycle("nous:test-model");
        state.processing_started_at = Some(Instant::now() - Duration::from_secs(2));
        state.last_progress_pulse_at = None;
        let before = state.recent_activity.len();
        state.maybe_emit_progress_pulse();
        assert!(state.recent_activity.len() > before);
        assert!(state
            .recent_activity
            .last()
            .is_some_and(|line| line.contains("working")));
    }

    #[test]
    fn test_processing_stage_labels() {
        // begin_processing_cycle yields the process-wide credits notice.
        let _guard = env_test_lock();
        let mut state = TuiState::default();
        assert_eq!(state.processing_stage_label(), "idle");
        state.begin_processing_cycle("nous:test-model");
        assert_eq!(state.processing_stage_label(), "phase-driven");
        state.processing_phase_label.clear();
        state.active_tools.push("terminal".to_string());
        assert_eq!(state.processing_stage_label(), "running tools (pre-token)");
        state.saw_first_token = true;
        assert_eq!(state.processing_stage_label(), "running tools + streaming");
        state.active_tools.clear();
        assert_eq!(state.processing_stage_label(), "streaming response");
    }

    #[test]
    fn test_phase_updates_set_progress_and_activity() {
        // begin_processing_cycle yields the process-wide credits notice.
        let _guard = env_test_lock();
        let mut state = TuiState::default();
        state.begin_processing_cycle("nous:test-model");
        state.update_processing_phase("retrieval", "collecting evidence", Some(42));
        assert_eq!(state.processing_phase, "retrieval");
        assert_eq!(state.processing_phase_label, "collecting evidence");
        assert_eq!(state.processing_phase_progress, 42);
        assert!(state
            .recent_activity
            .last()
            .is_some_and(|line| line.contains("phase 42%")));
    }

    #[test]
    fn test_moa_reference_event_updates_activity_and_thinking() {
        let _guard = env_test_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut app = build_test_app(tmp.path());
        let mut state = TuiState::default();
        state.begin_processing_cycle("moa:default");
        let chunk = StreamChunk {
            delta: Some(hermes_core::StreamDelta {
                content: None,
                tool_calls: None,
                extra: Some(serde_json::json!({
                    "ui_event": "moa_reference",
                    "index": 1,
                    "count": 2,
                    "label": "ref-a",
                    "text": "first reference answer"
                })),
            }),
            finish_reason: None,
            usage: None,
        };

        assert!(process_stream_lane_event(
            &mut app,
            &mut state,
            Event::StreamChunk(chunk)
        ));
        assert!(state
            .recent_activity
            .iter()
            .any(|line| line.contains("MoA reference 1/2 ref-a")));
        assert!(state.live_thinking.contains("first reference answer"));
    }

    #[cfg(unix)]
    include!("streaming_tests.rs");
    #[cfg(unix)]
    include!("tests/modal_runtime_contract.rs");
    #[cfg(unix)]
    include!("tests/input_navigation_contract.rs");

    #[test]
    fn test_animated_processing_bar_width_and_motion() {
        let bar_a = animated_processing_bar(0, 12);
        let bar_b = animated_processing_bar(4, 12);
        assert_eq!(bar_a.chars().count(), 12);
        assert_eq!(bar_b.chars().count(), 12);
        assert_ne!(bar_a, bar_b);
    }

    #[test]
    fn test_find_anchor_line_index_prefers_near_expected_window() {
        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from("dup anchor"));
        for idx in 1..2500 {
            lines.push(Line::from(format!("line-{idx}")));
        }
        lines.push(Line::from("dup anchor"));
        let idx = find_anchor_line_index(&lines, "dup anchor", 2499).expect("anchor index");
        assert_eq!(idx, 2500);
    }

    #[test]
    fn test_find_anchor_line_index_falls_back_to_global_search() {
        let lines = vec![Line::from("alpha"), Line::from("beta"), Line::from("gamma")];
        let idx = find_anchor_line_index(&lines, "gamma", 0).expect("anchor index");
        assert_eq!(idx, 2);
    }

    #[test]
    fn test_stream_handle() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let handle: StreamHandle = tx.into();
        handle.send_delta("test delta");
        handle.send_done();
    }

    #[test]
    fn test_is_ctrl_c_detection() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let ctrl_upper_c = KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL);
        let raw_etx = KeyEvent::new(KeyCode::Char('\u{3}'), KeyModifiers::NONE);
        let plain_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(is_ctrl_c(&ctrl_c));
        assert!(is_ctrl_c(&ctrl_upper_c));
        assert!(is_ctrl_c(&raw_etx));
        assert!(!is_ctrl_c(&plain_c));
    }

    #[test]
    fn test_submit_shortcuts_are_detected() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let plain_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let ctrl_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        let alt_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
        let ctrl_m = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL);

        assert!(is_submit_shortcut(&plain_enter, "hello"));
        assert!(is_submit_shortcut(&ctrl_enter, "hello"));
        assert!(is_submit_shortcut(&alt_enter, "hello"));
        assert!(is_submit_shortcut(&ctrl_m, "hello"));
    }

    #[test]
    fn test_submit_shortcuts_exclude_newline_shortcuts() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        let ctrl_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);

        assert!(!is_submit_shortcut(&shift_enter, "hello"));
        assert!(!is_submit_shortcut(&ctrl_j, "hello"));
    }

    #[test]
    fn test_submit_shortcut_rejects_multiline_slash_commands() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let plain_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(is_submit_shortcut(&plain_enter, "/model\nlist"));
    }

    #[test]
    fn test_bracketed_paste_inserts_multiline_text_without_submit_shortcut() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut state = TuiState {
            input: "before  after".to_string(),
            cursor_position: "before ".len(),
            ..Default::default()
        };

        state.insert_paste_at_cursor("line1\r\nline2\rline3");

        assert_eq!(state.input, "before line1\nline2\nline3 after");
        assert_eq!(state.cursor_position, "before line1\nline2\nline3".len());

        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        assert!(!is_submit_shortcut(&shift_enter, &state.input));
    }

    #[test]
    fn test_insert_control_chords_toggle_ui_state_without_text_mutation() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut state = TuiState::default();
        state.input = "keep me".to_string();
        state.cursor_position = state.input.len();

        assert!(state
            .handle_insert_control_chord(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)));
        assert!(!state.activity_lane_open);
        assert_eq!(state.status_message, "Activity lane hidden");

        assert!(state
            .handle_insert_control_chord(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)));
        assert_eq!(state.activity_lane_mode, ActivityLaneMode::Cockpit);
        assert_eq!(state.status_message, "Activity lane mode: ops cockpit");

        assert!(state
            .handle_insert_control_chord(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)));
        assert_eq!(state.view_density, ViewDensity::Compact);
        assert_eq!(state.status_message, "Compact transcript mode");

        assert!(state
            .handle_insert_control_chord(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)));
        assert!(state.show_timestamps);
        assert_eq!(state.status_message, "Timestamps visible");

        let (message, persist) = state.apply_timestamps_command(&["off".to_string()]);
        assert_eq!(message, "Timestamps hidden");
        assert_eq!(persist, Some(false));
        assert!(!state.show_timestamps);
        let (message, persist) = state.apply_timestamps_command(&["on".to_string()]);
        assert_eq!(message, "Timestamps visible");
        assert_eq!(persist, Some(true));
        assert!(state.show_timestamps);
        let (message, persist) = state.apply_timestamps_command(&["status".to_string()]);
        assert_eq!(message, "Timestamps visible");
        assert_eq!(persist, None);
        let (message, persist) = state.apply_timestamps_command(&["bogus".to_string()]);
        assert_eq!(message, "Usage: /timestamps [on|off|toggle|status]");
        assert_eq!(persist, None);
        assert!(state.show_timestamps);

        assert!(state
            .handle_insert_control_chord(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL)));
        assert!(state.expanded_tool_cards.contains("__all__"));
        assert_eq!(state.input, "keep me");
    }

    #[test]
    fn test_insert_control_word_navigation_respects_unicode_boundaries() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut state = TuiState::default();
        state.input = "alpha beta éclair".to_string();
        state.cursor_position = state.input.len();

        assert!(
            state.handle_insert_control_chord(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL))
        );
        assert_eq!(&state.input[state.cursor_position..], "éclair");

        assert!(
            state.handle_insert_control_chord(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL))
        );
        assert_eq!(state.cursor_position, state.input.len());
    }

    #[test]
    fn test_parse_interactive_question_request_pipe_syntax() {
        let request = parse_interactive_question_request(
            "/ask Proceed with deploy? | yes (recommended)::ship now | no::pause and inspect",
        )
        .expect("parse request");
        assert_eq!(request.prompt, "Proceed with deploy?");
        assert_eq!(request.options.len(), 2);
        assert_eq!(request.options[0].label, "yes (recommended)");
        assert_eq!(request.options[0].detail, "ship now");
        assert_eq!(request.options[1].label, "no");
    }

    #[test]
    fn test_parse_interactive_question_request_multiline_syntax() {
        let request = parse_interactive_question_request(
            "/question\nWhat path should we take?\n- continue implementation\n- pause for diagnosis",
        )
        .expect("parse request");
        assert_eq!(request.prompt, "What path should we take?");
        assert_eq!(request.options.len(), 2);
        assert_eq!(request.options[0].label, "continue implementation");
    }

    #[test]
    fn test_parse_interactive_question_request_requires_two_options() {
        let err = parse_interactive_question_request("/ask choose one | only-one-option")
            .expect_err("expected parse error");
        assert!(err.contains("at least 2 options"));
    }

    #[test]
    fn test_insert_newline_at_cursor_updates_input_and_cursor() {
        let mut state = TuiState {
            input: "hello".to_string(),
            cursor_position: 5,
            ..Default::default()
        };
        state.insert_newline_at_cursor();
        assert_eq!(state.input, "hello\n");
        assert_eq!(state.cursor_position, 6);
    }

    #[test]
    fn test_insert_newline_at_cursor_clamps_non_char_boundary() {
        let mut state = TuiState {
            input: "éx".to_string(),
            cursor_position: 1, // interior byte of 'é'
            ..Default::default()
        };
        state.insert_newline_at_cursor();
        assert_eq!(state.input, "\néx");
        assert_eq!(state.cursor_position, 1);
    }

    #[test]
    fn test_cursor_row_col_clamps_non_char_boundary() {
        assert_eq!(TuiState::cursor_row_col("éx", 1), (0, 0));
        assert_eq!(TuiState::cursor_row_col("éx", 2), (0, 1));
    }

    #[test]
    fn test_native_editor_input_inserts_and_deletes_at_cursor() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut state = TuiState {
            input: "helo".to_string(),
            cursor_position: 2,
            ..Default::default()
        };

        state.apply_editor_input(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        assert_eq!(state.input, "hello");
        assert_eq!(state.cursor_position, 3);

        state.apply_editor_input(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(state.input, "helo");
        assert_eq!(state.cursor_position, 2);

        state.apply_editor_input(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(state.input, "heo");
        assert_eq!(state.cursor_position, 2);
    }

    #[test]
    fn test_native_editor_cursor_navigation_respects_multiline_unicode() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut state = TuiState::default();
        state.input = "ab\nécd\nxy".to_string();
        state.cursor_position = TuiState::row_col_to_byte_offset(&state.input, 1, 2);

        state.apply_editor_input(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(
            TuiState::cursor_row_col(&state.input, state.cursor_position),
            (0, 2)
        );

        state.apply_editor_input(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            TuiState::cursor_row_col(&state.input, state.cursor_position),
            (1, 2)
        );

        state.apply_editor_input(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(
            TuiState::cursor_row_col(&state.input, state.cursor_position),
            (1, 0)
        );

        state.apply_editor_input(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(
            TuiState::cursor_row_col(&state.input, state.cursor_position),
            (1, 3)
        );
    }

    #[test]
    fn test_scroll_history_offset_not_capped_to_u16() {
        let mut state = TuiState {
            scroll_offset: (u16::MAX as usize).saturating_sub(1),
            ..Default::default()
        };
        state.scroll_history_up(8);
        assert_eq!(state.scroll_offset, (u16::MAX as usize).saturating_add(7));
        assert!(!state.auto_follow_transcript);
    }

    #[test]
    fn test_jump_to_oldest_sets_unbounded_offset() {
        let mut state = TuiState::default();
        state.jump_to_oldest();
        assert_eq!(state.scroll_offset, usize::MAX);
        assert!(!state.auto_follow_transcript);
    }

    #[test]
    fn test_project_transcript_window_virtualizes_large_offsets() {
        let lines: Vec<Line<'static>> = (0..100_000)
            .map(|idx| Line::from(format!("line-{idx}")))
            .collect();
        let (window, local_scroll) = project_transcript_window(&lines, 80, 70_000, 30);
        assert!(!window.is_empty());
        assert_eq!(local_scroll, 0);
        assert_eq!(window[0].to_string(), "line-70000");
    }

    #[test]
    fn test_status_message_style_critical_for_error() {
        let colors = Theme::default_theme().colors.to_ratatui_colors();
        let style = status_message_style("Error: boom", &colors);
        assert_eq!(style.fg, Some(colors.status_bar_critical));
        assert_eq!(style.bg, Some(colors.status_bar_bg));
    }

    #[test]
    fn test_status_message_style_warn_for_warning() {
        let colors = Theme::default_theme().colors.to_ratatui_colors();
        let style = status_message_style("Warning: retrying", &colors);
        assert_eq!(style.fg, Some(colors.status_bar_warn));
        assert_eq!(style.bg, Some(colors.status_bar_bg));
    }

    #[test]
    fn test_pet_frame_token_hidden_when_disabled() {
        let settings = crate::app::PetSettings {
            enabled: false,
            ..crate::app::PetSettings::default()
        };
        assert!(pet_frame_token(&settings, 0, false).is_none());
    }

    #[test]
    fn test_pet_frame_token_cycles_each_species_and_mood() {
        let cases = [
            ("boba", "sleepy", ["(-_- )z", "(-_- )Z"]),
            ("boba", "working", ["(>_< )", "(<_< )"]),
            ("boba", "hyped", ["(o_o)!", "(!o_o)"]),
            ("boba", "chill", ["(u_u )", "(u_U )"]),
            ("boba", "ready", ["(o_o )", "(O_O )"]),
            ("bytecat", "sleepy", ["= -.-=z", "= -.-=Z"]),
            ("bytecat", "working", ["=^x^=", "=^_^="]),
            ("bytecat", "hyped", ["=^o^=!", "=^O^=!"]),
            ("bytecat", "chill", ["=^.^=~", "=^.-=~"]),
            ("bytecat", "ready", ["=^.^=", "=^o^="]),
            ("otter", "sleepy", ["(>< )z", "(>< )Z"]),
            ("otter", "working", ["(>> )~", "(<< )~"]),
            ("otter", "hyped", ["(OO )~", "(oo )~"]),
            ("otter", "chill", ["(~~ )~", "(~_ )~"]),
            ("otter", "ready", ["(>< )~", "(~>< )"]),
            ("fox", "sleepy", ["{-- }z", "{-- }Z"]),
            ("fox", "working", ["{^x }", "{x^ }"]),
            ("fox", "hyped", ["{^^ }!", "{oo }!"]),
            ("fox", "chill", ["{.. }", "{._ }"]),
            ("fox", "ready", ["{^.^}", "{^o^}"]),
            ("owl", "sleepy", ["(v_v)z", "(v_v)Z"]),
            ("owl", "working", ["(O_O)", "(0_0)"]),
            ("owl", "hyped", ["(O0O)!", "(0O0)!"]),
            ("owl", "chill", ["(o_o)", "(o_O)"]),
            ("owl", "ready", ["(OvO)", "(oVo)"]),
            ("capy", "sleepy", ["(._.)z", "(._.)Z"]),
            ("capy", "working", ["(>_.)", "(._<)"]),
            ("capy", "hyped", ["(o_.)!", "(._o)!"]),
            ("capy", "chill", ["(._.)~", "(.._)~"]),
            ("capy", "ready", ["(._.)", "(o_.)"]),
            ("unknown", "ready", ["(o_o )", "(O_O )"]),
        ];
        for (species, mood, frames) in cases {
            let settings = crate::app::PetSettings {
                enabled: true,
                species: species.to_string(),
                mood: mood.to_string(),
                ..crate::app::PetSettings::default()
            };
            for (frame, expected) in [(0, frames[0]), (1, frames[1]), (2, frames[0])] {
                assert_eq!(
                    pet_frame_token(&settings, frame, false).as_deref(),
                    Some(expected),
                    "{species} in {mood} mood, frame {frame}"
                );
            }
        }
    }

    #[test]
    fn test_pet_frame_token_keeps_sleepy_mood_during_processing() {
        let mut settings = crate::app::PetSettings {
            enabled: true,
            species: "fox".to_string(),
            mood: "chill".to_string(),
            ..crate::app::PetSettings::default()
        };
        assert_eq!(
            pet_frame_token(&settings, 0, true).as_deref(),
            Some("{^x }")
        );
        settings.mood = "sleepy".to_string();
        assert_eq!(
            pet_frame_token(&settings, 1, true).as_deref(),
            Some("{-- }Z")
        );
    }

    #[test]
    fn test_transcript_hides_system_messages() {
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let styles = theme.resolved_styles();
        let mut state = TuiState::default();
        let messages = vec![
            Message::system("internal system payload"),
            Message::user("reply with 1"),
            Message::assistant("1"),
        ];
        let rendered = build_transcript_lines(&messages, &mut state, &styles, &colors, 80);
        let rendered_text = rendered
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered_text.contains("SYSTEM"));
        assert!(!rendered_text.contains("internal system payload"));
        assert!(rendered_text.contains("USER"));
        assert!(rendered_text.contains("REFORMED"));
        assert!(rendered_text.contains("reply with 1"));
        assert!(rendered_text.contains("1"));
    }

    #[test]
    fn transcript_keeps_its_anchor_when_resized_with_new_messages() {
        let _guard = env_test_lock();
        let home = tempfile::tempdir().unwrap();
        let mut app = build_test_app(home.path());
        app.messages = vec![Message::user("earlier\nvisible anchor\nmiddle\nlast")];
        let styles = Theme::default_theme().resolved_styles();
        let draw = |width, height, app: &App, state: &mut TuiState| {
            let area = Rect::new(0, 0, width, height);
            rendered_frame(width, height, |frame, colors| {
                render_messages(frame, app, state, area, &styles, colors);
            })
        };
        let mut state = TuiState {
            view_density: ViewDensity::Compact,
            auto_follow_transcript: false,
            scroll_offset: 1,
            ..TuiState::default()
        };

        let _ = draw(2, 2, &app, &mut state);
        assert!(state.transcript_cache.lines.is_empty());
        assert_eq!(state.scroll_offset, 1);
        let before = draw(48, 4, &app, &mut state);
        assert!(before.contains("visible anchor"), "{before}");

        app.push_ui_user("new arrival");
        let resized = draw(32, 4, &app, &mut state);
        assert!(resized.contains("visible anchor"), "{resized}");
        assert!(!resized.contains("new arrival"), "{resized}");
        assert_eq!(state.scroll_offset, 3);

        state.auto_follow_transcript = true;
        let latest = draw(32, 4, &app, &mut state);
        assert!(latest.contains("new arrival"), "{latest}");
        assert_eq!(state.scroll_offset, 0);
    }

    #[test]
    fn transcript_density_and_tool_expansion_preserve_the_turn() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let _guard = env_test_lock();
        let theme = Theme::default_theme();
        let styles = theme.resolved_styles();
        let colors = theme.colors.to_ratatui_colors();
        let mut assistant = Message::assistant_with_tool_calls(
            Some("I checked the fixture.".into()),
            vec![hermes_core::ToolCall {
                id: "fixture-call".into(),
                function: hermes_core::FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{"path":"fixture.txt"}"#.into(),
                },
                extra_content: None,
            }],
        );
        assistant.reasoning_content = Some("Checking the fixture contents.  ".into());
        let messages = [
            assistant,
            Message::tool_result("fixture-call", "one\ntwo\nthree\nfour\nfive\nsix"),
        ];
        let render = |state: &mut TuiState| {
            build_transcript_lines(&messages, state, &styles, &colors, 80)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut state = TuiState {
            view_density: ViewDensity::Detailed,
            ..TuiState::default()
        };
        let collapsed = render(&mut state);
        assert!(collapsed.contains("I checked the fixture."));
        assert!(collapsed.contains("Checking the fixture contents.\n"));
        assert!(collapsed.contains("read_file"));
        assert!(collapsed.contains("fixture.txt"));
        assert!(collapsed.contains("tool card: collapsed | 6 lines"));
        assert!(collapsed.contains("… 2 more lines"));
        assert!(!collapsed.contains("    six"));

        let toggle_card = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(state.handle_insert_control_chord(toggle_card));
        let expanded = render(&mut state);
        assert!(expanded.contains("tool card: expanded | 6 lines"));
        assert!(expanded.contains("    six"));
        assert!(!expanded.contains("more lines"));

        assert!(state
            .handle_insert_control_chord(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)));
        let compact = render(&mut state);
        assert!(compact.contains("I checked the fixture."));
        assert!(compact.contains("    six"));
        assert!(!compact.contains("Checking the fixture contents."));

        assert!(state.handle_insert_control_chord(toggle_card));
        let collapsed_again = render(&mut state);
        assert!(collapsed_again.contains("tool card: collapsed | 6 lines"));
        assert!(!collapsed_again.contains("    six"));
    }

    #[test]
    fn test_transcript_placeholder_shows_when_empty() {
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let styles = theme.resolved_styles();
        let mut state = TuiState::default();
        let rendered = build_transcript_lines(&[], &mut state, &styles, &colors, 80);
        let rendered_text = rendered
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered_text.contains("Printing press 2.0"));
        assert!(rendered_text.contains("Start chatting"));
    }

    #[test]
    fn test_count_renderable_messages_ignores_system() {
        let messages = vec![
            Message::system("hidden"),
            Message::user("u"),
            Message::assistant("a"),
        ];
        assert_eq!(count_renderable_messages(&messages), 2);
    }

    #[test]
    fn test_format_tool_message_lines_parses_json_payload() {
        let _guard = env_test_lock();
        let payload = r#"{"result":"line1\nline2","_budget_warning":"[BUDGET WARNING: Iteration 40/50.]","error":"boom"}"#;
        let lines = format_tool_message_lines(payload);
        let joined = lines.join("\n");
        assert!(joined.contains("[BUDGET WARNING"));
        assert!(joined.contains("[result]"));
        assert!(joined.contains("line1"));
        assert!(joined.contains("[error]"));
        assert!(joined.contains("boom"));
    }

    #[test]
    fn test_format_tool_message_lines_adds_policy_remediation_block() {
        let _guard = env_test_lock();
        let payload = r#"{
  "error":"Blocked by tool policy: tool params matched deny pattern '(?i)api[_-]?key'",
  "policy":{"code":"params_pattern_denied","mode":"enforce"}
}"#;
        let lines = format_tool_message_lines(payload);
        let joined = lines.join("\n");
        assert!(joined.contains("[remediation]"));
        assert!(joined.contains("Remove secret-like parameter names"));
    }

    #[test]
    fn tool_message_remediation_matches_denial_reason() {
        let _guard = env_test_lock();
        for (code, hint) in [
            ("PARAMS_TOO_LARGE", "Reduce payload size"),
            ("tool_denylisted", "Switch to an approved tool surface"),
            ("tool_not_allowlisted", "Switch to an approved tool surface"),
            (
                "sandbox_profile_violation",
                "Command matched sandbox denial pattern",
            ),
            ("fixture_policy_denial", "Review policy decision details"),
        ] {
            let payload = serde_json::json!({"policy": {"code": code}}).to_string();
            let lines = format_tool_message_lines(&payload);
            let header = lines
                .iter()
                .position(|line| line == "[remediation]")
                .unwrap();
            let advice = &lines[header + 1];
            assert!(
                advice.starts_with(&format!("- {hint}")),
                "{code}: {lines:?}"
            );
        }

        for error in ["Blocked by tool policy", "Denied by security policy"] {
            let payload = serde_json::json!({"error": error}).to_string();
            let lines = format_tool_message_lines(&payload);
            assert!(lines.iter().any(|line| line == error), "{lines:?}");
            assert!(
                lines.windows(2).any(|block| block[0] == "[remediation]"
                    && block[1].starts_with("- Review policy decision details")),
                "{lines:?}"
            );
        }
        assert_eq!(
            format_tool_message_lines(r#"{"error":"Fixture unavailable"}"#),
            ["[error]", "Fixture unavailable"]
        );
    }

    #[test]
    fn test_format_tool_message_lines_truncates_large_payload() {
        let _guard = env_test_lock();
        let cap = max_tool_output_lines();
        let long = (0..(cap + 40))
            .map(|idx| format!("row-{idx}-{}", "x".repeat(120)))
            .collect::<Vec<_>>()
            .join("\\n");
        let payload = format!(r#"{{"result":"{}"}}"#, long);
        let lines = format_tool_message_lines(&payload);
        let joined = lines.join("\n");
        assert!(joined.contains("tool output truncated"));
        assert!(lines.len() <= cap + 8);
    }

    #[test]
    fn test_format_tool_message_lines_keeps_verbose_preview_small() {
        let _guard = env_test_lock();
        let long = (0..80)
            .map(|idx| format!("row-{idx}-{}", "x".repeat(120)))
            .collect::<Vec<_>>()
            .join("\\n");
        let payload = format!(r#"{{"result":"{}"}}"#, long);
        let lines = format_tool_message_lines(&payload);
        let joined = lines.join("\n");

        assert!(joined.contains("tool output truncated"));
        assert!(
            joined.chars().count() < 2_000,
            "tool preview should stay small enough for retained TUI transcript lines"
        );
    }

    #[test]
    fn test_approximate_visual_rows_wraps_long_lines() {
        let lines = vec![Line::from("x".repeat(120))];
        assert_eq!(approximate_visual_rows(&lines, 40), 3);
        assert_eq!(approximate_visual_rows(&lines, 80), 2);
    }

    #[test]
    fn test_transcript_wrap_width_caps_at_80() {
        assert_eq!(transcript_wrap_width(12), 12);
        assert_eq!(transcript_wrap_width(80), 80);
        assert_eq!(transcript_wrap_width(140), 80);
    }

    #[test]
    fn test_hard_wrap_segments_prefers_word_boundaries() {
        let wrapped = hard_wrap_segments("context lattice integration is core", 12);
        assert_eq!(
            wrapped,
            vec![
                "context".to_string(),
                "lattice".to_string(),
                "integration".to_string(),
                "is core".to_string(),
            ]
        );
    }

    #[test]
    fn test_hard_wrap_segments_splits_overlong_token() {
        let wrapped = hard_wrap_segments("supercalifragilisticexpialidocious", 8);
        assert_eq!(
            wrapped,
            vec![
                "supercal".to_string(),
                "ifragili".to_string(),
                "sticexpi".to_string(),
                "alidocio".to_string(),
                "us".to_string(),
            ]
        );
    }

    #[test]
    fn test_stream_chunk_has_progress_for_extra_only_events() {
        let chunk = StreamChunk {
            delta: Some(hermes_core::StreamDelta {
                content: None,
                tool_calls: None,
                extra: Some(serde_json::json!({
                    "ui_event": "lifecycle",
                    "message": "dispatching request"
                })),
            }),
            finish_reason: None,
            usage: None,
        };
        assert!(stream_chunk_has_progress(&chunk));
    }

    #[test]
    fn test_stream_lane_budget_defaults_balanced() {
        let (cap, budget) = stream_lane_budget_from("advisory", "balanced", false, 0);
        assert_eq!(cap, 96);
        assert_eq!(budget, Duration::from_millis(6));
    }

    #[test]
    fn test_stream_lane_budget_throughput_profile_expands() {
        let (cap, budget) = stream_lane_budget_from("advisory", "throughput", false, 0);
        assert!(cap >= 320);
        assert!(budget >= Duration::from_millis(16));
    }

    #[test]
    fn test_stream_lane_budget_off_mode_uses_baseline() {
        let (cap, budget) = stream_lane_budget_from("off", "throughput", true, 200);
        assert_eq!(cap, 96);
        assert_eq!(budget, Duration::from_millis(6));
    }

    #[test]
    fn test_append_message_renderer_matches_full_builder() {
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let styles = theme.resolved_styles();
        let messages = vec![Message::user("hello"), Message::assistant("world")];

        let mut full_state = TuiState::default();
        let full = build_transcript_lines(&messages, &mut full_state, &styles, &colors, 80);

        let mut inc_state = TuiState::default();
        let divider = transcript_divider(80);
        let mut lines = Vec::new();
        let mut rendered = 0usize;
        for (idx, msg) in messages.iter().enumerate() {
            append_transcript_message_lines(
                &mut lines,
                msg,
                idx,
                &mut rendered,
                &mut inc_state,
                &styles,
                &colors,
                &divider,
            );
        }

        let as_text =
            |v: &[Line<'static>]| -> Vec<String> { v.iter().map(Line::to_string).collect() };
        assert_eq!(as_text(&full), as_text(&lines));
    }

    #[test]
    fn test_transcript_fingerprint_tracks_toolcard_expand_state() {
        let messages = vec![Message::tool_result("call-1", "{}")];
        let mut state_a = TuiState::default();
        let mut state_b = TuiState::default();
        state_b.expanded_tool_cards.insert("__all__".to_string());

        let fp_a = transcript_fingerprint(&messages, &state_a, 80);
        let fp_b = transcript_fingerprint(&messages, &state_b, 80);
        assert_ne!(fp_a, fp_b);

        // keep borrow-checker happy and ensure states are still usable
        state_a.stream_buffer.clear();
        state_b.stream_buffer.clear();
    }

    #[test]
    fn test_default_language_sanitizer_strips_non_ascii() {
        let raw = "to=functions.memory 大安快些 json ... But I can in one message as seen in logs.";
        let sanitized = sanitize_line_to_default_language_ascii(raw, true).expect("sanitized");
        assert!(!sanitized.contains('大'));
        assert!(!sanitized.contains('安'));
        assert!(sanitized.contains("to=functions.memory"));
        assert!(sanitized.contains("But I can in one message as seen in logs."));
    }

    #[test]
    fn test_render_assistant_markdown_lines_enforces_default_language_gate() {
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let styles = theme.resolved_styles();
        let content = "to=functions.memory 天安中彩樣\nregular line 大家好";
        let lines = render_assistant_markdown_lines(content, &styles, &colors);
        let joined = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("internal orchestration scaffold hidden"));
        assert!(!joined.contains('天'));
        assert!(!joined.contains('大'));
        assert!(joined.contains("regular line"));
    }

    #[test]
    fn assistant_code_fence_preserves_text_and_styles_syntax_tokens() {
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let styles = theme.resolved_styles();
        let code = "let note = (42, \"fixture text\");";
        let content = format!("~~~rust\n{code}\n~~~");

        let lines = render_assistant_markdown_lines(&content, &styles, &colors);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].to_string().contains("code (rust)"));
        assert_eq!(lines[1].to_string(), format!("    │ {code}"));
        assert!(lines[2].to_string().contains("end code"));

        for (text, foreground) in [
            ("let", colors.accent),
            ("note", colors.status_bar_text),
            (" ", colors.status_bar_text),
            ("42", colors.status_bar_good),
            ("\"fixture text\"", colors.status_bar_warn),
            (";", colors.status_bar_dim),
        ] {
            let span = lines[1]
                .spans
                .iter()
                .find(|span| span.content == text)
                .unwrap_or_else(|| panic!("missing code token {text:?}"));
            assert_eq!(span.style.fg, Some(foreground), "token {text:?}");
            assert_eq!(span.style.bg, Some(colors.background), "token {text:?}");
        }
    }

    #[test]
    fn assistant_code_fence_styles_a_partially_streamed_string() {
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let styles = theme.resolved_styles();
        let code = "let note = \"draft";
        let lines = render_assistant_markdown_lines(&format!("~~~rust\n{code}"), &styles, &colors);

        assert_eq!(lines[1].to_string(), format!("    │ {code}"));
        let string = lines[1].spans.last().unwrap();
        assert_eq!(string.content, "\"draft");
        assert_eq!(
            string.style.fg,
            Some(colors.status_bar_warn),
            "partial code string foreground"
        );
    }

    #[test]
    fn assistant_markdown_renders_headings_quotes_lists_and_tables() {
        if !crate::isolated_test_profile::enter(
            "tui::tests::assistant_markdown_renders_headings_quotes_lists_and_tables",
        ) {
            return;
        }
        std::env::set_var("HERMES_TUI_STRICT_DEFAULT_LANGUAGE", "off");
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let styles = theme.resolved_styles();
        let content = concat!(
            "## Checks\n",
            "> Read `report.log`\n",
            "- Confirm inputs\n",
            "| Check | Outcome |\n",
            "| :--- | ---: |\n",
            "| Report | Ready |\n",
            "1. Continue\n",
            "2) Finish",
        );
        let lines = render_assistant_markdown_lines(content, &styles, &colors);
        let text: Vec<_> = lines.iter().map(Line::to_string).collect();
        assert_eq!(text.len(), 8, "{text:?}");
        assert_eq!(text[0], "    ## Checks");
        assert_eq!(lines[0].spans[1].style.fg, Some(colors.status_bar_strong));
        assert_eq!(text[1], "    ▎ Read report.log");
        let inline = lines[1].spans.last().unwrap();
        assert_eq!(inline.content, "report.log");
        assert_eq!(inline.style.fg, Some(colors.accent));
        assert_eq!(text[2], "    • Confirm inputs");
        assert_eq!(text[3], "    │ Check │ Outcome │");
        assert!(text[4].starts_with("    ├─") && text[4].ends_with('┤'));
        assert_eq!(text[5], "    │ Report │ Ready │");
        assert_eq!(text[6], "    1. Continue");
        assert_eq!(text[7], "    2) Finish");
    }

    #[test]
    fn test_scaffold_detector_matches_embedded_tool_tags() {
        let line = "random prefix <tool_use><name>terminal</name></tool_use> suffix";
        assert!(looks_like_internal_scaffold_line(line));
    }

    #[test]
    fn test_scaffold_detector_matches_escaped_tool_tags() {
        let line = "noise \\u003ctool_use\\u003e <argument name=\"skill\">x</argument>";
        assert!(looks_like_internal_scaffold_line(line));
    }

    #[test]
    fn test_collapse_render_lines_adds_notice() {
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let input: Vec<Line<'static>> = (0..40)
            .map(|idx| Line::from(format!("line-{idx}")))
            .collect();
        let collapsed = collapse_render_lines_with_notice(input, 12, &colors);
        let joined = collapsed
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(collapsed.len() <= 13);
        assert!(joined.contains("transcript compressed for readability"));
    }

    #[test]
    fn test_tail_render_lines_keeps_latest_rows() {
        let theme = Theme::default_theme();
        let colors = theme.colors.to_ratatui_colors();
        let input: Vec<Line<'static>> = (0..20)
            .map(|idx| Line::from(format!("tail-{idx}")))
            .collect();
        let tailed = tail_render_lines_with_notice(input, 5, &colors);
        let joined = tailed
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(tailed.len() <= 6);
        assert!(joined.contains("tail-19"));
        assert!(joined.contains("live stream trimmed"));
    }

    #[test]
    fn provider_auth_hints_are_the_variables_runs_read() {
        for provider in ["zai", "anthropic", "minimax-cn", "qwen", "stepfun"] {
            assert_eq!(
                provider_env_key_hints(provider),
                hermes_core::providers::provider_api_key_env_vars(provider, provider),
                "{provider}"
            );
        }
    }

    struct CountingTuiProvider {
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl hermes_core::LlmProvider for CountingTuiProvider {
        async fn chat_completion(
            &self,
            _messages: &[Message],
            _tools: &[hermes_core::ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&serde_json::Value>,
        ) -> Result<hermes_core::LlmResponse, AgentError> {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(hermes_core::LlmResponse {
                message: Message::assistant("tui-ok"),
                usage: None,
                model: "counting-tui".to_string(),
                finish_reason: Some("stop".to_string()),
            })
        }

        fn chat_completion_stream(
            &self,
            _messages: &[Message],
            _tools: &[hermes_core::ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&serde_json::Value>,
        ) -> futures::stream::BoxStream<'static, Result<StreamChunk, AgentError>> {
            use futures::StreamExt;
            futures::stream::empty().boxed()
        }
    }

    async fn build_tui_test_app_with_counting_provider(
        home: &Path,
    ) -> (App, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let config_dir = home.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        let cli = crate::cli::Cli::try_parse_from(vec![
            "hermes".to_string(),
            "-C".to_string(),
            config_dir.display().to_string(),
            "--ignore-user-config".to_string(),
            "--ignore-rules".to_string(),
        ])
        .expect("parse cli");
        let mut app = App::new(cli).await.expect("build app");
        std::sync::Arc::make_mut(&mut app.config)
            .streaming
            .enabled = false;
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut agent_config = app.agent.config.clone();
        agent_config.skip_memory = true;
        agent_config.skip_context_files = true;
        agent_config.background_review_enabled = false;
        let agent = hermes_agent::AgentLoop::new(
            agent_config,
            app.agent.tool_registry.clone(),
            std::sync::Arc::new(CountingTuiProvider {
                requests: requests.clone(),
            }),
        );
        app.agent = std::sync::Arc::new(agent);
        (app, requests)
    }

    #[tokio::test]
    async fn direct_tui_turn_fails_closed_after_tool_snapshot_rebuild_failure() {
        let _guard = test_env_lock::lock_async().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let (mut app, requests) = build_tui_test_app_with_counting_provider(temp.path()).await;
        app.force_model_rebuild_failure_for_test(&app.current_model.clone());
        let refresh = app.refresh_agent_tool_snapshot();
        assert!(refresh.rebuild_error.is_some());

        let (stream_tx, _stream_rx) = mpsc::unbounded_channel();
        let mut state = TuiState::default();
        let task = spawn_tui_direct_agent_turn(&mut app, &mut state, "hello", stream_tx);
        if let Some(handle) = task {
            let _ = handle.await;
            panic!("direct TUI turn must fail closed after tool snapshot rebuild failure");
        }

        assert!(!state.processing);
        assert!(
            state.status_message.contains("Error:")
                && state.status_message.contains("rebuild failed"),
            "status_message: {}",
            state.status_message
        );
        assert!(
            state
                .recent_activity
                .iter()
                .any(|row| row.contains("rebuild failed")),
            "recent_activity: {:?}",
            state.recent_activity
        );
        assert!(
            app.ui_messages.iter().any(|msg| {
                msg.message
                    .content
                    .as_deref()
                    .is_some_and(|c| c.contains("Error:") && c.contains("rebuild failed"))
            }),
            "ui_messages: {:?}",
            app.ui_messages
        );
        assert!(app.messages.is_empty());
        assert!(app.input_history.is_empty());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn direct_tui_turn_refuses_schema_mismatch_and_runs_when_synced() {
        let _guard = test_env_lock::lock_async().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let (mut app, requests) = build_tui_test_app_with_counting_provider(temp.path()).await;

        app.tool_schemas.push(hermes_core::ToolSchema::new(
            "missing_unbridged_tool",
            "missing",
            hermes_core::JsonSchema::new("object"),
        ));
        let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
        let mut state = TuiState::default();
        let mismatch_task =
            spawn_tui_direct_agent_turn(&mut app, &mut state, "check mismatch", stream_tx.clone());
        if let Some(handle) = mismatch_task {
            let _ = handle.await;
            panic!("direct TUI turn must refuse out-of-sync tool schemas");
        }
        assert!(
            state.status_message.contains("Error:") && state.status_message.contains("out of sync"),
            "status_message: {}",
            state.status_message
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(app.messages.is_empty());

        app.tool_schemas.pop();
        let mut healthy_state = TuiState::default();
        let ok_task =
            spawn_tui_direct_agent_turn(&mut app, &mut healthy_state, "hello", stream_tx)
                .expect("synced TUI turn must spawn");
        ok_task.await.expect("join TUI turn");
        match stream_rx.try_recv() {
            Ok(Event::AgentRunComplete { result: Ok(_), .. }) => {}
            other => panic!("expected AgentRunComplete Ok, got {other:?}"),
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
