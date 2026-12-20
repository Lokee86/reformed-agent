#[tokio::test]
async fn logs_are_limited_and_feedback_appends_only_nonempty_notes() {
    if run_isolated("logs_are_limited_and_feedback_appends_only_nonempty_notes") {
        return;
    }

    let Some(home) = isolated_home(
        "logs_are_limited_and_feedback_appends_only_nonempty_notes",
        &[],
        |home, output| {
            let logs = home.join("logs");
            assert_eq!(output.len(), 6);
            assert_eq!(
                output[0],
                format!("No log files found in {}", logs.display())
            );

            let mut lines = output[1].lines();
            assert_eq!(
                lines.next(),
                Some(format!("Recent log files in {}:", logs.display()).as_str())
            );
            for index in (2..14).rev() {
                assert_eq!(lines.next(), Some(format!("  - {index:02}.log").as_str()));
            }
            assert_eq!(
                lines.next(),
                Some("Use `hermes logs` for full tail output.")
            );
            assert_eq!(lines.next(), None);

            assert!(output[2].starts_with("Usage: /feedback <note>\n"));
            assert_eq!(output[3], "Usage: /feedback <note>");
            let confirmation = format!(
                "Feedback captured in {}",
                logs.join("feedback.ndjson").display()
            );
            assert_eq!(
                &output[4..],
                &[confirmation.as_str(), confirmation.as_str()]
            );
        },
    ) else {
        return;
    };
    let mut app = test_app().await;
    let logs = home.join("logs");
    handled(handle_log_command(&mut app));

    fs::create_dir_all(logs.join("zzz-directory")).expect("create logs fixture");
    for index in 0..14 {
        fs::write(logs.join(format!("{index:02}.log")), b"fixture").expect("write log fixture");
    }
    handled(handle_log_command(&mut app));

    let feedback = logs.join("feedback.ndjson");
    handled(handle_feedback_command(&mut app, &[]));
    handled(handle_feedback_command(&mut app, &[" \t", " "]));
    assert!(!feedback.exists());

    handled(handle_feedback_command(&mut app, &["  first", "note  "]));
    handled(handle_feedback_command(&mut app, &["second note"]));
    let text = fs::read_to_string(&feedback).expect("read captured feedback");
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid feedback JSON line"))
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["note"], "first note");
    assert_eq!(records[1]["note"], "second note");
    for record in &records {
        assert_eq!(record["session_id"].as_str(), Some(app.session_id.as_str()));
        assert_eq!(record["model"].as_str(), Some(app.current_model.as_str()));
        assert!(record["at"].is_string());
    }
}

#[tokio::test]
async fn experiment_steering_changes_only_when_requested() {
    if run_isolated("experiment_steering_changes_only_when_requested") {
        return;
    }

    let Some(_home) = isolated_home(
        "experiment_steering_changes_only_when_requested",
        &[],
        |_, output| {
            let usage = "Usage: /experiment <label or instruction> | /experiment clear";
            assert_eq!(output.len(), 6);
            assert_eq!(output[0], format!("Experiment steering: (none)\n{usage}"));
            assert_eq!(output[1], usage);
            assert_eq!(
                output[2],
                "No experiment steering context active. Use `/experiment <instruction>`."
            );
            assert!(
                output[3].starts_with("Experiment steering applied.\nExperiment: compare models\n")
            );
            assert_eq!(
                output[4],
                format!("Experiment steering: compare models\n{usage}")
            );
            assert_eq!(output[5], "Cleared experiment steering context.");
        },
    ) else {
        return;
    };
    let mut app = test_app().await;

    handled(handle_experiment_command(&mut app, &[]));
    handled(handle_experiment_command(&mut app, &[" \t", " "]));
    assert!(current_session_steer(&app).is_none());

    set_session_steer(&mut app, Some("ordinary steering".to_string()));
    handled(handle_experiment_command(&mut app, &["CLEAR"]));
    assert_eq!(
        current_session_steer(&app).as_deref(),
        Some("ordinary steering")
    );

    handled(handle_experiment_command(
        &mut app,
        &["  compare", "models  "],
    ));
    assert_eq!(
        current_session_steer(&app).as_deref(),
        Some("Experiment: compare models")
    );
    handled(handle_experiment_command(&mut app, &[]));
    handled(handle_experiment_command(&mut app, &["clear"]));
    assert!(current_session_steer(&app).is_none());
}

#[tokio::test]
async fn restart_discards_the_previous_turn_and_keeps_the_requested_model() {
    if run_isolated("restart_discards_the_previous_turn_and_keeps_the_requested_model") {
        return;
    }

    let Some(_home) = isolated_home(
        "restart_discards_the_previous_turn_and_keeps_the_requested_model",
        &[],
        |_, output| {
            assert_eq!(output.len(), 1);
            let report = output[0]
                .strip_prefix("Session restarted.\n  new_session_id: ")
                .expect("restart should report the new session ID");
            let (session, model) = report
                .split_once("\n  model: ")
                .expect("restart should report the model");
            assert!(!session.is_empty());
            assert!(!model.is_empty());
        },
    ) else {
        return;
    };
    let mut app = test_app().await;
    let old_id = app.session_id.clone();
    let old_model = app.current_model.clone();
    add_message(&mut app, hermes_core::MessageRole::User, "previous turn");

    handled(handle_restart_command(&mut app, &["--KEEP-MODEL"]));
    assert_ne!(app.session_id, old_id);
    assert_eq!(app.current_model, old_model);
    assert!(app
        .messages
        .iter()
        .all(|message| message.content.as_deref() != Some("previous turn")));
}

#[tokio::test]
async fn copy_and_paste_report_clipboard_outcomes() {
    if run_isolated("copy_and_paste_report_clipboard_outcomes") {
        return;
    }

    let text = format!("{} full-preview-tail", "λ".repeat(300));
    let mock = format!("  {text}\n");
    let Some(_home) = isolated_home(
        "copy_and_paste_report_clipboard_outcomes",
        &[("HERMES_TEST_CLIPBOARD_TEXT", &mock)],
        |home, output| {
            assert_eq!(output.len(), 5);
            assert_eq!(output[4], "Clipboard is empty.");
            assert_eq!(
                output[0],
                "Copy skipped: no assistant message content available yet."
            );
            assert_eq!(output[1], "Copied latest assistant message (2 chars).");
            assert!(output[2].starts_with("Clipboard unavailable ("));
            assert!(output[2].ends_with("Copy directly from transcript as fallback."));
            let mut entries = fs::read_dir(home.join("pastes")).expect("read paste directory");
            let file = entries
                .next()
                .expect("one paste")
                .expect("paste entry")
                .path();
            assert!(entries.next().is_none());
            assert_eq!(fs::read_to_string(&file).expect("read paste file"), text);
            assert!(output[3].contains(&format!("  - saved: {}\n", file.display())));
            assert!(output[3].contains(&format!("  - chars: {}\n", text.chars().count())));
            assert!(output[3].contains(&format!("  - preview: {text}\n")));
        },
    ) else {
        return;
    };
    let mut app = test_app().await;
    app.messages.clear();
    add_message(&mut app, hermes_core::MessageRole::Assistant, " \t\n ");
    add_message(&mut app, hermes_core::MessageRole::User, "user-only text");

    // Keep this fixture on the path that skips accessing the real clipboard.
    assert!(app.transcript_messages().iter().all(|message| {
        message.role != hermes_core::MessageRole::Assistant
            || message
                .content
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
    }));
    handled(handle_copy_command(&mut app));
    add_message(&mut app, hermes_core::MessageRole::Assistant, "older reply");
    add_message(&mut app, hermes_core::MessageRole::Assistant, " λ🦀 ");
    add_message(&mut app, hermes_core::MessageRole::Assistant, "\n");
    add_message(&mut app, hermes_core::MessageRole::User, "follow-up");
    handled(handle_copy_command_with(&mut app, |text| {
        assert_eq!(text, "λ🦀");
        Ok(())
    }));
    handled(handle_copy_command_with(&mut app, |text| {
        assert_eq!(text, "λ🦀");
        Err(arboard::Error::ClipboardNotSupported)
    }));
    handled(handle_paste_command(&mut app, &["SHOW"]));
    handled(handle_paste_command_with(&mut app, &[], || {
        Ok("   ".to_string())
    }));
    assert!(handle_paste_command_with(&mut app, &[], || {
        Err(AgentError::Config("unavailable".to_string()))
    })
    .is_err());
}

#[tokio::test]
async fn quota_diagnostics_report_credential_names_without_values() {
    if run_isolated("quota_diagnostics_report_credential_names_without_values") {
        return;
    }

    let Some(home) = isolated_home(
        "quota_diagnostics_report_credential_names_without_values",
        &[("GOOGLE_API_KEY", "mock-key-not-for-display")],
        |_, output| {
            assert_eq!(output.len(), 2);
            let report = output[0];
            assert!(report.contains("  - active provider: google-gemini-cli\n"));
            assert!(report.contains("  - gemini creds in env: yes (GOOGLE_API_KEY)\n"));
            assert!(report.contains("  - oauth state file: missing\n"));
            assert!(!report.contains("mock-key-not-for-display"));
            assert!(!report.contains("token expiry:"));
            assert!(output[1].contains("  - oauth state file: present\n"));
            assert!(output[1].contains("  - token expiry: 2023-11-14T22:13:20+00:00"));
        },
    ) else {
        return;
    };
    let mut app = test_app().await;
    app.current_model = " Google-Gemini-CLI :gemini-test".to_string();
    handled(handle_gquota_command(&mut app, &[]).await);
    let _ = home;
    crate::auth::save_provider_auth_state(
        "google-gemini-cli",
        serde_json::json!({"expires_at_ms": 1_700_000_000_000_i64}),
    )
    .expect("save oauth state");
    handled(handle_gquota_command(&mut app, &[]).await);
}

#[tokio::test]
async fn pairing_commands_report_an_empty_store_and_unknown_devices() {
    if run_isolated("pairing_commands_report_an_empty_store_and_unknown_devices") {
        return;
    }

    let Some(home) = isolated_home(
        "pairing_commands_report_an_empty_store_and_unknown_devices",
        &[],
        |_, output| {
            assert_eq!(output.len(), 8);
            assert_eq!(
                output[0],
                "No pending devices to approve. Use `hermes pairing list` for full inventory."
            );
            assert_eq!(output[1], "Approved 0 pending device(s).");
            assert!(output[2].starts_with("Approve failed: "));
            assert_eq!(
                output[3],
                concat!(
                    "Pairing devices (deny/revoke candidates):\n",
                    "  - none\n",
                    "Revoke one with `/deny <device-id>` or purge pending with `/deny pending`."
                )
            );
            assert_eq!(output[4], "Removed 0 pending device(s).");
            assert!(output[5].starts_with("Deny failed: "));
            assert_eq!(output[6], "Approved 1 pending device(s).");
            assert!(output[7].starts_with("Failed clearing pending devices: "));
        },
    ) else {
        return;
    };
    let mut app = test_app().await;

    handled(handle_approve_command(&mut app, &[]));
    handled(handle_approve_command(&mut app, &["ALL"]));
    handled(handle_approve_command(&mut app, &["absent-device"]));
    handled(handle_deny_command(&mut app, &["LIST"]));
    handled(handle_deny_command(&mut app, &["clear-pending"]));
    handled(handle_deny_command(&mut app, &["absent-device"]));
    let store = PairingStore::open_default();
    assert!(store.list().expect("list devices").is_empty());
    store
        .save(&[crate::pairing_store::PairedDevice {
            device_id: "dev-1".to_string(),
            name: Some("phone".to_string()),
            status: PairingStatus::Pending,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            last_seen: None,
            shared_secret: None,
        }])
        .expect("seed pending device");
    handled(handle_approve_command(&mut app, &["ALL"]));
    fs::write(home.join("pairing.json"), "{invalid").expect("corrupt pairing store");
    handled(handle_deny_command(&mut app, &["pending"]));
}

#[tokio::test]
async fn mouse_status_validation_and_both_setting_forms_update_consistently() {
    if run_isolated("mouse_status_validation_and_both_setting_forms_update_consistently") {
        return;
    }

    let Some(_home) = isolated_home(
        "mouse_status_validation_and_both_setting_forms_update_consistently",
        &[("HERMES_TUI_MOUSE", "0")],
        |_, output| {
            assert_eq!(
                output,
                &[
                    "Mouse interactions: OFF (use `/mouse on` or `/mouse off`)",
                    "Usage: /mouse [on|off|toggle]",
                    "Usage: /mouse [on|off|toggle]",
                    "Mouse interactions: ON",
                    "Mouse interactions: ON (use `/mouse on` or `/mouse off`)",
                    "Mouse interactions: OFF",
                ]
            );
        },
    ) else {
        return;
    };
    let mut app = test_app().await;
    app.set_mouse_enabled(false);

    handled(handle_mouse_command(&mut app, &[]));
    for invalid in [&["SET", "invalid"][..], &["invalid"][..]] {
        handled(handle_mouse_command(&mut app, invalid));
        assert!(!app.mouse_enabled());
        assert_eq!(std::env::var("HERMES_TUI_MOUSE").as_deref(), Ok("0"));
    }

    handled(handle_mouse_command(&mut app, &["SeT", " YeS "]));
    assert!(app.mouse_enabled());
    assert_eq!(std::env::var("HERMES_TUI_MOUSE").as_deref(), Ok("1"));
    handled(handle_mouse_command(&mut app, &["STATUS"]));

    handled(handle_mouse_command(&mut app, &["toggle"]));
    assert!(!app.mouse_enabled());
    assert_eq!(std::env::var("HERMES_TUI_MOUSE").as_deref(), Ok("0"));
}

/// Re-runs one test of this module alone in a child test process with the isolation marker set,
/// because these tests change process-wide state. Returns true in the parent (which then returns)
/// once the child passed, and false inside the child, which runs the test body.
fn run_isolated(test: &str) -> bool {
    if std::env::var_os("HERMES_COVERAGE_GEN_ISOLATED").is_some() {
        return false;
    }
    let path = format!("{}::{test}", module_path!());
    let name = path
        .split_once("::")
        .map_or(path.as_str(), |(_, rest)| rest);
    let out = std::process::Command::new(std::env::current_exe().expect("test binary")) // nosemgrep: rust.lang.security.current-exe.current-exe
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env("HERMES_COVERAGE_GEN_ISOLATED", "1")
        .output()
        .expect("run the isolated test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "isolated test {name} failed:\n{stdout}\n{stderr}"
    );
    true
}

#[tokio::test]
async fn integrations_probe_and_update_command_cover_remaining_branches() {
    if run_isolated("integrations_probe_and_update_command_cover_remaining_branches") {
        return;
    }

    let Some(home) = isolated_home(
        "integrations_probe_and_update_command_cover_remaining_branches",
        &[("NO_PROXY", "127.0.0.1")],
        |_, output| {
            assert!(output[0].contains("oauth_manifest: n/a\n"));
            assert!(output[0].contains("probe: PASS ("));
            assert!(output[1].contains("probe: WARN (") && output[1].contains("status=503"));
            assert!(output[1].contains("remediation: upgrade runtime and retry auth."));
            assert!(output[2].contains("mode: check-only") && output[2].contains("v1.0.0"));
            assert!(output[3].contains("Update status") && !output[3].contains("mode: check-only"));
        },
    ) else {
        return;
    };
    let mut app = test_app().await;

    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/health"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/health"))
        .respond_with(wiremock::ResponseTemplate::new(503))
        .mount(&server)
        .await;
    std::env::set_var("CONTEXTLATTICE_ORCHESTRATOR_URL", server.uri());

    app.current_model = "ollama:llama3".to_string();
    handled(handle_integrations_command(&mut app, &["all"]).await);

    fs::write(
        home.join("oauth-gate-manifest.json"),
        r#"{"default_min_version":"99.99.99","required_oauth_provider_ids":["google-gemini-cli"]}"#,
    )
    .expect("write strict oauth gate manifest");
    app.current_model = "google-gemini-cli:gemini-test".to_string();
    handled(handle_integrations_command(&mut app, &["all"]).await);

    handled(
        handle_update_command_with(&mut app, &["--check"], async {
            Ok("  v1.0.0  ".to_string())
        })
        .await,
    );
    handled(handle_update_command_with(&mut app, &[], async { Ok("v1.0.0".to_string()) }).await);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local reject listener");
    let proxy = format!("http://{}", listener.local_addr().expect("listener addr"));
    drop(listener);
    std::env::set_var("HTTPS_PROXY", &proxy);
    std::env::remove_var("NO_PROXY");
    assert!(handle_update_command(&mut app, &[]).await.is_err());
    let fallback_calls = std::cell::Cell::new(0usize);
    let fallback = || {
        fallback_calls.set(fallback_calls.get() + 1);
        Ok("system".to_string())
    };
    let from_override = resolve_clipboard_text_with(Some("  clip  ".to_string()), fallback)
        .expect("non-empty override should bypass fallback");
    assert_eq!(from_override, "clip");
    assert_eq!(fallback_calls.get(), 0);
    for blank_or_missing in [Some(String::new()), Some("   ".to_string()), None] {
        let before = fallback_calls.get();
        let from_fallback = resolve_clipboard_text_with(blank_or_missing, fallback)
            .expect("blank or missing override should call fallback");
        assert_eq!(from_fallback, "system");
        assert_eq!(fallback_calls.get(), before + 1);
    }
    std::env::remove_var("HERMES_TEST_CLIPBOARD_TEXT");
    let _ = handle_paste_command(&mut app, &[]);

    let repair = render_integrations_repair_steps("openai", true, Some((true, "ok".into())), "ok");
    assert!(repair.contains("- oauth runtime gate: PASS (ok)"));

    handled(handle_walkthrough_command(&mut app, &["start", "quick"]));
    handled(handle_walkthrough_command(&mut app, &["reset"]));
    handled(handle_walkthrough_command(&mut app, &["reset"]));
}
