use super::*;
use crate::agent_loop::{classify_error, is_transient_stream_error, ErrorClass};
use crate::provider::redirect_guard::{
    format_origin, same_origin, validate_redirect_target, CROSS_ORIGIN_REDIRECT_ERR_LOWER,
    CROSS_ORIGIN_REDIRECT_ERR_PREFIX,
};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn anthropic_ok_body() -> Value {
    serde_json::json!({
        "id": "msg_redirect_ok",
        "type": "message",
        "role": "assistant",
        "model": "claude-3-5-sonnet-20241022",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
}

async fn mount_post_redirect(server: &MockServer, route: &str, status: u16, location: String) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).insert_header("location", location))
        .mount(server)
        .await;
}

async fn mount_anthropic_ok(server: &MockServer, route: &str, api_key: &str, relay_token: &str) {
    Mock::given(method("POST"))
        .and(path(route))
        .and(header("x-api-key", api_key))
        .and(header("x-relay-token", relay_token))
        .respond_with(ResponseTemplate::new(200).set_body_json(anthropic_ok_body()))
        .mount(server)
        .await;
}

async fn send_anthropic(
    provider: &AnthropicProvider,
    text: &str,
) -> Result<LlmResponse, AgentError> {
    provider
        .chat_completion(&[Message::user(text)], &[], None, None, None, None)
        .await
}

#[test]
fn same_origin_enforces_scheme_host_trailing_dot_and_port_rules() {
    let url = |raw: &str| reqwest::Url::parse(raw).expect("valid url");
    assert!(same_origin(
        &url("http://sentinel.invalid/v1/messages"),
        &url("http://SENTINEL.INVALID:80/next")
    ));
    assert!(same_origin(
        &url("https://[::1]/a"),
        &url("https://[::1]:443/b")
    ));
    for (from, to) in [
        ("https://sentinel.invalid/a", "http://sentinel.invalid/a"),
        (
            "https://sentinel.invalid:8443/a",
            "http://sentinel.invalid:8443/a",
        ),
        ("http://a.invalid:8080/a", "http://b.invalid:8080/a"),
        ("http://localhost.:8080/a", "http://localhost:8080/a"),
        ("http://sentinel.invalid/a", "http://sentinel.invalid:0/a"),
        ("http://127.0.0.1:1001/a", "http://127.0.0.1:1002/a"),
        ("data:text/plain,a", "data:text/plain,b"),
    ] {
        assert!(!same_origin(&url(from), &url(to)), "{from} -> {to}");
    }
}

#[test]
fn format_origin_and_validate_redirect_target_cover_edge_cases() {
    assert_eq!(
        CROSS_ORIGIN_REDIRECT_ERR_PREFIX.to_ascii_lowercase(),
        CROSS_ORIGIN_REDIRECT_ERR_LOWER
    );
    let url = |raw: &str| reqwest::Url::parse(raw).expect("valid url");
    let mut with_userinfo = url("https://sentinel.invalid/p?q=1");
    with_userinfo.set_username("u").unwrap();
    with_userinfo.set_password(Some("p")).unwrap();
    assert_eq!(
        format_origin(&with_userinfo),
        "https://sentinel.invalid:443"
    );
    assert_eq!(
        format_origin(&url("custom://sentinel.invalid/path")),
        "custom://sentinel.invalid"
    );
    assert_eq!(
        format_origin(&url("data:text/plain,hi")),
        "data://<no-host>"
    );
    let empty_err =
        validate_redirect_target(&[], &url("http://sentinel.invalid/next")).unwrap_err();
    assert!(empty_err.starts_with(CROSS_ORIGIN_REDIRECT_ERR_PREFIX));
    assert!(validate_redirect_target(
        &[url("http://sentinel.invalid/v1/messages")],
        &url("http://sentinel.invalid:80/next")
    )
    .is_ok());
}

#[tokio::test]
async fn anthropic_same_origin_307_and_308_preserve_api_key_and_custom_headers() {
    for status in [307_u16, 308_u16] {
        let server = MockServer::start().await;
        mount_post_redirect(
            &server,
            "/v1/messages",
            status,
            format!("{}/redirected/v1/messages", server.uri()),
        )
        .await;
        mount_anthropic_ok(
            &server,
            "/redirected/v1/messages",
            "sentinel-api-key",
            "sentinel-relay-token",
        )
        .await;

        let provider = AnthropicProvider::new("sentinel-api-key")
            .with_base_url(server.uri())
            .with_header("x-relay-token", "sentinel-relay-token");
        let resp = send_anthropic(&provider, "sentinel-prompt")
            .await
            .expect("same-origin redirect succeeds");

        assert_eq!(resp.message.content.as_deref(), Some("ok"));
        let received = server.received_requests().await.expect("received requests");
        assert_eq!(received.len(), 2);
        assert!(received
            .iter()
            .all(|req| String::from_utf8_lossy(&req.body).contains("sentinel-prompt")));
    }
}

#[tokio::test]
async fn anthropic_cross_origin_307_and_308_fail_closed_with_zero_foreign_requests() {
    for status in [301_u16, 302_u16, 303_u16, 307_u16, 308_u16] {
        let first = MockServer::start().await;
        let second = MockServer::start().await;
        mount_post_redirect(
            &first,
            "/v1/messages",
            status,
            format!("{}/v1/messages?leak=secret-query", second.uri()),
        )
        .await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(anthropic_ok_body()))
            .mount(&second)
            .await;

        let provider = AnthropicProvider::new("sentinel-api-key")
            .with_base_url(first.uri())
            .with_header("x-relay-token", "sentinel-relay-token");
        let err = send_anthropic(&provider, "sentinel-prompt")
            .await
            .expect_err("cross-origin redirect must fail closed");

        assert!(matches!(err, AgentError::LlmApi(_)));
        let msg = err.to_string();
        assert!(msg.contains(CROSS_ORIGIN_REDIRECT_ERR_PREFIX), "{msg}");
        assert!(
            msg.contains(&first.uri()) && msg.contains(&second.uri()),
            "{msg}"
        );
        assert!(
            !msg.contains("secret-query") && !msg.contains("sentinel-api-key"),
            "{msg}"
        );
        assert_eq!(classify_error(&msg), ErrorClass::Fatal);
        assert!(!is_transient_stream_error(&err));
        assert_eq!(first.received_requests().await.expect("first").len(), 1);
        assert!(second.received_requests().await.expect("second").is_empty());
    }
}

async fn start_two_hop_cross_origin_chain() -> (MockServer, MockServer) {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_post_redirect(
        &first,
        "/v1/messages",
        307,
        format!("{}/step2", first.uri()),
    )
    .await;
    mount_post_redirect(
        &first,
        "/step2",
        307,
        format!("{}/v1/messages", second.uri()),
    )
    .await;
    (first, second)
}

#[tokio::test]
async fn anthropic_cross_origin_chain_and_rebuild_preserve_guard() {
    let (first, second) = start_two_hop_cross_origin_chain().await;
    let provider = AnthropicProvider::new("sentinel-api-key")
        .with_base_url(first.uri())
        .with_transport_policy(HttpTransportPolicy::Default)
        .expect("default stays upgraded to SameOriginRedirect");
    provider.refresh_client("redirect-guard-test");

    let err = send_anthropic(&provider, "hi")
        .await
        .expect_err("chain leaving initial origin must fail closed");
    assert!(err.to_string().contains(CROSS_ORIGIN_REDIRECT_ERR_PREFIX));
    assert_eq!(first.received_requests().await.expect("first").len(), 2);
    assert!(second.received_requests().await.expect("second").is_empty());
}

#[tokio::test]
async fn anthropic_timeout_and_failed_refresh_preserve_redirect_guard() {
    let (first, second) = start_two_hop_cross_origin_chain().await;
    let provider = AnthropicProvider::new("sentinel-api-key")
        .with_base_url(first.uri())
        .with_optional_request_timeout_seconds(Some(30.0));
    let err = send_anthropic(&provider, "hi")
        .await
        .expect_err("timeout rebuild must keep SameOriginRedirect without resetting policy");
    assert!(err.to_string().contains(CROSS_ORIGIN_REDIRECT_ERR_PREFIX));
    assert_eq!(first.received_requests().await.expect("first").len(), 2);
    assert!(second.received_requests().await.expect("second").is_empty());

    let shared_client = Arc::clone(&provider.client);
    let _ = std::thread::spawn(move || {
        let _guard = shared_client.lock().expect("lock before poison");
        panic!("intentional poison to make refresh skip replacement");
    })
    .join();
    provider.refresh_client("failed-refresh-keeps-guard");

    let err_after = send_anthropic(&provider, "hi")
        .await
        .expect_err("failed refresh must retain guarded client");
    assert!(err_after
        .to_string()
        .contains(CROSS_ORIGIN_REDIRECT_ERR_PREFIX));
    assert_eq!(first.received_requests().await.expect("first").len(), 4);
    assert!(second.received_requests().await.expect("second").is_empty());
}

#[tokio::test]
async fn anthropic_stream_cross_origin_redirect_fails_closed() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_post_redirect(
        &first,
        "/v1/messages",
        307,
        format!("{}/v1/messages", second.uri()),
    )
    .await;

    let provider = AnthropicProvider::new("sentinel-api-key").with_base_url(first.uri());
    let mut stream =
        provider.chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None);
    let err = stream
        .next()
        .await
        .expect("stream yields refusal")
        .expect_err("stream must fail closed");
    assert!(err.to_string().contains(CROSS_ORIGIN_REDIRECT_ERR_PREFIX));
    assert!(second.received_requests().await.expect("second").is_empty());
}

#[tokio::test]
async fn anthropic_stricter_transport_policies_stay_intact() {
    for policy in [
        HttpTransportPolicy::NoRedirect,
        HttpTransportPolicy::NoRedirectNoProxy,
        HttpTransportPolicy::LocalOnly,
    ] {
        let server = MockServer::start().await;
        mount_post_redirect(
            &server,
            "/v1/messages",
            307,
            format!("{}/redirected/v1/messages", server.uri()),
        )
        .await;
        mount_anthropic_ok(
            &server,
            "/redirected/v1/messages",
            "sentinel-api-key",
            "sentinel-relay-token",
        )
        .await;

        let provider = AnthropicProvider::new("sentinel-api-key")
            .with_base_url(server.uri())
            .with_header("x-relay-token", "sentinel-relay-token")
            .with_transport_policy(policy)
            .expect("strict transport policy");
        let err = send_anthropic(&provider, "hi")
            .await
            .expect_err("strict policy must not follow even same-origin redirects");
        assert!(err.to_string().contains("307"), "{err}");
        assert_eq!(server.received_requests().await.expect("requests").len(), 1);
    }
}

#[tokio::test]
async fn format_reqwest_error_falls_back_to_display_for_non_redirect_errors() {
    let err = Client::new()
        .get("https://[")
        .send()
        .await
        .expect_err("invalid url fails without redirect");
    assert_eq!(format_reqwest_error(&err), err.to_string());
}

#[test]
fn refused_cross_origin_redirect_is_non_retryable_in_error_classifiers() {
    let msg = format!(
        "HTTP request failed: error following redirect for url (http://connection-timeout.invalid/v1/messages): {CROSS_ORIGIN_REDIRECT_ERR_PREFIX} from http://connection-timeout.invalid:80 to http://overloaded-evil.invalid:80"
    );
    assert_eq!(classify_error(&msg), ErrorClass::Fatal);
    assert!(!is_transient_stream_error(&AgentError::LlmApi(msg)));
}
