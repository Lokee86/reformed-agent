    #[test]
    fn test_acp_setup_browser_dependency_checks_reports_browser_failure() {
        let mut calls = Vec::new();
        let err = acp_setup_browser_dependency_checks(false, |command| {
            calls.push(command.to_string());
            command == "node"
        })
        .expect_err("browser dependency failure should be reported");

        assert_eq!(calls, vec!["node", "agent-browser"]);
        assert!(err.to_string().contains("browser"));
    }

    #[test]
    fn test_start_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/start"));
        let results = autocomplete("/sta");
        assert!(results.contains(&"/start"));
    }

    #[tokio::test]
    async fn mute_command_is_registered_and_points_to_the_gateway() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;

        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/mute"));
        handle_slash_command(&mut app, "/mute", &[])
            .await
            .expect("mute");
        assert!(latest_ui_assistant_text(&app).contains("reformed gateway run"));
    }

    #[test]
    fn test_pet_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/pet"));
        let results = autocomplete("/pe");
        assert!(results.contains(&"/pet"));
    }

    #[test]
    fn test_objective_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/objective"));
        let results = autocomplete("/obj");
        assert!(results.contains(&"/objective"));
    }

    #[tokio::test]
    async fn harness_command_reports_issue_backed_cockpit_and_teach_skill() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;

        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/harness"));
        assert!(autocomplete("/har").contains(&"/harness"));

        handle_slash_command(&mut app, "/harness", &["json"])
            .await
            .expect("harness json");
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("https://github.com/sheawinkler/hermes-agent-ultra/issues/702"));
        assert!(output.contains("\"teach\""));
        assert!(output.contains("\"Rust dashboard OIDC loader\""));

        handle_slash_command(&mut app, "/harness", &["skills"])
            .await
            .expect("harness skills");
        let skills_output = latest_ui_assistant_text(&app);
        assert!(skills_output.contains("\"mattpocock\""));
        assert!(skills_output.contains("\"teach\""));
    }

    #[test]
    fn test_handoff_and_subgoal_commands_are_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/handoff"));
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/subgoal"));
        let handoff_results = autocomplete("/han");
        assert!(handoff_results.contains(&"/handoff"));
        let subgoal_results = autocomplete("/sub");
        assert!(subgoal_results.contains(&"/subgoal"));
    }

    #[test]
    fn test_kanban_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/kanban"));
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/tasks"));
        let results = autocomplete("/kan");
        assert!(results.contains(&"/kanban"));
    }

    #[test]
    fn test_parse_kanban_add_defaults() {
        let input = parse_kanban_add(&["Ship", "kanban"]).expect("parse");
        assert_eq!(input.title, "Ship kanban");
        assert_eq!(input.lane, KanbanLane::Todo);
        assert_eq!(input.priority, 3);
        assert!(!input.goal_mode);
        assert_eq!(input.goal_max_turns, None);
    }

    #[test]
    fn test_parse_kanban_add_flags() {
        let input = parse_kanban_add(&[
            "Task",
            "--lane",
            "doing",
            "--priority",
            "2",
            "--assignee",
            "runner",
            "--depends",
            "K-0001,K-0002",
            "--desc",
            "note",
            "--goal",
            "--goal-max-turns",
            "7",
        ])
        .expect("parse");
        assert_eq!(input.title, "Task");
        assert_eq!(input.lane, KanbanLane::Doing);
        assert_eq!(input.priority, 2);
        assert_eq!(input.assignee.as_deref(), Some("runner"));
        assert_eq!(input.depends_on, vec!["K-0001", "K-0002"]);
        assert_eq!(input.description.as_deref(), Some("note"));
        assert!(input.goal_mode);
        assert_eq!(input.goal_max_turns, Some(7));
    }

    #[test]
    fn test_goal_alias_maps_to_objective() {
        assert_eq!(canonical_command("/goal"), "/objective");
    }

    #[test]
    fn test_golden_upstream_surface_aliases_are_registered() {
        for command in [
            "/bp",
            "/v",
            "/credits",
            "/billing",
            "/suggest",
            "/suggestions",
        ] {
            assert!(
                SLASH_COMMANDS.iter().any(|(name, _)| *name == command),
                "{command} should be registered"
            );
        }
        assert_eq!(canonical_command("/bp"), "/blueprint");
        assert_eq!(canonical_command("/v"), "/version");
        assert_eq!(canonical_command("/credits"), "/usage");
        assert_eq!(canonical_command("/billing"), "/billing");
        assert_eq!(canonical_command("/suggest"), "/suggestions");
        assert!(autocomplete("/cre").contains(&"/credits"));
        assert!(autocomplete("/bill").contains(&"/billing"));
        assert!(autocomplete("/sugg").contains(&"/suggestions"));
    }

    #[tokio::test]
    async fn suggestions_catalog_accept_and_dismiss_flow() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let _cron_provider = EnvVarGuard::set("HERMES_CRON_PROVIDER", "local");
        let mut app = build_test_app_with_stream(tmp.path()).await;

        let empty = handle_slash_command(&mut app, "/suggestions", &[])
            .await
            .expect("empty suggestions");
        assert_eq!(empty, CommandResult::Handled);
        assert!(latest_ui_assistant_text(&app).contains("No suggested automations"));

        handle_slash_command(&mut app, "/suggestions", &["catalog"])
            .await
            .expect("seed catalog");
        let seeded = latest_ui_assistant_text(&app);
        assert!(seeded.contains("Added"));
        assert!(seeded.contains("Morning briefing"));

        handle_slash_command(&mut app, "/suggest", &[])
            .await
            .expect("alias list suggestions");
        let listed = latest_ui_assistant_text(&app);
        assert!(listed.contains("Suggested automations"));
        assert!(listed.contains("Important-mail monitor"));

        let dir = app.state_root.join("cron");
        let store = hermes_cron::SuggestionStore::for_cron_dir(dir.clone());
        assert_eq!(store.path(), &dir.join("suggestions").join("catalog.json"));
        assert!(dir.starts_with(tmp.path()));
        assert!(!hermes_cron::SuggestionStore::default().path().exists());
        let original = std::fs::read(store.path()).expect("read fixture suggestions");

        for (args, expected) in [
            (&["catalog"][..], "No new catalog automations"),
            (&["accept"][..], "Usage: /suggestions accept <number|id>"),
            (&["accept", "missing"][..], "No pending suggestion matches 'missing'"),
            (&["dismiss"][..], "Usage: /suggestions dismiss <number|id>"),
            (&["dismiss", "missing"][..], "No pending suggestion matches 'missing'"),
        ] {
            let result = handle_slash_command(&mut app, "/suggestions", args)
                .await
                .expect("handle suggestion request");
            assert_eq!(result, CommandResult::Handled);
            let output = latest_ui_assistant_text(&app);
            assert!(output.contains(expected), "{args:?}: {output}");
        }
        assert_eq!(std::fs::read(store.path()).unwrap(), original);

        let mut fixture: serde_json::Value = serde_json::from_slice(&original).unwrap();
        let job = &mut fixture["suggestions"][0]["job_spec"];
        assert_eq!(job["name"], "Morning briefing");
        job["deliver"] = serde_json::json!("unavailable");
        let unsupported = serde_json::to_vec(&fixture).unwrap();
        std::fs::write(store.path(), &unsupported).unwrap();
        let result = handle_slash_command(&mut app, "/suggestions", &["accept", "1"])
            .await
            .expect("handle unsupported delivery target");
        assert_eq!(result, CommandResult::Handled);
        assert!(latest_ui_assistant_text(&app)
            .contains("cannot be scheduled: unsupported deliver target `unavailable`"));
        assert_eq!(std::fs::read(store.path()).unwrap(), unsupported);
        assert!(app.cron_scheduler.list_jobs().await.is_empty());
        std::fs::write(store.path(), original).unwrap();

        handle_slash_command(&mut app, "/suggestions", &["accept", "1"])
            .await
            .expect("accept suggestion");
        let accepted = latest_ui_assistant_text(&app);
        assert!(accepted.contains("Scheduled 'Morning briefing'"));
        let jobs = app.cron_scheduler.list_jobs().await;
        let scheduled = jobs.iter().find(|job| job.name.as_deref() == Some("Morning briefing")).unwrap();
        assert_eq!(scheduled.schedule, "0 8 * * *");
        assert_eq!(scheduled.owner, Some(crate::runtime_tool_wiring::local_cron_owner(&app.config)));
        let restarted = hermes_cron::cli_support::cron_scheduler_for_data_dir(dir);
        restarted.load_persisted_jobs().await.unwrap();
        assert_eq!(restarted.get_job(&scheduled.id).await.as_ref(), Some(scheduled));

        handle_slash_command(&mut app, "/suggestions", &["dismiss", "1"])
            .await
            .expect("dismiss suggestion");
        assert!(latest_ui_assistant_text(&app).contains("Dismissed."));

        handle_slash_command(&mut app, "/suggestions", &["clear"])
            .await
            .expect("clear suggestions");
        assert!(latest_ui_assistant_text(&app).contains("Cleared 1 resolved"));
    }

    #[tokio::test]
    async fn objective_lifecycle_pause_resume_updates_session_injection() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;

        let set_result = handle_slash_command(&mut app, "/objective", &["stabilize", "indexing"])
            .await
            .expect("set objective");
        assert_eq!(set_result, CommandResult::Handled);
        assert_eq!(app.session_objective.as_deref(), Some("stabilize indexing"));

        let pause_result =
            handle_slash_command(&mut app, "/objective", &["pause", "manual", "hold"])
                .await
                .expect("pause objective");
        assert_eq!(pause_result, CommandResult::Handled);
        assert!(app.session_objective.is_none());
        assert!(latest_ui_assistant_text(&app).contains("status=paused"));

        let resume_result = handle_slash_command(&mut app, "/objective", &["resume", "continue"])
            .await
            .expect("resume objective");
        assert_eq!(resume_result, CommandResult::Handled);
        assert_eq!(app.session_objective.as_deref(), Some("stabilize indexing"));
        assert!(latest_ui_assistant_text(&app).contains("status=active"));
    }

    #[tokio::test]
    async fn objective_wait_pid_and_unwait_update_contract() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;

        handle_slash_command(&mut app, "/objective", &["stabilize", "release"])
            .await
            .expect("set objective");

        let wait_result = handle_slash_command(
            &mut app,
            "/objective",
            &["wait", "4242", "CI", "still", "running"],
        )
        .await
        .expect("set wait pid");
        assert_eq!(wait_result, CommandResult::Handled);
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("Objective wait barrier set"));
        assert!(output.contains("pid=4242"));
        let contract = load_objective_contract()
            .expect("load contract")
            .expect("contract");
        assert_eq!(contract.waiting_on_pid, Some(4242));
        assert_eq!(contract.waiting_reason, "CI still running");

        let unwait_result = handle_slash_command(&mut app, "/goal", &["unwait"])
            .await
            .expect("unwait");
        assert_eq!(unwait_result, CommandResult::Handled);
        let contract = load_objective_contract()
            .expect("load contract")
            .expect("contract");
        assert!(contract.waiting_on_pid.is_none());
        assert!(contract.waiting_on_session.is_none());
        assert_eq!(contract.waiting_until_unix_ms, 0);
    }

    #[tokio::test]
    async fn objective_wait_supports_session_and_seconds_forms() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;

        handle_slash_command(&mut app, "/objective", &["ship", "build"])
            .await
            .expect("set objective");

        handle_slash_command(
            &mut app,
            "/objective",
            &["wait", "--session", "proc_abc", "build", "watcher"],
        )
        .await
        .expect("set session wait");
        let contract = load_objective_contract()
            .expect("load contract")
            .expect("contract");
        assert_eq!(contract.waiting_on_session.as_deref(), Some("proc_abc"));
        assert_eq!(contract.waiting_reason, "build watcher");

        handle_slash_command(
            &mut app,
            "/objective",
            &["wait", "for", "30s", "rate", "limit"],
        )
        .await
        .expect("set seconds wait");
        let contract = load_objective_contract()
            .expect("load contract")
            .expect("contract");
        assert!(contract.waiting_on_session.is_none());
        assert!(contract.waiting_until_unix_ms > crate::alpha_runtime::objective_now_unix_ms());
        assert_eq!(contract.waiting_reason, "rate limit");
        assert!(latest_ui_assistant_text(&app).contains("remaining_seconds="));
    }

    #[tokio::test]
    async fn objective_behavior_mode_can_be_switched() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;

        handle_slash_command(&mut app, "/objective", &["improve", "planner", "quality"])
            .await
            .expect("set objective");

        let mode_result = handle_slash_command(&mut app, "/objective", &["behavior", "strict"])
            .await
            .expect("set behavior");
        assert_eq!(mode_result, CommandResult::Handled);
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("mode=strict"));
        assert!(output.contains("directives:"));

        let mission_result = handle_slash_command(&mut app, "/objective", &["behavior", "sigma"])
            .await
            .expect("set behavior sigma");
        assert_eq!(mission_result, CommandResult::Handled);
        let mission_output = latest_ui_assistant_text(&app);
        assert!(mission_output.contains("mode=mission"));
    }

    #[tokio::test]
    async fn promoted_subgoal_command_supports_add_update_and_clear() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        app.set_session_objective(Some("stabilize alpha".to_string()));

        handle_subgoal_command(&mut app, &["inspect", "wallet", "drift"]).expect("subgoal add");
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("Subgoal checklist"));
        assert!(output.contains("inspect wallet drift"));
        assert!(output.contains("[ ] 1."));

        handle_subgoal_command(&mut app, &["complete", "1"]).expect("subgoal complete");
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("Updated subgoal 1 -> completed"));
        assert!(output.contains("[x] 1."));

        handle_subgoal_command(&mut app, &["clear"]).expect("subgoal clear");
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("Subgoal checklist cleared."));
    }

    #[tokio::test]
    async fn promoted_handoff_command_surfaces_usage_and_unknown_platform() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;

        handle_handoff_command(&mut app, &[]).expect("handoff usage");
        let usage = latest_ui_assistant_text(&app);
        assert!(usage.contains("Usage: /handoff <platform>"));

        handle_handoff_command(&mut app, &["pagerduty"]).expect("handoff unknown platform");
        let unknown = latest_ui_assistant_text(&app);
        assert!(unknown.contains("Unknown platform 'pagerduty'"));
    }

    #[test]
    fn test_mission_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/mission"));
        let results = autocomplete("/mis");
        assert!(results.contains(&"/mission"));
    }

    #[test]
    fn test_skins_alias_maps_to_skin() {
        assert_eq!(canonical_command("/skins"), "/skin");
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/skins"));
    }

    #[test]
    fn test_whoami_alias_maps_to_profile() {
        assert_eq!(canonical_command("/whoami"), "/profile");
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/whoami"));
        let results = autocomplete("/who");
        assert!(results.contains(&"/whoami"));
    }

    #[test]
    fn test_resume_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/resume"));
        let results = autocomplete("/res");
        assert!(results.contains(&"/resume"));
    }

    #[tokio::test]
    async fn slash_resume_skips_oneshots_when_bare_and_continues_one_as_a_new_session() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions dir");
        let snapshot = |id: &str, age_minutes: u64| {
            let path = sessions.join(format!("{id}.json"));
            std::fs::write(
                &path,
                format!(
                    r#"{{"session_info":{{"session_id":"{id}"}},"messages":[{{"role":"User","content":"hi"}}]}}"#
                ),
            )
            .expect("write snapshot");
            std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| {
                    file.set_modified(
                        std::time::SystemTime::now()
                            - std::time::Duration::from_secs(age_minutes * 60),
                    )
                })
                .expect("date snapshot");
            path
        };
        let interactive_id = "c0ffee00-0000-4000-8000-000000000001";
        let oneshot_id = "oneshot-c0ffee00-0000-4000-8000-000000000002";
        snapshot(interactive_id, 20);
        let oneshot = snapshot(oneshot_id, 10);

        handle_slash_command(&mut app, "/resume", &[])
            .await
            .expect("bare resume");
        assert_eq!(app.session_id, interactive_id);
        assert_eq!(
            app.agent.config.session_id.as_deref(),
            Some(interactive_id),
            "the agent follows the resumed session"
        );

        handle_slash_command(&mut app, "/resume", &[oneshot_id])
            .await
            .expect("resume one-shot");
        assert_eq!(app.messages.len(), 1);
        assert_ne!(app.session_id, oneshot_id);
        assert_eq!(
            app.agent.config.session_id.as_deref(),
            Some(app.session_id.as_str())
        );
        let saved = std::fs::read(&oneshot).expect("read one-shot");
        app.persist_session_snapshot(None)
            .expect("the resumed one-shot saves as a new session");
        assert_eq!(std::fs::read(&oneshot).expect("read one-shot"), saved);
    }

    #[test]
    fn test_timetravel_command_and_alias_are_registered() {
        assert!(SLASH_COMMANDS
            .iter()
            .any(|(name, _)| *name == "/timetravel"));
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/tt"));
        assert_eq!(canonical_command("/tt"), "/timetravel");
        let results = autocomplete("/time");
        assert!(results.contains(&"/timetravel"));
    }

    #[test]
    fn test_simulate_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/simulate"));
        let results = autocomplete("/sim");
        assert!(results.contains(&"/simulate"));
    }

    #[test]
    fn test_qos_and_eval_commands_are_registered() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/qos"));
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/eval"));
        let qos = autocomplete("/qo");
        assert!(qos.contains(&"/qos"));
        let eval = autocomplete("/eva");
        assert!(eval.contains(&"/eval"));
    }

    #[test]
    fn test_sessions_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/sessions"));
        let results = autocomplete("/sess");
        assert!(results.contains(&"/sessions"));
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/session"));
        assert_eq!(canonical_command("/session"), "/sessions");
        assert_eq!(canonical_command("/switch"), "/sessions");
        assert!(autocomplete("/sw").contains(&"/switch"));
    }

    #[test]
    fn test_browser_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS.iter().any(|(name, _)| *name == "/browser"));
        let results = autocomplete("/bro");
        assert!(results.contains(&"/browser"));
    }

    #[test]
    fn browser_connect_candidates_prefer_chrome_before_brave_on_linux() {
        let chrome = "/usr/bin/google-chrome";
        let brave = "/usr/bin/brave-browser";
        let candidates = chrome_debug_candidates_with(
            "Linux",
            |_| None,
            |name| match name {
                "google-chrome" => Some(chrome.to_string()),
                "brave-browser" => Some(brave.to_string()),
                _ => None,
            },
            |candidate| candidate == chrome || candidate == brave,
        );

        assert_eq!(candidates[..2], [chrome.to_string(), brave.to_string()]);
        let command =
            manual_chrome_debug_command_with_candidates(9222, "Linux", &candidates).unwrap();
        assert!(command.starts_with("/usr/bin/google-chrome --remote-debugging-port=9222"));
        assert!(command.contains("--no-first-run"));
        assert!(command.contains("--no-default-browser-check"));
    }

    #[test]
    fn browser_connect_candidates_prefer_install_path_before_later_provider_on_path() {
        let chrome = "/opt/google/chrome/chrome";
        let brave = "/usr/bin/brave-browser";
        let candidates = chrome_debug_candidates_with(
            "Linux",
            |_| None,
            |name| (name == "brave-browser").then(|| brave.to_string()),
            |candidate| candidate == chrome || candidate == brave,
        );

        assert_eq!(candidates[..2], [chrome.to_string(), brave.to_string()]);
    }

    #[test]
    fn browser_connect_candidates_include_arch_brave_and_edge_paths() {
        let brave = "/opt/brave-bin/brave";
        let edge = "/usr/bin/microsoft-edge-stable";
        let candidates = chrome_debug_candidates_with(
            "Linux",
            |_| None,
            |_| None,
            |candidate| candidate == brave || candidate == edge,
        );

        assert_eq!(candidates, vec![brave.to_string(), edge.to_string()]);
    }

    #[test]
    fn browser_connect_windows_candidates_prefer_chrome_install_before_brave_path() {
        let chrome = "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe";
        let brave = "C:\\Brave\\brave.exe";
        let candidates = chrome_debug_candidates_with(
            "Windows",
            |key| (key == "ProgramFiles").then(|| "C:\\Program Files".to_string()),
            |name| (name == "brave.exe").then(|| brave.to_string()),
            |candidate| candidate == chrome || candidate == brave,
        );

        assert_eq!(candidates[..2], [chrome.to_string(), brave.to_string()]);
        let command =
            manual_chrome_debug_command_with_candidates(9333, "Windows", &candidates).unwrap();
        assert!(command.starts_with("\"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe\" --remote-debugging-port=9333"));
        assert!(!command.contains('\''));
    }

    #[test]
    fn browser_connect_manual_command_uses_posix_quoting_for_wsl_paths() {
        let chrome = "/mnt/c/Program Files/Google/Chrome/Application/chrome.exe".to_string();
        let command =
            manual_chrome_debug_command_with_candidates(9222, "Linux", &[chrome]).unwrap();

        assert!(command.starts_with(
            "'/mnt/c/Program Files/Google/Chrome/Application/chrome.exe' --remote-debugging-port=9222"
        ));
    }

    #[test]
    fn browser_probe_base_accepts_websocket_cdp_urls() {
        assert_eq!(
            browser_http_probe_base("ws://127.0.0.1:9222/devtools/browser/abc"),
            "http://127.0.0.1:9222/devtools/browser/abc"
        );
        assert_eq!(
            browser_http_probe_base("wss://example.com/devtools/browser/abc"),
            "https://example.com/devtools/browser/abc"
        );
    }

    #[test]
    fn test_disk_cleanup_command_is_registered_and_completable() {
        assert!(SLASH_COMMANDS
            .iter()
            .any(|(name, _)| *name == "/disk-cleanup"));
        let results = autocomplete("/disk");
        assert!(results.contains(&"/disk-cleanup"));
    }

    #[test]
    fn test_p0_p1_surface_commands_registered_and_completable() {
        for command in [
            "/commands",
            "/boot",
            "/walkthrough",
            "/triage",
            "/subconscious",
            "/integrations",
            "/bundles",
            "/codex-runtime",
            "/platform",
        ] {
            assert!(
                SLASH_COMMANDS.iter().any(|(name, _)| *name == command),
                "missing slash command: {command}"
            );
        }
        assert_eq!(canonical_command("/onboard"), "/walkthrough");
        assert_eq!(canonical_command("/codex_runtime"), "/codex-runtime");
        assert!(autocomplete("/boo").contains(&"/boot"));
        assert!(autocomplete("/wal").contains(&"/walkthrough"));
        assert!(autocomplete("/tri").contains(&"/triage"));
        assert!(autocomplete("/subc").contains(&"/subconscious"));
        assert!(autocomplete("/inte").contains(&"/integrations"));
        assert!(autocomplete("/bun").contains(&"/bundles"));
        assert!(autocomplete("/codex").contains(&"/codex-runtime"));
        assert!(autocomplete("/plat").contains(&"/platform"));
    }

    #[tokio::test]
    async fn p0_walkthrough_and_integrations_commands_emit_expected_sections() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;

        handle_slash_command(&mut app, "/walkthrough", &["start", "quick"])
            .await
            .expect("walkthrough start");
        let started = latest_ui_assistant_text(&app);
        assert!(started.contains("walkthrough"));
        assert!(started.contains("Use `/walkthrough done <step-id>`"));

        handle_slash_command(&mut app, "/integrations", &["status"])
            .await
            .expect("integrations status");
        let integrations = latest_ui_assistant_text(&app);
        assert!(integrations.contains("Integration Control Plane"));
        assert!(integrations.contains("provider:"));
        assert!(integrations.contains("saved_toolset_lists: "));
    }

    #[tokio::test]
    async fn upstream_parity_bundles_command_lists_skill_bundles() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        let bundle_dir = app.state_root.join("skill-bundles");
        std::fs::create_dir_all(&bundle_dir).expect("create bundle dir");
        std::fs::write(
            bundle_dir.join("review-pack.yaml"),
            "name: Review Pack\ndescription: Review plus Rust checks\nskills:\n  - code-review\n  - rust-code-quality\n",
        )
        .expect("write bundle");

        handle_slash_command(&mut app, "/bundles", &[])
            .await
            .expect("bundles");
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("Skill Bundles (1 installed):"));
        assert!(output.contains("/review-pack"));
        assert!(output.contains("code-review"));
    }

    #[tokio::test]
    async fn upstream_parity_codex_runtime_persists_auto_without_codex_binary() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        std::fs::write(
            app.state_root.join("config.yaml"),
            "model:\n  provider: openai\n  default: dynamic\n  openai_runtime: codex_app_server\n",
        )
        .expect("write config");

        handle_slash_command(&mut app, "/codex-runtime", &["auto"])
            .await
            .expect("codex runtime");
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("openai_runtime: codex_app_server -> auto"));
        let updated = std::fs::read_to_string(app.state_root.join("config.yaml")).expect("config");
        assert!(updated.contains("openai_runtime: auto"));
    }

    #[tokio::test]
    async fn upstream_parity_platform_command_lists_cli_platform_state() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        let mut config = GatewayConfig::default();
        config.platforms.insert(
            "telegram".to_string(),
            hermes_config::PlatformConfig {
                enabled: true,
                token: Some("secret-token".to_string()),
                ..Default::default()
            },
        );
        app.config = std::sync::Arc::new(config);

        handle_slash_command(&mut app, "/platform", &["list"])
            .await
            .expect("platform list");
        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("Gateway platforms"));
        assert!(output.contains("telegram: enabled=true token=configured"));
        assert!(!output.contains("secret-token"));

        handle_slash_command(&mut app, "/platform", &["pause", "telegram"])
            .await
            .expect("platform pause");
        assert!(latest_ui_assistant_text(&app).contains("running gateway process"));
    }

    #[tokio::test]
    async fn p0_compress_rules_set_and_apply_updates_runtime_env() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        std::env::remove_var("HERMES_TUI_MAX_ASSISTANT_RENDER_LINES");

        handle_slash_command(
            &mut app,
            "/compress",
            &["rules", "set", "user", "assistant_lines", "320"],
        )
        .await
        .expect("compress rules set user");
        let set_output = latest_ui_assistant_text(&app);
        assert!(set_output.contains("Updated user compression rule"));
        assert!(set_output.contains("assistant_lines=320"));

        handle_slash_command(&mut app, "/compress", &["rules", "apply"])
            .await
            .expect("compress rules apply");
        let applied = latest_ui_assistant_text(&app);
        assert!(applied.contains("Applied compression policy to runtime env"));
        assert_eq!(
            std::env::var("HERMES_TUI_MAX_ASSISTANT_RENDER_LINES")
                .ok()
                .as_deref(),
            Some("320")
        );
    }

    #[tokio::test]
    async fn compression_prioritises_an_explicit_phrase_outside_recent_history() {
        use hermes_core::Message;
        let home = tempfile::tempdir().unwrap();
        let mut app = build_test_app_with_stream(home.path()).await;
        let mut transcript = vec![Message::user("First draft. Keep Blue Sky in June.")];
        for i in 0..20 {
            transcript.extend([Message::user(format!("Update {i}")), Message::assistant("Done")]);
        }
        for (args, expected) in [(vec![], false), (vec!["blue", "sky"], true)] {
            app.messages = transcript.clone();
            handle_slash_command(&mut app, "/compress", &args).await.unwrap();
            let summary = app.messages[0].content.as_deref().unwrap();
            assert_eq!(summary.contains("Blue Sky in June"), expected, "{summary}");
        }
    }

    #[tokio::test]
    async fn compression_rules_status_and_recommend_report_the_current_transcript() {
        use hermes_core::Message;

        if !crate::isolated_test_profile::enter(
            "commands::tests::compression_rules_status_and_recommend_report_the_current_transcript",
        ) {
            return;
        }
        let home = hermes_config::hermes_home();
        std::fs::create_dir(home.join(".git")).unwrap();
        let mut app = build_test_app_with_stream(&home).await;
        handle_slash_command(&mut app, "/compress", &["rules", "status"])
            .await
            .unwrap();
        let status = latest_ui_assistant_text(&app);
        assert!(status.contains("user: not configured"));
        assert!(status.contains("project: not configured"));
        assert!(status.contains("merged:\n  - max_assistant_render_lines=260"));

        app.messages = vec![Message::assistant("Short response"); 6];
        app.messages.extend([
            Message::tool_result("first", "First result"),
            Message::tool_result("second", "Second result"),
        ]);
        handle_slash_command(&mut app, "/compress", &["rules", "recommend"])
            .await
            .unwrap();
        let recommendation = latest_ui_assistant_text(&app);
        for line in [
            "assistant_lines: 260 -> 220",
            "tool_lines: 180 -> 160",
            "tool_line_chars: 600 -> 600",
            "tool_total_chars: 48000 -> 40000",
        ] {
            assert!(recommendation.lines().any(|row| row == line), "{recommendation}");
        }
        assert!(!home.join("compression/user-rules.json").exists());
        assert!(!home.join(".reformed-agent/compression-rules.json").exists());
    }

    #[tokio::test]
    async fn compression_rules_reject_invalid_edits_without_changing_saved_limits() {
        if !crate::isolated_test_profile::enter(
            "commands::tests::compression_rules_reject_invalid_edits_without_changing_saved_limits",
        ) {
            return;
        }
        let home = hermes_config::hermes_home();
        let file = home.join("compression/user-rules.json");
        let saved = br#"{"max_assistant_render_lines":310}"#;
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, saved).unwrap();
        let mut app = build_test_app_with_stream(&home).await;
        let usage = "Usage: /compress rules set <user|project> <key> <value>";
        let plane = "Plane must be `user` or `project`.";
        let cases: &[(&[&str], &str)] = &[
            (&["rules", "set"], usage),
            (&["rules", "set", "user"], usage),
            (&["rules", "set", "user", "assistant_lines"], usage),
            (&["rules", "set", "global", "assistant_lines", "200"], plane),
            (&["rules", "clear"], "Usage: /compress rules clear <user|project>"),
            (&["rules", "clear", "global"], plane),
            (&["rules", "unknown"], "Usage: /compress rules [status|preview|recommend|"),
        ];
        for &(args, expected) in cases {
            app.ui_messages.clear();
            assert_eq!(
                handle_slash_command(&mut app, "/compress", args).await.unwrap(),
                CommandResult::Handled
            );
            let reply = latest_ui_assistant_text(&app);
            assert!(reply.contains(expected), "{args:?}: {reply}");
            assert_eq!(std::fs::read(&file).unwrap(), saved);
        }
        let invalid = handle_slash_command(
            &mut app,
            "/compress",
            &["rules", "set", "user", "assistant_lines", "many"],
        )
        .await;
        assert!(matches!(invalid, Err(AgentError::Config(message)) if message == "Invalid value 'many' (expected positive integer)."));
        assert_eq!(std::fs::read(&file).unwrap(), saved);

        std::fs::create_dir(home.join(".git")).unwrap();
        let project_dir = home.join(".reformed-agent");
        std::fs::write(&project_dir, b"existing file").unwrap();
        let result = handle_slash_command(
            &mut app,
            "/compress",
            &["rules", "set", "project", "assistant_lines", "200"],
        )
        .await;
        assert!(matches!(result, Err(AgentError::Io(message))
            if message.starts_with("Failed to create ") && message.contains(".reformed-agent")));
        assert_eq!(std::fs::read(&project_dir).unwrap(), b"existing file");
        assert_eq!(std::fs::read(&file).unwrap(), saved);
    }

    #[tokio::test]
    async fn compression_recommends_limits_for_compact_verbose_and_long_transcripts() {
        use hermes_core::Message;

        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        let base = CompressionRenderPolicy::builtin_defaults();
        let limits = |policy: CompressionRenderPolicy| {
            [
                policy.max_assistant_render_lines,
                policy.max_tool_output_lines,
                policy.max_tool_output_line_chars,
                policy.max_tool_output_total_chars,
            ]
        };

        app.messages = vec![Message::assistant("Short response"); 6];
        app.messages.extend([
            Message::tool_result("fixture-1", "First result"),
            Message::tool_result("fixture-2", "Second result"),
            Message::assistant_with_tool_calls(None, Vec::new()),
        ]);
        assert_eq!(
            limits(recommend_compression_policy_for_app(&app, &base)),
            [220, 160, 600, 40_000]
        );

        let assistant = format!("{}\n", "é".repeat(161)).repeat(61);
        app.messages = vec![Message::assistant(assistant); 6];
        assert_eq!(
            limits(recommend_compression_policy_for_app(&app, &base)),
            [320, 180, 720, 48_000]
        );

        let tool = format!("{}\n", "x".repeat(721)).repeat(121);
        app.messages.extend([
            Message::tool_result("fixture-1", &tool),
            Message::tool_result("fixture-2", &tool),
        ]);
        assert_eq!(
            limits(recommend_compression_policy_for_app(&app, &base)),
            [320, 260, 920, 96_000]
        );

        app.messages.extend(vec![Message::user("Earlier user turn"); 131]);
        assert_eq!(
            limits(recommend_compression_policy_for_app(&app, &base)),
            [320, 260, 920, 96_000]
        );
        app.messages.push(Message::user("One more user turn"));
        assert_eq!(
            limits(recommend_compression_policy_for_app(&app, &base)),
            [240, 260, 920, 64_000]
        );
    }

    #[tokio::test]
    async fn compression_autotune_dry_run_apply_and_clear_manage_the_user_plane() {
        let _guard = test_env_lock::lock_async().await;
        let keys = [
            "HERMES_TUI_MAX_ASSISTANT_RENDER_LINES",
            "HERMES_TUI_MAX_TOOL_OUTPUT_LINES",
            "HERMES_TUI_MAX_TOOL_OUTPUT_LINE_CHARS",
            "HERMES_TUI_MAX_TOOL_OUTPUT_TOTAL_CHARS",
        ];
        let inherited = keys.map(std::env::var_os);
        let tmp = tempdir().expect("tempdir");
        let home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        app.messages.clear();
        let path = tmp.path().join("compression/user-rules.json");
        let before = keys.map(std::env::var_os);
        let (current, _, _) = merged_compression_policy();
        let limits = [
            current.max_assistant_render_lines,
            current.max_tool_output_lines,
            current.max_tool_output_line_chars,
            current.max_tool_output_total_chars,
        ];

        handle_slash_command(&mut app, "/compress", &["rules", "autotune"])
            .await
            .expect("dry-run autotune");
        assert!(latest_ui_assistant_text(&app).contains("Dry-run only"));
        assert!(!path.exists());
        assert_eq!(keys.map(std::env::var_os), before);

        handle_slash_command(
            &mut app,
            "/compress",
            &["rules", "autotune", "apply", "global"],
        )
        .await
        .expect("reject unknown rule plane");
        assert!(latest_ui_assistant_text(&app).contains("Plane must be `user` or `project`"));
        assert!(!path.exists());
        assert_eq!(keys.map(std::env::var_os), before);

        handle_slash_command(&mut app, "/compress", &["rules", "autotune", "apply"])
            .await
            .expect("apply autotune to default user plane");
        assert!(latest_ui_assistant_text(&app).contains("Autotune applied to user plane"));
        let saved = load_compression_plane(&path).expect("persist the user plane");
        assert_eq!(
            [
                saved.max_assistant_render_lines,
                saved.max_tool_output_lines,
                saved.max_tool_output_line_chars,
                saved.max_tool_output_total_chars,
            ],
            limits.map(Some)
        );
        for (key, value) in keys.into_iter().zip(limits) {
            assert_eq!(std::env::var(key).unwrap(), value.to_string());
        }

        for expected in ["Cleared user plane rules", "user plane rules already clear"] {
            handle_slash_command(&mut app, "/compress", &["rules", "clear", "user"])
                .await
                .expect("clear user plane");
            assert!(latest_ui_assistant_text(&app).contains(expected));
            assert!(!path.exists());
        }
        drop(app);
        drop(home_guard);
        assert_eq!(keys.map(std::env::var_os), inherited);
    }

    #[tokio::test]
    async fn compress_command_reports_before_after_message_and_token_summary() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        app.messages = (0..6)
            .map(|idx| hermes_core::Message::user(format!("message-{idx} {}", "x".repeat(80))))
            .collect();

        handle_slash_command(&mut app, "/compress", &[])
            .await
            .expect("compress command");

        let output = latest_ui_assistant_text(&app);
        assert!(output.contains("Compressed:"));
        assert!(output.contains("6 → 3 messages"));
        assert!(output.contains("tokens"));
        assert!(output.contains("removed 4 messages, kept 2"));
    }

    #[tokio::test]
    async fn compress_command_keeps_each_tool_result_with_its_call() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        let call = hermes_core::ToolCall {
            id: "call_heron".to_string(),
            function: hermes_core::FunctionCall {
                name: "read_file".to_string(),
                arguments: r#"{"path":"field-notes.md"}"#.to_string(),
            },
            extra_content: None,
        };
        // Keeping the last 2 messages alone would cut between the call and
        // its result.
        app.messages = vec![
            hermes_core::Message::user("where did the heron nest"),
            hermes_core::Message::assistant("under the willow bridge"),
            hermes_core::Message::user("check the field notes"),
            hermes_core::Message::assistant_with_tool_calls(None, vec![call]),
            hermes_core::Message::tool_result("call_heron", "heron: willow bridge"),
            hermes_core::Message::assistant("the notes agree"),
        ];

        handle_slash_command(&mut app, "/compress", &[])
            .await
            .expect("compress command");

        for (i, msg) in app.messages.iter().enumerate() {
            if msg.role == hermes_core::MessageRole::Tool {
                let called = app.messages[..i]
                    .iter()
                    .flat_map(|m| m.tool_calls.iter().flatten())
                    .any(|c| Some(c.id.as_str()) == msg.tool_call_id.as_deref());
                assert!(called, "tool result without its call: {:?}", app.messages);
            }
        }
        assert!(latest_ui_assistant_text(&app).contains("6 → 5 messages"));

        // Only the kept block is left, so a second /compress changes nothing.
        handle_slash_command(&mut app, "/compress", &[])
            .await
            .expect("second compress command");
        assert!(latest_ui_assistant_text(&app).contains("Nothing to compress (5 messages)."));
    }

    /// Search `app`'s sessions.db as `session_search` does, offline: without
    /// a summary key each result shows the matched session's own turns.
    async fn search_sessions(app: &App, query: Option<&str>) -> serde_json::Value {
        use hermes_tools::SessionSearchBackend;
        let _key = EnvVarGuard::set("HERMES_SESSION_SEARCH_SUMMARY_API_KEY", " ");
        let _url = EnvVarGuard::set("HERMES_SESSION_SEARCH_SUMMARY_BASE_URL", "http://127.0.0.1:9");
        let db = app.state_root.join("sessions.db");
        let backend = hermes_tools::SqliteSessionSearchBackend::new(db.to_str().expect("utf-8"))
            .expect("open session search");
        let found = backend
            .search(query, None, 5, None)
            .await
            .expect("session search");
        serde_json::from_str(&found).expect("search json")
    }

    #[tokio::test]
    async fn compress_command_keeps_the_compressed_turns_searchable_under_the_session() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        app.session_id = "c0ffee00-0000-4000-8000-000000000003".to_string();
        app.messages = vec![
            hermes_core::Message::user("where did the heron nest"),
            hermes_core::Message::assistant("under the willow bridge"),
            hermes_core::Message::user("and the kingfisher"),
            hermes_core::Message::assistant("beside the old mill"),
            hermes_core::Message::user("and the otter"),
            hermes_core::Message::assistant("in the reeds"),
        ];
        app.persist_session_snapshot(None).expect("save session");

        handle_slash_command(&mut app, "/compress", &[])
            .await
            .expect("compress command");
        // A later autosave must not drop the compressed turns.
        app.persist_session_snapshot(None)
            .expect("save compressed session");

        let found = search_sessions(&app, Some("willow")).await;
        assert_eq!(found["count"], 1);
        assert_eq!(found["results"][0]["session_id"], app.session_id.as_str());
        let summary = found["results"][0]["summary"].as_str().expect("summary");
        assert!(summary.contains("willow"), "{summary}");

        let recent = search_sessions(&app, None).await;
        assert_eq!(recent["count"], 1, "the session is listed once");
        assert_eq!(recent["results"][0]["session_id"], app.session_id.as_str());
    }

    #[tokio::test]
    async fn compressed_agent_runs_keep_the_replaced_turns_searchable_under_the_session() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let mut app = build_test_app_with_stream(tmp.path()).await;
        app.session_id = "c0ffee00-0000-4000-8000-000000000004".to_string();
        let first = vec![
            hermes_core::Message::user("where did the heron nest"),
            hermes_core::Message::assistant("under the willow bridge"),
        ];
        app.apply_agent_result_and_persist(hermes_core::AgentResult {
            messages: first.clone(),
            finished_naturally: true,
            total_turns: 1,
            ..Default::default()
        })
        .expect("save first run");

        let mut replaced = first;
        replaced.push(hermes_core::Message::user("and the kingfisher"));
        app.apply_agent_result_and_persist(hermes_core::AgentResult {
            messages: vec![
                hermes_core::Message::system("summary"),
                hermes_core::Message::user("and the kingfisher"),
                hermes_core::Message::assistant("beside the old mill"),
            ],
            finished_naturally: true,
            total_turns: 1,
            native_memory: None,
            compressed_transcripts: vec![replaced],
            ..Default::default()
        })
        .expect("save compressed run");

        for query in ["willow", "mill", "kingfisher"] {
            let found = search_sessions(&app, Some(query)).await;
            assert_eq!(found["count"], 1, "{query}");
            assert_eq!(
                found["results"][0]["session_id"],
                app.session_id.as_str(),
                "{query}"
            );
            let summary = found["results"][0]["summary"].as_str().expect("summary");
            assert!(summary.contains(query), "{query}: {summary}");
        }

        let recent = search_sessions(&app, None).await;
        assert_eq!(recent["count"], 1, "the session is listed once");
        assert_eq!(recent["results"][0]["session_id"], app.session_id.as_str());
    }

    #[tokio::test]
    async fn recent_sessions_reach_past_a_much_compressed_conversation() {
        let _guard = test_env_lock::lock_async().await;
        let tmp = tempdir().expect("tempdir");
        let _home_guard = TempHomeGuard::new(tmp.path());
        let app = build_test_app_with_stream(tmp.path()).await;
        let persistence = hermes_agent::SessionPersistence::new(&app.state_root);
        let turn = |text: &str| vec![hermes_core::Message::user(text)];
        persistence
            .persist_session("older", &turn("an older chat"), None, None, None, None)
            .expect("save older");
        // More compressions than the 45 rows recent mode used to scan.
        let compressed: Vec<_> = (0..60).map(|n| turn(&format!("turn {n}"))).collect();
        persistence
            .persist_session_after_compression("busy", &compressed, &turn("latest"), None, None, None)
            .expect("save busy");

        let recent = search_sessions(&app, None).await;
        let listed: Vec<&str> = recent["results"]
            .as_array()
            .expect("results")
            .iter()
            .filter_map(|result| result["session_id"].as_str())
            .collect();
        assert_eq!(listed, ["busy", "older"]);
    }
