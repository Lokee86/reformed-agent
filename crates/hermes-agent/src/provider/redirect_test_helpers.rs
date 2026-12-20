use super::*;
use crate::agent_loop::{classify_error, is_transient_stream_error, ErrorClass};
use crate::provider::redirect_guard::CROSS_ORIGIN_REDIRECT_ERR_PREFIX;
use wiremock::matchers::{any, body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub(super) struct GuardCheck<'a> {
    pub(super) from: &'a str,
    pub(super) to: &'a str,
    pub(super) secret: &'a str,
    pub(super) first_hits: usize,
}

pub(super) struct OkSseFixture {
    pub(super) auth: &'static str,
    pub(super) ok_json: Value,
    pub(super) sse: &'static str,
}

pub(super) fn openai_ok_body() -> Value {
    serde_json::json!({
        "id": "chatcmpl-redirect-ok",
        "object": "chat.completion",
        "model": "gpt-4o",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3}
    })
}

pub(super) fn openai_sse_body() -> &'static str {
    "data: {\"choices\":[{\"delta\":{\"content\":\"stream-ok\"},\"finish_reason\":null}]}\n\n\
     data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
     data: [DONE]\n\n"
}

pub(super) fn codex_ok_body() -> Value {
    serde_json::json!({
        "id": "resp_redirect_ok",
        "model": "codex-mini-latest",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "codex-ok"}]
        }],
        "usage": {"input_tokens": 2, "output_tokens": 1}
    })
}

pub(super) fn codex_sse_body() -> &'static str {
    "event: response.output_text.delta\n\
     data: {\"delta\":\"codex-stream\"}\n\n\
     event: response.completed\n\
     data: {\"response\":{\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}}\n\n"
}

pub(super) async fn mount_redirect(
    server: &MockServer,
    route: &str,
    status: u16,
    location: String,
) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).insert_header("location", location))
        .mount(server)
        .await;
}

pub(super) async fn mount_ok_and_sse(server: &MockServer, route: &str, fixture: OkSseFixture) {
    Mock::given(method("POST"))
        .and(path(route))
        .and(header("authorization", fixture.auth))
        .and(header("x-relay-token", "sentinel-relay"))
        .and(body_string_contains("sentinel-prompt"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture.ok_json))
        .up_to_n_times(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(route))
        .and(header("authorization", fixture.auth))
        .and(header("x-relay-token", "sentinel-relay"))
        .and(body_string_contains("sentinel-stream"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(fixture.sse, "text/event-stream"))
        .mount(server)
        .await;
}

pub(super) async fn mount_any_ok(server: &MockServer, body: Value) {
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

pub(super) async fn assert_guard_err(
    err: AgentError,
    first: &MockServer,
    second: Option<&MockServer>,
    check: GuardCheck<'_>,
) {
    assert!(matches!(err, AgentError::LlmApi(_)));
    let msg = err.to_string();
    assert!(msg.contains(CROSS_ORIGIN_REDIRECT_ERR_PREFIX), "{msg}");
    assert!(msg.contains(check.from) && msg.contains(check.to), "{msg}");
    assert!(
        !msg.contains("secret-query") && !msg.contains(check.secret),
        "{msg}"
    );
    assert_eq!(classify_error(&msg), ErrorClass::Fatal);
    assert!(!is_transient_stream_error(&err));
    assert_eq!(
        first.received_requests().await.expect("first").len(),
        check.first_hits
    );
    if let Some(other) = second {
        assert!(other.received_requests().await.expect("second").is_empty());
    }
}

pub(super) async fn send_completion(
    provider: &dyn LlmProvider,
    text: &str,
) -> Result<LlmResponse, AgentError> {
    provider
        .chat_completion(&[Message::user(text)], &[], None, None, None, None)
        .await
}

pub(super) async fn poll_stream_text(
    provider: &dyn LlmProvider,
    text: &str,
) -> Result<String, AgentError> {
    let mut stream =
        provider.chat_completion_stream(&[Message::user(text)], &[], None, None, None, None);
    let mut out = String::new();
    while let Some(item) = stream.next().await {
        let chunk = item?;
        if let Some(delta) = chunk.delta.and_then(|d| d.content) {
            out.push_str(&delta);
        }
    }
    Ok(out)
}

pub(super) async fn assert_cross_port_completion_and_stream<P: LlmProvider>(
    provider: &P,
    first: &MockServer,
    second: &MockServer,
    secret: &str,
) {
    let (from, to) = (first.uri(), second.uri());
    let err = send_completion(provider, "hi").await.unwrap_err();
    let check1 = GuardCheck {
        from: &from,
        to: &to,
        secret,
        first_hits: 1,
    };
    assert_guard_err(err, first, Some(second), check1).await;
    let s_err = poll_stream_text(provider, "hi").await.unwrap_err();
    let check2 = GuardCheck {
        from: &from,
        to: &to,
        secret,
        first_hits: 2,
    };
    assert_guard_err(s_err, first, Some(second), check2).await;
}

pub(super) async fn assert_chain_refused<F, P>(route: &str, secret: &str, build: F)
where
    F: Fn(String) -> P,
    P: LlmProvider,
{
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_redirect(&first, route, 307, format!("{}/hop2", first.uri())).await;
    mount_redirect(&first, "/hop2", 307, format!("{}{route}", second.uri())).await;
    let err = send_completion(&build(first.uri()), "hi")
        .await
        .unwrap_err();
    let check = GuardCheck {
        from: &first.uri(),
        to: &second.uri(),
        secret,
        first_hits: 2,
    };
    assert_guard_err(err, &first, Some(&second), check).await;
}

pub(super) async fn assert_host_and_scheme_refused<F, P>(route: &str, secret: &str, build: F)
where
    F: Fn(String) -> P,
    P: LlmProvider,
{
    let host_srv = MockServer::start().await;
    let hp = host_srv.address().port();
    let host_to = format!("http://localhost:{hp}");
    mount_redirect(
        &host_srv,
        route,
        308,
        format!("{host_to}{route}?leak=secret-query"),
    )
    .await;
    let h_err = send_completion(&build(host_srv.uri()), "hi")
        .await
        .unwrap_err();
    let h_check = GuardCheck {
        from: &host_srv.uri(),
        to: &host_to,
        secret,
        first_hits: 1,
    };
    assert_guard_err(h_err, &host_srv, None, h_check).await;

    let scheme_srv = MockServer::start().await;
    let sp = scheme_srv.address().port();
    let scheme_to = format!("https://127.0.0.1:{sp}");
    mount_redirect(&scheme_srv, route, 308, format!("{scheme_to}{route}")).await;
    let sc_err = send_completion(&build(scheme_srv.uri()), "hi")
        .await
        .unwrap_err();
    let s_check = GuardCheck {
        from: &scheme_srv.uri(),
        to: &scheme_to,
        secret,
        first_hits: 1,
    };
    assert_guard_err(sc_err, &scheme_srv, None, s_check).await;
}
