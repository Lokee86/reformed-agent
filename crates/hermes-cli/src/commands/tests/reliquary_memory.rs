#[test]
fn reliquary_git_sources_match_reviewed_revisions() {
    use std::collections::BTreeSet;

    // cargo-deny matches repository URLs and requires rev, but does not check its value.
    let lock = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"));
    let lock: toml::Table = toml::from_str(lock).unwrap();
    let sources: BTreeSet<_> = lock["package"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|package| package.get("source")?.as_str())
        .filter(|source| source.starts_with("git+"))
        .collect();
    let pinned = |repo: &str, rev: &str| {
        format!("git+https://github.com/Lokee86/{repo}.git?rev={rev}#{rev}")
    };
    let core = pinned("Reliquary", "421953348dc879e7a4cdf9b46f31caaf69bf18f9");
    let lodestone = pinned("lodestone", "ba67b28a463b63c65e9dbe1120bd8205f1784cdd");
    assert_eq!(sources, BTreeSet::from([core.as_str(), lodestone.as_str()]));
}

#[cfg(feature = "reliquary")]
#[tokio::test]
async fn reliquary_cli_enrolls_paired_owners_and_dispatches_memory_actions() {
    if !crate::isolated_test_profile::enter(
        "commands::tests::reliquary_cli_enrolls_paired_owners_and_dispatches_memory_actions",
    ) {
        return;
    }
    let home = hermes_config::hermes_home();
    let rel = home.join("chosen.rel");
    let phy = home.join("chosen.phy");
    let disabled = home.join(".memory_disabled");
    std::fs::write(&disabled, "").unwrap();
    let call = |action: &str, target: Option<&str>, options| {
        handle_cli_memory(Some(action.to_owned()), target.map(str::to_owned), options)
    };
    let error = call(
        "setup",
        Some("reliquary"),
        MemorySetupCliOptions {
            rel: Some(rel.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("provide both --rel and --phy"));

    let options = MemorySetupCliOptions {
        rel: Some(rel.clone()),
        phy: Some(phy.clone()),
        ..Default::default()
    };
    for (action, provider) in [("setup", None), ("setup", Some("mem0")), ("reset", None)] {
        let error = call(action, provider, options.clone()).await.unwrap_err();
        assert!(error.to_string().contains("require memory setup reliquary"));
    }
    call(
        "setup",
        Some("reliquary"),
        MemorySetupCliOptions {
            dry_run: true,
            ..options.clone()
        },
    )
    .await
    .unwrap();
    assert!(disabled.exists());
    assert!(!home.join("reliquary.json").exists());
    assert!(!rel.exists() && !phy.exists());

    call("setup", Some("reliquary"), options).await.unwrap();
    assert!(rel.is_file() && phy.is_file());
    assert!(!disabled.exists());
    call("status", None, MemorySetupCliOptions::default())
        .await
        .unwrap();
    for action in ["pause", "resume", "archive-tree"] {
        call(action, None, MemorySetupCliOptions::default())
            .await
            .unwrap();
    }

    for (action, target, expected) in [
        ("archive", None, "provide an Archive query"),
        (
            "archive",
            Some("test query"),
            "configure the embedding route first",
        ),
        ("retry", None, "provide a retry target"),
        ("identity", None, "enable Ego"),
    ] {
        let error = call(action, target, MemorySetupCliOptions::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{action}: {error}");
    }
}

#[cfg(feature = "reliquary")]
#[tokio::test]
async fn reliquary_setup_without_a_disabled_marker_enrolls_default_owners() {
    if !crate::isolated_test_profile::enter(
        "commands::tests::reliquary_setup_without_a_disabled_marker_enrolls_default_owners",
    ) {
        return;
    }
    let home = hermes_config::hermes_home();
    assert!(!home.join(".memory_disabled").exists());
    handle_cli_memory(
        Some("setup".into()),
        Some("reliquary".into()),
        MemorySetupCliOptions::default(),
    )
    .await
    .unwrap();
    assert!(hermes_agent::native_reliquary::enabled_at(&home));
    let registration: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("reliquary.json")).unwrap()).unwrap();
    for (key, name) in [("rel", "general.rel"), ("phy", "active.phy")] {
        let path = home.join("reliquary").join(name).canonicalize().unwrap();
        assert_eq!(registration["local"][key], serde_json::json!(path));
    }
    let status = hermes_agent::native_reliquary::status(&home)
        .unwrap()
        .unwrap();
    assert_eq!(status["enabled"], true);
}

#[cfg(feature = "reliquary")]
#[tokio::test]
async fn reliquary_acp_persists_the_turn_for_the_loaded_profile() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    if !crate::isolated_test_profile::enter(
        "commands::tests::reliquary_acp_persists_the_turn_for_the_loaded_profile",
    ) {
        return;
    }
    let home = hermes_config::hermes_home();
    hermes_agent::native_reliquary::enroll(&home, None, None).unwrap();
    let mock = MockServer::start().await;
    let chunk = serde_json::json!({
        "id": "reply",
        "model": "fixture",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": "fixture ACP answer"},
            "finish_reason": "stop"
        }]
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .expect(2)
        .mount(&mock)
        .await;
    let mut config: GatewayConfig = serde_json::from_value(serde_json::json!({
        "model": "local-test:fixture",
        "llm_providers": {
            "local-test": {
                "base_url": mock.uri(),
                "api_key": "mock",
                "discover_models": false,
                "models": ["fixture"]
            }
        }
    }))
    .unwrap();
    config.home_dir = Some(home.to_string_lossy().into_owned());
    let executor = CliAcpPromptExecutor {
        terminal_backend: crate::terminal_backend::build_terminal_backend(&config),
        config: Arc::new(config),
        tool_registry: Arc::new(hermes_tools::ToolRegistry::new()),
        interrupts: Arc::new(Mutex::new(HashMap::new())),
        event_sink: Arc::new(hermes_acp::EventSink::default()),
        session_manager: Arc::new(hermes_acp::SessionManager::new()),
    };
    let session = hermes_acp::SessionState::new(
        "fixture-acp".to_string(),
        home.to_string_lossy().into_owned(),
    );
    let reply = hermes_acp::AcpPromptExecutor::execute_prompt(
        &executor,
        &session,
        "fixture ACP question",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(reply.response_text, "fixture ACP answer");
    let persistence = hermes_agent::session_persistence::SessionPersistence::new(&home);
    let messages = persistence.load_session(&session.session_id).unwrap();
    assert_eq!(
        messages.last().and_then(|row| row.content.as_deref()),
        Some("fixture ACP answer")
    );

    let db = rusqlite::Connection::open(persistence.db_path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_capture BEFORE INSERT ON reliquary_capture_events
         BEGIN SELECT RAISE(ABORT, 'fixture capture refused'); END;",
    )
    .unwrap();
    let failed = hermes_acp::AcpPromptExecutor::execute_prompt(
        &executor,
        &session,
        "A second question that must roll back",
        &[],
    )
    .await;
    assert!(matches!(failed, Err(error) if error.contains("fixture capture refused")));
    assert_eq!(
        persistence.load_session(&session.session_id).unwrap(),
        messages
    );
}

#[tokio::test]
async fn reliquary_cli_oneshot_saves_a_searchable_completed_turn() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    if !crate::isolated_test_profile::enter(
        "commands::tests::reliquary_cli_oneshot_saves_a_searchable_completed_turn",
    ) {
        return;
    }
    let home = hermes_config::hermes_home();
    #[cfg(feature = "reliquary")]
    hermes_agent::native_reliquary::enroll(&home, None, None).unwrap();

    let mock = MockServer::start().await;
    std::fs::write(
        home.join("config.yaml"),
        format!(
            r#"model: local-test:deterministic
llm_providers:
  local-test:
    base_url: {}
    api_key: mock
    discover_models: false
    models:
      deterministic: {{}}
"#,
            mock.uri()
        ),
    )
    .unwrap();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "fixture-chat",
            "model": "deterministic",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "one-shot answer"},
                "finish_reason": "stop"
            }]
        })))
        .expect(1)
        .mount(&mock)
        .await;
    assert!(handle_cli_chat(
        Some("one-shot question".to_string()),
        None,
        false,
        None,
        None,
        false,
    )
    .await
    .unwrap()
    .is_none());

    let files: Vec<_> = std::fs::read_dir(home.join("sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oneshot-")
        })
        .collect();
    assert_eq!(files.len(), 1);
    let session_id = files[0].file_stem().unwrap().to_str().unwrap();
    let persistence = hermes_agent::session_persistence::SessionPersistence::new(&home);
    let saved = persistence.load_session(session_id).unwrap();
    assert_eq!(
        saved.last().and_then(|row| row.content.as_deref()),
        Some("one-shot answer")
    );
    #[cfg(feature = "reliquary")]
    {
        let db = rusqlite::Connection::open(persistence.db_path()).unwrap();
        let copies: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM reliquary_capture_events WHERE is_removal = 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(copies, 1, "completed CLI turn must stage one memory copy");
    }
}
