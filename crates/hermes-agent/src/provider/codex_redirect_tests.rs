use super::redirect_test_helpers::{
    assert_chain_refused, assert_cross_port_completion_and_stream, assert_guard_err,
    assert_host_and_scheme_refused, codex_ok_body, codex_sse_body, mount_any_ok, mount_ok_and_sse,
    mount_redirect, poll_stream_text, send_completion, GuardCheck, OkSseFixture,
};
use super::*;
use crate::api_bridge::CodexProvider;
use crate::providers_extra::CopilotProvider;
use wiremock::MockServer;

const KEY: &str = "sentinel-codex-key";
const ROUTE: &str = "/responses";

#[tokio::test]
async fn codex_same_origin_307_preserves_post_body_and_headers() {
    let server = MockServer::start().await;
    mount_redirect(&server, ROUTE, 307, format!("{}/v2{ROUTE}", server.uri())).await;
    mount_ok_and_sse(
        &server,
        "/v2/responses",
        OkSseFixture {
            auth: "Bearer sentinel-codex-key",
            ok_json: codex_ok_body(),
            sse: codex_sse_body(),
        },
    )
    .await;

    let provider = CodexProvider::new(KEY)
        .with_base_url(server.uri())
        .with_headers(vec![("x-relay-token".into(), "sentinel-relay".into())]);
    let resp = send_completion(&provider, "sentinel-prompt").await.unwrap();
    assert_eq!(resp.message.content.as_deref(), Some("codex-ok"));
    assert_eq!(
        poll_stream_text(&provider, "sentinel-stream")
            .await
            .unwrap(),
        "codex-stream"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn codex_cross_port_308_and_chained_host_scheme_fail_closed() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    let loc = format!("{}{ROUTE}?leak=secret-query", second.uri());
    mount_redirect(&first, ROUTE, 308, loc).await;
    mount_any_ok(&second, codex_ok_body()).await;

    let provider = CodexProvider::new(KEY).with_base_url(first.uri());
    assert_cross_port_completion_and_stream(&provider, &first, &second, KEY).await;
    assert_chain_refused(ROUTE, KEY, |uri| CodexProvider::new(KEY).with_base_url(uri)).await;
    assert_host_and_scheme_refused(ROUTE, KEY, |uri| CodexProvider::new(KEY).with_base_url(uri))
        .await;
}

#[tokio::test]
async fn codex_openai_pro_cross_port_308_fails_closed_without_retry() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    let loc = format!("{}{ROUTE}?leak=secret-query", second.uri());
    mount_redirect(&first, ROUTE, 308, loc).await;
    mount_any_ok(&second, codex_ok_body()).await;

    let pro = CodexProvider::openai_pro("sentinel-oauth-key", "gpt-5.4").with_base_url(first.uri());
    assert_cross_port_completion_and_stream(&pro, &first, &second, "sentinel-oauth-key").await;
}

#[tokio::test]
async fn codex_timeout_rebuild_and_explicit_default_opt_out() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_redirect(&first, ROUTE, 308, format!("{}{ROUTE}", second.uri())).await;
    mount_any_ok(&second, codex_ok_body()).await;

    let rebuilt = CodexProvider::new(KEY)
        .with_base_url(first.uri())
        .with_optional_request_timeout_seconds(Some(30.0));
    let err = send_completion(&rebuilt, "hi").await.unwrap_err();
    let check = GuardCheck {
        from: &first.uri(),
        to: &second.uri(),
        secret: KEY,
        first_hits: 1,
    };
    assert_guard_err(err, &first, Some(&second), check).await;

    let opt_out = CodexProvider::new(KEY)
        .with_base_url(first.uri())
        .with_transport_policy(HttpTransportPolicy::Default)
        .unwrap();
    let ok = send_completion(&opt_out, "hi").await.unwrap();
    assert_eq!(ok.message.content.as_deref(), Some("codex-ok"));
}

#[tokio::test]
async fn codex_restrictive_policies_both_orders_and_copilot_forwarding() {
    let same = MockServer::start().await;
    mount_redirect(&same, ROUTE, 307, format!("{}/v2{ROUTE}", same.uri())).await;

    for policy in [
        HttpTransportPolicy::NoRedirect,
        HttpTransportPolicy::NoRedirectNoProxy,
        HttpTransportPolicy::LocalOnly,
    ] {
        let a = CodexProvider::new(KEY)
            .with_base_url(same.uri())
            .with_transport_policy(policy)
            .unwrap()
            .with_optional_request_timeout_seconds(Some(30.0));
        let b = CodexProvider::new(KEY)
            .with_base_url(same.uri())
            .with_optional_request_timeout_seconds(Some(30.0))
            .with_transport_policy(policy)
            .unwrap();
        for p in [a, b] {
            assert!(send_completion(&p, "hi")
                .await
                .unwrap_err()
                .to_string()
                .contains("307"));
        }
    }

    let copilot = CopilotProvider::new(same.uri(), "sk-copilot")
        .with_model("gpt-5.2")
        .with_transport_policy(HttpTransportPolicy::NoRedirect)
        .unwrap();
    assert!(send_completion(&copilot, "hi")
        .await
        .unwrap_err()
        .to_string()
        .contains("307"));
}
