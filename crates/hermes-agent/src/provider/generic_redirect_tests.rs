use super::redirect_guard::CROSS_ORIGIN_REDIRECT_ERR_PREFIX;
use super::redirect_test_helpers::{
    assert_chain_refused, assert_cross_port_completion_and_stream, assert_guard_err,
    assert_host_and_scheme_refused, mount_any_ok, mount_ok_and_sse, mount_redirect, openai_ok_body,
    openai_sse_body, poll_stream_text, send_completion, GuardCheck, OkSseFixture,
};
use super::*;
use wiremock::MockServer;

const KEY: &str = "sentinel-generic-key";
const ROUTE: &str = "/chat/completions";

#[tokio::test]
async fn generic_same_origin_307_preserves_post_body_and_headers() {
    let server = MockServer::start().await;
    mount_redirect(&server, ROUTE, 307, format!("{}/v2{ROUTE}", server.uri())).await;
    mount_ok_and_sse(
        &server,
        "/v2/chat/completions",
        OkSseFixture {
            auth: "Bearer sentinel-generic-key",
            ok_json: openai_ok_body(),
            sse: openai_sse_body(),
        },
    )
    .await;

    let provider = GenericProvider::new(server.uri(), KEY, "gpt-4o")
        .with_header("x-relay-token", "sentinel-relay");
    let resp = send_completion(&provider, "sentinel-prompt").await.unwrap();
    assert_eq!(resp.message.content.as_deref(), Some("ok"));
    assert_eq!(
        poll_stream_text(&provider, "sentinel-stream")
            .await
            .unwrap(),
        "stream-ok"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn generic_cross_port_308_and_chained_host_scheme_fail_closed() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    let loc = format!("{}{ROUTE}?leak=secret-query", second.uri());
    mount_redirect(&first, ROUTE, 308, loc).await;
    mount_any_ok(&second, openai_ok_body()).await;

    let provider = GenericProvider::new(first.uri(), KEY, "gpt-4o");
    assert_cross_port_completion_and_stream(&provider, &first, &second, KEY).await;
    assert_chain_refused(ROUTE, KEY, |uri| GenericProvider::new(uri, KEY, "gpt-4o")).await;
    assert_host_and_scheme_refused(ROUTE, KEY, |uri| GenericProvider::new(uri, KEY, "gpt-4o"))
        .await;
}

#[tokio::test]
async fn generic_default_opt_out_wrappers_and_reconnect_retry_error() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_redirect(&first, ROUTE, 308, format!("{}{ROUTE}", second.uri())).await;
    mount_any_ok(&second, openai_ok_body()).await;

    let oai = OpenAiProvider::new(KEY).with_base_url(first.uri());
    let or = OpenRouterProvider::new(KEY).with_base_url(first.uri());
    for p in [&oai as &dyn LlmProvider, &or as &dyn LlmProvider] {
        let msg = send_completion(p, "hi").await.unwrap_err().to_string();
        assert!(msg.contains(CROSS_ORIGIN_REDIRECT_ERR_PREFIX), "{msg}");
    }

    let opt_out = GenericProvider::new(first.uri(), KEY, "gpt-4o")
        .with_transport_policy(HttpTransportPolicy::Default)
        .unwrap();
    let ok = send_completion(&opt_out, "hi").await.unwrap();
    assert_eq!(ok.message.content.as_deref(), Some("ok"));

    let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dead = GenericProvider::new(format!("http://127.0.0.1:{closed_port}"), KEY, "gpt-4o");
    let retry_err = send_completion(&dead, "hi").await.unwrap_err().to_string();
    assert!(
        retry_err.contains("HTTP request failed after reconnect retry:"),
        "{retry_err}"
    );
}

#[tokio::test]
async fn generic_timeout_and_refresh_preserve_same_origin_guard() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_redirect(&first, ROUTE, 308, format!("{}{ROUTE}", second.uri())).await;

    let rebuilt = GenericProvider::new(first.uri(), KEY, "gpt-4o")
        .with_optional_request_timeout_seconds(Some(30.0));
    rebuilt.refresh_client("test-refresh");
    let err = send_completion(&rebuilt, "hi").await.unwrap_err();
    let check = GuardCheck {
        from: &first.uri(),
        to: &second.uri(),
        secret: KEY,
        first_hits: 1,
    };
    assert_guard_err(err, &first, Some(&second), check).await;

    let shared = Arc::clone(&rebuilt.client);
    let _ = std::thread::spawn(move || {
        let _g = shared.lock().unwrap();
        panic!("poison");
    })
    .join();
    rebuilt.refresh_client("failed-refresh");
    let msg = send_completion(&rebuilt, "hi")
        .await
        .unwrap_err()
        .to_string();
    assert!(msg.contains(CROSS_ORIGIN_REDIRECT_ERR_PREFIX), "{msg}");
}

#[tokio::test]
async fn generic_restrictive_policies_hold_across_timeout_builder_orders() {
    let same = MockServer::start().await;
    mount_redirect(&same, ROUTE, 307, format!("{}/v2{ROUTE}", same.uri())).await;

    for policy in [
        HttpTransportPolicy::NoRedirect,
        HttpTransportPolicy::NoRedirectNoProxy,
        HttpTransportPolicy::LocalOnly,
    ] {
        let a = GenericProvider::new(same.uri(), KEY, "gpt-4o")
            .with_transport_policy(policy)
            .unwrap()
            .with_optional_request_timeout_seconds(Some(30.0));
        let b = GenericProvider::new(same.uri(), KEY, "gpt-4o")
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
}

#[tokio::test]
async fn generic_precedence_local_only_above_direct_endpoint_above_default() {
    let same = MockServer::start().await;
    mount_redirect(&same, ROUTE, 307, format!("{}/v2{ROUTE}", same.uri())).await;

    for (policy, expected) in [
        (
            HttpTransportPolicy::Default,
            HttpTransportPolicy::NoRedirectNoProxy,
        ),
        (
            HttpTransportPolicy::LocalOnly,
            HttpTransportPolicy::LocalOnly,
        ),
    ] {
        let dir_first = GenericProvider::new(same.uri(), KEY, "gpt-4o")
            .with_direct_endpoint()
            .unwrap()
            .with_transport_policy(policy)
            .unwrap();
        let pol_first = GenericProvider::new(same.uri(), KEY, "gpt-4o")
            .with_transport_policy(policy)
            .unwrap()
            .with_direct_endpoint()
            .unwrap();
        for p in [dir_first, pol_first] {
            assert_eq!(p.effective_transport_policy(), expected);
            assert!(send_completion(&p, "hi")
                .await
                .unwrap_err()
                .to_string()
                .contains("307"));
        }
    }
}
