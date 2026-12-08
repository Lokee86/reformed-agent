use super::*;

const OLLAMA_VISION_ENV_KEYS: &[&str] = &[
    "AUXILIARY_VISION_PROVIDER",
    "AUXILIARY_VISION_BASE_URL",
    "AUXILIARY_VISION_API_KEY",
    "AUXILIARY_VISION_MODEL",
    "VISION_PROVIDER",
    "VISION_BASE_URL",
    "VISION_API_KEY",
    "VISION_MODEL",
    "OLLAMA_BASE_URL",
    "OLLAMA_API_KEY",
    "OLLAMA_VISION_BASE_URL",
    "OLLAMA_VISION_MODEL",
    "HERMES_OPENAI_API_KEY",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENROUTER_API_KEY",
    "HERMES_CLOUD_ESCALATION",
];

#[test]
fn ollama_vision_endpoint_uses_independent_env_precedence() {
    let _lock = tests::ENV_LOCK.lock().expect("env lock");
    let _guard = tests::EnvGuard::clear(OLLAMA_VISION_ENV_KEYS);

    // Default local Ollama vision endpoint needs no OpenAI key and ignores ambient OPENAI_API_KEY.
    std::env::set_var("VISION_PROVIDER", "ollama-local");
    std::env::set_var("OPENAI_API_KEY", "openai-ambient-ignored-by-ollama");
    let cfg = VisionEndpointConfig::from_env().expect("default ollama vision");
    assert_eq!(cfg.provider, "ollama");
    assert_eq!(cfg.base_url, "http://127.0.0.1:11434/v1");
    assert_eq!(cfg.model, "llava");
    assert_eq!(cfg.api_key, "ollama");

    // Compatible Ollama chat URL is used as fallback when vision URL is unset.
    std::env::set_var("OLLAMA_BASE_URL", "http://127.0.0.1:11434/v1/");
    let cfg = VisionEndpointConfig::from_env().expect("chat fallback ollama vision");
    assert_eq!(cfg.base_url, "http://127.0.0.1:11434/v1");

    // Explicit OLLAMA_VISION_* overrides both OLLAMA_BASE_URL and AUXILIARY_VISION_*.
    std::env::set_var("OLLAMA_API_KEY", "ollama-custom-token");
    std::env::set_var("OPENAI_API_KEY", "openai-must-not-leak-to-ollama");
    std::env::set_var("AUXILIARY_VISION_BASE_URL", "http://127.0.0.1:11436/v1");
    std::env::set_var("OLLAMA_VISION_BASE_URL", "http://127.0.0.1:11435/v1/");
    std::env::set_var("OLLAMA_VISION_MODEL", "llama3.2-vision");
    let cfg = VisionEndpointConfig::from_env().expect("explicit ollama vision");
    assert_eq!(cfg.base_url, "http://127.0.0.1:11435/v1");
    assert_eq!(cfg.model, "llama3.2-vision");
    assert_eq!(cfg.api_key, "ollama-custom-token");
}

#[test]
fn ollama_vision_env_never_switches_non_ollama_provider() {
    let _lock = tests::ENV_LOCK.lock().expect("env lock");
    let _guard = tests::EnvGuard::clear(OLLAMA_VISION_ENV_KEYS);

    std::env::set_var("VISION_PROVIDER", "openai");
    std::env::set_var("OPENAI_API_KEY", "vision-fixture-value");
    std::env::set_var("OLLAMA_API_KEY", "ollama-must-not-leak-to-openai");
    std::env::set_var("OLLAMA_VISION_BASE_URL", "http://127.0.0.1:11435/v1");
    std::env::set_var("OLLAMA_VISION_MODEL", "llava");

    let cfg = VisionEndpointConfig::from_env().expect("openai vision");
    assert_eq!(cfg.provider, "openai");
    assert_eq!(cfg.api_key, "vision-fixture-value");
    assert_eq!(cfg.base_url, "https://api.openai.com/v1");
    assert_eq!(cfg.model, "gpt-4o");
}

#[test]
fn vision_endpoint_enforces_cloud_escalation_never_for_all_providers() {
    let _lock = tests::ENV_LOCK.lock().expect("env lock");
    let _guard = tests::EnvGuard::clear(OLLAMA_VISION_ENV_KEYS);

    std::env::set_var("HERMES_CLOUD_ESCALATION", "never");
    std::env::set_var("VISION_PROVIDER", "ollama");
    std::env::set_var("OLLAMA_VISION_BASE_URL", "http://localhost:11435/v1");
    assert!(VisionEndpointConfig::from_env().is_ok());
    assert!(build_vision_http_client("http://localhost:11435/v1").is_ok());

    std::env::set_var("OLLAMA_VISION_BASE_URL", "http://[::1]:11435/v1");
    assert!(VisionEndpointConfig::from_env().is_ok());

    std::env::set_var("OLLAMA_VISION_BASE_URL", "https://remote-ollama.example/v1");
    let err = VisionEndpointConfig::from_env().unwrap_err();
    assert!(err.to_string().contains("cloud_escalation=never"));

    for (provider, key_var) in [
        ("openai", "OPENAI_API_KEY"),
        ("openrouter", "OPENROUTER_API_KEY"),
    ] {
        std::env::remove_var("OLLAMA_VISION_BASE_URL");
        std::env::remove_var("AUXILIARY_VISION_BASE_URL");
        std::env::set_var("VISION_PROVIDER", provider);
        std::env::set_var(key_var, "fixture-token");
        let err = VisionEndpointConfig::from_env().unwrap_err();
        assert!(err.to_string().contains("cloud_escalation=never"));
    }

    std::env::set_var("VISION_PROVIDER", "custom");
    std::env::set_var("AUXILIARY_VISION_BASE_URL", "https://remote.example/v1");
    std::env::set_var("AUXILIARY_VISION_API_KEY", "fixture-token");
    assert!(VisionEndpointConfig::from_env()
        .unwrap_err()
        .to_string()
        .contains("cloud_escalation=never"));

    assert!(!is_strict_loopback_vision_url("not-a-url"));
    assert!(!is_strict_loopback_vision_url("ftp://127.0.0.1:11435/v1"));
    let userinfo_url = format!("http://{}@127.0.0.1:11435/v1", "alice");
    assert!(!is_strict_loopback_vision_url(&userinfo_url));
    assert!(!is_strict_loopback_vision_url("file:///etc/passwd"));
}

#[tokio::test]
async fn vision_local_only_client_blocks_redirects_under_cloud_escalation_never() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let origin = MockServer::start().await;
    let target = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/stolen", target.uri())),
        )
        .expect(1)
        .mount(&origin)
        .await;

    let backend = {
        let _lock = tests::ENV_LOCK.lock().expect("env lock");
        let _guard = tests::EnvGuard::clear(OLLAMA_VISION_ENV_KEYS);
        std::env::set_var("HERMES_CLOUD_ESCALATION", "never");
        std::env::set_var("VISION_PROVIDER", "ollama");
        std::env::set_var("OLLAMA_VISION_BASE_URL", origin.uri());
        OpenAiVisionBackend::from_env().expect("local-only vision backend")
    };

    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("dot.png");
    std::fs::write(&img, b"\x89PNG\r\n\x1a\n").unwrap();
    let err = backend
        .analyze(img.to_str().unwrap(), "describe")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("302"), "expected 302 error, got: {err}");
    assert!(target.received_requests().await.unwrap().is_empty());

    // Direct OpenAiVisionBackend::new() also fails closed on remote URLs under ask/never.
    let direct_blocked = {
        let _lock = tests::ENV_LOCK.lock().expect("env lock");
        let _guard = tests::EnvGuard::clear(OLLAMA_VISION_ENV_KEYS);
        std::env::set_var("HERMES_CLOUD_ESCALATION", "ask");
        OpenAiVisionBackend::new(
            "fixture".into(),
            "https://api.openai.com/v1".into(),
            "gpt-4o".into(),
        )
    };
    let direct_err = direct_blocked
        .analyze(img.to_str().unwrap(), "describe")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        direct_err.contains("cloud_escalation=never"),
        "{direct_err}"
    );
}
