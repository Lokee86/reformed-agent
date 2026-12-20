use super::super::*;
use super::views_and_meta::parse_slack_composite_thread_ref;
use super::views_and_meta::validate_slack_title;
use super::views_and_meta::SLACK_TITLE_MAX_CHARS;
use serde_json::json;
use wiremock::matchers::body_json;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;

fn slack_title_adapter(server: &MockServer) -> SlackAdapter {
    let mut adapter = SlackAdapter::new(SlackConfig {
        token: concat!("fixture", "-slack-bot").into(),
        app_token: None,
        socket_mode: false,
        reactions: true,
        require_mention: false,
        bot_user_id: None,
        mention_patterns: Vec::new(),
        proxy: AdapterProxyConfig::default(),
    })
    .expect("adapter");
    adapter.api_base = server.uri();
    adapter.client = Client::builder().no_proxy().build().expect("client");
    adapter
}

#[test]
fn slack_titles_reject_unicode_separators_controls_and_overflow() {
    assert_eq!(
        validate_slack_title("  Sprint 18 review  ").expect("clean title"),
        "Sprint 18 review"
    );
    let exact_max = "a".repeat(SLACK_TITLE_MAX_CHARS);
    assert_eq!(
        validate_slack_title(&exact_max).expect("exact 250 chars"),
        exact_max
    );
    for bad in [
        "",
        "   ",
        "Line\u{2028}separator",
        "\u{2028}leading",
        "trailing\u{2028}",
        "Para\u{2029}separator",
        "\u{2029}leading",
        "trailing\u{2029}",
        "new\nline",
        "carriage\rreturn",
        "tab\tchar",
        "bidi\u{202e}spoof",
        "zwsp\u{200b}hidden",
        "bom\u{feff}title",
        "tag\u{e0001}title",
        &"b".repeat(SLACK_TITLE_MAX_CHARS + 1),
    ] {
        assert!(validate_slack_title(bad).is_err(), "reject {bad:?}");
    }
    assert_eq!(
        parse_slack_composite_thread_ref(" C123 : 1700.01 "),
        Some(("C123", "1700.01"))
    );
    for invalid in ["C123", ":1700.01", "C123:", "C123:1700.01:extra", " : "] {
        assert!(
            parse_slack_composite_thread_ref(invalid).is_none(),
            "{invalid}"
        );
    }
}

#[tokio::test]
async fn slack_title_endpoints_reject_unicode_separators_before_network() {
    let server = MockServer::start().await;
    let adapter = slack_title_adapter(&server);

    assert!(adapter.set_topic("C1", "Bad\u{2028}topic").await.is_err());
    assert!(adapter.set_topic("C1", "Bad\u{2029}topic").await.is_err());
    assert!(adapter
        .post_assistant_thread_title(" ", "1.0", "Valid")
        .await
        .is_err());
    assert!(adapter
        .post_assistant_thread_title("C1", " ", "Valid")
        .await
        .is_err());
    assert!(adapter
        .post_assistant_thread_title("C1", "1.0", "Bad\u{2028}title")
        .await
        .is_err());
    assert!(adapter
        .upload_file("C1", "/nonexistent", Some("Bad\u{2029}title"), None)
        .await
        .is_err());
    assert!(
        PlatformAdapter::rename_thread(&adapter, "C1:1.0", "Bad\u{2028}title")
            .await
            .is_err()
    );
    assert!(
        !PlatformAdapter::rename_thread(&adapter, "not-composite", "Valid title")
            .await
            .expect("false")
    );
    assert!(server.received_requests().await.expect("reqs").is_empty());
}

#[tokio::test]
async fn slack_rename_thread_and_set_topic_post_trimmed_titles() {
    let server = MockServer::start().await;
    let adapter = slack_title_adapter(&server);
    Mock::given(method("POST"))
        .and(path("/assistant.threads.setTitle"))
        .and(body_json(json!({
            "channel_id": "C1",
            "thread_ts": "1700.01",
            "title": "Release readiness"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/conversations.setTopic"))
        .and(body_json(json!({
            "channel": "C1",
            "topic": "Daily sync"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    assert!(
        PlatformAdapter::rename_thread(&adapter, "C1:1700.01", "  Release readiness  ")
            .await
            .expect("rename thread")
    );
    adapter
        .set_topic("C1", "  Daily sync  ")
        .await
        .expect("set topic");
}

#[tokio::test]
async fn slack_upload_file_sends_validated_trimmed_title() {
    let server = MockServer::start().await;
    let mut adapter = slack_title_adapter(&server);
    adapter.file_upload_origin = reqwest::Url::parse(&server.uri()).expect("origin");
    adapter.file_upload_client = Client::builder().no_proxy().build().expect("upload client");

    let url_body =
        json!({"ok": true, "file_id": "F42", "upload_url": format!("{}/up", server.uri())});
    Mock::given(method("POST"))
        .and(path("/files.getUploadURLExternal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(url_body))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/up"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let done = json!({"files": [{"id": "F42", "title": "Build log"}], "channel_id": "C1", "thread_ts": "1700.01"});
    Mock::given(method("POST"))
        .and(path("/files.completeUploadExternal"))
        .and(body_json(done))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("build.log");
    tokio::fs::write(&file, b"ok").await.expect("write");
    adapter
        .upload_file(
            "C1",
            file.to_str().expect("path"),
            Some("  Build log  "),
            Some("1700.01"),
        )
        .await
        .expect("upload");
}
