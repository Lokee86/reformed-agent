// Each caller runs in its own process so the provider environment and auth store are private.
async fn nous_sign_in_portal() -> MockServer {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    restrict_auth_fixture_to_loopback();
    let portal = MockServer::start().await;
    let origin = portal.uri();
    std::env::set_var("HERMES_NO_BROWSER", "1");
    std::env::set_var("HERMES_TOKEN_STORE_KEY_B64", STANDARD.encode([0u8; 32]));
    std::env::set_var("HERMES_PORTAL_BASE_URL", &origin);
    std::env::set_var("NOUS_INFERENCE_BASE_URL", format!("{origin}/inference/v1"));
    Mock::given(method("POST"))
        .and(path("/api/oauth/device/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "fixture-device",
            "user_code": "FIXTURE",
            "verification_uri": format!("{origin}/verify"),
            "interval": 1,
        })))
        .expect(1)
        .mount(&portal)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .and(wiremock::matchers::body_string_contains(
            "device_code=fixture-device",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": nous_fixture_jwt("approved", 3600),
            "refresh_token": "fixture-renewal",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&portal)
        .await;
    portal
}

#[tokio::test]
async fn runtime_sign_in_refreshes_the_approved_session_and_reuses_it() {
    if !crate::isolated_test_profile::enter(
        "app::tests::runtime_sign_in_refreshes_the_approved_session_and_reuses_it",
    ) {
        return;
    }
    let portal = nous_sign_in_portal().await;
    let refreshed = nous_fixture_jwt("refreshed", 3600);
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .and(refresh_form_with_token("fixture-renewal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": refreshed,
            "refresh_token": "next-renewal",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&portal)
        .await;

    let mut app = build_minimal_test_app_with_memory(hermes_home_dir(), false);
    app.current_model = "nous:fixture".into();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(StreamHandle::from(tx)));
    app.refresh_runtime_provider_credentials_if_needed(false)
        .await;
    assert!(runtime_auth_notice(&mut events).contains("launching portal login flow"));
    assert!(runtime_auth_notice(&mut events).contains("Nous OAuth state refreshed"));
    assert_eq!(
        runtime_auth_notice(&mut events),
        "refreshed Nous runtime credential"
    );
    assert_eq!(std::env::var("NOUS_API_KEY").unwrap(), refreshed);
    let saved = crate::auth::read_nous_auth_state().unwrap().unwrap();
    assert_eq!(saved.access_token, refreshed);
    assert_eq!(saved.refresh_token.as_deref(), Some("next-renewal"));

    std::env::remove_var("NOUS_API_KEY");
    app.refresh_runtime_provider_credentials_if_needed(false)
        .await;
    assert_eq!(std::env::var("NOUS_API_KEY").unwrap(), refreshed);
    assert_eq!(
        runtime_auth_notice(&mut events),
        "refreshed Nous runtime credential"
    );
    app.refresh_runtime_provider_credentials_if_needed(false)
        .await;
    assert!(events.try_recv().is_err());
    assert_eq!(portal.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn runtime_sign_in_does_not_install_a_credential_after_refresh_is_refused() {
    if !crate::isolated_test_profile::enter(
        "app::tests::runtime_sign_in_does_not_install_a_credential_after_refresh_is_refused",
    ) {
        return;
    }
    let portal = nous_sign_in_portal().await;
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .and(refresh_form_with_token("fixture-renewal"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .expect(1)
        .mount(&portal)
        .await;
    let mut app = build_minimal_test_app_with_memory(hermes_home_dir(), false);
    app.current_model = "nous:fixture".into();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(StreamHandle::from(tx)));
    app.refresh_runtime_provider_credentials_if_needed(false)
        .await;
    assert!(runtime_auth_notice(&mut events).contains("launching portal login flow"));
    assert!(runtime_auth_notice(&mut events).contains("Nous OAuth state refreshed"));
    let warning = runtime_auth_notice(&mut events);
    assert!(warning.contains("Nous credential refresh skipped"));
    assert!(warning.contains("400"));
    assert!(std::env::var_os("NOUS_API_KEY").is_none());
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn runtime_sign_in_reports_a_failed_save_without_replacing_the_store() {
    if !crate::isolated_test_profile::enter(
        "app::tests::runtime_sign_in_reports_a_failed_save_without_replacing_the_store",
    ) {
        return;
    }
    let _portal = nous_sign_in_portal().await;
    let home = hermes_home_dir();
    let mut app = build_minimal_test_app_with_memory(home.clone(), false);
    let blocked = home.join("directory-instead-of-file.json");
    std::fs::create_dir(&blocked).unwrap();
    std::env::set_var("HERMES_AUTH_FILE", &blocked);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(StreamHandle::from(tx)));
    assert!(!app.attempt_interactive_nous_login("expired").await);
    assert!(runtime_auth_notice(&mut events).contains("launching portal login flow"));
    assert!(runtime_auth_notice(&mut events).contains("Nous OAuth state save failed"));
    assert!(blocked.is_dir());
    assert!(std::env::var_os("NOUS_API_KEY").is_none());
}

#[tokio::test]
async fn attempt_interactive_nous_login_saves_device_code_tokens() {
    if !crate::isolated_test_profile::enter(
        "app::tests::attempt_interactive_nous_login_saves_device_code_tokens",
    ) {
        return;
    }
    let _portal = nous_sign_in_portal().await;
    let mut app = build_minimal_test_app_with_memory(hermes_home_dir(), false);
    assert!(app.attempt_interactive_nous_login("expired").await);
    let saved = crate::auth::read_nous_auth_state().unwrap().unwrap();
    assert_eq!(saved.refresh_token.as_deref(), Some("fixture-renewal"));
    assert_eq!(saved.token_type, "Bearer");
}

#[tokio::test]
async fn runtime_sign_in_does_not_reuse_expired_state_during_refresh_contention() {
    if !crate::isolated_test_profile::enter(
        "app::tests::runtime_sign_in_does_not_reuse_expired_state_during_refresh_contention",
    ) {
        return;
    }
    let portal = nous_sign_in_portal().await;
    let mut app = build_minimal_test_app_with_memory(hermes_home_dir(), false);
    assert!(app.attempt_interactive_nous_login("expired").await);
    let mut saved = crate::auth::read_nous_auth_state().unwrap().unwrap();
    saved.access_token = nous_fixture_jwt("expired", -3600);
    crate::auth::save_nous_auth_state_async(&saved)
        .await
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .and(refresh_form_with_token("fixture-renewal"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({"error": "slow_down"})))
        .expect(2)
        .mount(&portal)
        .await;

    app.current_model = "nous:fixture".into();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(StreamHandle::from(tx)));
    app.refresh_runtime_provider_credentials_if_needed(true)
        .await;
    let warning = runtime_auth_notice(&mut events);
    assert!(warning.contains("cached credential hydration failed after refresh contention"));
    assert!(runtime_auth_notice(&mut events).contains("Nous credential refresh skipped"));
    assert!(std::env::var_os("NOUS_API_KEY").is_none());
    let retained = crate::auth::read_nous_auth_state().unwrap().unwrap();
    assert_eq!(retained.access_token, saved.access_token);
    assert_eq!(retained.refresh_token, saved.refresh_token);
}

#[tokio::test]
async fn runtime_sign_in_reports_a_refused_device_request() {
    if !crate::isolated_test_profile::enter(
        "app::tests::runtime_sign_in_reports_a_refused_device_request",
    ) {
        return;
    }
    restrict_auth_fixture_to_loopback();
    let portal = MockServer::start().await;
    std::env::set_var("HERMES_NO_BROWSER", "1");
    std::env::set_var("HERMES_PORTAL_BASE_URL", portal.uri());
    Mock::given(method("POST"))
        .and(path("/api/oauth/device/code"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error": "denied"})))
        .expect(1)
        .mount(&portal)
        .await;
    let mut app = build_minimal_test_app_with_memory(hermes_home_dir(), false);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(StreamHandle::from(tx)));
    assert!(!app.attempt_interactive_nous_login("expired").await);
    assert!(runtime_auth_notice(&mut events).contains("launching portal login flow"));
    let warning = runtime_auth_notice(&mut events);
    assert!(warning.contains("interactive login failed"));
    assert!(warning.contains("403"));
    assert!(crate::auth::read_nous_auth_state().unwrap().is_none());
}

#[tokio::test]
async fn force_auth_refresh_relogins_nous_when_credentials_missing() {
    if !crate::isolated_test_profile::enter(
        "app::tests::force_auth_refresh_relogins_nous_when_credentials_missing",
    ) {
        return;
    }
    let portal = nous_sign_in_portal().await;
    let refreshed = nous_fixture_jwt("relogged", 3600);
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .and(refresh_form_with_token("fixture-renewal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": refreshed,
            "refresh_token": "next-renewal",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&portal)
        .await;

    let mut app = build_minimal_test_app_with_memory(hermes_home_dir(), false);
    app.current_model = "nous:fixture".into();
    assert!(app.force_auth_refresh_after_error().await);
    assert_eq!(std::env::var("NOUS_API_KEY").unwrap(), refreshed);
}
