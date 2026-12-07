use super::*;

fn build_test_app(home: &std::path::Path) -> App {
    use clap::Parser;

    let config_dir = home.join("config");
    std::fs::create_dir_all(&config_dir).expect("create config dir");
    let cli = crate::cli::Cli::try_parse_from([
        "hermes",
        "-C",
        config_dir.to_str().expect("UTF-8 test configuration path"),
        "--ignore-user-config",
        "--ignore-rules",
    ])
    .expect("parse cli");
    tokio::runtime::Runtime::new()
        .expect("tokio runtime")
        .block_on(App::new(cli))
        .expect("build app")
}

#[test]
fn assistant_markdown_closes_unlabelled_fence_before_following_text() {
    if !crate::isolated_test_profile::enter(
        "tui::rendering_tests::assistant_markdown_closes_unlabelled_fence_before_following_text",
    ) {
        return;
    }
    std::env::set_var("HERMES_TUI_STRICT_DEFAULT_LANGUAGE", "off");
    let theme = Theme::default_theme();
    let content = "```\nfixture text\n```\n   \n##\n<tool_use>\nReport complete";
    let lines = render_assistant_markdown_lines(
        content,
        &theme.resolved_styles(),
        &theme.colors.to_ratatui_colors(),
    );
    assert_eq!(
        lines.iter().map(Line::to_string).collect::<Vec<_>>(),
        [
            "    ┌─ code",
            "    │ fixture text",
            "    └─ end code",
            "",
            "    ##",
            "    Report complete",
        ]
    );
}

#[test]
fn rendering_accepts_a_zero_width_or_height() {
    if !crate::isolated_test_profile::enter(
        "tui::rendering_tests::rendering_accepts_a_zero_width_or_height",
    ) {
        return;
    }
    let app = build_test_app(&hermes_config::hermes_home());
    let theme = Theme::default_theme();
    let mut state = TuiState::default();
    for (width, height) in [(0, 20), (80, 0)] {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, &app, &mut state, &theme))
            .unwrap();
        assert!(terminal.backend().buffer().content().is_empty());
    }
}

#[test]
fn empty_conversation_renders_the_huguenot_cross_when_it_fits() {
    if !crate::isolated_test_profile::enter(
        "tui::rendering_tests::empty_conversation_renders_the_huguenot_cross_when_it_fits",
    ) {
        return;
    }
    let app = build_test_app(&hermes_config::hermes_home());
    let theme = Theme::default_theme();
    let mut state = TuiState::default();
    for (width, height, expected_large, expected_compact) in [
        (100, 34, true, false),
        (80, 24, false, true),
        (80, 12, false, false),
        (20, 24, false, false),
    ] {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, &app, &mut state, &theme))
            .unwrap();
        let output: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for line in [r">#######################<", r"`~-.__\#/__.-~'"] {
            assert_eq!(output.contains(line), expected_large, "{width}x{height}");
        }
        for line in [r">###############<", r"`~-.#.-~'"] {
            assert_eq!(output.contains(line), expected_compact, "{width}x{height}");
        }
    }
}

#[test]
fn compact_activity_status_survives_a_taller_viewport() {
    if !crate::isolated_test_profile::enter(
        "tui::rendering_tests::compact_activity_status_survives_a_taller_viewport",
    ) {
        return;
    }
    let mut app = build_test_app(&hermes_config::hermes_home());
    app.messages = vec![hermes_core::Message::user(
        "Count the garden stock.\n".repeat(12),
    )];
    let theme = Theme::default_theme();
    let mut state = TuiState {
        activity_lane_open: true,
        activity_lane_mode: ActivityLaneMode::Cockpit,
        active_subagents_running: 3,
        auto_follow_transcript: false,
        background_jobs_running: 2,
        scroll_offset: 2,
        show_timestamps: true,
        view_density: ViewDensity::Compact,
        ..TuiState::default()
    };
    let width = 160;
    for (height, expected_offset) in [(12, 2), (32, 0)] {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, &app, &mut state, &theme))
            .unwrap();
        let cells = terminal.backend().buffer().content();
        let status: String = cells[cells.len() - usize::from(width)..]
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            status.contains(" | compact | ts:on | lane:on (cockpit) | bg:2"),
            "{status}"
        );
        assert!(status.replace(' ', "").contains("⛓:3"), "{status}");
        assert_eq!(state.scroll_offset, expected_offset);
    }
}

#[test]
fn status_shows_cached_credits_when_the_activity_lane_is_closed() {
    if !crate::isolated_test_profile::enter(
        "tui::rendering_tests::status_shows_cached_credits_when_the_activity_lane_is_closed",
    ) {
        return;
    }
    let app = build_test_app(&hermes_config::hermes_home());
    hermes_core::credits::capture_nous_credits_from_pairs([
        ("x-nous-credits-version", "1"),
        ("x-nous-credits-remaining-micros", "5000000"),
        ("x-nous-credits-subscription-micros", "5000000"),
        ("x-nous-credits-subscription-limit-micros", "10000000"),
        ("x-nous-credits-subscription-limit-usd", "10.00"),
        ("x-nous-credits-rollover-micros", "0"),
        ("x-nous-credits-purchased-micros", "0"),
        ("x-nous-credits-denominator-kind", "subscription_cap"),
        ("x-nous-credits-paid-access", "true"),
    ])
    .expect("capture fixture credits");
    let state = TuiState {
        activity_lane_open: false,
        ..TuiState::default()
    };
    let colors = Theme::default_theme().colors.to_ratatui_colors();
    let backend = ratatui::backend::TestBackend::new(160, 1);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            render_status(frame, &app, &state, area, &colors);
        })
        .unwrap();
    let status: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(status.contains(" | lane:off"), "{status}");
    assert!(
        status.contains("credits: 50% used - run /usage"),
        "{status}"
    );
}

#[test]
fn composer_draft_restores_unsent_text_and_can_be_cleared() {
    if !crate::isolated_test_profile::enter(
        "tui::rendering_tests::composer_draft_restores_unsent_text_and_can_be_cleared",
    ) {
        return;
    }
    let app = build_test_app(&hermes_config::hermes_home());
    let draft = "draft café";
    let mut state = TuiState {
        input: draft.to_string(),
        ..TuiState::default()
    };
    persist_tui_composer_draft(&app, &state);
    state.input.clear();
    assert!(restore_tui_composer_draft(&app, &mut state));
    assert_eq!(state.input, draft);
    assert_eq!(state.cursor_position, draft.len());
    assert_eq!(
        state.status_message,
        "Restored unsent composer draft for this session."
    );

    clear_tui_composer_draft(&app);
    state.input.clear();
    assert!(!restore_tui_composer_draft(&app, &mut state));
    assert!(state.input.is_empty());
}

#[test]
fn composer_draft_keeps_input_and_store_when_saved_data_is_invalid() {
    if !crate::isolated_test_profile::enter(
        "tui::rendering_tests::composer_draft_keeps_input_and_store_when_saved_data_is_invalid",
    ) {
        return;
    }
    let app = build_test_app(&hermes_config::hermes_home());
    let draft_path = app.state_root.join("composer-drafts.json");
    std::fs::create_dir_all(&app.state_root).unwrap();
    std::fs::write(&draft_path, "{").unwrap();
    let mut state = TuiState {
        input: "unsent text".to_string(),
        ..TuiState::default()
    };

    assert!(!restore_tui_composer_draft(&app, &mut state));
    assert_eq!(state.input, "unsent text");
    persist_tui_composer_draft(&app, &state);
    assert_eq!(std::fs::read_to_string(&draft_path).unwrap(), "{");
    clear_tui_composer_draft(&app);
    assert_eq!(std::fs::read_to_string(&draft_path).unwrap(), "{");
}
