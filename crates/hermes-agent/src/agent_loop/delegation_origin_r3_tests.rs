use std::sync::Arc;

use hermes_core::{LlmProvider, Message};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::agent_loop::delegation_origin::{is_kimi_provider, parse_http_origin};
use crate::agent_loop::delegation_origin_r2_tests::{
    make_unit_agent, synthetic_kimi_code_val, synthetic_val, EnvRestore,
};
use crate::agent_loop::{AgentLoop, RuntimeProviderConfig};
use crate::provider_profiles::{KIMI_CODE_BASE_URL, KIMI_LEGACY_BASE_URL};

async fn mount_reply(server: &MockServer, content: &str) {
    let body = serde_json::json!({
        "id": "chatcmpl-r3",
        "object": "chat.completion",
        "model": "openai/gpt-4o",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": "stop"
        }]
    });
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

fn build_explicit_openrouter(
    agent: &AgentLoop,
    server: &MockServer,
    label: &str,
) -> Arc<dyn LlmProvider> {
    let url = format!("{}/v1", server.uri());
    let key = synthetic_val(label);
    agent
        .build_delegation_runtime_provider("openrouter", "openai/gpt-4o", Some(&url), Some(&key))
        .expect("explicit openrouter provider")
}

async fn assert_cached_reply(
    provider: &Arc<dyn LlmProvider>,
    server: &MockServer,
    msg: &[Message],
    extra: &serde_json::Value,
    expected_reply: &str,
    expected_hits: usize,
) {
    let reply = provider
        .chat_completion(msg, &[], None, None, None, Some(extra))
        .await
        .expect("chat completion");
    assert_eq!(reply.message.content.as_deref(), Some(expected_reply));
    assert_eq!(
        server.received_requests().await.expect("requests").len(),
        expected_hits
    );
}

#[test]
fn parsed_http_origin_classifies_local_private_and_public_hosts() {
    for local_url in [
        "http://localhost:11434/v1",
        "http://LOCALHOST:11434/v1",
        "http://127.1:18080/v1",
        "http://127.0.0.1:11434/v1",
        "http://10.0.0.5:8080/v1",
        "http://169.254.1.1:8080/v1",
        "http://[::1]:11434/v1",
        "http://[fd00::1]:11434/v1",
    ] {
        let origin = parse_http_origin(local_url).expect("valid local url");
        assert!(origin.is_local_or_private(), "{local_url}");
    }
    for public_url in [
        "https://relay.invalid/v1",
        "https://8.8.8.8/v1",
        "https://[2001:db8::1]/v1",
    ] {
        let origin = parse_http_origin(public_url).expect("valid public url");
        assert!(!origin.is_local_or_private(), "{public_url}");
    }
}

#[test]
fn explicit_only_keyless_accepts_abbreviated_loopback_and_rejects_public_ip() {
    let agent = make_unit_agent([]);
    assert!(agent
        .build_delegation_runtime_provider("ollama", "llama3", Some("http://127.1:18080/v1"), None)
        .is_ok());
    assert!(agent
        .build_delegation_runtime_provider("ollama", "llama3", Some("http://[::1]:18080/v1"), None)
        .is_ok());
    assert!(agent
        .build_delegation_runtime_provider("ollama", "llama3", Some("https://8.8.8.8/v1"), None)
        .is_err());
}

#[test]
fn kimi_builder_sites_handle_mixed_case_provider_defaults_and_keys() {
    let _env_lock = super::tests::env_test_lock();
    let _clear_kimi = EnvRestore::clear("KIMI_BASE_URL");
    let kimi_code = synthetic_kimi_code_val();
    let legacy = synthetic_val("kimi-legacy");

    for alias in ["kimi", "Kimi", " Moonshot ", "KIMI-CODING"] {
        assert!(is_kimi_provider(alias), "{alias}");
        assert_eq!(
            AgentLoop::resolve_runtime_default_base_url(alias).as_deref(),
            Some(KIMI_LEGACY_BASE_URL)
        );
    }
    assert!(!is_kimi_provider("openai"));

    let agent = make_unit_agent([(
        "Kimi",
        RuntimeProviderConfig {
            api_key: Some(kimi_code.clone()),
            ..Default::default()
        },
    )]);
    assert!(!agent.has_explicit_runtime_base_url("Kimi", None));
    assert_eq!(
        agent
            .resolve_kimi_runtime_base_url_for_key(
                "Kimi",
                None,
                &kimi_code,
                Some(KIMI_LEGACY_BASE_URL.to_string()),
            )
            .as_deref(),
        Some(KIMI_CODE_BASE_URL)
    );
    assert_eq!(
        agent
            .resolve_kimi_runtime_base_url_for_key(
                "Kimi",
                None,
                &legacy,
                Some(KIMI_LEGACY_BASE_URL.to_string()),
            )
            .as_deref(),
        Some(KIMI_LEGACY_BASE_URL)
    );
}

#[test]
fn kimi_mixed_case_env_override_and_delegation_baseline_agree() {
    let _env_lock = super::tests::env_test_lock();
    let _clear_kimi = EnvRestore::clear("KIMI_BASE_URL");
    let kimi_code = synthetic_kimi_code_val();

    let agent = make_unit_agent([(
        "Kimi",
        RuntimeProviderConfig {
            api_key: Some(kimi_code.clone()),
            ..Default::default()
        },
    )]);
    assert!(agent
        .build_delegation_runtime_provider("Kimi", "kimi-k2", Some(KIMI_CODE_BASE_URL), None)
        .is_ok());
    assert!(agent
        .build_delegation_runtime_provider("Kimi", "kimi-k2", Some(KIMI_LEGACY_BASE_URL), None)
        .is_err());

    let _env_kimi = EnvRestore::set("KIMI_BASE_URL", "https://env-kimi.example.test/v1");
    assert!(agent.has_explicit_runtime_base_url("Kimi", None));
    assert_eq!(
        agent
            .resolve_kimi_runtime_base_url_for_key(
                "Kimi",
                None,
                &kimi_code,
                Some("https://env-kimi.example.test/v1".to_string()),
            )
            .as_deref(),
        Some("https://env-kimi.example.test/v1")
    );
}

#[tokio::test]
async fn openrouter_response_cache_scopes_entries_by_endpoint_url() {
    let srv_a = MockServer::start().await;
    let srv_b = MockServer::start().await;
    mount_reply(&srv_a, "reply-a").await;
    mount_reply(&srv_b, "reply-b").await;

    let agent = make_unit_agent([(
        "openrouter",
        RuntimeProviderConfig {
            api_key: Some(synthetic_val("parent-or")),
            ..Default::default()
        },
    )]);
    let p_a = build_explicit_openrouter(&agent, &srv_a, "child-a");
    let p_b = build_explicit_openrouter(&agent, &srv_b, "child-b");
    let msg = [Message::user(format!("r3-cache-{}", uuid::Uuid::new_v4()))];
    let on = serde_json::json!({
        "response_cache": { "enabled": true, "ttl_secs": 120 }
    });
    let clear = serde_json::json!({
        "response_cache": { "enabled": true, "clear": true, "ttl_secs": 120 }
    });

    for (prov, srv, extra, reply, hits) in [
        (&p_a, &srv_a, &on, "reply-a", 1),
        (&p_a, &srv_a, &on, "reply-a", 1),
        (&p_b, &srv_b, &on, "reply-b", 1),
        (&p_b, &srv_b, &on, "reply-b", 1),
        (&p_a, &srv_a, &on, "reply-a", 1),
        (&p_a, &srv_a, &clear, "reply-a", 2),
    ] {
        assert_cached_reply(prov, srv, &msg, extra, reply, hits).await;
    }
}
