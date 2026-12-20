// Keep the synthetic voter stable when the local provider catalogue changes.
const NOUS_VOTER: &str = "fixture-voter-20260101";

fn fixture_nous_jwt(sub: &str) -> String {
    use base64::{engine::general_purpose, Engine as _};

    let claims = serde_json::json!({
        "sub": sub,
        "exp": jiff::Timestamp::now().as_second() + 3600,
        "scope": "inference:invoke",
    });
    format!(
        "e30.{}.fixture",
        general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    )
}

fn write_legacy_nous_oauth(home: &Path, server_uri: &str, access_token: &str) -> std::path::PathBuf {
    std::fs::create_dir_all(home.join("auth")).unwrap();
    let legacy_nous = home.join("nous-oauth.json");
    let oauth = serde_json::json!({
        "client_id": "fixture-client",
        "scope": "inference:invoke",
        "token_type": "Bearer",
        "access_token": access_token,
        "refresh_token": "fixture-nous-refresh",
        "portal_base_url": server_uri,
        "inference_base_url": server_uri,
        "obtained_at": hermes_core::time::now_rfc3339(),
    });
    std::fs::write(&legacy_nous, oauth.to_string()).unwrap();
    legacy_nous
}

/// Routes the Nous voter to the mock server with `access_token` as its stored credential.
fn configure_nous_refresh_environment(
    home: &Path,
    server_uri: &str,
    access_token: &str,
) -> EnvSnapshot {
    use base64::{engine::general_purpose, Engine as _};

    let env = EnvSnapshot::capture(&[
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "HERMES_QUORUM_VOTER_RETRY_LIMIT",
        "HERMES_NOUS_OAUTH_FILE",
        "HERMES_PORTAL_BASE_URL",
        "NOUS_INFERENCE_BASE_URL",
        "HERMES_AUTO_NOUS_REAUTH",
        "HERMES_TOKEN_STORE_KEY_B64",
        "NOUS_API_KEY",
    ]);
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NOUS_API_KEY"] {
        std::env::remove_var(key);
    }
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("HERMES_QUORUM_VOTER_PASSES", "1");
    std::env::set_var("HERMES_QUORUM_VOTER_RETRY_LIMIT", "2");
    let legacy_nous = write_legacy_nous_oauth(home, server_uri, access_token);
    std::env::set_var("HERMES_NOUS_OAUTH_FILE", &legacy_nous);
    std::env::set_var("HERMES_PORTAL_BASE_URL", server_uri);
    std::env::set_var("NOUS_INFERENCE_BASE_URL", server_uri);
    std::env::set_var("HERMES_AUTO_NOUS_REAUTH", "off");
    let store_key = general_purpose::STANDARD.encode([0u8; 32]);
    std::env::set_var("HERMES_TOKEN_STORE_KEY_B64", store_key);
    env
}

fn nous_chat_request() -> wiremock::MockBuilder {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"model": NOUS_VOTER}),
        ))
}

async fn mount_nous_refresh_mocks(server: &MockServer, refreshed_key: &str) {
    // 1. OAuth refresh endpoint returns a new Nous bearer token.
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": refreshed_key,
            "refresh_token": "fixture-nous-refresh-next",
            "expires_in": 3600,
        })))
        .expect(1..)
        .mount(server)
        .await;

    // 2. The first Nous request returns 401. The refreshed credential succeeds.
    nous_chat_request()
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": {"message": "401 unauthorized token"}
        })))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
    let refreshed = format!("Bearer {refreshed_key}");
    nous_chat_request()
        .and(wiremock::matchers::header("Authorization", refreshed.as_str()))
        .respond_with(quorum_survey_response(
            NOUS_VOTER,
            "Heron confirmed after refresh.",
        ))
        .expect(1)
        .mount(server)
        .await;
}

fn nous_refresh_app(
    home: &Path,
    server: &MockServer,
    fixture_key: String,
) -> (App, tokio::sync::mpsc::UnboundedReceiver<crate::tui::Event>) {
    // Block sessions.db with a directory so quorum autosave logs a warning and continues.
    std::fs::create_dir_all(home.join("sessions.db")).unwrap();
    set_quorum_policy(
        true,
        Some(3),
        Some(vec![
            format!("nous:{NOUS_VOTER}"),
            "custom:survey-b".into(),
            "custom:survey-c".into(),
        ]),
    )
    .unwrap();

    let mut app = survey_quorum_app(home, server, fixture_key);
    Arc::make_mut(&mut app.config).llm_providers.insert(
        "nous".to_string(),
        LlmProviderConfig {
            base_url: Some(server.uri()),
            api_key: None,
            models: vec![NOUS_VOTER.to_string()],
            request_timeout_seconds: Some(5.0),
            ..Default::default()
        },
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(StreamHandle::from(tx)));
    app.quorum_armed_once = true;
    (app, rx)
}

fn assert_nous_refresh_outcome(
    app: &App,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::tui::Event>,
    home: &Path,
) {
    assert_eq!(
        App::extract_last_assistant_output(&app.messages),
        "Two voters confirmed the heron."
    );
    let mut saw_done = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, crate::tui::Event::AgentDone) {
            saw_done = true;
        }
    }
    assert!(saw_done, "quorum should emit AgentDone on stream_handle");
    let report = read_quorum_artifact(home);
    assert_eq!(report["voters"][0]["status"], "ok");
    assert_eq!(report["voters"][1]["status"], "ok");
    let failed = &report["voters"][2];
    assert_eq!(failed["status"], "error");
    let error = failed["error"].as_str().unwrap();
    assert!(error.contains("empty assistant output"), "{failed}");
}

#[tokio::test]
async fn quorum_auth_refresh_empty_output_and_autosave_skip() {
    let _lock = test_env_lock::lock_async().await;
    let temp = tempfile::tempdir().unwrap();
    let _env = configure_quorum_fixture_environment(temp.path());
    let server = MockServer::start().await;
    let fixture_key = format!("fixture-{}", uuid::Uuid::new_v4());
    let initial_key = fixture_nous_jwt("original");
    let _nous_env = configure_nous_refresh_environment(temp.path(), &server.uri(), &initial_key);
    mount_nous_refresh_mocks(&server, &fixture_nous_jwt("refreshed")).await;

    // 3. survey-b succeeds, survey-c returns empty output, survey-summary synthesizes.
    mock_quorum_surveys(
        &server,
        &fixture_key,
        &[
            ("survey-b", "Heron spotted by the bridge."),
            ("survey-c", "   "),
            ("survey-summary", "Two voters confirmed the heron."),
        ],
    )
    .await;

    let (mut app, mut rx) = nous_refresh_app(temp.path(), &server, fixture_key);
    // Hang guard only: this flow takes about 13 s in a plain build and over 20 s under
    // coverage instrumentation.
    tokio::time::timeout(std::time::Duration::from_secs(60), app.run_agent())
        .await
        .expect("run_agent quorum timed out")
        .expect("quorum run_agent should succeed");
    assert_nous_refresh_outcome(&app, &mut rx, temp.path());
}
