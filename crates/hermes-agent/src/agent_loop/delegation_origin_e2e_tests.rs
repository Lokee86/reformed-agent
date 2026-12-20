use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use hermes_core::{
    AgentError, LlmProvider, LlmResponse, Message, StreamChunk, ToolSchema, UsageStats,
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::agent_loop::delegation_origin::INVALID_DELEGATION_BASE_URL_ERR;
use crate::agent_loop::{AgentConfig, AgentLoop, RuntimeProviderConfig, ToolRegistry};
use crate::credential_pool::CredentialPool;
use crate::interrupt::InterruptController;
use crate::sub_agent_orchestrator::{
    SubAgentOrchestrator, SubAgentOrchestratorConfig, SubAgentRequest,
};

struct NoopProvider;

#[async_trait]
impl LlmProvider for NoopProvider {
    async fn chat_completion(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&serde_json::Value>,
    ) -> Result<LlmResponse, AgentError> {
        Ok(LlmResponse {
            message: Message::assistant("noop"),
            finish_reason: Some("stop".into()),
            usage: Some(UsageStats::default()),
            model: "noop".into(),
        })
    }

    fn chat_completion_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&serde_json::Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        futures::stream::empty().boxed()
    }
}

fn dyn_secret(tag: &str) -> String {
    format!("unit-{tag}-token-98765")
}

fn write_oauth_store_sync(home: &Path, provider: &str, token: &str) {
    let auth_dir = home.join("auth");
    std::fs::create_dir_all(&auth_dir).expect("create auth dir");
    let body = json!({
        provider: {
            "provider": provider,
            "access_token": token,
            "refresh_token": dyn_secret("refresh"),
            "token_type": "Bearer",
            "expires_at": "2099-01-01T00:00:00Z"
        }
    });
    std::fs::write(auth_dir.join("tokens.json"), body.to_string()).expect("write tokens.json");
}

async fn mount_chat_ok(server: &MockServer, endpoint_path: &str) {
    Mock::given(method("POST"))
        .and(path(endpoint_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-origin-test",
            "object": "chat.completion",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .mount(server)
        .await;
}

fn make_agent(config: AgentConfig, pool_key: Option<String>) -> AgentLoop {
    let agent = AgentLoop::new(
        config,
        Arc::new(ToolRegistry::new()),
        Arc::new(NoopProvider),
    );
    match pool_key {
        Some(key) => agent.with_primary_credential_pool(Arc::new(CredentialPool::single(key))),
        None => agent,
    }
}

fn make_providers_agent(
    home: &Path,
    providers: impl IntoIterator<Item = (&'static str, RuntimeProviderConfig)>,
    pool_key: Option<String>,
) -> AgentLoop {
    let runtime_providers = providers
        .into_iter()
        .map(|(name, cfg)| (name.to_string(), cfg))
        .collect();
    make_agent(
        AgentConfig {
            hermes_home: Some(home.to_string_lossy().to_string()),
            runtime_providers,
            ..AgentConfig::default()
        },
        pool_key,
    )
}

fn make_single_provider_agent(
    home: &Path,
    provider: &'static str,
    provider_cfg: RuntimeProviderConfig,
    pool_key: Option<String>,
) -> AgentLoop {
    make_providers_agent(home, [(provider, provider_cfg)], pool_key)
}

const ISOLATED_ANTHROPIC_ENV_VARS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "HERMES_TEST_DELEGATION_ORIGIN_UNSET_ENV",
];

struct ScopedEnvVars(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl ScopedEnvVars {
    fn apply(unset: &[&'static str], set: &[(&'static str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(unset.len() + set.len());
        for &key in unset {
            saved.push((key, std::env::var_os(key)));
            std::env::remove_var(key);
        }
        for &(key, val) in set {
            saved.push((key, std::env::var_os(key)));
            std::env::set_var(key, val);
        }
        Self(saved)
    }
}

impl Drop for ScopedEnvVars {
    fn drop(&mut self) {
        for (key, prev) in self.0.drain(..).rev() {
            match prev {
                Some(val) => std::env::set_var(key, val),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn make_orchestrator(
    parent_config: AgentConfig,
    home: &Path,
    pool_key: Option<String>,
) -> Arc<SubAgentOrchestrator> {
    Arc::new(SubAgentOrchestrator::new(SubAgentOrchestratorConfig {
        parent_config,
        tool_registry: Arc::new(ToolRegistry::new()),
        llm_provider: Arc::new(NoopProvider),
        parent_credential_pool: pool_key.map(|k| Arc::new(CredentialPool::single(k))),
        parent_interrupt: InterruptController::new(),
        hermes_home: home.to_path_buf(),
        parent_session_id: Some("origin-parent".into()),
        timeout: Duration::from_secs(5),
        background_delegation_callback: None,
        code_index: None,
    }))
}

#[tokio::test]
async fn cross_origin_loopback_withholds_configured_key_oauth_and_pool() {
    let relay = MockServer::start().await;
    mount_chat_ok(&relay, "/v1/chat/completions").await;
    let home = tempfile::tempdir().expect("tempdir");
    let parent_key = dyn_secret("openai-cfg");
    let oauth_tok = dyn_secret("openai-oauth");
    let pool_key = dyn_secret("openai-pool");
    write_oauth_store_sync(home.path(), "openai", &oauth_tok);

    let agent = make_single_provider_agent(
        home.path(),
        "openai",
        RuntimeProviderConfig {
            api_key: Some(parent_key.clone()),
            ..Default::default()
        },
        Some(pool_key.clone()),
    );
    let target_url = format!("{}/v1", relay.uri());
    let built = agent
        .build_delegation_runtime_provider("openai", "gpt-4o", Some(&target_url), None)
        .expect("loopback cross-origin builds keyless provider");
    assert!(!built.credential_from_oauth_store());
    assert_ne!(
        built.active_credential().as_deref(),
        Some(parent_key.as_str())
    );
    assert_ne!(
        built.active_credential().as_deref(),
        Some(oauth_tok.as_str())
    );
    assert_ne!(
        built.active_credential().as_deref(),
        Some(pool_key.as_str())
    );

    built
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .expect("loopback chat succeeds");
    let reqs = relay.received_requests().await.expect("requests");
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].headers.get("authorization").is_none());
}

#[tokio::test]
async fn cross_origin_remote_fails_closed_without_explicit_key_for_configured_and_oauth() {
    let home = tempfile::tempdir().expect("tempdir");
    let anth_oauth = dyn_secret("anth-oauth");
    let openrouter_key = dyn_secret("or-cfg");
    let custom_key = dyn_secret("custom-cfg");
    write_oauth_store_sync(home.path(), "anthropic", &anth_oauth);

    let agent = make_providers_agent(
        home.path(),
        [
            (
                "openrouter",
                RuntimeProviderConfig {
                    api_key: Some(openrouter_key.clone()),
                    ..Default::default()
                },
            ),
            (
                "CustomRelay",
                RuntimeProviderConfig {
                    base_url: Some("https://trusted.example.test/v1".to_string()),
                    api_key: Some(custom_key.clone()),
                    ..Default::default()
                },
            ),
        ],
        Some(dyn_secret("pool")),
    );

    for (provider, foreign_url) in [
        ("anthropic", "https://relay.invalid/v1"),
        ("openrouter", "https://relay.invalid/api/v1"),
        ("customrelay", "https://other.example.test/v1"),
        ("customrelay", "http://trusted.example.test/v1"),
        ("customrelay", "https://trusted.example.test:8443/v1"),
    ] {
        let err = agent
            .build_delegation_runtime_provider(provider, "m", Some(foreign_url), None)
            .err()
            .expect("cross-origin remote without explicit key must fail closed");
        let text = err.to_string();
        assert!(
            text.contains("Cross-origin delegation_base_url"),
            "expected missing-key error for cross-origin delegation"
        );
        assert!(!text.contains(&anth_oauth));
        assert!(!text.contains(&openrouter_key));
        assert!(!text.contains(&custom_key));
    }
}

#[tokio::test]
async fn cross_origin_with_explicit_delegation_key_sends_only_explicit_key() {
    let relay = MockServer::start().await;
    mount_chat_ok(&relay, "/v1/chat/completions").await;
    let home = tempfile::tempdir().expect("tempdir");
    let parent_key = dyn_secret("parent-or");
    let pool_key = dyn_secret("pool-or");
    let child_key = dyn_secret("child-explicit");

    let agent = make_single_provider_agent(
        home.path(),
        "openrouter",
        RuntimeProviderConfig {
            api_key: Some(parent_key.clone()),
            ..Default::default()
        },
        Some(pool_key.clone()),
    );
    let target_url = format!("{}/v1", relay.uri());
    let built = agent
        .build_delegation_runtime_provider(
            "openrouter",
            "openai/gpt-4o",
            Some(&target_url),
            Some(&child_key),
        )
        .expect("explicit delegation key builds provider");

    built
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .expect("chat succeeds");
    let reqs = relay.received_requests().await.expect("requests");
    assert_eq!(reqs.len(), 1);
    let auth = reqs[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("authorization header present");
    assert_eq!(auth, format!("Bearer {child_key}"));
    assert!(!auth.contains(&parent_key));
    assert!(!auth.contains(&pool_key));
}

#[tokio::test]
async fn same_origin_path_override_preserves_credentials_and_pool() {
    let configured = MockServer::start().await;
    mount_chat_ok(&configured, "/alt/v2/chat/completions").await;
    let home = tempfile::tempdir().expect("tempdir");
    let parent_key = dyn_secret("same-origin-cfg");
    let pool_key = dyn_secret("same-origin-pool");

    let agent = make_single_provider_agent(
        home.path(),
        "openai",
        RuntimeProviderConfig {
            base_url: Some(format!("{}/v1", configured.uri())),
            api_key: Some(parent_key),
            ..Default::default()
        },
        Some(pool_key.clone()),
    );
    let same_origin_alt_path = format!("{}/alt/v2", configured.uri());
    let built = agent
        .build_delegation_runtime_provider("openai", "gpt-4o", Some(&same_origin_alt_path), None)
        .expect("same origin path override succeeds");

    built
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .expect("same origin chat succeeds");
    let reqs = configured.received_requests().await.expect("requests");
    assert_eq!(reqs.len(), 1);
    let auth = reqs[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("authorization header present");
    assert_eq!(auth, format!("Bearer {pool_key}"));
}

#[test]
fn same_origin_default_port_inherits_oauth_and_custom_without_baseline_fails_closed() {
    const CUSTOM_ENV: &str = "HERMES_TEST_DELEGATION_ORIGIN_CUSTOM_ENV";
    let _env_lock = super::tests::env_test_lock();
    std::env::remove_var("HERMES_TEST_DELEGATION_ORIGIN_UNSET_ENV");
    std::env::set_var(CUSTOM_ENV, "prior-custom-env");

    let home = tempfile::tempdir().expect("tempdir");
    let anth_oauth = dyn_secret("anth-same-origin");
    let custom_env_secret = dyn_secret("custom-env");
    write_oauth_store_sync(home.path(), "anthropic", &anth_oauth);
    let env_guard = ScopedEnvVars::apply(
        ISOLATED_ANTHROPIC_ENV_VARS,
        &[(CUSTOM_ENV, &custom_env_secret)],
    );

    let agent = make_single_provider_agent(
        home.path(),
        "custom",
        RuntimeProviderConfig {
            api_key_env: Some(CUSTOM_ENV.to_string()),
            ..Default::default()
        },
        None,
    );
    let anth = agent
        .build_delegation_runtime_provider(
            "anthropic",
            "claude-test",
            Some("https://API.ANTHROPIC.COM:443/v1"),
            None,
        )
        .expect("default-port same-origin inherits oauth");
    assert!(anth.credential_from_oauth_store());
    assert_eq!(
        anth.active_credential().as_deref(),
        Some(anth_oauth.as_str())
    );

    let custom_err = agent
        .build_delegation_runtime_provider("custom", "m", Some("https://relay.invalid/v1"), None)
        .err()
        .expect("custom without baseline base_url must withhold api_key_env");
    assert!(!custom_err.to_string().contains(&custom_env_secret));

    drop(env_guard);
    assert!(std::env::var(CUSTOM_ENV).as_deref() == Ok("prior-custom-env"));
    std::env::remove_var(CUSTOM_ENV);
}

#[tokio::test]
async fn orchestrator_rejects_cross_origin_without_leaking_parent_secrets() {
    let home = tempfile::tempdir().expect("tempdir");
    let parent_key = dyn_secret("orch-parent");
    let pool_key = dyn_secret("orch-pool");
    let parent_cfg = AgentConfig {
        max_turns: 4,
        model: "openai:gpt-4o".into(),
        provider: Some("openai".into()),
        delegation_provider: Some("openai".into()),
        delegation_base_url: Some("https://foreign.example.test/v1".into()),
        runtime_providers: HashMap::from([(
            "openai".to_string(),
            RuntimeProviderConfig {
                api_key: Some(parent_key.clone()),
                ..Default::default()
            },
        )]),
        ..AgentConfig::default()
    };
    let orch = make_orchestrator(parent_cfg, home.path(), Some(pool_key.clone()));
    let out = orch
        .execute(SubAgentRequest {
            task: "check".into(),
            child_depth: 1,
            max_depth: 4,
            ..Default::default()
        })
        .await;
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(parsed["status"], "failed");
    let err_msg = parsed["error"].as_str().expect("error string");
    assert!(
        err_msg.contains("Cross-origin delegation_base_url"),
        "{err_msg}"
    );
    assert!(!err_msg.contains(&parent_key));
    assert!(!err_msg.contains(&pool_key));
}

#[tokio::test]
async fn orchestrator_rejects_credential_bearing_delegation_url_without_echo() {
    let home = tempfile::tempdir().expect("tempdir");
    let embedded_pw = dyn_secret("embedded-pw");
    let bad_url = format!("https://user:{embedded_pw}@api.openai.com/v1");
    let bad_cfg = AgentConfig {
        max_turns: 4,
        model: "openai:gpt-4o".into(),
        provider: Some("openai".into()),
        delegation_base_url: Some(bad_url),
        ..AgentConfig::default()
    };
    let bad_orch = make_orchestrator(bad_cfg, home.path(), None);
    let bad_out = bad_orch
        .execute(SubAgentRequest {
            task: "check".into(),
            child_depth: 1,
            max_depth: 4,
            ..Default::default()
        })
        .await;
    let bad_parsed: serde_json::Value = serde_json::from_str(&bad_out).expect("json");
    assert_eq!(bad_parsed["status"], "failed");
    let bad_err = bad_parsed["error"].as_str().expect("error string");
    assert!(
        bad_err.contains(INVALID_DELEGATION_BASE_URL_ERR),
        "{bad_err}"
    );
    assert!(!bad_err.contains(&embedded_pw));
}

#[tokio::test]
async fn bedrock_and_vertex_fail_closed_on_cross_origin_even_with_explicit_key() {
    let agent = make_agent(AgentConfig::default(), None);
    let explicit_key = dyn_secret("explicit");
    let bedrock_err = agent
        .build_delegation_runtime_provider(
            "bedrock",
            "anthropic.claude-3-5-sonnet-20241022-v2:0",
            Some("http://127.0.0.1:18080/v1"),
            Some(&explicit_key),
        )
        .err()
        .expect("bedrock cross-origin must fail closed even on loopback with explicit key");
    assert!(bedrock_err.to_string().contains("ambient-authenticated"));

    let vertex_err = agent
        .build_delegation_runtime_provider(
            "vertex",
            "google/gemini-3-flash-preview",
            Some("https://relay.example.test/v1"),
            Some(&explicit_key),
        )
        .err()
        .expect("vertex must reject delegation_base_url");
    assert!(vertex_err.to_string().contains("vertex"));

    let same_origin_bedrock_cfg = AgentConfig {
        runtime_providers: HashMap::from([(
            "bedrock".to_string(),
            RuntimeProviderConfig {
                base_url: Some("https://bedrock-proxy.example.test/v1".to_string()),
                ..Default::default()
            },
        )]),
        ..AgentConfig::default()
    };
    let bedrock_agent = make_agent(same_origin_bedrock_cfg, None);
    assert!(bedrock_agent
        .build_delegation_runtime_provider(
            "bedrock",
            "anthropic.claude-3-5-sonnet-20241022-v2:0",
            Some("https://bedrock-proxy.example.test:443/v2"),
            None,
        )
        .is_ok());
}
