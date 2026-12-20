use super::super::*;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;

fn test_adapter(api_base: String) -> SlackAdapter {
    let config: SlackConfig =
        serde_json::from_str(r#"{"token":"xoxb-test","app_token":"xapp-test"}"#).expect("config");
    let mut adapter = SlackAdapter::new(config).expect("adapter");
    adapter.api_base = api_base;
    adapter.client = Client::builder().no_proxy().build().expect("client");
    adapter
}

fn closed_local_base() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

#[test]
fn slack_config_socket_and_helper_edge_cases() {
    let cfg: SlackConfig = serde_json::from_str(r#"{"token":"xoxb-test"}"#).expect("cfg");
    assert!(cfg.reactions);
    assert!(SlackMediaFile::from_value(&serde_json::json!({})).is_none());

    let mut session = SocketModeSession::new();
    for env_type in ["interactive", "slash_commands"] {
        let env = SocketModeEnvelope {
            envelope_type: env_type.into(),
            envelope_id: Some("e1".into()),
            payload: None,
        };
        assert_eq!(session.handle_envelope(&env), SocketModeAction::Ack);
    }

    assert!(parse_slack_mention_pattern_values("   ").is_empty());
    assert_eq!(
        parse_slack_mention_pattern_values("[123, true]"),
        vec!["123"]
    );
    assert_eq!(
        parse_slack_mention_pattern_values(r#"{"a":1}"#),
        vec![r#"{"a":1}"#]
    );
    assert!(compile_slack_mention_patterns(&["[unclosed".into()]).is_empty());
    assert!(!slack_message_matches_mention_patterns(
        "   ",
        &["bot".into()]
    ));
    assert_eq!(split_message("日本", 2), vec!["日", "本"]);
}

#[test]
fn slack_reactions_enabled_and_poisoned_warning_locks() {
    let adapter = test_adapter(closed_local_base());
    let _ = adapter.reactions_enabled();

    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = adapter.group_dm_scope_warned.lock().expect("lock");
        panic!("poison group_dm_scope_warned");
    }));
    assert!(!adapter.warn_if_missing_group_dm_scopes("im:history", Some("ws")));

    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = adapter.user_token_warned.lock().expect("lock");
        panic!("poison user_token_warned");
    }));
    assert!(!adapter.warn_if_user_token(Some("U1"), None, Some("ws")));

    let err = SlackAdapter::build_file_upload_client(Client::builder().user_agent("\n"))
        .expect_err("invalid user agent");
    assert!(err
        .to_string()
        .contains("Failed to build Slack file upload client:"));
}

#[tokio::test]
async fn slack_adapter_network_and_json_parse_error_paths() {
    let closed = test_adapter(closed_local_base());
    assert!(closed.get_socket_mode_url().await.is_err());
    assert!(closed.list_user_conversations().await.is_err());
    assert!(closed.get_permalink("C1", "1.0").await.is_err());

    let server = MockServer::start().await;
    for (verb, route, body) in [
        ("POST", "/chat.postMessage", r#"{"ok":true}"#),
        ("POST", "/reactions.remove", r#"{"ok":true}"#),
        ("POST", "/files.getUploadURLExternal", "not-json"),
        ("POST", "/apps.connections.open", "not-json"),
        ("POST", "/auth.test", "not-json"),
        ("GET", "/users.info", "not-json"),
        ("GET", "/users.conversations", "not-json"),
        ("GET", "/chat.getPermalink", "not-json"),
        ("POST", "/conversations.setTopic", "not-json"),
    ] {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
    }

    let adapter = test_adapter(server.uri());
    assert_eq!(
        adapter.post_message("C1", "hi", None).await.expect("post"),
        ""
    );
    adapter
        .remove_reaction("C1", "1.0", "thumbsup")
        .await
        .expect("remove");
    assert!(adapter.get_socket_mode_url().await.is_err());
    assert!(adapter
        .warn_if_slack_auth_test_health_issues(&server.uri())
        .await
        .is_err());
    assert!(adapter.get_user_info("U1").await.is_err());
    assert!(adapter.list_user_conversations().await.is_err());
    assert!(adapter.get_permalink("C1", "1.0").await.is_err());
    assert!(adapter.set_topic("C1", "topic").await.is_err());
}

#[tokio::test]
async fn slack_adapter_upload_transport_and_parse_errors() {
    let closed = test_adapter(closed_local_base());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/files.getUploadURLExternal"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
        .mount(&server)
        .await;
    let adapter = test_adapter(server.uri());

    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("a.txt");
    tokio::fs::write(&file, b"hi").await.expect("write");
    let file_str = file.to_str().expect("path");
    assert!(closed
        .upload_file("C1", file_str, None, None)
        .await
        .is_err());
    assert!(adapter
        .upload_file("C1", file_str, None, None)
        .await
        .is_err());

    let closed_upload_base = closed_local_base();
    let upload_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/files.getUploadURLExternal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file_id": "F1",
            "upload_url": format!("{closed_upload_base}/upload"),
        })))
        .expect(1)
        .mount(&upload_server)
        .await;
    let mut upload_err_adapter = test_adapter(upload_server.uri());
    upload_err_adapter.file_upload_origin = reqwest::Url::parse(&closed_upload_base).expect("url");
    upload_err_adapter.file_upload_client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let upload_err = upload_err_adapter
        .upload_file("C1", file_str, None, None)
        .await
        .expect_err("upload transport error");
    assert!(upload_err.to_string().contains("Slack file upload failed:"));
}
