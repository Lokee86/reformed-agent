fn configure_quorum_fixture_environment(home: &Path) -> EnvSnapshot {
    let env = EnvSnapshot::capture(&[
        "HOME",
        "USERPROFILE",
        "HERMES_HOME",
        "HERMES_MANAGED_DIR",
        "HERMES_AUTH_FILE",
        "NO_PROXY",
        "HERMES_MODEL",
        "HERMES_INFERENCE_MODEL",
        "HERMES_INFERENCE_PROVIDER",
        "HERMES_TUI_PROVIDER",
        "HERMES_QUORUM_AGENT_CONTRACT_PATH",
        "HERMES_QUORUM_VOTER_PASSES",
        "HERMES_QUORUM_VOTER_TOOLS",
        "HERMES_QUORUM_SYNTHESIS_TOOLS",
        "HERMES_SKILL_GUARD_MODE",
        "HERMES_GUARD_MODE",
    ]);
    for name in ["HOME", "USERPROFILE", "HERMES_HOME", "HERMES_MANAGED_DIR"] {
        std::env::set_var(name, home);
    }
    let contract = home.join("fixture-contract.md");
    std::fs::write(&contract, "Report the fixture survey evidence.").unwrap();
    std::env::set_var("HERMES_AUTH_FILE", home.join("absent-auth.json"));
    std::env::set_var("NO_PROXY", "127.0.0.1");
    std::env::set_var("HERMES_QUORUM_AGENT_CONTRACT_PATH", &contract);
    std::env::set_var("HERMES_QUORUM_VOTER_PASSES", "2");
    std::env::set_var("HERMES_QUORUM_VOTER_TOOLS", "false");
    std::env::set_var("HERMES_QUORUM_SYNTHESIS_TOOLS", "false");
    env
}

#[test]
fn quorum_requires_enabled_policy_and_a_user_turn() {
    let _lock = env_test_lock();
    let home = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(home.path());
    let _auto_arm = EnvSnapshot::capture(&["HERMES_QUORUM_AUTO_ARM"]);
    std::env::remove_var("HERMES_QUORUM_AUTO_ARM");

    let state_dir = crate::alpha_runtime::alpha_state_dir();
    assert!(state_dir.starts_with(home.path()));
    let mut app = build_minimal_test_app_with_state_root(home.path().to_path_buf());
    let prompt = hermes_core::Message::user("Review the fixture survey.");
    app.quorum_armed_once = true;
    app.messages.push(prompt.clone());

    set_quorum_policy(false, Some(3), Some(vec!["custom:survey-a".into()])).unwrap();
    assert!(app.quorum_mode_armed_for_turn().is_none());

    let enabled = set_quorum_policy(true, None, None).unwrap();
    app.messages.clear();
    assert!(app.quorum_mode_armed_for_turn().is_none());

    app.messages.push(prompt);
    assert_eq!(app.quorum_mode_armed_for_turn().unwrap().voters, 3);
    app.quorum_armed_once = false;
    assert!(app.quorum_mode_armed_for_turn().is_none());

    std::env::set_var("HERMES_QUORUM_AUTO_ARM", " YES ");
    assert_eq!(
        app.quorum_mode_armed_for_turn().unwrap().models,
        enabled.models
    );

    std::env::remove_var("HERMES_QUORUM_AUTO_ARM");
    app.messages.insert(
        0,
        hermes_core::Message::system(format!("{QUORUM_HINT_PREFIX}survey")),
    );
    assert_eq!(app.quorum_mode_armed_for_turn().unwrap().voters, 3);

    std::fs::write(state_dir.join("quorum_policy.json"), "{").unwrap();
    assert!(app.quorum_mode_armed_for_turn().is_none());
}

fn quorum_survey_request(model: &str, fixture_key: &str) -> wiremock::MockBuilder {
    use wiremock::matchers::{body_partial_json, header};

    let authorization = format!("Bearer {fixture_key}");
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("Authorization", authorization.as_str()))
        .and(body_partial_json(serde_json::json!({"model": model})))
}

fn quorum_survey_response(model: &str, content: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": format!("completion-{model}"),
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
    }))
}

async fn mock_quorum_surveys(server: &MockServer, fixture_key: &str, surveys: &[(&str, &str)]) {
    for &(model, content) in surveys {
        quorum_survey_request(model, fixture_key)
            .respond_with(quorum_survey_response(model, content))
            .expect(1..)
            .mount(server)
            .await;
    }
}

fn survey_quorum_app(home: &Path, server: &MockServer, fixture_key: String) -> App {
    assert!(server.address().ip().is_loopback());
    let mut app = build_minimal_test_app_with_state_root(home.to_path_buf());
    let config = Arc::make_mut(&mut app.config);
    config.streaming.enabled = false;
    config.llm_providers.insert(
        "custom".into(),
        LlmProviderConfig {
            base_url: Some(server.uri()),
            api_key: Some(fixture_key),
            request_timeout_seconds: Some(3.0),
            ..Default::default()
        },
    );
    app.try_switch_model("custom:survey-summary").unwrap();
    app.messages = vec![hermes_core::Message::user("Summarise the fixture surveys.")];
    app
}

fn survey_quorum_policy() -> QuorumPolicy {
    QuorumPolicy {
        enabled: true,
        voters: 3,
        models: ["custom:survey-a", "custom:survey-b", "custom:survey-c"]
            .map(str::to_owned)
            .to_vec(),
        mode: "balanced".into(),
        updated_at: hermes_core::time::now_rfc3339(),
    }
}

async fn run_survey_quorum(app: &mut App, server: &MockServer) -> Result<bool, AgentError> {
    // Three voters make two sequential passes each, followed by synthesis.
    // The fixture gives each request a three-second timeout.
    match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        app.run_quorum_fanout_turn(Instant::now(), survey_quorum_policy()),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => panic!(
            "quorum fixture timed out after {} mock requests",
            server.received_requests().await.unwrap().len()
        ),
    }
}

#[tokio::test]
async fn quorum_defers_to_the_normal_run_when_voters_resolve_to_one_model() {
    let _lock = test_env_lock::lock_async().await;
    let temp = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(temp.path());
    let server = MockServer::start().await;
    let fixture_key = format!("fixture-{}", uuid::Uuid::new_v4());
    let mut app = survey_quorum_app(temp.path(), &server, fixture_key);
    let policy = QuorumPolicy {
        models: vec![app.current_model.clone(), "CUSTOM:survey-summary".into()],
        ..survey_quorum_policy()
    };

    assert!(!app
        .run_quorum_fanout_turn(Instant::now(), policy)
        .await
        .unwrap());
    assert_eq!(app.current_model, "custom:survey-summary");
    assert!(App::extract_last_assistant_output(&app.messages).is_empty());
    assert!(!temp.path().join("quorum").exists());
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|request| request.method.as_str() != "POST"));
}

#[tokio::test]
async fn quorum_synthesises_a_majority_and_preserves_each_voter_outcome() {
    let _lock = test_env_lock::lock_async().await;
    let temp = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(temp.path());
    let server = MockServer::start().await;
    let fixture_key = format!("fixture-{}", uuid::Uuid::new_v4());
    let synthesis = "The 2 surveys agree that the heron returned.";
    mock_quorum_surveys(
        &server,
        &fixture_key,
        &[
            ("survey-a", "The heron returned at dawn."),
            ("survey-b", "The heron returned after the rain."),
            ("survey-c", "I cannot access the survey tools."),
            ("survey-summary", synthesis),
        ],
    )
    .await;

    let mut app = survey_quorum_app(temp.path(), &server, fixture_key);
    let completed = run_survey_quorum(&mut app, &server).await.unwrap();
    assert!(completed);
    assert_eq!(app.current_model, "custom:survey-summary");
    assert_eq!(App::extract_last_assistant_output(&app.messages), synthesis);
    let report = read_quorum_artifact(temp.path());
    assert_eq!(report["synthesis"], synthesis);
    let voters = report["voters"].as_array().unwrap();
    assert_eq!(voters.len(), 3);
    assert_eq!(voters[0]["status"], "ok");
    assert_eq!(voters[1]["status"], "ok");
    assert_eq!(voters[2]["status"], "degraded");
    assert_eq!(voters[2]["error"], "voter returned degraded non-answer");
    assert_quorum_requests(&server).await;
}

#[tokio::test]
async fn quorum_retries_a_transient_voter_error_and_uses_the_recovered_response() {
    let _lock = test_env_lock::lock_async().await;
    let temp = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(temp.path());
    std::env::set_var("HERMES_QUORUM_VOTER_PASSES", "1");
    let server = MockServer::start().await;
    let fixture_key = format!("fixture-{}", uuid::Uuid::new_v4());
    let recovered = "The heron returned to Croft Manor at dawn.";
    let synthesis = "The surveys agree that the heron returned.";
    mock_quorum_surveys(
        &server,
        &fixture_key,
        &[
            ("survey-a", recovered),
            ("survey-b", "I saw the heron by the pond."),
            ("survey-c", "I cannot access the survey tools."),
            ("survey-summary", synthesis),
        ],
    )
    .await;
    quorum_survey_request("survey-a", &fixture_key)
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": {"message": "Survey temporarily unavailable"}
        })))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;

    let mut app = survey_quorum_app(temp.path(), &server, fixture_key);
    assert!(run_survey_quorum(&mut app, &server).await.unwrap());
    assert_eq!(App::extract_last_assistant_output(&app.messages), synthesis);
    let report = read_quorum_artifact(temp.path());
    assert_eq!(report["voters"][0]["status"], "ok");
    assert_eq!(report["voters"][0]["output"], recovered);
    let requests = server.received_requests().await.unwrap();
    let survey_a_requests = requests
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .filter(|body| body["model"] == "survey-a")
        .count();
    assert_eq!(survey_a_requests, 2);
}

#[tokio::test]
async fn quorum_keeps_failed_voters_and_skips_synthesis_without_a_majority() {
    let _lock = test_env_lock::lock_async().await;
    let temp = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(temp.path());
    let server = MockServer::start().await;
    let fixture_key = format!("fixture-{}", uuid::Uuid::new_v4());
    mock_quorum_surveys(
        &server,
        &fixture_key,
        &[
            ("survey-a", "The heron returned at dawn."),
            ("survey-c", "I cannot access the survey tools."),
        ],
    )
    .await;
    quorum_survey_request("survey-b", &fixture_key)
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount(&server)
        .await;

    let mut app = survey_quorum_app(temp.path(), &server, fixture_key);
    let err = run_survey_quorum(&mut app, &server).await.unwrap_err();
    assert!(
        matches!(err, AgentError::LlmApi(ref message) if message.contains("required=2, got=1")),
        "{err}"
    );
    assert_eq!(app.current_model, "custom:survey-summary");
    assert!(App::extract_last_assistant_output(&app.messages).is_empty());

    let requests = server.received_requests().await.unwrap();
    for request in requests
        .iter()
        .filter(|request| request.method.as_str() == "POST")
    {
        assert_eq!(request.url.path(), "/chat/completions");
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert!(matches!(
            body["model"].as_str(),
            Some("survey-a" | "survey-b" | "survey-c")
        ));
        assert!(!String::from_utf8_lossy(&request.body).contains("[QUORUM_SYNTHESIS]"));
    }

    let report = read_quorum_artifact(temp.path());
    assert!(report.get("synthesis").is_none());
    let voters = report["voters"].as_array().unwrap();
    assert_eq!(voters.len(), 3);
    assert_eq!(voters[0]["status"], "ok");
    assert_eq!(voters[1]["model"], "custom:survey-b");
    assert_eq!(voters[1]["status"], "error");
    assert!(voters[1]["error"].as_str().unwrap().contains("400"));
    assert_eq!(voters[2]["status"], "degraded");
}

#[tokio::test]
async fn quorum_retries_rejected_tool_schemas_once_and_preserves_voter_outcomes() {
    use wiremock::matchers::body_string_contains;

    let _lock = test_env_lock::lock_async().await;
    let temp = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(temp.path());
    let _fallback = EnvSnapshot::capture(&["HERMES_QUORUM_TOOLLESS_PROVIDER_FALLBACK"]);
    std::env::set_var("HERMES_QUORUM_TOOLLESS_PROVIDER_FALLBACK", "true");
    std::env::set_var("HERMES_QUORUM_VOTER_PASSES", "1");
    std::env::set_var("HERMES_QUORUM_VOTER_TOOLS", "true");
    let server = MockServer::start().await;
    let fixture_key = format!("fixture-{}", uuid::Uuid::new_v4());
    let recovered = "The heron returned at dawn.";
    let corroborating = "I saw the heron by the pond.";
    let synthesis = "Two surveys found the heron.";
    mock_quorum_surveys(
        &server,
        &fixture_key,
        &[
            ("survey-a", recovered),
            ("survey-c", corroborating),
            ("survey-summary", synthesis),
        ],
    )
    .await;

    let rejection = ResponseTemplate::new(400)
        .set_body_json(serde_json::json!({"error": {"message": "invalid tool schema"}}));
    for model in ["survey-a", "survey-b"] {
        quorum_survey_request(model, &fixture_key)
            .and(body_string_contains("fixture_survey"))
            .respond_with(rejection.clone())
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    quorum_survey_request("survey-b", &fixture_key)
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": {"message": "fixture rejected the retry"}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut app = survey_quorum_app(temp.path(), &server, fixture_key);
    register_test_tool(&app.tool_registry, "fixture_survey");
    app.tool_schemas.push(ToolSchema::new(
        "fixture_survey",
        "test tool",
        hermes_core::JsonSchema::new("object"),
    ));
    assert!(run_survey_quorum(&mut app, &server).await.unwrap());
    assert_eq!(App::extract_last_assistant_output(&app.messages), synthesis);

    let requests: Vec<Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|request| serde_json::from_slice(&request.body).ok())
        .collect();
    for model in ["survey-a", "survey-b"] {
        let offered_tools: Vec<_> = requests
            .iter()
            .filter(|body| body["model"] == model)
            .map(|body| {
                body["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty())
            })
            .collect();
        assert_eq!(offered_tools, [true, false], "{model}");
    }
    let synthesis_request = requests
        .iter()
        .find(|body| body["model"] == "survey-summary")
        .unwrap();
    let prompt = synthesis_request["messages"].to_string();
    for expected in ["[QUORUM_SYNTHESIS]", recovered, corroborating] {
        assert!(prompt.contains(expected), "missing {expected}");
    }

    let report = read_quorum_artifact(temp.path());
    assert_eq!(report["synthesis"], synthesis);
    assert_eq!(report["voters"][0]["status"], "ok");
    assert_eq!(report["voters"][0]["output"], recovered);
    assert!(report["voters"][0]["error"]
        .as_str()
        .unwrap()
        .contains("retried this voter pass"));
    assert_eq!(report["voters"][1]["status"], "error");
    assert!(report["voters"][1]["error"]
        .as_str()
        .unwrap()
        .contains("fixture rejected the retry"));
    assert_eq!(report["voters"][2]["output"], corroborating);
}

#[tokio::test]
async fn quorum_keeps_synthesis_when_the_voter_artifact_cannot_be_parsed() {
    let _lock = test_env_lock::lock_async().await;
    let temp = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(temp.path());
    let server = MockServer::start().await;
    let fixture_key = format!("fixture-{}", uuid::Uuid::new_v4());
    let synthesis = "The surveys agree that the heron returned.";
    mock_quorum_surveys(
        &server,
        &fixture_key,
        &[
            ("survey-a", "I saw the heron at dawn."),
            ("survey-b", "I saw the heron by the pond."),
            ("survey-c", "I saw the heron at dusk."),
        ],
    )
    .await;
    let incomplete = b"{\"voters\": [";
    quorum_survey_request("survey-summary", &fixture_key)
        .respond_with(overwrite_artifact_then_reply(temp.path(), incomplete, synthesis))
        .expect(1)
        .mount(&server)
        .await;

    let mut app = survey_quorum_app(temp.path(), &server, fixture_key);
    assert!(run_survey_quorum(&mut app, &server).await.unwrap());
    assert_eq!(App::extract_last_assistant_output(&app.messages), synthesis);
    let artifact = tokio::fs::read(quorum_artifact_path(temp.path())).await;
    assert_eq!(artifact.unwrap(), incomplete);
}

fn overwrite_artifact_then_reply(
    home: &Path,
    bytes: &'static [u8],
    synthesis: &'static str,
) -> impl Fn(&wiremock::Request) -> ResponseTemplate + Send + Sync + 'static {
    let home = home.to_path_buf();
    move |_| {
        std::fs::write(quorum_artifact_path(&home), bytes).unwrap();
        quorum_survey_response("survey-summary", synthesis)
    }
}

#[test]
fn quorum_artifact_errors_preserve_existing_bytes() {
    let _lock = env_test_lock();
    let home = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(home.path());
    let app = build_minimal_test_app_with_state_root(home.path().to_path_buf());
    let blocked = home.path().join("quorum");
    let original = b"unfinished report";
    std::fs::write(&blocked, original).unwrap();

    assert!(matches!(
        app.persist_quorum_artifact(&survey_quorum_policy(), &[]),
        Err(AgentError::Io(message)) if message.contains("Failed to create quorum artifact dir")
    ));
    assert!(matches!(
        App::update_quorum_artifact_with_synthesis(&blocked, "survey summary"),
        Err(AgentError::Config(message)) if message.contains("Failed to parse quorum artifact")
    ));
    assert_eq!(std::fs::read(blocked).unwrap(), original);
}

fn quorum_artifact_path(home: &Path) -> std::path::PathBuf {
    std::fs::read_dir(home.join("quorum"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .unwrap()
}

fn read_quorum_artifact(home: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(quorum_artifact_path(home)).unwrap()).unwrap()
}

async fn assert_quorum_requests(server: &MockServer) {
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().any(|request| {
        let body = String::from_utf8_lossy(&request.body);
        body.contains("[PRIOR_VOTER_DRAFT]") && body.contains("The heron returned at dawn.")
    }));
    assert!(requests.iter().any(|request| {
        let body = String::from_utf8_lossy(&request.body);
        body.contains("[QUORUM_SYNTHESIS]")
            && body.contains("The heron returned after the rain.")
            && body.contains("Report the fixture survey evidence.")
    }));
}

include!("quorum_auth_refresh.rs");
