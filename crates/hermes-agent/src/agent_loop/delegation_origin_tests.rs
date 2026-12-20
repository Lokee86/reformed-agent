use std::sync::Arc;

use hermes_core::AgentError;

use crate::agent_loop::delegation_origin::{
    credential_policy_for_decision, evaluate_delegation_origin, is_bedrock_provider,
    is_vertex_provider, missing_runtime_api_key_error, parse_http_origin,
    provider_default_http_base_url, select_delegation_credential_pool, DelegationOriginDecision,
    RuntimeCredentialPolicy, INVALID_DELEGATION_BASE_URL_ERR,
};
use crate::credential_pool::CredentialPool;

fn synthetic_cred(label: &str) -> String {
    format!("fixture-{label}-val")
}

#[test]
fn parse_http_origin_normalises_scheme_host_and_default_ports() {
    let https_default = parse_http_origin("https://api.example.test/v1").expect("https default");
    let https_explicit =
        parse_http_origin("  HTTPS://API.EXAMPLE.TEST:443/v2/chat  ").expect("https explicit");
    assert_eq!(https_default, https_explicit);

    let http_default = parse_http_origin("http://relay.example.test/v1").expect("http default");
    let http_explicit = parse_http_origin("HTTP://RELAY.EXAMPLE.TEST:80/v2").expect("http :80");
    assert_eq!(http_default, http_explicit);
    assert_ne!(https_default, http_default);

    let ipv6_short = parse_http_origin("https://[::1]/v1").expect("ipv6 short");
    let ipv6_full = parse_http_origin("https://[0:0:0:0:0:0:0:1]:443/v2").expect("ipv6 full");
    assert_eq!(ipv6_short, ipv6_full);

    let with_query_at = parse_http_origin("https://api.example.test?contact=a@b").expect("query @");
    let with_path_at = parse_http_origin("https://api.example.test/users/@me").expect("path @");
    assert_eq!(with_query_at, https_default);
    assert_eq!(with_path_at, https_default);

    let bare_host = parse_http_origin("https://api.example.test").expect("bare host");
    assert_eq!(bare_host, https_default);
}

#[test]
fn parse_http_origin_distinguishes_scheme_host_trailing_dot_and_port() {
    let base = parse_http_origin("https://api.example.test/v1").expect("base");
    let http_same_port = parse_http_origin("http://api.example.test:443/v1").expect("http 443");
    let https_port_80 = parse_http_origin("https://api.example.test:80/v1").expect("https 80");
    let alt_port = parse_http_origin("https://api.example.test:8443/v1").expect("alt port");
    let trailing_dot = parse_http_origin("https://api.example.test./v1").expect("trailing dot");
    let subdomain = parse_http_origin("https://sub.api.example.test/v1").expect("subdomain");
    let suffix = parse_http_origin("https://api.example.test.evil.invalid/v1").expect("suffix");
    let loopback_v4 = parse_http_origin("http://127.0.0.1:8080/v1").expect("v4");
    let loopback_v4_port = parse_http_origin("http://127.0.0.1:8081/v1").expect("v4 port");
    let loopback_v6 = parse_http_origin("http://[::1]:8080/v1").expect("v6");

    for other in [
        http_same_port,
        https_port_80,
        alt_port,
        trailing_dot,
        subdomain,
        suffix,
    ] {
        assert_ne!(
            base, other,
            "distinct origin must not equal base: {other:?}"
        );
    }
    assert_ne!(loopback_v4, loopback_v4_port);
    assert_ne!(loopback_v4, loopback_v6);
}

#[test]
fn parse_http_origin_rejects_malformed_credential_and_slash_folded_urls() {
    let alice_fixture = "alice_fixture";
    let opaque_fixture = "opaque_fixture";
    let with_userinfo = format!("https://{alice_fixture}:{opaque_fixture}@api.example.test/v1");
    let cases = [
        "".to_string(),
        "   ".to_string(),
        "api.example.test/v1".to_string(),
        "//api.example.test/v1".to_string(),
        "https:/api.example.test/v1".to_string(),
        "https:///api.example.test/v1".to_string(),
        "https:////api.example.test/v1".to_string(),
        "ftp://api.example.test/v1".to_string(),
        "file:///etc/hosts".to_string(),
        "acp://copilot".to_string(),
        "javascript:alert(1)".to_string(),
        with_userinfo,
        "https://@api.example.test/v1".to_string(),
        "https://user@api.example.test?ok=1".to_string(),
        "https://api.example.test:/v1".to_string(),
        "https://[::1]:/v1".to_string(),
        "https://api.example.test:99999/v1".to_string(),
        "https://[::1/v1".to_string(),
        "https://api.example.test\\@evil.invalid/v1".to_string(),
        "https://api.example.test/v1\\sub".to_string(),
        "https://api.example.test /v1".to_string(),
        "https://api.example.test/v1 extra".to_string(),
        "https://api.example.test/v1\nX-Inject: 1".to_string(),
        "\thttps://api.example.test/v1".to_string(),
        "https://api.example.test/v1#frag".to_string(),
        "https://#api.example.test".to_string(),
        "https://?api.example.test".to_string(),
    ];
    for raw in &cases {
        let err = parse_http_origin(raw).expect_err("must reject invalid URL");
        assert_eq!(
            err, INVALID_DELEGATION_BASE_URL_ERR,
            "expected invalid delegation_base_url error"
        );
        assert!(!err.contains(opaque_fixture), "must not echo URL userinfo");
        assert!(!err.contains(alice_fixture), "must not echo URL username");
    }
}

#[test]
fn provider_classification_recognises_bedrock_and_vertex_aliases() {
    for bedrock in [
        "bedrock",
        "AWS",
        " aws-bedrock ",
        "amazon-bedrock",
        "amazon",
    ] {
        assert!(is_bedrock_provider(bedrock), "{bedrock}");
        let default_url =
            provider_default_http_base_url(bedrock).expect("bedrock has default runtime url");
        assert!(default_url.starts_with("https://bedrock-runtime."));
    }
    assert!(!is_bedrock_provider("openai"));

    for vertex in [
        "vertex",
        "google-vertex",
        "vertex-ai",
        "gcp-vertex",
        "vertexai",
    ] {
        assert!(is_vertex_provider(vertex), "{vertex}");
        assert_eq!(provider_default_http_base_url(vertex), None, "{vertex}");
    }
    assert!(!is_vertex_provider("gemini"));
}

#[test]
fn provider_default_http_base_urls_cover_all_families() {
    let expected = [
        ("openai", "https://api.openai.com/v1"),
        ("anthropic", "https://api.anthropic.com"),
        ("claude", "https://api.anthropic.com"),
        ("nous", "https://inference-api.nousresearch.com/v1"),
        ("openrouter", "https://openrouter.ai/api/v1"),
        ("or", "https://openrouter.ai/api/v1"),
        ("minimax", "https://api.minimax.chat/v1"),
        ("minimax-cn", "https://api.minimaxi.com/anthropic"),
        (
            "qwen-oauth",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "qwen-cli",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
        ),
        ("openai-codex", "https://chatgpt.com/backend-api/codex"),
        ("deepseek", "https://api.deepseek.com/v1"),
        ("ollama", "http://127.0.0.1:11434/v1"),
    ];
    for (provider, url) in expected {
        assert_eq!(
            provider_default_http_base_url(provider).as_deref(),
            Some(url),
            "{provider}"
        );
    }
    assert_eq!(provider_default_http_base_url("custom"), None);
    assert_eq!(provider_default_http_base_url("unknown-provider"), None);
}

#[test]
fn evaluate_delegation_origin_allows_same_origin_and_isolates_cross_origin() {
    assert_eq!(
        evaluate_delegation_origin("openai", Some("https://api.openai.com/v1"), None)
            .expect("no route override inherits"),
        DelegationOriginDecision::InheritProviderCredentials
    );
    assert_eq!(
        evaluate_delegation_origin("openai", Some("https://api.openai.com/v1"), Some("   "))
            .expect("blank route override inherits"),
        DelegationOriginDecision::InheritProviderCredentials
    );
    assert_eq!(
        evaluate_delegation_origin(
            "openai",
            Some("https://api.openai.com/v1"),
            Some("https://API.OPENAI.COM:443/v2"),
        )
        .expect("same origin inherits"),
        DelegationOriginDecision::InheritProviderCredentials
    );
    assert_eq!(
        evaluate_delegation_origin(
            "openai",
            Some("https://api.openai.com/v1"),
            Some("https://relay.example.test/v1"),
        )
        .expect("cross origin isolates"),
        DelegationOriginDecision::ExplicitKeyOnly
    );
    assert_eq!(
        evaluate_delegation_origin("custom", None, Some("https://relay.example.test/v1"))
            .expect("missing baseline isolates"),
        DelegationOriginDecision::ExplicitKeyOnly
    );
    assert_eq!(
        evaluate_delegation_origin(
            "copilot-acp",
            Some("acp://copilot"),
            Some("https://relay.example.test/v1"),
        )
        .expect("non-http baseline isolates"),
        DelegationOriginDecision::ExplicitKeyOnly
    );
}

#[test]
fn evaluate_delegation_origin_handles_ambient_auth_and_malformed_urls() {
    assert_eq!(
        evaluate_delegation_origin(
            "bedrock",
            Some("https://bedrock-runtime.us-east-1.amazonaws.com"),
            Some("https://bedrock-runtime.us-east-1.amazonaws.com:443/custom"),
        )
        .expect("same origin bedrock allowed"),
        DelegationOriginDecision::InheritProviderCredentials
    );
    let bedrock_err = evaluate_delegation_origin(
        "bedrock",
        Some("https://bedrock-runtime.us-east-1.amazonaws.com"),
        Some("https://relay.example.test/v1"),
    )
    .expect_err("cross origin bedrock fails closed");
    assert!(matches!(bedrock_err, AgentError::Config(msg) if msg.contains("bedrock")));

    let vertex_err = evaluate_delegation_origin(
        "vertex",
        Some("https://relay.example.test/v1"),
        Some("https://relay.example.test/v1"),
    )
    .expect_err("vertex rejects delegation_base_url");
    assert!(matches!(vertex_err, AgentError::Config(msg) if msg.contains("vertex")));

    let malformed_err = evaluate_delegation_origin(
        "openai",
        Some("https://api.openai.com/v1"),
        Some("https:///api.openai.com/v1"),
    )
    .expect_err("malformed delegation_base_url fails closed");
    assert!(matches!(
        malformed_err,
        AgentError::Config(msg) if msg == INVALID_DELEGATION_BASE_URL_ERR
    ));
}

#[test]
fn select_delegation_credential_pool_gates_on_decision_and_explicit_key() {
    let pool = Arc::new(CredentialPool::single(synthetic_cred("pool")));
    assert!(select_delegation_credential_pool(
        Some(&pool),
        DelegationOriginDecision::InheritProviderCredentials,
        None,
    )
    .is_some());
    assert!(select_delegation_credential_pool(
        Some(&pool),
        DelegationOriginDecision::InheritProviderCredentials,
        Some("  "),
    )
    .is_some());
    assert!(select_delegation_credential_pool(
        Some(&pool),
        DelegationOriginDecision::InheritProviderCredentials,
        Some(&synthetic_cred("explicit")),
    )
    .is_none());
    assert!(select_delegation_credential_pool(
        Some(&pool),
        DelegationOriginDecision::ExplicitKeyOnly,
        None,
    )
    .is_none());
    assert!(select_delegation_credential_pool(
        None,
        DelegationOriginDecision::InheritProviderCredentials,
        None,
    )
    .is_none());
}

#[test]
fn credential_policy_and_missing_key_error_match_decision() {
    assert_eq!(
        credential_policy_for_decision(DelegationOriginDecision::InheritProviderCredentials),
        RuntimeCredentialPolicy::AllowProviderFallback
    );
    assert_eq!(
        credential_policy_for_decision(DelegationOriginDecision::ExplicitKeyOnly),
        RuntimeCredentialPolicy::ExplicitOnly
    );
    let fallback_err =
        missing_runtime_api_key_error("openai", RuntimeCredentialPolicy::AllowProviderFallback);
    assert!(matches!(
        fallback_err,
        AgentError::Config(msg) if msg.contains("No API key configured for runtime-routed provider 'openai'")
    ));
    let explicit_err =
        missing_runtime_api_key_error("openai", RuntimeCredentialPolicy::ExplicitOnly);
    assert!(matches!(
        explicit_err,
        AgentError::Config(msg) if msg.contains("Cross-origin delegation_base_url for provider 'openai'")
    ));
}
