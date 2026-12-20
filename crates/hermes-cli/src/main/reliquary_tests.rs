#[cfg(feature = "reliquary")]
#[test]
fn reliquary_gateway_cannot_fall_back_to_a_route_when_ownership_is_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(tmp.path());
    let ctx = GatewayRuntimeContext {
        home: Some(tmp.path().to_string_lossy().into_owned()),
        session_key: "fixture:route".into(),
        logical_session_id: Some("fixture-logical".into()),
        platform: "fixture".into(),
        ..Default::default()
    };
    let result = hermes_core::AgentResult {
        messages: vec![hermes_core::Message::user("sensitive fixture")],
        ..Default::default()
    };
    let db = rusqlite::Connection::open(store.db_path()).unwrap();
    db.execute("CREATE TABLE reliquary_capture_sources (source TEXT)", [])
        .unwrap();
    assert!(
        hermes_agent::native_reliquary::owns_gateway_session(tmp.path(), "fixture-logical").is_err()
    );
    persist_admitted_gateway_result(&ctx, &GatewayConfig::default(), &result, "model");
    db.execute("DROP TABLE reliquary_capture_sources", []).unwrap();
    assert!(store.load_session("fixture:route").unwrap().is_empty());
    assert!(store.load_session("fixture-logical").unwrap().is_empty());
    persist_admitted_gateway_result(&ctx, &GatewayConfig::default(), &result, "model");
    assert_eq!(
        store.load_session("fixture:route").unwrap()[0].content,
        result.messages[0].content
    );
}

#[cfg(feature = "reliquary")]
#[test]
fn reliquary_gateway_persistence_uses_the_admitted_logical_session() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path();
    let config = GatewayConfig {
        home_dir: Some(path.to_string_lossy().into_owned()),
        ..Default::default()
    };
    hermes_agent::native_reliquary::enroll(path, None, None).unwrap();
    let generation = hermes_tools::gateway_approval::SessionGeneration::default();
    let mut ctx = GatewayRuntimeContext {
        session_key: "fixture:route".to_owned(),
        logical_session_id: Some("fixture-logical".to_owned()),
        session_generation: Some(generation.clone()),
        platform: "fixture".to_owned(),
        ..Default::default()
    };
    let result = |text| hermes_core::AgentResult {
        messages: vec![hermes_core::Message::user(text)],
        ..Default::default()
    };
    let saved = |id| SessionPersistence::new(path).load_session(id).unwrap();
    persist_admitted_gateway_result(&ctx, &config, &result("current turn"), "fixture-model");
    assert_eq!(
        saved("fixture-logical")[0].content.as_deref(),
        Some("current turn")
    );
    assert!(saved("fixture:route").is_empty());

    std::fs::write(path.join(".memory_disabled"), []).unwrap();
    persist_admitted_gateway_result(&ctx, &config, &result("current turn"), "fixture-model");
    assert!(saved("fixture:route").is_empty(), "disabled capture switched sessions");
    generation.retire();
    persist_admitted_gateway_result(&ctx, &config, &result("retired turn"), "fixture-model");
    assert_eq!(
        saved("fixture-logical")[0].content.as_deref(),
        Some("current turn")
    );

    ctx.session_generation = None;
    ctx.logical_session_id = None;
    persist_admitted_gateway_result(&ctx, &config, &result("unscoped turn"), "fixture-model");
    assert_eq!(
        saved("fixture:route")[0].content.as_deref(),
        Some("unscoped turn")
    );
}

#[cfg(all(feature = "reliquary", feature = "gateway-api-server"))]
#[tokio::test]
async fn reliquary_gateway_only_captures_an_authorized_runtime_caller() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    if !crate::isolated_test_profile::enter(
        "tests::reliquary_gateway_only_captures_an_authorized_runtime_caller",
    ) {
        return;
    }

    let home = hermes_config::hermes_home();
    hermes_agent::native_reliquary::enroll(&home, None, None).unwrap();
    let path_to_profile = home.join("reliquary.json");
    let mut profile: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path_to_profile).unwrap()).unwrap();
    let local = profile["local"].clone();
    profile["scopes"]["gateway:[\"telegram\",\"chat\",\"thread\",\"user\"]"] = local.clone();
    profile["scopes"]["gateway:[\"api_server\",\"api-credential\",null,\"api-credential\"]"] =
        local.clone();
    // Even a matching registration cannot make a webhook an admissible caller.
    profile["scopes"]["gateway:[\"webhook\",\"chat\",\"thread\",\"user\"]"] = local;
    std::fs::write(&path_to_profile, serde_json::to_vec(&profile).unwrap()).unwrap();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "fixture-chat",
            "model": "test",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "fixture reply"},
                "finish_reason": "stop"
            }]
        })))
        .expect(4)
        .mount(&mock)
        .await;
    let mut config: GatewayConfig = serde_json::from_value(serde_json::json!({
        "model": "local-test:test",
        "llm_providers": {
            "local-test": {
                "base_url": mock.uri(),
                "api_key": "mock",
                "discover_models": false,
                "models": ["test"]
            }
        },
        "streaming": {"enabled": false},
        "platforms": {"api-server": {"token": "local-fixture"}}
    }))
    .unwrap();
    config.home_dir = Some(home.to_string_lossy().into_owned());
    for (platform, authenticated, expected_scope) in [
        (
            "telegram",
            true,
            Some("gateway:[\"telegram\",\"chat\",\"thread\",\"user\"]"),
        ),
        ("webhook", true, None),
        (
            "api_server",
            true,
            Some("gateway:[\"api_server\",\"api-credential\",null,\"api-credential\"]"),
        ),
        ("api_server", false, None),
    ] {
        if !authenticated {
            config.platforms.clear();
        }
        let ctx = GatewayRuntimeContext {
            session_key: "fixture-routing".to_string(),
            logical_session_id: Some("fixture-logical".to_string()),
            session_generation: Some(hermes_tools::gateway_approval::SessionGeneration::default()),
            platform: platform.to_string(),
            chat_id: "chat".to_string(),
            thread_id: Some("thread".to_string()),
            user_id: "user".to_string(),
            ..Default::default()
        };
        let agent = build_agent_for_gateway_context(
            &config,
            &ctx,
            Arc::new(hermes_agent::agent_loop::ToolRegistry::new()),
        );
        let result = agent
            .run(vec![hermes_core::Message::user("query")], Some(Vec::new()))
            .await
            .unwrap();
        assert!(result.finished_naturally, "{platform}");
        assert_eq!(
            result
                .native_memory
                .as_ref()
                .map(|capture| capture.scope.as_str()),
            expected_scope,
            "{platform}"
        );
    }
}
