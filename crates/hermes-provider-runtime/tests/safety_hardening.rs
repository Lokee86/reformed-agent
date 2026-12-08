//! Regression tests for Local-First Safety Baseline hardening (B1, B2, B5, S2-S5, S10).

use std::env::VarError;
use std::ffi::OsString;
use std::time::Duration;

use futures::StreamExt;
use hermes_agent::provider::{GenericProvider, HttpTransportPolicy, OpenRouterProvider};
use hermes_agent::providers_extra::{
    CopilotProvider, KimiProvider, MiniMaxProvider, NousProvider, QwenProvider,
};
use hermes_config::{GatewayConfig, LlmProviderConfig};
use hermes_core::{LlmProvider, Message};
use hermes_provider_runtime::build_provider_with_policy;
use hermes_provider_runtime::key_verify::{
    verify_api_key, ApiKeyVerificationRequest, ApiKeyVerificationStatus,
};
use hermes_provider_runtime::local_policy::{
    classify_provider_capability, is_safe_custom_endpoint_url, sanitize_url_for_diagnostic,
    validate_cloud_escalation, CloudEscalationPolicy, ProviderEndpointCapability,
    CLOUD_ESCALATION_ENV,
};
use wiremock::matchers::{any, header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[test]
fn env_not_unicode_fails_closed_and_unknown_provider_rejected_under_never() {
    assert_eq!(
        CloudEscalationPolicy::from_env_result(Err(VarError::NotPresent)),
        CloudEscalationPolicy::Allow
    );
    assert_eq!(
        CloudEscalationPolicy::from_env_result(Err(VarError::NotUnicode(OsString::from("bad")))),
        CloudEscalationPolicy::Never
    );

    assert_eq!(
        classify_provider_capability(""),
        ProviderEndpointCapability::Unknown
    );
    assert_eq!(
        classify_provider_capability("totally-unknown-provider-xyz"),
        ProviderEndpointCapability::Unknown
    );
    let err = validate_cloud_escalation(
        CloudEscalationPolicy::Never,
        "totally-unknown-provider-xyz",
        "totally-unknown-provider-xyz",
        Some("http://127.0.0.1:8080/v1"),
    )
    .expect_err("unknown provider must fail closed under Never");
    assert!(err.contains("unknown endpoint capability"));
}

#[test]
fn url_sanitization_and_custom_endpoint_validation() {
    assert_eq!(
        sanitize_url_for_diagnostic(
            "https://user:secret@api.example.com:8443/v1/keys/sk-path-leak?api_key=abc#frag"
        ),
        "https://api.example.com:8443"
    );
    assert_eq!(sanitize_url_for_diagnostic("not-a-url"), "<invalid-url>");
    assert_eq!(sanitize_url_for_diagnostic("://host"), "<invalid-url>");
    assert_eq!(
        sanitize_url_for_diagnostic("https://user@"),
        "<invalid-url>"
    );

    assert!(is_safe_custom_endpoint_url("http://127.0.0.1:11434/v1"));
    assert!(is_safe_custom_endpoint_url("https://api.example.com/v1"));
    assert!(is_safe_custom_endpoint_url(
        "https://api.example.com:8443/v1"
    ));
    assert!(is_safe_custom_endpoint_url("https://[2001:db8::1]:443/v1"));
    assert!(!is_safe_custom_endpoint_url("http://api.example.com/v1"));
    assert!(!is_safe_custom_endpoint_url(
        "https://user:pass@api.example.com/v1"
    ));
    assert!(!is_safe_custom_endpoint_url(
        "https://api.example.com:99999/v1"
    ));
    assert!(!is_safe_custom_endpoint_url("https://:443/v1"));
    assert!(!is_safe_custom_endpoint_url("https://[::1/v1"));

    assert_eq!(
        sanitize_url_for_diagnostic("https://api.example.com\\secret/path"),
        "<invalid-url>"
    );
    assert_eq!(
        sanitize_url_for_diagnostic("https://bad host/v1"),
        "<invalid-url>"
    );
    assert!(!is_safe_custom_endpoint_url("https://127.1/v1"));
    assert!(!is_safe_custom_endpoint_url("https://0x7f000001/v1"));
    assert!(!is_safe_custom_endpoint_url("https://0177.0.0.1/v1"));
    assert!(!is_safe_custom_endpoint_url("https://./v1"));

    // Sanitized Debug and policy errors strip userinfo, path, query and embedded API keys
    let req = ApiKeyVerificationRequest {
        provider: "openai".to_string(),
        api_key: "sk-secret-123".to_string(),
        model: None,
        base_url: Some("https://u:pw@sk-secret-123.example.com/v1?token=leak#h".to_string()),
        allow_custom_base_url: true,
        timeout_seconds: Some(5),
        cloud_escalation: CloudEscalationPolicy::Never,
    };
    let dbg = format!("{req:?}");
    assert!(!dbg.contains("pw"));
    assert!(!dbg.contains("leak"));
    assert!(!dbg.contains("sk-secret-123"));
    assert!(dbg.contains("[REDACTED-URL]"));
    assert!(!dbg.contains("/v1"));

    let pol_err = validate_cloud_escalation(
        CloudEscalationPolicy::Never,
        "openai",
        "openai",
        req.base_url.as_deref(),
    )
    .expect_err("non-loopback blocked");
    assert!(!pol_err.contains("pw"));
    assert!(!pol_err.contains("leak"));
}

#[tokio::test]
async fn verify_api_key_enforces_env_never_custom_opt_in_redirect_block_and_deadline() {
    // B1: HERMES_CLOUD_ESCALATION=never overrides explicit Allow in verify_api_key
    {
        let _guard = ENV_LOCK.lock().await;
        let prev = std::env::var_os(CLOUD_ESCALATION_ENV);
        std::env::set_var(CLOUD_ESCALATION_ENV, "never");
        let res = verify_api_key(&ApiKeyVerificationRequest {
            provider: "openai".to_string(),
            api_key: "sk-test-env-never".to_string(),
            model: Some("gpt-4o-mini".to_string()),
            base_url: None,
            allow_custom_base_url: false,
            timeout_seconds: Some(2),
            cloud_escalation: CloudEscalationPolicy::Allow,
        })
        .await;
        match prev {
            Some(v) => std::env::set_var(CLOUD_ESCALATION_ENV, v),
            None => std::env::remove_var(CLOUD_ESCALATION_ENV),
        }
        assert_eq!(res.status, ApiKeyVerificationStatus::BlockedByPolicy);
    }

    // B5: custom base_url rejected without allow_custom_base_url=true
    let rejected_custom = verify_api_key(&ApiKeyVerificationRequest {
        provider: "openai".to_string(),
        api_key: "sk-test".to_string(),
        model: None,
        base_url: Some("http://127.0.0.1:9999/v1".to_string()),
        allow_custom_base_url: false,
        timeout_seconds: Some(2),
        cloud_escalation: CloudEscalationPolicy::Allow,
    })
    .await;
    assert_eq!(
        rejected_custom.status,
        ApiKeyVerificationStatus::InvalidInput
    );

    // B5: unsafe custom base_url rejected even with allow_custom_base_url=true
    let unsafe_custom = verify_api_key(&ApiKeyVerificationRequest {
        provider: "openai".to_string(),
        api_key: "sk-test".to_string(),
        model: None,
        base_url: Some("http://example.com/v1".to_string()),
        allow_custom_base_url: true,
        timeout_seconds: Some(2),
        cloud_escalation: CloudEscalationPolicy::Allow,
    })
    .await;
    assert_eq!(unsafe_custom.status, ApiKeyVerificationStatus::InvalidInput);

    // S10: unknown provider without custom base_url rejected instead of falling through to OpenAI
    let unknown = verify_api_key(&ApiKeyVerificationRequest {
        provider: "unknown-vendor-xyz".to_string(),
        api_key: "sk-test".to_string(),
        model: None,
        base_url: None,
        allow_custom_base_url: false,
        timeout_seconds: Some(2),
        cloud_escalation: CloudEscalationPolicy::Allow,
    })
    .await;
    assert_eq!(unknown.status, ApiKeyVerificationStatus::InvalidInput);

    // B2: loopback-to-remote 302 redirect is NOT followed under Never
    let redirect_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "https://example.invalid/steal"),
        )
        .expect(2)
        .mount(&redirect_server)
        .await;
    let redir_res = verify_api_key(&ApiKeyVerificationRequest {
        provider: "openai".to_string(),
        api_key: "sk-no-redirect".to_string(),
        model: Some("gpt-4o-mini".to_string()),
        base_url: Some(redirect_server.uri()),
        allow_custom_base_url: true,
        timeout_seconds: Some(5),
        cloud_escalation: CloudEscalationPolicy::Never,
    })
    .await;
    assert_eq!(redir_res.status, ApiKeyVerificationStatus::ProviderError);
    assert!(redir_res.message.contains("302"));

    // S5: end-to-end async deadline terminates stalled verification server
    let slow_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(4)))
        .mount(&slow_server)
        .await;
    let timeout_res = verify_api_key(&ApiKeyVerificationRequest {
        provider: "openai".to_string(),
        api_key: "sk-slow".to_string(),
        model: Some("gpt-4o-mini".to_string()),
        base_url: Some(slow_server.uri()),
        allow_custom_base_url: true,
        timeout_seconds: Some(1),
        cloud_escalation: CloudEscalationPolicy::Never,
    })
    .await;
    assert_eq!(timeout_res.status, ApiKeyVerificationStatus::NetworkError);

    // B2: build_provider_with_policy under Never builds LocalOnly transport (no redirect, no proxy)
    let mut cfg = GatewayConfig::default();
    cfg.llm_providers.insert(
        "anthropic".to_string(),
        LlmProviderConfig {
            api_key: Some("sk-ant-local".to_string()),
            base_url: Some(redirect_server.uri()),
            ..LlmProviderConfig::default()
        },
    );
    let ant = build_provider_with_policy(
        &cfg,
        "anthropic:claude-haiku-4-5-20251001",
        None,
        CloudEscalationPolicy::Never,
    );
    let ant_err = ant
        .chat_completion(&[Message::user("hi")], &[], Some(1), None, None, None)
        .await
        .expect_err("302 redirect must not be followed");
    assert!(ant_err.to_string().contains("302"));

    // OpenAI Codex JWT token blocked under Never even with loopback base_url
    let mut codex_cfg = GatewayConfig::default();
    let fake_jwt = "eyJhbGciOiJub25lIn0.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdF8xIn19.sig";
    codex_cfg.llm_providers.insert(
        "openai".to_string(),
        LlmProviderConfig {
            api_key: Some(fake_jwt.to_string()),
            base_url: Some(redirect_server.uri()),
            ..LlmProviderConfig::default()
        },
    );
    let codex_blocked = build_provider_with_policy(
        &codex_cfg,
        "openai:gpt-4o",
        None,
        CloudEscalationPolicy::Never,
    );
    let codex_err = codex_blocked
        .chat_completion(&[Message::user("hi")], &[], Some(1), None, None, None)
        .await
        .expect_err("Codex token must be blocked under Never");
    assert!(codex_err.to_string().contains("Cloud escalation blocked"));
}

#[tokio::test]
async fn verify_api_key_openai_allow_custom_base_url_and_invalid_port() {
    assert!(!is_safe_custom_endpoint_url("https://example.com:99999/v1"));
    assert!(!is_safe_custom_endpoint_url("https://example.com:/v1"));

    let ok_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-test",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        })))
        .mount(&ok_server)
        .await;
    let ok_res = verify_api_key(&ApiKeyVerificationRequest {
        provider: "openai".to_string(),
        api_key: "sk-valid-local".to_string(),
        model: Some("gpt-4o-mini".to_string()),
        base_url: Some(ok_server.uri()),
        allow_custom_base_url: true,
        timeout_seconds: Some(5),
        cloud_escalation: CloudEscalationPolicy::Allow,
    })
    .await;
    assert_eq!(ok_res.status, ApiKeyVerificationStatus::Valid);
}

#[tokio::test]
async fn verify_api_key_transport_isolation_proxy_bypass_redirects_and_no_openai_fallback() {
    // H5: BaseUrlHonouring provider without canonical default is rejected (no silent OpenAI fallback).
    let no_default = verify_api_key(&ApiKeyVerificationRequest {
        provider: "custom".to_string(),
        api_key: "sk-must-not-go-to-openai".to_string(),
        model: Some("gpt-4o-mini".to_string()),
        base_url: None,
        allow_custom_base_url: false,
        timeout_seconds: Some(2),
        cloud_escalation: CloudEscalationPolicy::Allow,
    })
    .await;
    assert_eq!(no_default.status, ApiKeyVerificationStatus::InvalidInput);
    assert!(no_default.message.contains("no canonical endpoint"));

    // M6: unsafe-endpoint rejection strips path and scrubs secret.
    let unsafe_res = verify_api_key(&ApiKeyVerificationRequest {
        provider: "openai".to_string(),
        api_key: "sk-embedded-secret".to_string(),
        model: Some("gpt-4o-mini".to_string()),
        base_url: Some("http://sk-embedded-secret.evil.test/secret-path".to_string()),
        allow_custom_base_url: true,
        timeout_seconds: Some(2),
        cloud_escalation: CloudEscalationPolicy::Allow,
    })
    .await;
    assert_eq!(unsafe_res.status, ApiKeyVerificationStatus::InvalidInput);
    assert!(!unsafe_res.message.contains("sk-embedded-secret"));
    assert!(!unsafe_res.message.contains("secret-path"));

    // URL normalization & malformed authority sanitization regressions (M6/M7).
    assert!(
        !hermes_provider_runtime::local_policy::is_safe_custom_endpoint_url(
            "https://127.0.0.1./v1"
        )
    );
    assert!(
        !hermes_provider_runtime::local_policy::is_safe_custom_endpoint_url(
            "https://%31%32%37.1/v1"
        )
    );
    assert!(
        !hermes_provider_runtime::local_policy::is_safe_custom_endpoint_url(
            "https://\u{ff11}\u{ff12}\u{ff17}\u{ff0e}\u{ff11}/v1"
        )
    );
    assert_eq!(
        hermes_provider_runtime::local_policy::sanitize_url_for_diagnostic(
            "https://user:secret\\@example.com/v1"
        ),
        "<invalid-url>"
    );
    let leak_req = ApiKeyVerificationRequest {
        provider: "sk-AbC123".to_string(),
        api_key: "sk-AbC123".to_string(),
        model: Some("model-sk-AbC123".to_string()),
        base_url: Some("http://sk-AbC123.example.test/v1".to_string()),
        allow_custom_base_url: true,
        timeout_seconds: Some(2),
        cloud_escalation: CloudEscalationPolicy::Allow,
    };
    let leak_dbg = format!("{leak_req:?}");
    assert!(!leak_dbg.to_ascii_lowercase().contains("sk-abc123"));
    let leak_res = verify_api_key(&leak_req).await;
    assert!(!leak_res.provider.to_ascii_lowercase().contains("sk-abc123"));
    assert!(!leak_res.model.to_ascii_lowercase().contains("sk-abc123"));
    assert!(!leak_res.message.to_ascii_lowercase().contains("sk-abc123"));
    let unsafe_mixed = verify_api_key(&ApiKeyVerificationRequest {
        provider: "openai".to_string(),
        api_key: "sk-AbC123".to_string(),
        model: Some("gpt-4o-mini".to_string()),
        base_url: Some("http://sk-AbC123.example.test/v1".to_string()),
        allow_custom_base_url: true,
        timeout_seconds: Some(2),
        cloud_escalation: CloudEscalationPolicy::Allow,
    })
    .await;
    assert_eq!(unsafe_mixed.status, ApiKeyVerificationStatus::InvalidInput);
    assert!(!unsafe_mixed
        .message
        .to_ascii_lowercase()
        .contains("sk-abc123"));

    // M7 & M12: control ALL proxy vars (upper+lower incl. NO_PROXY), same destination for
    // positive control vs LocalOnly, and keep proxy trap active for NoRedirectNoProxy.
    const PROXY_KEYS: [&str; 8] = [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ];
    let proxy_trap = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(502))
        .expect(1)
        .mount(&proxy_trap)
        .await;
    let ok_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer sk-exact-cred"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-exact",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        })))
        .expect(1)
        .mount(&ok_server)
        .await;
    let redirect_trap = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&redirect_trap)
        .await;
    let redirect_src = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/steal", redirect_trap.uri())),
        )
        .mount(&redirect_src)
        .await;
    {
        let _guard = ENV_LOCK.lock().await;
        let saved: Vec<_> = PROXY_KEYS
            .iter()
            .map(|k| (*k, std::env::var_os(k)))
            .collect();
        for k in PROXY_KEYS {
            std::env::remove_var(k);
        }
        std::env::set_var("HTTP_PROXY", proxy_trap.uri());
        std::env::set_var("http_proxy", proxy_trap.uri());

        let proxied = GenericProvider::new(ok_server.uri(), "sk-ctrl", "gpt-4o-mini");
        let _ = proxied
            .chat_completion(&[Message::user("hi")], &[], Some(1), None, None, None)
            .await;
        let res = verify_api_key(&ApiKeyVerificationRequest {
            provider: "openai".to_string(),
            api_key: "sk-exact-cred".to_string(),
            model: Some("gpt-4o-mini".to_string()),
            base_url: Some(ok_server.uri()),
            allow_custom_base_url: true,
            timeout_seconds: Some(5),
            cloud_escalation: CloudEscalationPolicy::Allow,
        })
        .await;
        // Direct-endpoint GenericProvider exercised while proxy trap is active.
        let direct = GenericProvider::new(redirect_src.uri(), "sk-direct", "gpt-4o-mini")
            .with_direct_endpoint()
            .expect("direct endpoint client builds");
        let direct_err = direct
            .chat_completion(&[Message::user("hi")], &[], Some(1), None, None, None)
            .await
            .expect_err("direct endpoint must reject 302 redirect");
        let mut stream =
            direct.chat_completion_stream(&[Message::user("hi")], &[], Some(1), None, None, None);
        let first = stream.next().await.expect("stream yields error");

        for (k, v) in saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        assert_eq!(res.status, ApiKeyVerificationStatus::Valid);
        assert!(direct_err.to_string().contains("302"));
        assert!(
            first.is_err(),
            "streaming 302 must fail without following redirect"
        );
    }

    // Exercise all 6 extra adapters directly with NoRedirect against 302.
    let adapters: Vec<Box<dyn LlmProvider>> = vec![
        Box::new(
            OpenRouterProvider::new("sk-or")
                .with_base_url(redirect_src.uri())
                .with_transport_policy(HttpTransportPolicy::NoRedirect)
                .unwrap(),
        ),
        Box::new(
            QwenProvider::new("sk-q")
                .with_base_url(redirect_src.uri())
                .with_transport_policy(HttpTransportPolicy::NoRedirect)
                .unwrap(),
        ),
        Box::new(
            KimiProvider::new("sk-k")
                .with_base_url(redirect_src.uri())
                .with_transport_policy(HttpTransportPolicy::NoRedirect)
                .unwrap(),
        ),
        Box::new(
            MiniMaxProvider::new("sk-m")
                .with_base_url(redirect_src.uri())
                .with_transport_policy(HttpTransportPolicy::NoRedirect)
                .unwrap(),
        ),
        Box::new(
            NousProvider::new("sk-n")
                .with_base_url(redirect_src.uri())
                .with_transport_policy(HttpTransportPolicy::NoRedirect)
                .unwrap(),
        ),
        Box::new(
            CopilotProvider::new(redirect_src.uri(), "sk-c")
                .with_transport_policy(HttpTransportPolicy::NoRedirect)
                .unwrap(),
        ),
    ];
    for adapter in adapters {
        let err = adapter
            .chat_completion(&[Message::user("hi")], &[], Some(1), None, None, None)
            .await
            .expect_err("adapter must reject 302 redirect");
        assert!(err.to_string().contains("302"));
    }
}
