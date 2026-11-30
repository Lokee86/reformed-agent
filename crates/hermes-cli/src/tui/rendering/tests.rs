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
