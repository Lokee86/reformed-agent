//! Initial onboarding detection from `config.yaml` and environment policy.

use std::path::Path;

use super::security::canonicalize_endpoint_url;
use super::{OnboardingFlow, DEFAULT_OLLAMA_BASE_URL};

const LOCAL_PROVIDER_IDS: &[&str] = &[
    "ollama",
    "lmstudio",
    "vllm",
    "llama_cpp",
    "llamacpp",
    "sglang",
    "mlx",
    "mlx_lm",
];

const REMOTE_PROVIDER_IDS: &[&str] = &[
    "openai",
    "anthropic",
    "openrouter",
    "google",
    "gemini",
    "deepseek",
    "xai",
    "mistral",
    "groq",
    "together",
    "fireworks",
    "bedrock",
    "vertex",
    "nous",
    "qwen",
    "kimi",
    "minimax",
    "copilot",
];

/// Detects initial onboarding state by parsing `home` configuration via `hermes_config`
/// and checking both `[safety].cloud_escalation` and `HERMES_CLOUD_ESCALATION`
/// (fail-closed on unreadable/unparseable config, non-UTF-8, or non-`allow` values).
pub fn detect_initial_onboarding(home: &Path) -> OnboardingFlow {
    let config_path = home.join("config.yaml");
    let config_cloud_blocked = match std::fs::read_to_string(&config_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
        Ok(contents) => match serde_yaml::from_str::<serde_yaml::Value>(&contents) {
            Ok(raw) if !raw.is_mapping() => true,
            Ok(raw) => match raw.get("safety") {
                None => false,
                Some(s) if !s.is_mapping() => true,
                Some(s) => s.get("cloud_escalation").is_some_and(|v| {
                    v.as_str()
                        .map(|s| !s.trim().eq_ignore_ascii_case("allow"))
                        .unwrap_or(true)
                }),
            },
            Err(_) => true,
        },
    };
    let env_cloud_blocked =
        env_blocks_cloud_escalation(std::env::var_os("HERMES_CLOUD_ESCALATION").as_deref());
    let cloud_blocked = config_cloud_blocked || env_cloud_blocked;
    let parsed_cfg = config_path
        .is_file()
        .then(|| hermes_config::loader::load_from_yaml(&config_path).ok())
        .flatten();
    let configured_ollama_url = parsed_cfg
        .as_ref()
        .and_then(|cfg| {
            cfg.llm_providers.iter().find_map(|(name, entry)| {
                name.trim()
                    .eq_ignore_ascii_case("ollama")
                    .then_some(entry.base_url.as_deref())
                    .flatten()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .map(str::to_string)
            })
        })
        .unwrap_or_else(|| DEFAULT_OLLAMA_BASE_URL.to_string());
    let has_configured_provider = parsed_cfg.is_some_and(|cfg| {
        cfg.llm_providers.iter().any(|(name, entry)| {
            let id = name.trim().to_ascii_lowercase();
            if LOCAL_PROVIDER_IDS.contains(&id.as_str()) {
                entry
                    .base_url
                    .as_deref()
                    .is_some_and(|u| canonicalize_endpoint_url(u, cloud_blocked).is_some())
            } else if REMOTE_PROVIDER_IDS.contains(&id.as_str()) {
                !cloud_blocked
                    && (entry
                        .api_key
                        .as_deref()
                        .is_some_and(|k| !k.trim().is_empty())
                        || entry
                            .api_key_env
                            .as_deref()
                            .is_some_and(|e| !e.trim().is_empty()))
            } else {
                false
            }
        })
    });
    OnboardingFlow::open_if_needed(has_configured_provider, cloud_blocked)
        .with_configured_ollama_url(configured_ollama_url)
}

fn env_blocks_cloud_escalation(raw: Option<&std::ffi::OsStr>) -> bool {
    raw.is_some_and(|v| {
        v.to_str()
            .is_none_or(|s| !s.trim().eq_ignore_ascii_case("allow"))
    })
}

#[cfg(test)]
mod tests {
    use super::env_blocks_cloud_escalation;
    use std::ffi::OsStr;

    #[test]
    fn env_cloud_escalation_policy_parses_allow_vs_block() {
        assert!(!env_blocks_cloud_escalation(None));
        assert!(!env_blocks_cloud_escalation(Some(OsStr::new("allow"))));
        assert!(env_blocks_cloud_escalation(Some(OsStr::new("never"))));
    }
}
