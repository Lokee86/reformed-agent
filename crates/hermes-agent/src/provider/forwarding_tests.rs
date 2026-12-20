use super::redirect_test_helpers::{mount_redirect, send_completion};
use super::*;
use crate::providers_extra::{KimiProvider, MiniMaxProvider, NousProvider, QwenProvider};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ROUTE: &str = "/chat/completions";

/// The 5 providers sharing `provider_options!` forward the base URL, the model, the timeout
/// and the transport policy to the inner provider: the mock only answers (with a redirect that
/// `NoRedirect` must refuse) for the forwarded model on the forwarded base URL.
#[tokio::test]
async fn shared_provider_options_reach_the_inner_provider() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(ROUTE))
        .and(body_string_contains("forwarded-model"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/v2/chat/completions"))
        .mount(&server)
        .await;
    mount_redirect(&server, "/v2/chat/completions", 200, String::new()).await;

    macro_rules! check {
        ($provider:expr) => {{
            let provider = $provider
                .with_base_url(server.uri())
                .with_model("forwarded-model")
                .with_optional_request_timeout_seconds(Some(30.0))
                .with_transport_policy(HttpTransportPolicy::NoRedirect)
                .unwrap();
            let err = send_completion(&provider, "hi").await.unwrap_err();
            assert!(err.to_string().contains("307"), "{err}");
        }};
    }
    check!(OpenAiProvider::new("k"));
    check!(QwenProvider::new("k"));
    check!(KimiProvider::new("k"));
    check!(MiniMaxProvider::new("k"));
    check!(NousProvider::new("k"));
}
