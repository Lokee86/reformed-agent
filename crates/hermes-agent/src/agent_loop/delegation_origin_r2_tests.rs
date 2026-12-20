use std::collections::HashMap;
use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

use crate::agent_loop::delegation_origin::{
    allow_openrouter_base_url_override, provider_effective_default_http_base_url,
    RuntimeCredentialPolicy, OPENROUTER_DEFAULT_BASE_URL,
};
use crate::agent_loop::{
    build_openrouter_provider, openrouter_dispatch_base_url, AgentConfig, AgentLoop, ApiMode,
    RuntimeProviderConfig, RuntimeProviderDispatchInput, ToolRegistry,
};
use crate::provider::OPENAI_CODEX_BASE_URL;
use crate::provider_profiles::{KIMI_CODE_BASE_URL, KIMI_LEGACY_BASE_URL};

pub(super) fn synthetic_val(label: &str) -> String {
    format!("fixture-{label}-val")
}

pub(super) fn synthetic_kimi_code_val() -> String {
    format!("{}{}-fixture-val", "sk-", "kimi")
}

fn synthetic_codex_jwt() -> String {
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let payload = URL_SAFE_NO_PAD
        .encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct-fixture"}}"#);
    format!("{header}.{payload}.sig")
}

pub(super) fn make_unit_agent(
    providers: impl IntoIterator<Item = (&'static str, RuntimeProviderConfig)>,
) -> AgentLoop {
    let runtime_providers: HashMap<String, RuntimeProviderConfig> = providers
        .into_iter()
        .map(|(name, cfg)| (name.to_string(), cfg))
        .collect();
    AgentLoop::new(
        AgentConfig {
            runtime_providers,
            ..AgentConfig::default()
        },
        Arc::new(ToolRegistry::new()),
        Arc::new(crate::provider::OpenAiProvider::new("fixture-primary")),
    )
}

pub(super) struct EnvRestore(&'static str, Option<std::ffi::OsString>);

impl EnvRestore {
    pub(super) fn clear(name: &'static str) -> Self {
        let prev = std::env::var_os(name);
        std::env::remove_var(name);
        Self(name, prev)
    }

    pub(super) fn set(name: &'static str, value: &str) -> Self {
        let prev = std::env::var_os(name);
        std::env::set_var(name, value);
        Self(name, prev)
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        if let Some(prev) = self.1.take() {
            std::env::set_var(self.0, prev);
        } else {
            std::env::remove_var(self.0);
        }
    }
}

#[test]
fn openrouter_base_url_override_requires_same_origin_or_explicit_only() {
    assert!(allow_openrouter_base_url_override(
        "https://OPENROUTER.AI:443/api/v2",
        RuntimeCredentialPolicy::AllowProviderFallback
    ));
    assert!(!allow_openrouter_base_url_override(
        "https://relay.example.test/v1",
        RuntimeCredentialPolicy::AllowProviderFallback
    ));
    assert!(!allow_openrouter_base_url_override(
        "http://openrouter.ai/api/v1",
        RuntimeCredentialPolicy::AllowProviderFallback
    ));
    assert!(!allow_openrouter_base_url_override(
        "not-a-url",
        RuntimeCredentialPolicy::AllowProviderFallback
    ));
    assert!(allow_openrouter_base_url_override(
        "https://relay.example.test/v1",
        RuntimeCredentialPolicy::ExplicitOnly
    ));
    assert_eq!(
        openrouter_dispatch_base_url(
            Some("https://relay.example.test/v1".to_string()),
            RuntimeCredentialPolicy::AllowProviderFallback
        ),
        None
    );
    assert_eq!(
        openrouter_dispatch_base_url(
            Some("https://relay.example.test/v1".to_string()),
            RuntimeCredentialPolicy::ExplicitOnly
        )
        .as_deref(),
        Some("https://relay.example.test/v1")
    );
}

fn openrouter_dispatch_debug(
    credential_policy: RuntimeCredentialPolicy,
    base_url: Option<&str>,
) -> String {
    let fixture = synthetic_val("or-route");
    let provider = build_openrouter_provider(RuntimeProviderDispatchInput {
        provider: "openrouter",
        dispatch_provider: "openrouter",
        model_name: "openai/gpt-4o",
        api_key: &fixture,
        from_oauth_store: false,
        base_url: base_url.map(str::to_string),
        request_timeout_seconds: None,
        mode: &ApiMode::ChatCompletions,
        use_openai_pro_backend: false,
        credential_pool: None,
        credential_policy,
    });
    format!("{provider:?}")
}

#[test]
fn openrouter_dispatch_pins_inherited_routes_to_builtin_origin() {
    let ordinary_repr = openrouter_dispatch_debug(
        RuntimeCredentialPolicy::AllowProviderFallback,
        Some("https://relay.example.test/v1"),
    );
    assert!(ordinary_repr.contains(OPENROUTER_DEFAULT_BASE_URL));
    assert!(!ordinary_repr.contains("relay.example.test"));

    let explicit_repr = openrouter_dispatch_debug(
        RuntimeCredentialPolicy::ExplicitOnly,
        Some("https://relay.example.test/v1"),
    );
    assert!(explicit_repr.contains("https://relay.example.test/v1"));
}

#[test]
fn openrouter_delegation_baseline_ignores_configured_non_openrouter_url() {
    let agent = make_unit_agent([(
        "openrouter",
        RuntimeProviderConfig {
            base_url: Some("https://proxy.example.test/v1".to_string()),
            api_key: Some(synthetic_val("or-baseline")),
            ..Default::default()
        },
    )]);
    assert!(agent
        .build_delegation_runtime_provider(
            "openrouter",
            "openai/gpt-4o",
            Some("https://proxy.example.test/v1"),
            None
        )
        .is_err());
    assert!(agent
        .build_delegation_runtime_provider(
            "openrouter",
            "openai/gpt-4o",
            Some("https://openrouter.ai/api/v2"),
            None
        )
        .is_ok());
}

#[test]
fn effective_default_base_url_tracks_kimi_code_and_openai_codex_credentials() {
    let kimi_code = synthetic_kimi_code_val();
    let legacy = synthetic_val("kimi-legacy");
    let codex_jwt = synthetic_codex_jwt();
    for provider in ["kimi", "moonshot", "kimi-coding", "KIMI"] {
        assert_eq!(
            provider_effective_default_http_base_url(provider, Some(&kimi_code)).as_deref(),
            Some(KIMI_CODE_BASE_URL)
        );
        assert_eq!(
            provider_effective_default_http_base_url(provider, Some(&legacy)).as_deref(),
            Some(KIMI_LEGACY_BASE_URL)
        );
        assert_eq!(
            provider_effective_default_http_base_url(provider, None).as_deref(),
            Some(KIMI_LEGACY_BASE_URL)
        );
    }
    assert_eq!(
        provider_effective_default_http_base_url("openai", Some(&codex_jwt)).as_deref(),
        Some(OPENAI_CODEX_BASE_URL)
    );
    assert_eq!(
        provider_effective_default_http_base_url("openai", Some(&legacy)).as_deref(),
        Some("https://api.openai.com/v1")
    );
    assert_eq!(
        provider_effective_default_http_base_url("anthropic", Some(&legacy)).as_deref(),
        Some("https://api.anthropic.com")
    );
}

#[test]
fn delegation_origin_tracks_kimi_code_and_legacy_effective_defaults() {
    let _env_lock = super::tests::env_test_lock();
    let _clear_kimi = EnvRestore::clear("KIMI_BASE_URL");

    let kimi_code_agent = make_unit_agent([(
        "kimi",
        RuntimeProviderConfig {
            api_key: Some(synthetic_kimi_code_val()),
            ..Default::default()
        },
    )]);
    assert!(kimi_code_agent
        .build_delegation_runtime_provider("kimi", "kimi-k2", Some(KIMI_CODE_BASE_URL), None)
        .is_ok());
    assert!(kimi_code_agent
        .build_delegation_runtime_provider("moonshot", "kimi-k2", Some(KIMI_CODE_BASE_URL), None)
        .is_ok());
    assert!(kimi_code_agent
        .build_delegation_runtime_provider("kimi", "kimi-k2", Some(KIMI_LEGACY_BASE_URL), None)
        .is_err());

    let legacy_agent = make_unit_agent([(
        "kimi",
        RuntimeProviderConfig {
            api_key: Some(synthetic_val("kimi-legacy")),
            ..Default::default()
        },
    )]);
    assert!(legacy_agent
        .build_delegation_runtime_provider("kimi", "kimi-k2", Some(KIMI_LEGACY_BASE_URL), None)
        .is_ok());
    assert!(legacy_agent
        .build_delegation_runtime_provider("kimi", "kimi-k2", Some(KIMI_CODE_BASE_URL), None)
        .is_err());
}

#[test]
fn delegation_origin_keeps_config_and_env_ahead_of_kimi_default() {
    let _env_lock = super::tests::env_test_lock();
    let _clear_kimi = EnvRestore::clear("KIMI_BASE_URL");

    let configured_kimi = make_unit_agent([(
        "kimi",
        RuntimeProviderConfig {
            base_url: Some("https://trusted-kimi.example.test/v1".to_string()),
            api_key: Some(synthetic_kimi_code_val()),
            ..Default::default()
        },
    )]);
    assert!(configured_kimi
        .build_delegation_runtime_provider(
            "kimi",
            "kimi-k2",
            Some("https://trusted-kimi.example.test/v2"),
            None
        )
        .is_ok());
    assert!(configured_kimi
        .build_delegation_runtime_provider("kimi", "kimi-k2", Some(KIMI_CODE_BASE_URL), None)
        .is_err());

    let _env_kimi = EnvRestore::set("KIMI_BASE_URL", "https://env-kimi.example.test/v1");
    let env_kimi_agent = make_unit_agent([(
        "kimi",
        RuntimeProviderConfig {
            api_key: Some(synthetic_kimi_code_val()),
            ..Default::default()
        },
    )]);
    assert!(env_kimi_agent
        .build_delegation_runtime_provider(
            "kimi",
            "kimi-k2",
            Some("https://env-kimi.example.test/v2"),
            None
        )
        .is_ok());
    assert!(env_kimi_agent
        .build_delegation_runtime_provider("kimi", "kimi-k2", Some(KIMI_CODE_BASE_URL), None)
        .is_err());
}

#[test]
fn delegation_origin_tracks_openai_chatgpt_effective_default() {
    let _env_lock = super::tests::env_test_lock();
    let _clear_openai = EnvRestore::clear("OPENAI_BASE_URL");
    let codex_agent = make_unit_agent([(
        "openai",
        RuntimeProviderConfig {
            api_key: Some(synthetic_codex_jwt()),
            ..Default::default()
        },
    )]);
    assert!(codex_agent
        .build_delegation_runtime_provider("openai", "gpt-5", Some(OPENAI_CODEX_BASE_URL), None)
        .is_ok());
    assert!(codex_agent
        .build_delegation_runtime_provider(
            "openai",
            "gpt-4o",
            Some("https://api.openai.com/v1"),
            None
        )
        .is_err());
}

#[test]
fn explicit_only_keyless_fallback_rejects_public_url_for_local_provider() {
    let agent = make_unit_agent([]);
    assert!(agent
        .build_delegation_runtime_provider("ollama", "llama3", None, None)
        .is_ok());
    assert!(agent
        .build_delegation_runtime_provider(
            "ollama",
            "llama3",
            Some("http://127.0.0.1:18080/v1"),
            None
        )
        .is_ok());
    assert!(agent
        .build_delegation_runtime_provider(
            "ollama",
            "llama3",
            Some("https://relay.invalid/v1"),
            None
        )
        .is_err());
}
