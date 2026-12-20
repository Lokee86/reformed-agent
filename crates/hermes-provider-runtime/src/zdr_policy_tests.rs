use std::env::VarError;
use std::ffi::OsString;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use hermes_config::managed_policy::parse_managed_policy_json;
use hermes_config::{GatewayConfig, LlmProviderConfig};
use hermes_core::{AgentError, LlmProvider, LlmResponse, Message, StreamChunk, ToolSchema};
use serde_json::{json, Value};

use super::{
    enforce_zdr_extra_body, validate_zdr_provider, ZdrAdapter, ZdrBlockedProvider,
    ZdrEnforcingProvider, ZdrPolicy, COMMAND_CODE_CANONICAL_ZDR_BASE_URL,
    OPENROUTER_CANONICAL_ZDR_BASE_URL,
};
use crate::{
    build_provider_with_managed_policy, build_provider_with_policies, CloudEscalationPolicy,
};

struct RecordingProvider {
    seen_bodies: Arc<Mutex<Vec<Option<Value>>>>,
}

#[async_trait]
impl LlmProvider for RecordingProvider {
    async fn chat_completion(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        self.seen_bodies
            .lock()
            .expect("lock")
            .push(extra_body.cloned());
        Ok(LlmResponse {
            message: Message::assistant("ok"),
            usage: None,
            model: "m".to_string(),
            finish_reason: Some("stop".to_string()),
        })
    }

    fn chat_completion_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        self.seen_bodies
            .lock()
            .expect("lock")
            .push(extra_body.cloned());
        stream::once(async {
            Ok(StreamChunk {
                delta: None,
                finish_reason: Some("stop".to_string()),
                usage: None,
            })
        })
        .boxed()
    }
}

#[test]
fn zdr_policy_parses_fail_closed_and_merges_monotonically() {
    for allow in ["", "  ", "allow", "ALLOW", "false", "0", "off"] {
        assert_eq!(ZdrPolicy::parse_value(allow), ZdrPolicy::Allow);
    }
    for req in ["require", "true", "1", "on", "unknown-mode", "yes"] {
        assert_eq!(ZdrPolicy::parse_value(req), ZdrPolicy::Require);
    }

    assert_eq!(
        ZdrPolicy::from_env_result(Err(VarError::NotPresent)),
        ZdrPolicy::Allow
    );
    assert_eq!(
        ZdrPolicy::from_env_result(Err(VarError::NotUnicode(OsString::from("bad")))),
        ZdrPolicy::Require
    );
    assert_eq!(
        ZdrPolicy::from_env_result(Ok("1".into())),
        ZdrPolicy::Require
    );

    let managed = parse_managed_policy_json(
        r#"{"schema_version":1,"organization":"ZDR","limits":{"require_zero_data_retention":true}}"#,
    )
    .expect("managed");
    assert_eq!(
        ZdrPolicy::effective(Some(&managed), ZdrPolicy::Allow),
        ZdrPolicy::Require
    );
    assert_eq!(
        ZdrPolicy::effective(None, ZdrPolicy::Require),
        ZdrPolicy::Require
    );
    assert_eq!(
        ZdrPolicy::effective(None, ZdrPolicy::Allow),
        ZdrPolicy::Allow
    );
}

#[test]
fn validate_zdr_provider_rejects_loopback_non_canonical_and_unverified() {
    assert_eq!(
        validate_zdr_provider(ZdrPolicy::Allow, "openai", "openai", None).unwrap(),
        None
    );

    // Verified canonical OpenRouter & Command Code pass.
    assert_eq!(
        validate_zdr_provider(ZdrPolicy::Require, "openrouter", "openrouter", None).unwrap(),
        Some(ZdrAdapter::OpenRouter)
    );
    assert_eq!(
        validate_zdr_provider(
            ZdrPolicy::Require,
            "openrouter",
            "openrouter",
            Some(OPENROUTER_CANONICAL_ZDR_BASE_URL)
        )
        .unwrap(),
        Some(ZdrAdapter::OpenRouter)
    );
    assert_eq!(
        validate_zdr_provider(
            ZdrPolicy::Require,
            "openrouter",
            "openrouter",
            Some(&format!("{OPENROUTER_CANONICAL_ZDR_BASE_URL}/"))
        )
        .unwrap(),
        Some(ZdrAdapter::OpenRouter)
    );
    assert_eq!(
        validate_zdr_provider(ZdrPolicy::Require, "command-code", "command-code", None).unwrap(),
        Some(ZdrAdapter::CommandCode)
    );
    assert_eq!(
        validate_zdr_provider(
            ZdrPolicy::Require,
            "command-code",
            "command-code",
            Some(COMMAND_CODE_CANONICAL_ZDR_BASE_URL)
        )
        .unwrap(),
        Some(ZdrAdapter::CommandCode)
    );
    assert_eq!(
        validate_zdr_provider(
            ZdrPolicy::Require,
            "command-code",
            "command-code",
            Some(&format!("{COMMAND_CODE_CANONICAL_ZDR_BASE_URL}/"))
        )
        .unwrap(),
        Some(ZdrAdapter::CommandCode)
    );

    // Loopback MUST NOT qualify as ZDR.
    for local in [
        "http://127.0.0.1:11434/v1",
        "http://localhost:8080/v1",
        "http://[::1]:1234/v1",
    ] {
        let err = validate_zdr_provider(ZdrPolicy::Require, "ollama", "ollama", Some(local))
            .expect_err("loopback rejected");
        assert!(err.contains("loopback"), "{err}");
    }

    // Non-canonical OpenRouter / Command Code endpoints fail closed (including default port & path traversal).
    for bad in [
        "http://openrouter.ai/api/v1",
        "https://openrouter.ai:443/api/v1",
        "https://openrouter.ai:8443/api/v1",
        "https://openrouter.ai/api/v1//",
        "https://openrouter.ai/api/../api/v1",
        "https://user@openrouter.ai/api/v1",
        "https://openrouter.ai/api/v1?x=1",
        "https://evil.example/api/v1",
        "not-a-url",
    ] {
        assert!(
            validate_zdr_provider(ZdrPolicy::Require, "openrouter", "openrouter", Some(bad))
                .is_err(),
            "expected reject for {bad}"
        );
    }
    assert!(validate_zdr_provider(
        ZdrPolicy::Require,
        "command-code",
        "command-code",
        Some("https://evil.example/v1")
    )
    .is_err());

    // Unverified cloud providers fail closed.
    for prov in ["openai", "anthropic", "bedrock", "vertex", "unknown"] {
        assert!(validate_zdr_provider(ZdrPolicy::Require, prov, prov, None).is_err());
    }
}

#[test]
fn enforce_zdr_extra_body_locks_openrouter_and_rejects_tampering() {
    let locked = enforce_zdr_extra_body(ZdrAdapter::OpenRouter, None).expect("default locked");
    assert_eq!(locked["provider"]["data_collection"], "deny");
    assert_eq!(locked["provider"]["zdr"], true);
    assert_eq!(locked["provider"]["allow_fallbacks"], false);

    let with_disabled_cache = enforce_zdr_extra_body(
        ZdrAdapter::OpenRouter,
        Some(&json!({
            "response_cache": false,
            "response_cache_enabled": false,
            "provider": { "data_collection": "deny", "zdr": true, "allow_fallbacks": false, "order": ["Anthropic"] }
        })),
    )
    .expect("compliant caller extra_body passes");
    assert_eq!(with_disabled_cache["response_cache"], false);
    assert_eq!(with_disabled_cache["response_cache_enabled"], false);
    assert_eq!(
        with_disabled_cache["provider"]["order"],
        json!(["Anthropic"])
    );

    for tampered in [
        json!("not-an-object"),
        json!({"plugins": [{"id": "web"}]}),
        json!({"provider_preferences": {"data_collection": "allow"}}),
        json!({"openrouter_min_coding_score": 0.5}),
        json!({"response_cache": true}),
        json!({"response_cache": {"enabled": true}}),
        json!({"response_cache": "yes"}),
        json!({"response_cache_enabled": true}),
        json!({"provider": "invalid"}),
        json!({"provider": {"data_collection": "allow"}}),
        json!({"provider": {"zdr": false}}),
        json!({"provider": {"allow_fallbacks": true}}),
    ] {
        assert!(
            enforce_zdr_extra_body(ZdrAdapter::OpenRouter, Some(&tampered)).is_err(),
            "expected reject for {tampered}"
        );
    }

    assert!(enforce_zdr_extra_body(ZdrAdapter::CommandCode, None).is_ok());
    for bad_cc in [
        json!({"plugins": [{"id": "web"}]}),
        json!({"headers": {"x-cmd-zdr": "0"}}),
        json!({"extra_headers": {"x-cmd-zdr": "0"}}),
    ] {
        assert!(enforce_zdr_extra_body(ZdrAdapter::CommandCode, Some(&bad_cc)).is_err());
    }
}

#[tokio::test]
async fn zdr_wrapper_and_builder_enforce_completion_streaming_and_cloud_precedence() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let inner = Arc::new(RecordingProvider {
        seen_bodies: Arc::clone(&seen),
    });
    let wrapped = ZdrEnforcingProvider::new(inner, ZdrAdapter::OpenRouter);

    // Completion & streaming both inject locked ZDR parameters.
    let _ = wrapped
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .expect("completion ok");
    let stream_items: Vec<_> = wrapped
        .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
        .collect()
        .await;
    assert_eq!(stream_items.len(), 1);
    assert!(stream_items[0].is_ok());

    {
        let bodies = seen.lock().expect("lock");
        assert_eq!(bodies.len(), 2);
        for body in bodies.iter() {
            let b = body.as_ref().expect("enforced body");
            assert_eq!(b["provider"]["data_collection"], "deny");
            assert_eq!(b["provider"]["zdr"], true);
            assert_eq!(b["provider"]["allow_fallbacks"], false);
        }
    }

    // Tampered streaming requests (including profile-level overrides) fail before reaching inner provider.
    for bad_extra in [
        json!({"provider": {"zdr": false}}),
        json!({"provider_preferences": {"data_collection": "allow"}}),
        json!({"openrouter_min_coding_score": 0.7}),
    ] {
        let err_items: Vec<_> = wrapped
            .chat_completion_stream(
                &[Message::user("hi")],
                &[],
                None,
                None,
                None,
                Some(&bad_extra),
            )
            .collect()
            .await;
        assert_eq!(err_items.len(), 1);
        assert!(err_items[0].is_err());
    }

    // ZdrBlockedProvider fails closed on both completion and streaming.
    let blocked = ZdrBlockedProvider {
        model: "openai:gpt-4o".into(),
        reason: "zdr blocked".into(),
    };
    assert!(blocked
        .chat_completion(&[], &[], None, None, None, None)
        .await
        .is_err());
    let blocked_stream: Vec<_> = blocked
        .chat_completion_stream(&[], &[], None, None, None, None)
        .collect()
        .await;
    assert!(blocked_stream[0].is_err());

    // Precedence: CloudEscalationPolicy::Never MUST block openrouter BEFORE ZDR.
    let mut cfg = GatewayConfig::default();
    cfg.llm_providers.insert(
        "openrouter".into(),
        LlmProviderConfig {
            api_key: Some("synthetic-key".into()),
            ..Default::default()
        },
    );
    let cloud_blocked = build_provider_with_policies(
        &cfg,
        "openrouter:anthropic/claude-sonnet-4.6",
        None,
        CloudEscalationPolicy::Never,
        ZdrPolicy::Require,
    );
    let err = cloud_blocked
        .chat_completion(&[], &[], None, None, None, None)
        .await
        .expect_err("cloud_escalation=never takes precedence");
    assert!(err.to_string().contains("cloud escalation"), "{err}");

    // Under Allow + ZdrPolicy::Require, unverified provider is blocked by ZDR.
    let zdr_blocked = build_provider_with_policies(
        &cfg,
        "openai:gpt-4o",
        None,
        CloudEscalationPolicy::Allow,
        ZdrPolicy::Require,
    );
    let err = zdr_blocked
        .chat_completion(&[], &[], None, None, None, None)
        .await
        .expect_err("openai blocked by zdr");
    assert!(err.to_string().contains("zero data retention"), "{err}");

    // Under Allow + ZdrPolicy::Require, canonical openrouter & command-code construct cleanly.
    let _or = build_provider_with_policies(
        &cfg,
        "openrouter:anthropic/claude-sonnet-4.6",
        None,
        CloudEscalationPolicy::Allow,
        ZdrPolicy::Require,
    );
    cfg.llm_providers.insert(
        "command-code".into(),
        LlmProviderConfig {
            api_key: Some("synthetic-key".into()),
            ..Default::default()
        },
    );
    // Managed policy propagation: require_zero_data_retention: true blocks unverified providers even when explicit ZdrPolicy::Allow.
    let managed_zdr = parse_managed_policy_json(
        r#"{"schema_version":1,"organization":"ZDR Corp","limits":{"require_zero_data_retention":true}}"#,
    )
    .expect("managed zdr");
    let managed_blocked = build_provider_with_managed_policy(
        &cfg,
        "openai:gpt-4o",
        None,
        Some(&managed_zdr),
        CloudEscalationPolicy::Allow,
        ZdrPolicy::Allow,
    );
    assert!(managed_blocked
        .chat_completion(&[], &[], None, None, None, None)
        .await
        .is_err());
    let managed_err_blocked = crate::build_provider_with_managed_policy_result(
        &cfg,
        "openai:gpt-4o",
        None,
        Err(hermes_config::managed_policy::ManagedPolicyError::UntrustedLocation("bad".into())),
        CloudEscalationPolicy::Allow,
        ZdrPolicy::Allow,
    );
    assert!(managed_err_blocked
        .chat_completion(&[], &[], None, None, None, None)
        .await
        .is_err());

    let _cc = build_provider_with_policies(
        &cfg,
        "command-code:default",
        None,
        CloudEscalationPolicy::Allow,
        ZdrPolicy::Require,
    );

    let failed_transport = super::finish_zdr_provider::<RecordingProvider>(
        Err(AgentError::Config("transport init failed".into())),
        ZdrAdapter::OpenRouter,
        "openrouter:m".into(),
    );
    assert!(failed_transport
        .chat_completion(&[], &[], None, None, None, None)
        .await
        .is_err());
}
