use std::collections::BTreeMap;

use wiremock::matchers::{header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

fn setup_webhook_test_state(port: u16) -> (tempfile::TempDir, Cli) {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_yaml = format!(
        "platforms:\n  webhook:\n    enabled: true\n    host: \"127.0.0.1\"\n    port: {port}\n"
    );
    std::fs::write(dir.path().join("config.yaml"), config_yaml).expect("write config");

    let mut cli = <Cli as clap::Parser>::try_parse_from(["reformed"]).expect("parse cli");
    cli.config_dir = Some(dir.path().to_string_lossy().into_owned());

    let mut subs = BTreeMap::new();
    subs.insert(
        "hook-a".to_string(),
        WebhookSubscription {
            description: "fixture route".to_string(),
            events: vec![],
            secret: "fixture-webhook-hmac-material".to_string(),
            prompt: String::new(),
            skills: vec![],
            deliver: "log".to_string(),
            created_at: "2026-12-18T00:00:00Z".to_string(),
            deliver_extra: None,
            deliver_only: false,
        },
    );
    save_webhook_subscriptions(&webhook_subscriptions_path(&cli), &subs)
        .expect("save subscriptions");
    (dir, cli)
}

async fn invoke_webhook_test(cli: Cli, payload: Option<&str>) -> Result<(), AgentError> {
    run_webhook(
        cli,
        Some("test".to_string()),
        Some("hook-a".to_string()),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        payload.map(str::to_owned),
    )
    .await
}

#[tokio::test]
async fn run_webhook_test_refuses_redirects_to_capture_server() {
    let trap = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&trap)
        .await;

    let origin = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhooks/hook-a"))
        .and(header_exists("x-hub-signature-256"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/capture", trap.uri())),
        )
        .expect(1)
        .mount(&origin)
        .await;

    let (_dir, cli) = setup_webhook_test_state(origin.address().port());
    let err = invoke_webhook_test(cli, Some(r#"{"event":"ping"}"#))
        .await
        .expect_err("redirect from webhook test target must fail closed");
    assert!(err.to_string().contains("refused redirect"), "{err}");
    origin.verify().await;
    trap.verify().await;
}

#[tokio::test]
async fn run_webhook_test_delivers_signed_request_on_200() {
    let ok_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhooks/hook-a"))
        .and(header_exists("x-hub-signature-256"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .expect(1)
        .mount(&ok_server)
        .await;

    let (_dir, cli) = setup_webhook_test_state(ok_server.address().port());
    invoke_webhook_test(cli, None)
        .await
        .expect("200 OK webhook test succeeds");
    ok_server.verify().await;
}
