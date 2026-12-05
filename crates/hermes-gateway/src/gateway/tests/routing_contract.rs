use super::*;

#[tokio::test]
async fn streaming_preview_and_final_reply_keep_the_incoming_thread() {
    let sends = Arc::new(Mutex::new(Vec::new()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gateway = Gateway::new(
        Arc::new(SessionManager::new(SessionConfig::default())),
        dm_manager,
        GatewayConfig {
            streaming_enabled: true,
            ..GatewayConfig::default()
        },
    );
    gateway
        .register_adapter(
            "test",
            Arc::new(ThreadOptionTestAdapter {
                sends: sends.clone(),
            }),
        )
        .await;
    let preview = "The timetable and the first section of the workshop outline are ready.";
    let observed = sends.clone();
    gateway
        .set_streaming_handler(Arc::new(move |_, on_chunk| {
            let observed = observed.clone();
            Box::pin(async move {
                on_chunk(preview.to_owned());
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while {
                        let sends = observed.lock().unwrap();
                        !sends.iter().any(|send| send.1 == preview)
                    } {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the preview reached the adapter during the turn");
                Ok("The complete workshop outline is ready.".to_owned())
            })
        }))
        .await;
    let mut input = test_incoming("Prepare the workshop outline");
    input.thread_id = Some("workshop-thread".into());

    gateway.route_message(&input).await.unwrap();

    assert_eq!(gateway.stream_manager().active_stream_count().await, 0);
    let sends = sends.lock().unwrap();
    let deliveries: Vec<_> = sends
        .iter()
        .map(|(chat, text, thread, notify)| {
            (chat.as_str(), text.as_str(), thread.as_deref(), *notify)
        })
        .collect();
    assert_eq!(
        deliveries,
        [
            ("chat1", "...", Some("workshop-thread"), false),
            ("chat1", preview, Some("workshop-thread"), false),
            (
                "chat1",
                "The complete workshop outline is ready.",
                Some("workshop-thread"),
                true,
            ),
        ]
    );
}

#[tokio::test]
async fn provider_errors_keep_their_details_and_notify_the_incoming_thread() {
    let sends = Arc::new(Mutex::new(Vec::new()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gateway = Gateway::new(
        Arc::new(SessionManager::new(SessionConfig::default())),
        dm_manager,
        GatewayConfig::default(),
    );
    gateway
        .register_adapter(
            "test",
            Arc::new(ThreadOptionTestAdapter {
                sends: sends.clone(),
            }),
        )
        .await;
    type ErrorCase = (&'static str, fn() -> GatewayError);
    let cases: [ErrorCase; 4] = [
        ("ConnectionFailed", || {
            GatewayError::ConnectionFailed("provider unavailable".into())
        }),
        ("Auth", || GatewayError::Auth("sign-in required".into())),
        ("RateLimited", || GatewayError::RateLimited {
            retry_after_secs: Some(9),
        }),
        ("SessionExpired", || {
            GatewayError::SessionExpired("conversation window elapsed".into())
        }),
    ];
    for (variant, fail) in cases {
        gateway
            .set_message_handler(Arc::new(move |_| Box::pin(async move { Err(fail()) })))
            .await;
        let mut input = test_incoming("Prepare the workshop outline");
        input.thread_id = Some("workshop-thread".into());

        let error = gateway.route_message(&input).await.unwrap_err();
        let expected = fail();
        assert_eq!(
            std::mem::discriminant(&error),
            std::mem::discriminant(&expected)
        );
        let detail = expected.to_string();
        assert_eq!(error.to_string(), detail);
        let mut sends = sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "{variant}");
        let (chat, notice, thread, _) = sends.pop().unwrap();
        assert_eq!(chat, "chat1");
        assert_eq!(thread.as_deref(), Some("workshop-thread"));
        assert!(notice.contains(&format!("error ({variant})")));
        assert!(notice.contains(&detail));
        assert!(notice.contains("/reset"));
    }
}

#[tokio::test]
async fn gateway_reports_background_cancellation_and_its_status() {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gateway = Gateway::new(
        Arc::new(SessionManager::new(SessionConfig::default())),
        dm_manager,
        GatewayConfig::default(),
    );
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: messages.clone(),
            }),
        )
        .await;
    gateway
        .background_tasks
        .submit_with_id("bg-workshop".into(), "Prepare the timetable".into())
        .unwrap();

    for command in [
        "/background cancel bg-workshop",
        "/background status bg-workshop",
        "/background cancel bg-workshop",
    ] {
        gateway
            .route_message(&test_incoming(command))
            .await
            .unwrap();
    }

    assert_eq!(
        gateway.background_tasks.get_status("bg-workshop"),
        Some(TaskStatus::Cancelled)
    );
    let messages = messages.lock().unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>(),
        [
            "Cancelled background task bg-workshop",
            "Task bg-workshop was cancelled",
            "Task bg-workshop was not running or not found",
        ]
    );
}

#[tokio::test]
async fn quick_aliases_send_the_expected_reply_and_preserve_arguments() {
    let cases = [
        (
            "later",
            " /queue ",
            "review the notes",
            "🧵 Queued follow-up for the active session: review the notes",
        ),
        (
            "guide",
            "/steer",
            "use the draft",
            "🧭 Steering instruction accepted: use the draft",
        ),
        (
            "modelpick",
            "/model",
            "fixture-model",
            "🔀 Model switch alias parsed: fixture-model",
        ),
        (
            "label",
            "/title",
            "Review notes",
            "🏷 Session title set to: Review notes",
        ),
        (
            "showlabel",
            "/title",
            "",
            "Quick command `showlabel` routed to `/title`.",
        ),
        (
            "empty",
            " ",
            "",
            "Quick command `empty` has no target defined.",
        ),
        ("fresh", "/new", "", "🆕 New conversation started."),
        ("detail", "/verbose", "", "📝 Verbose mode toggled."),
        (
            "thinkmore",
            "/reasoning",
            "",
            "🧠 Reasoning display toggled.",
        ),
        ("usageinfo", "/usage", "", "Usage statistics will be shown."),
        ("compact", "/compress", "", "📦 Context compressed."),
        ("halt", "/stop", "", "⏹ Agent stopped."),
        (
            "speed",
            "/fast",
            "off",
            "⚡ Priority processing disabled for this gateway session.",
        ),
    ];
    let mut config = GatewayConfig::default();
    for (name, target, _, _) in cases {
        config.quick_commands.insert(
            name.to_owned(),
            QuickCommandConfig {
                kind: "alias".to_owned(),
                target: Some(target.to_owned()),
                ..Default::default()
            },
        );
    }
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let gateway = Gateway::with_defaults(sessions, config);
    let messages = Arc::new(Mutex::new(Vec::new()));
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: messages.clone(),
            }),
        )
        .await;

    for (index, (name, _, arguments, expected)) in cases.into_iter().enumerate() {
        let command = format!("/{name} {arguments}");
        let command = command.trim_end();
        let incoming = test_incoming(command);
        let outcome = gateway
            .execute_slash_command(
                &incoming,
                "fixture-session",
                command,
                handle_command(command),
                None,
                None,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, SlashCommandOutcome::Handled), "{command}");
        let messages = messages.lock().unwrap();
        assert_eq!(messages.len(), index + 1, "{command}");
        assert_eq!(messages[index].0, incoming.chat_id, "{command}");
        assert_eq!(messages[index].1, expected, "{command}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn quick_exec_reports_stdout_stderr_and_empty_output() {
    let cases = [
        (
            "report",
            r"printf 'report ready\n'; printf 'a secondary note\n' >&2",
            "report ready",
        ),
        (
            "unavailable",
            r"printf 'the report is unavailable\n' >&2; exit 1",
            "the report is unavailable",
        ),
        (
            "empty_report",
            "exit 0",
            "Quick command completed with no output.",
        ),
    ];
    let mut config = GatewayConfig::default();
    for (name, command, _) in cases {
        config.quick_commands.insert(
            name.into(),
            QuickCommandConfig {
                kind: "exec".into(),
                command: Some(command.into()),
                timeout_secs: Some(5),
                ..QuickCommandConfig::default()
            },
        );
    }
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gateway = Gateway::new(
        Arc::new(SessionManager::new(SessionConfig::default())),
        dm_manager,
        config,
    );
    let sends = Arc::new(Mutex::new(Vec::new()));
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: sends.clone(),
            }),
        )
        .await;
    for (name, _, expected) in cases {
        gateway
            .route_message(&test_incoming(format!("/{name}")))
            .await
            .unwrap();
        let mut sends = sends.lock().unwrap();
        assert_eq!(sends.pop(), Some(("chat1".into(), expected.into())));
        assert!(sends.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn quick_command_explains_unsupported_configured_types() {
    let mut config = GatewayConfig::default();
    config.quick_commands.insert(
        "report".into(),
        QuickCommandConfig {
            kind: " schedule ".into(),
            ..QuickCommandConfig::default()
        },
    );
    let gateway = Gateway::with_defaults(
        Arc::new(SessionManager::new(SessionConfig::default())),
        config,
    );
    assert_eq!(
        gateway
            .resolve_quick_command("/report")
            .await
            .unwrap()
            .as_deref(),
        Some("Quick command `report` has unsupported type `schedule`.")
    );
    assert!(gateway
        .resolve_quick_command("/missing")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn slash_dispatch_forwards_learning_prompts_and_replies_with_insights() {
    let gateway = Gateway::with_defaults(
        Arc::new(SessionManager::new(SessionConfig::default())),
        GatewayConfig::default(),
    );
    let messages = Arc::new(Mutex::new(Vec::new()));
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: messages.clone(),
            }),
        )
        .await;

    let lesson = "Keep completed tasks in the notes.";
    let command = format!("/learn {lesson}");
    let result = handle_command(&command);
    let GatewayCommandResult::ForwardPrompt { prompt } = &result else {
        panic!("the learn command must produce a prompt");
    };
    let expected_prompt = prompt.clone();
    assert!(expected_prompt.contains(lesson));
    let outcome = gateway
        .execute_slash_command(
            &test_incoming(&command),
            "fixture-session",
            &command,
            result,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(
        matches!(outcome, SlashCommandOutcome::ForwardToAgent { message }
        if message == expected_prompt)
    );
    assert!(messages.lock().unwrap().is_empty());

    let command = "/insights";
    let outcome = gateway
        .execute_slash_command(
            &test_incoming(command),
            "fixture-session",
            command,
            handle_command(command),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, SlashCommandOutcome::Handled));
    assert_eq!(
        *messages.lock().unwrap(),
        [(
            "chat1".to_owned(),
            "📌 Conversation insights will be shown here.".to_owned(),
        )]
    );
}

#[tokio::test]
async fn smart_routing_keeps_an_explicit_session_model_and_uses_defaults_for_new_sessions() {
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let gateway = Gateway::new(
        sessions.clone(),
        DmManager::with_ignore_behavior(),
        GatewayConfig {
            model: Some("fixture:configured-model".into()),
            ..GatewayConfig::default()
        },
    );
    assert!(Arc::ptr_eq(gateway.session_manager(), &sessions));
    assert_eq!(
        gateway.config().model.as_deref(),
        Some("fixture:configured-model")
    );
    assert_eq!(
        gateway.load_smart_model_routing("quick summary").as_deref(),
        Some("fixture:configured-model")
    );
    assert!(gateway.load_smart_model_routing("hello").is_none());

    let session = sessions.compose_session_key("test", "second-chat", "user1");
    gateway
        .maybe_apply_smart_model_routing(&session, "hello")
        .await;
    assert!(gateway.runtime_state.read().await.get(&session).is_none());
    *gateway.default_model.write().await = None;
    gateway
        .maybe_apply_smart_model_routing(&session, "analyze the fixture")
        .await;
    assert_eq!(
        gateway.runtime_state.read().await[&session]
            .model
            .as_deref(),
        Some("fixture:configured-model")
    );

    gateway
        .merge_request_runtime_overrides(
            "test",
            "second-chat",
            "user1",
            Some("fixture:explicit-model".into()),
            None,
            None,
        )
        .await;
    *gateway.default_model.write().await = Some("fixture:new-default".into());
    gateway
        .maybe_apply_smart_model_routing(&session, "refactor the fixture")
        .await;
    assert_eq!(
        gateway.runtime_state.read().await[&session]
            .model
            .as_deref(),
        Some("fixture:explicit-model")
    );
    let new_session = sessions.compose_session_key("test", "third-chat", "user1");
    gateway
        .maybe_apply_smart_model_routing(&new_session, "refactor the fixture")
        .await;
    assert_eq!(
        gateway.runtime_state.read().await[&new_session]
            .model
            .as_deref(),
        Some("fixture:new-default")
    );
}

#[tokio::test]
async fn background_start_does_not_leave_a_running_task_on_error() {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let mut dm_manager = DmManager::with_pair_behavior();
    dm_manager.authorize_user("user1");
    let gateway = Gateway::new(
        Arc::new(SessionManager::new(SessionConfig::default())),
        dm_manager,
        GatewayConfig::default(),
    );
    gateway
        .register_adapter(
            "test",
            Arc::new(TestAdapter {
                messages: messages.clone(),
            }),
        )
        .await;
    let input = test_incoming("/background prepare timetable");

    let error = gateway.route_message(&input).await.unwrap_err();
    assert!(
        matches!(error, GatewayError::Platform(message) if message == "No message handler configured")
    );
    assert!(gateway.background_tasks.list_tasks().is_empty());
    assert!(messages.lock().unwrap().is_empty());

    gateway
        .set_message_handler(Arc::new(|_| {
            Box::pin(async { Ok("fixture result".into()) })
        }))
        .await;
    gateway
        .register_adapter(
            "test",
            Arc::new(FailingSendAdapter {
                messages: messages.clone(),
                error: "fixture acknowledgement failed",
            }),
        )
        .await;
    let error = gateway.route_message(&input).await.unwrap_err();
    assert!(error.to_string().contains("fixture acknowledgement failed"));
    let tasks = gateway.background_tasks.list_tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].1, TaskStatus::Cancelled);
    assert_eq!(tasks[0].2, "prepare timetable");
    assert!(!messages.lock().unwrap().is_empty());
}

#[tokio::test]
async fn gateway_prompt_and_media_hints_avoid_inserting_empty_context() {
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let gateway = Gateway::new(
        sessions,
        DmManager::with_ignore_behavior(),
        GatewayConfig::default(),
    );
    let root = tempfile::tempdir().unwrap();
    let prompt = root.path().join("ephemeral.txt");
    assert!(gateway.load_ephemeral_system_prompt(&prompt).is_none());
    std::fs::write(&prompt, "  \n").unwrap();
    assert!(gateway.load_ephemeral_system_prompt(&prompt).is_none());
    std::fs::write(&prompt, "  Fixture prompt\n").unwrap();
    assert_eq!(
        gateway.load_ephemeral_system_prompt(&prompt).as_deref(),
        Some("Fixture prompt")
    );
    assert_eq!(
        gateway.enrich_message_with_vision("plain text"),
        "plain text"
    );
    assert_eq!(
        gateway.enrich_message_with_vision("See https://example.invalid/chart.png"),
        "[vision_candidate]\nSee https://example.invalid/chart.png"
    );
    assert_eq!(
        gateway.enrich_message_with_transcription("plain text"),
        "plain text"
    );
    assert_eq!(
        gateway.enrich_message_with_transcription("See recording.m4a"),
        "[transcription_candidate]\nSee recording.m4a"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn process_watcher_delivers_lines_and_surfaces_absent_or_invalid_stdout() {
    use std::process::Stdio;

    let gateway = Gateway::new(
        Arc::new(SessionManager::new(SessionConfig::default())),
        DmManager::with_ignore_behavior(),
        GatewayConfig::default(),
    );
    let lines = Arc::new(Mutex::new(Vec::new()));
    let captured = lines.clone();
    let on_output: Arc<dyn Fn(String) + Send + Sync> =
        Arc::new(move |line| captured.lock().unwrap().push(line));

    for (script, stdout) in [
        (r"printf 'first\nsecond'", Stdio::piped()),
        ("exit 0", Stdio::null()),
        (r"printf '\377\n'", Stdio::piped()),
    ] {
        let child = tokio::process::Command::new("/bin/sh")
            .env_clear()
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            gateway.run_process_watcher(child, on_output.clone()),
        )
        .await
        .expect("fixture process watcher timed out");
        match script {
            "exit 0" => assert!(matches!(
                result,
                Err(GatewayError::Platform(reason)) if reason == "Process has no stdout"
            )),
            r"printf '\377\n'" => assert!(matches!(
                result,
                Err(GatewayError::Platform(reason)) if reason.starts_with("Watcher read error")
            )),
            _ => result.unwrap(),
        }
    }
    assert_eq!(*lines.lock().unwrap(), ["first", "second"]);
}
