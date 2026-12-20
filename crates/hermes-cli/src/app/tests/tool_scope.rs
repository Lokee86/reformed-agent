    /// Records the tool names each request offers the model; each request
    /// reports `cost_usd` when set.
    #[derive(Default)]
    struct OfferedToolsRecorder {
        offered: StdMutex<Vec<Vec<String>>>,
        cost_usd: Option<f64>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for OfferedToolsRecorder {
        async fn chat_completion(
            &self,
            _messages: &[hermes_core::Message],
            tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&serde_json::Value>,
        ) -> Result<hermes_core::LlmResponse, AgentError> {
            let mut names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
            names.sort();
            self.offered.lock().unwrap().push(names);
            Ok(hermes_core::LlmResponse {
                message: hermes_core::Message::assistant("answer"),
                usage: self.cost_usd.map(|cost| hermes_core::UsageStats {
                    estimated_cost: Some(cost),
                    ..Default::default()
                }),
                model: "recorder".into(),
                finish_reason: Some("stop".into()),
            })
        }

        fn chat_completion_stream(
            &self,
            _messages: &[hermes_core::Message],
            _tools: &[ToolSchema],
            _max_tokens: Option<u32>,
            _temperature: Option<f64>,
            _model: Option<&str>,
            _extra_body: Option<&serde_json::Value>,
        ) -> futures::stream::BoxStream<'static, Result<hermes_core::StreamChunk, AgentError>> {
            use futures::StreamExt;
            futures::stream::empty().boxed()
        }
    }

    /// Trip the agent's rapid-refill watch, pausing automatic compaction.
    fn pause_automatic_compaction(app: &App) {
        let mut watch = app.agent.refill_watch();
        for _ in 0..4 {
            watch.note_compacted();
            watch.note_reading(9_990, 10_000);
            watch.gate(10_001, 10_000, 12_500);
        }
        assert_ne!(
            watch.gate(10_001, 10_000, 12_500),
            hermes_agent::context::refill_watch::RefillGate::Compact
        );
    }

    #[test]
    fn reset_lifts_an_automatic_compaction_pause() {
        let _guard = env_test_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut app = build_minimal_test_app_with_state_root(tmp.path().to_path_buf());
        pause_automatic_compaction(&app);
        app.reset_session();
        assert_eq!(*app.agent.refill_watch(), Default::default());
    }

    #[test]
    fn manual_compress_lifts_an_automatic_compaction_pause() {
        let _guard = env_test_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut app = build_minimal_test_app_with_state_root(tmp.path().to_path_buf());
        app.messages = (0..6)
            .map(|i| hermes_core::Message::user(format!("message-{i} {}", "x".repeat(80))))
            .collect();
        pause_automatic_compaction(&app);
        block_on_test(crate::commands::handle_slash_command(&mut app, "/compress", &[]))
            .expect("compress command");
        assert_eq!(app.messages.len(), 3, "compressed");
        assert_eq!(*app.agent.refill_watch(), Default::default());
    }

    /// A quorum pass run without tools (as after a provider rejects the tool
    /// schemas) offers the model no tools, not every tool the agent holds.
    #[test]
    fn a_turn_run_without_tools_offers_none() {
        let mut app = build_minimal_test_app();
        register_test_tool(&app.tool_registry, "planned_tool");
        register_test_tool(&app.tool_registry, "other_tool");
        app.tool_schemas = vec![ToolSchema::new(
            "planned_tool",
            "test tool",
            hermes_core::JsonSchema::new("object"),
        )];
        let recorder = Arc::new(OfferedToolsRecorder::default());
        let mut config = build_agent_config(app.config.as_ref(), "dynamic");
        config.skip_memory = true;
        config.skip_context_files = true;
        config.background_review_enabled = false;
        app.agent = Arc::new(AgentLoop::new(
            config,
            Arc::new(bridge_tool_registry(&app.tool_registry)),
            recorder.clone(),
        ));

        block_on_test(app.run_messages_with_current_agent_tools(
            vec![hermes_core::Message::user("hi")],
            false,
            false,
        ))
        .expect("tool-less turn");
        block_on_test(app.run_messages_with_current_agent_tools(
            vec![hermes_core::Message::user("hi")],
            false,
            true,
        ))
        .expect("turn with tools");

        let offered = recorder.offered.lock().unwrap().clone();
        assert_eq!(offered.first(), Some(&Vec::<String>::new()));
        assert_eq!(offered.last(), Some(&vec!["planned_tool".to_string()]));
    }

    #[test]
    fn resuming_a_capped_app_reads_spend_and_reset_clears_it_while_the_cap_is_off() {
        let _guard = env_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let mut first = build_minimal_test_app_with_state_root(tmp.path().into());
        let id = first.session_id.clone();
        let provider = Arc::new(OfferedToolsRecorder { cost_usd: Some(0.004), ..Default::default() });
        let mut config = build_agent_config(first.config.as_ref(), "dynamic");
        config.skip_memory = true;
        config.skip_context_files = true;
        config.background_review_enabled = false;
        config.max_cost_usd = Some(0.01);
        config.session_id = Some(id.clone());
        first.agent = Arc::new(AgentLoop::new(config, Arc::new(bridge_tool_registry(&first.tool_registry)), provider.clone())
            .with_session_budget_root(tmp.path().into()));
        let run = block_on_test(first.run_messages_with_current_agent_tools(
            vec![hermes_core::Message::user("fixture")], false, false)).unwrap();
        assert!(run.finished_naturally);
        drop(first);

        let mut resumed = build_minimal_test_app_with_state_root(tmp.path().into());
        Arc::make_mut(&mut resumed.config).agent.max_session_cost_usd = Some(0.01);
        resumed.resume_session_id(id.clone());
        assert!((resumed.session_cost_usd - 0.004).abs() < 1e-9);
        // Keep the production resume builder's session id and state root, replacing only its provider.
        let registry = Arc::clone(&resumed.agent.tool_registry);
        let mut recovered = resumed.agent.clone_with_tool_registry(registry);
        recovered.llm_provider = provider;
        recovered.config.skip_memory = true;
        recovered.config.skip_context_files = true;
        recovered.config.background_review_enabled = false;
        resumed.agent = Arc::new(recovered);
        let second = block_on_test(resumed.run_messages_with_current_agent_tools(
            vec![hermes_core::Message::user("after restart")], false, false)).unwrap();
        assert!(second.finished_naturally);
        let store = SessionPersistence::new(tmp.path());
        assert!((store.session_spend_usd(&id).unwrap() - 0.008).abs() < 1e-9);
        Arc::make_mut(&mut resumed.config).agent.max_session_cost_usd = None;
        resumed.reset_session();
        assert_eq!(store.session_spend_usd(&id).unwrap(), 0.0);
        resumed.new_session();
        assert_ne!(resumed.session_id, id);
        assert_eq!(store.session_spend_usd(&resumed.session_id).unwrap(), 0.0);
    }

    #[tokio::test]
    async fn init_at_the_spend_cap_records_the_prompt_and_reports_the_refusal() {
        use hermes_core::MessageRole;

        const TEST: &str =
            "app::tests::init_at_the_spend_cap_records_the_prompt_and_reports_the_refusal";
        const COMMAND: &str = "/init note the fixtures";
        const CAP: f64 = 0.01;
        if !crate::isolated_test_profile::enter(TEST) {
            return;
        }
        std::env::set_var("HERMES_CONTEXTLATTICE_UI_STATUS", "off");

        for tui in [false, true] {
            let root = tempfile::tempdir_in(hermes_home_dir()).unwrap();
            let mut app = build_minimal_test_app_with_memory(root.path().into(), false);
            app.current_model = "ollama-local:fixture-model".into();
            Arc::make_mut(&mut app.config).streaming.enabled = false;
            let mut config = build_agent_config(&app.config, &app.current_model);
            config.skip_memory = true;
            config.skip_context_files = true;
            config.background_review_enabled = false;
            config.max_cost_usd = Some(CAP);
            let recorder = Arc::new(OfferedToolsRecorder::default());
            app.agent = Arc::new(AgentLoop::new(
                config,
                Arc::new(bridge_tool_registry(&app.tool_registry)),
                recorder.clone(),
            ));
            app.session_cost_usd = CAP;

            let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
            if tui {
                app.set_stream_handle(Some(StreamHandle::from(tx)));
                app.handle_input_with_charge_key(COMMAND, None).await.unwrap();
            } else {
                app.handle_input("  /init note the fixtures  ")
                    .await
                    .unwrap();
            }
            assert_eq!(app.input_history, [COMMAND]);

            let saved = SessionPersistence::new(root.path())
                .load_session(&app.session_id)
                .unwrap();
            let mut users = saved
                .iter()
                .filter(|message| message.role == MessageRole::User);
            let prompt = users.next().unwrap().content.as_deref().unwrap();
            assert!(prompt.starts_with("[/init]") && prompt.ends_with("note the fixtures"));
            assert!(users.next().is_none());
            let refusal = saved.last().unwrap();
            assert_eq!(refusal.role, MessageRole::System);
            let note = refusal.content.as_deref().unwrap();
            assert!(note.starts_with("Cost guard tripped") && note.contains("before this run"));

            let notice = format!("[{note}]");
            let ui_count = |role, text: &str| {
                app.ui_messages
                    .iter()
                    .filter(|entry| {
                        entry.message.role == role && entry.message.content.as_deref() == Some(text)
                    })
                    .count()
            };
            assert_eq!(ui_count(MessageRole::User, COMMAND), usize::from(tui));
            assert_eq!(ui_count(MessageRole::Assistant, &notice), usize::from(tui));
            assert!(saved
                .iter()
                .all(|message| message.content.as_deref() != Some(notice.as_str())));
            let done = std::iter::from_fn(|| events.try_recv().ok())
                .filter(|event| matches!(event, crate::tui::Event::AgentDone))
                .count();
            assert_eq!(done, usize::from(tui));
            assert!(app.pending_agent_seed.is_none());
            assert_eq!(app.session_cost_usd, CAP);
            assert!(recorder.offered.lock().unwrap().is_empty());
        }
    }

    /// Runs whose results are never applied (objective continuations, quorum
    /// voters) still count towards the session's spend cap.
    #[test]
    fn runs_whose_results_are_not_applied_count_towards_the_spend_cap() {
        let mut app = build_minimal_test_app();
        let provider = Arc::new(OfferedToolsRecorder {
            cost_usd: Some(0.004),
            ..Default::default()
        });
        let mut config = build_agent_config(app.config.as_ref(), "dynamic");
        config.skip_memory = true;
        config.skip_context_files = true;
        config.background_review_enabled = false;
        config.max_cost_usd = Some(0.01);
        app.agent = Arc::new(AgentLoop::new(
            config,
            Arc::new(bridge_tool_registry(&app.tool_registry)),
            provider.clone(),
        ));

        for _ in 0..2 {
            let run = block_on_test(app.run_messages_with_current_agent_tools(
                vec![hermes_core::Message::user("hi")],
                false,
                false,
            ))
            .expect("run under the cap");
            assert!(run.finished_naturally);
        }
        assert!((app.session_cost_usd - 0.008).abs() < 1e-9, "{}", app.session_cost_usd);

        let third = block_on_test(app.run_messages_with_current_agent_tools(
            vec![hermes_core::Message::user("hi")],
            false,
            false,
        ))
        .expect("third run");
        assert!(!third.finished_naturally, "$0.008 + $0.004 passes $0.01");
        let fourth = block_on_test(app.run_messages_with_current_agent_tools(
            vec![hermes_core::Message::user("hi")],
            false,
            false,
        ))
        .expect("refused run");
        assert_eq!(fourth.total_turns, 0);
        assert_eq!(provider.offered.lock().unwrap().len(), 3);

        // The refusal keeps its note when applied, and counts nothing.
        app.apply_agent_result(fourth);
        assert!(app
            .cost_guard_note()
            .is_some_and(|note| note.contains("before this run")));
        assert!((app.session_cost_usd - 0.012).abs() < 1e-9, "{}", app.session_cost_usd);
    }
