use super::*;

#[test]
fn current_policy_profile_maps_presets_in_isolated_processes() {
    const PRESET: &str = "HERMES_TOOL_POLICY_PRESET";
    const CHILD_EXPECTED: &str = "HERMES_POLICY_CONTEXT_COVERAGE_EXPECTED_PROFILE";
    const CHILD_OK: &str = "policy-context-profile-assertion-passed";

    if let Ok(expected) = std::env::var(CHILD_EXPECTED) {
        assert_eq!(current_policy_profile_name(), expected.as_str());
        println!("{CHILD_OK}");
        return;
    }

    let qualified_name = concat!(
        module_path!(),
        "::current_policy_profile_maps_presets_in_isolated_processes"
    );
    let (_, test_name) = qualified_name
        .split_once("::")
        .expect("the test name should include a crate prefix");
    let executable = std::env::current_exe().expect("locate the unit test harness"); // nosemgrep: rust.lang.security.current-exe.current-exe

    // Set presets only in the child so other tests never see these values.
    for (preset, expected) in [
        (None, "standard"),
        (Some(" \tStRiCt\n"), "strict"),
        (Some(" DeV "), "dev"),
        (Some("balanced"), "standard"),
        (Some("unrecognized-preset"), "standard"),
    ] {
        let mut child = std::process::Command::new(&executable);
        child
            .args(["--exact", test_name, "--nocapture"])
            .env(CHILD_EXPECTED, expected);
        match preset {
            Some(value) => child.env(PRESET, value),
            None => child.env_remove(PRESET),
        };
        let output = child.output().expect("run the isolated profile test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains(CHILD_OK),
            "profile assertion for preset {preset:?} did not pass: {}\nstdout: {stdout}\nstderr: {stderr}",
            output.status,
        );
    }
}

#[test]
fn truncate_chars_respects_unicode_character_limits() {
    assert_eq!(truncate_chars("é🦀界", 0), "");
    assert_eq!(truncate_chars("", 5), "");
    assert_eq!(truncate_chars("é🦀界", 3), "é🦀界");
    assert_eq!(truncate_chars("é🦀界", 5), "é🦀界");
    assert_eq!(truncate_chars("é🦀界x", 3), "é🦀…");
    assert_eq!(truncate_chars("é🦀界", 1), "…");
}

#[tokio::test]
async fn context_auth_and_runtime_ui_mode_branches_are_covered() {
    use clap::Parser;

    assert!(auth_gate_block_message("verify", "openai", Some((false, "old".into()))).is_some());
    assert!(auth_gate_block_message("verify", "openai", Some((true, "ok".into()))).is_none());

    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let cli = crate::cli::Cli::try_parse_from([
        "hermes",
        "-C",
        &cfg.display().to_string(),
        "--ignore-user-config",
        "--ignore-rules",
    ])
    .unwrap();
    let mut app = App::new(cli).await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(tx.into()));
    app.current_model = "openai/gpt-4o".to_string();
    Arc::make_mut(&mut app.config).agent.skip_context_files = true;

    let _ = handle_context_command(&mut app, &["status"]).unwrap();
    let _ = handle_context_command(&mut app, &["compress"]).unwrap();

    let _lock = crate::test_env_lock::lock_async().await;
    let _env_guard = crate::test_env_lock::EnvGuard::capture(&[
        "OPENAI_API_KEY",
        "HERMES_THEME",
        "HERMES_OAUTH_GATE_MANIFEST_PATH",
    ]);
    std::env::set_var("OPENAI_API_KEY", "sk-test-1234567890");
    let _ = handle_auth_command(&mut app, &["status"]).await.unwrap();
    let _ = handle_auth_command(&mut app, &["verify"]).await.unwrap();
    let _ = handle_auth_command(&mut app, &["refresh"]).await.unwrap();
    let _ = handle_auth_command(&mut app, &["unknown"]).await.unwrap();
    let _ = handle_runtime_ui_mode_command(&mut app, "/skin", &["default"]).unwrap();
    let _ = handle_runtime_ui_mode_command(&mut app, "/unknown", &[]).unwrap();

    let gate_manifest = dir.path().join("oauth-gate-manifest.json");
    std::fs::write(
        &gate_manifest,
        r#"{"default_min_version":"99.0.0","required_oauth_provider_ids":["nous"],"provider_min_versions":{"nous":"99.0.0"}}"#,
    )
    .unwrap();
    std::env::set_var("HERMES_OAUTH_GATE_MANIFEST_PATH", &gate_manifest);
    app.current_model = "nous/hermes-3".to_string();
    assert!(matches!(
        oauth_runtime_gate_for_provider(&app.current_runtime_provider()),
        Some((false, _))
    ));
    assert!(matches!(
        handle_auth_command(&mut app, &["verify"]).await,
        Ok(CommandResult::Handled)
    ));
}
