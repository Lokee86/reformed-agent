use super::*;
use crate::conformance::close_after_reading;
use hermes_core::errors::SendErrorKind;
use std::collections::BTreeMap;
use std::time::Duration;
use wiremock::matchers::{basic_auth, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT: &str = "fixture-account";
const FROM: &str = "+10000000000";
const TO: &str = "+10000000001";
/// Twilio's documented limit for GSM-7 text; the suite's long text is sized by it.
const MAX_SMS_CHARS: usize = 1600;
const MESSAGES_PATH: &str = "/2010-04-01/Accounts/fixture-account/Messages.json";

fn fixture_adapter(server: &MockServer) -> SmsAdapter {
    let mut adapter = SmsAdapter::new(SmsConfig {
        provider: "twilio".into(),
        account_sid: ACCOUNT.into(),
        auth_token: format!("sms-fixture-{}", server.address().port()),
        from_number: FROM.into(),
        proxy: AdapterProxyConfig::default(),
    })
    .unwrap();
    assert_eq!(
        adapter.messages_url,
        format!("https://api.twilio.com{MESSAGES_PATH}")
    );
    adapter.messages_url = format!("{}{MESSAGES_PATH}", server.uri());
    adapter.client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    adapter
}

#[tokio::test]
async fn sms_adapter_tracks_running_state_and_ignores_edits() {
    let server = MockServer::start().await;
    let adapter = fixture_adapter(&server);
    assert_eq!(adapter.platform_name(), "sms");
    assert_eq!(adapter.config().from_number, FROM);
    assert!(!adapter.is_running());

    adapter.start().await.unwrap();
    assert!(adapter.is_running());
    adapter
        .edit_message(TO, "message-1", "Revised")
        .await
        .unwrap();
    adapter.stop().await.unwrap();
    assert!(!adapter.is_running());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn sms_and_mms_submit_the_expected_fields_and_local_attachment_label() {
    let server = MockServer::start().await;
    let adapter = fixture_adapter(&server);
    Mock::given(method("POST"))
        .and(path(MESSAGES_PATH))
        .and(basic_auth(ACCOUNT, adapter.config().auth_token.as_str()))
        .respond_with(ResponseTemplate::new(201))
        .expect(3)
        .mount(&server)
        .await;
    let media = "https://example.invalid/fixture.png";
    adapter
        .send_message(TO, "Sample & notes", None)
        .await
        .unwrap();
    adapter
        .send_file(TO, media, Some("Image caption"))
        .await
        .unwrap();
    adapter
        .send_file(TO, "fixtures/notes.txt", Some("Local caption"))
        .await
        .unwrap();

    server.verify().await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    for (request, (body, media)) in requests.iter().zip([
        ("Sample & notes", None),
        ("Image caption", Some(media)),
        ("[Attachment: notes.txt] Local caption", None),
    ]) {
        let fields: BTreeMap<_, _> = url::form_urlencoded::parse(&request.body).collect();
        assert_eq!(fields.get("To").map(|value| value.as_ref()), Some(TO));
        assert_eq!(fields.get("From").map(|value| value.as_ref()), Some(FROM));
        assert_eq!(fields.get("Body").map(|value| value.as_ref()), Some(body));
        assert_eq!(fields.get("MediaUrl").map(|value| value.as_ref()), media);
        assert_eq!(fields.len(), 3 + usize::from(media.is_some()));
    }
}

#[tokio::test]
async fn sms_and_mms_report_api_rejections_and_request_errors() {
    let server = MockServer::start().await;
    let mut adapter = fixture_adapter(&server);
    Mock::given(method("POST"))
        .and(path(MESSAGES_PATH))
        .and(basic_auth(ACCOUNT, adapter.config().auth_token.as_str()))
        .respond_with(ResponseTemplate::new(400).set_body_string("Fixture rejection"))
        .expect(2)
        .mount(&server)
        .await;
    let media = "https://example.invalid/fixture.png";
    let error = adapter.send_message(TO, "Sample", None).await.unwrap_err();
    assert!(
        matches!(error, GatewayError::SendFailed(text) if text == "Twilio API error: HTTP 400 Bad Request: Fixture rejection")
    );
    let error = adapter.send_file(TO, media, None).await.unwrap_err();
    assert!(
        matches!(error, GatewayError::SendFailed(text) if text == "Twilio MMS error: HTTP 400 Bad Request: Fixture rejection")
    );
    server.verify().await;

    server.reset().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3"))
        .expect(2)
        .mount(&server)
        .await;
    let error = adapter.send_message(TO, "Sample", None).await.unwrap_err();
    assert!(matches!(
        error,
        GatewayError::RateLimited {
            retry_after_secs: Some(3)
        }
    ));
    let error = adapter.send_file(TO, media, None).await.unwrap_err();
    assert!(matches!(error, GatewayError::RateLimited { .. }));
    server.verify().await;

    // A URL that cannot be built never reached the network.
    adapter.messages_url = "http://[".into();
    let error = adapter.send_message(TO, "Sample", None).await.unwrap_err();
    assert!(
        matches!(error, GatewayError::SendFailed(text) if text.starts_with("Twilio send failed:"))
    );
    let error = adapter.send_file(TO, media, None).await.unwrap_err();
    assert!(
        matches!(error, GatewayError::SendFailed(text) if text.starts_with("Twilio MMS send failed:"))
    );
}

#[tokio::test]
async fn sms_failure_after_the_request_was_sent_is_not_marked_retryable() {
    let mut adapter = fixture_adapter(&MockServer::start().await);
    let media = "https://example.invalid/fixture.png";
    adapter.messages_url = format!(
        "{}{MESSAGES_PATH}",
        close_after_reading("Body=Accepted").await
    );
    let error = adapter
        .send_message(TO, "Accepted", None)
        .await
        .unwrap_err();
    assert_eq!(error.send_error_kind(), SendErrorKind::Unknown);
    assert!(matches!(error, GatewayError::SendFailed(_)));
    assert!(!error.to_string().contains(ACCOUNT), "{error}");

    adapter.messages_url = format!("{}{MESSAGES_PATH}", close_after_reading("Body=").await);
    let error = adapter.send_file(TO, media, None).await.unwrap_err();
    assert_eq!(error.send_error_kind(), SendErrorKind::Unknown);
    assert!(!error.to_string().contains(ACCOUNT), "{error}");

    // Nothing listens here, so nothing was sent and a retry is safe.
    adapter.messages_url = format!("http://127.0.0.1:9{MESSAGES_PATH}");
    let error = adapter
        .send_message(TO, "Accepted", None)
        .await
        .unwrap_err();
    assert!(matches!(error, GatewayError::ConnectionFailed(_)));
    assert_eq!(error.send_error_kind(), SendErrorKind::Transient);
    assert!(!error.to_string().contains(ACCOUNT), "{error}");
}

fn form_field(request: &wiremock::Request, name: &str) -> Option<String> {
    url::form_urlencoded::parse(&request.body)
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// SMS under the shared adapter conformance suite: an outbound-only REST
/// adapter with no edits, deletes, reactions, splitting or inbound events.
struct Sms;

impl crate::conformance::Subject for Sms {
    const PLATFORM: &'static str = "sms";
    const CHAT: &'static str = TO;
    const SECRET: &'static str = "conformance-sms-token";

    fn capabilities() -> crate::conformance::Capabilities {
        crate::conformance::Capabilities {
            max_text_chars: Some(MAX_SMS_CHARS),
            native_image_url: false,
            edits: false,
            deletes: false,
            reactions: false,
            inbound: None,
        }
    }

    fn adapter(base_url: &str) -> Box<dyn PlatformAdapter> {
        let mut adapter = SmsAdapter::new(SmsConfig {
            provider: "twilio".into(),
            account_sid: ACCOUNT.into(),
            auth_token: Self::SECRET.into(),
            from_number: FROM.into(),
            proxy: AdapterProxyConfig::default(),
        })
        .unwrap();
        adapter.messages_url = format!("{base_url}{MESSAGES_PATH}");
        adapter.client = Client::builder().no_proxy().build().unwrap();
        Box::new(adapter)
    }

    fn ok_response(_request: &wiremock::Request) -> ResponseTemplate {
        ResponseTemplate::new(201).set_body_json(serde_json::json!({"sid": "SM0"}))
    }

    fn delivered_text(request: &wiremock::Request) -> Option<String> {
        form_field(request, "Body")
    }

    fn delivered_chat(request: &wiremock::Request) -> Option<String> {
        form_field(request, "To")
    }
}

#[tokio::test]
async fn sms_meets_the_adapter_conformance_contract() {
    // S3 is a known failure: Twilio's limit depends on the text encoding, and
    // sending a long reply as several messages can fail part-way after earlier
    // parts were sent and billed, so the adapter sends one message.
    crate::conformance::run::<Sms>(&["S3"]).await;
}
