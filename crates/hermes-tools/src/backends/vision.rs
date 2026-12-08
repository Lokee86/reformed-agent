//! Real vision backend: call OpenAI-compatible multimodal API.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;

use async_trait::async_trait;
use base64::Engine;
use reqwest::Client;
use serde_json::{json, Value};

use crate::tools::vision::VisionBackend;
use hermes_core::ToolError;

/// Vision backend that calls an OpenAI-compatible vision endpoint.
pub struct OpenAiVisionBackend {
    client: Result<Client, String>,
    api_key: String,
    base_url: String,
    model: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VisionEndpointConfig {
    provider: String,
    api_key: String,
    base_url: String,
    model: String,
}

fn build_vision_http_client(base_url: &str) -> Result<Client, ToolError> {
    if !cloud_escalation_is_never() {
        return Ok(Client::new());
    }
    if !is_strict_loopback_vision_url(base_url) {
        return Err(ToolError::ExecutionFailed(
            "Vision endpoint blocked by cloud_escalation=never: non-loopback base_url is not allowed"
                .into(),
        ));
    }
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    let parsed =
        reqwest::Url::parse(base_url.trim()).expect("strict loopback vision URL already validated");
    if parsed
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("localhost"))
    {
        let port = parsed.port_or_known_default().unwrap_or(11434);
        builder = builder.resolve(
            "localhost",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        );
    }
    builder
        .build()
        .map_err(|e| ToolError::ExecutionFailed(format!("Vision client setup failed: {e}")))
}

impl OpenAiVisionBackend {
    pub fn new(api_key: String, base_url: String, model: String) -> Self {
        let client = build_vision_http_client(&base_url).map_err(|e| e.to_string());
        Self::with_client(client, api_key, base_url, model)
    }

    fn with_client(
        client: Result<Client, String>,
        api_key: String,
        base_url: String,
        model: String,
    ) -> Self {
        Self {
            client,
            api_key,
            base_url,
            model,
        }
    }

    pub fn from_env() -> Result<Self, ToolError> {
        let cfg = VisionEndpointConfig::from_env()?;
        let client = build_vision_http_client(&cfg.base_url)?;
        Ok(Self::with_client(
            Ok(client),
            cfg.api_key,
            cfg.base_url,
            cfg.model,
        ))
    }

    async fn encode_image_if_local(&self, image_url: &str) -> Result<Value, ToolError> {
        if image_url.starts_with("http://") || image_url.starts_with("https://") {
            if !validate_image_url_for_vision(image_url) {
                return Err(ToolError::InvalidParams(format!(
                    "Image URL is blocked by vision URL safety policy: {image_url}"
                )));
            }
            Ok(json!({"type": "image_url", "image_url": {"url": image_url}}))
        } else {
            // Local file - read and base64 encode
            let data = tokio::fs::read(image_url).await.map_err(|e| {
                ToolError::ExecutionFailed(format!("Failed to read image '{}': {}", image_url, e))
            })?;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
            let mime = determine_image_mime_type(Path::new(image_url));
            Ok(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{};base64,{}", mime, encoded)}
            }))
        }
    }
}

impl VisionEndpointConfig {
    fn from_env() -> Result<Self, ToolError> {
        let explicit_base_url = env_nonempty(&["AUXILIARY_VISION_BASE_URL", "VISION_BASE_URL"]);
        let provider = env_nonempty(&["AUXILIARY_VISION_PROVIDER", "VISION_PROVIDER"])
            .unwrap_or_else(|| {
                if explicit_base_url.is_some() {
                    "custom".to_string()
                } else {
                    "openai".to_string()
                }
            });
        let provider = canonical_vision_provider(&provider);
        let base_url = if provider == "ollama" {
            env_nonempty(&["OLLAMA_VISION_BASE_URL"])
                .or(explicit_base_url)
                .or_else(|| env_nonempty(&["OLLAMA_BASE_URL"]))
                .or_else(|| default_vision_base_url(&provider).map(str::to_string))
        } else {
            explicit_base_url
                .or_else(|| {
                    if provider == "openai" {
                        env_nonempty(&["OPENAI_BASE_URL"])
                    } else {
                        None
                    }
                })
                .or_else(|| default_vision_base_url(&provider).map(str::to_string))
        }
        .ok_or_else(|| {
            ToolError::ExecutionFailed(format!(
                "Unsupported vision provider `{provider}`; set AUXILIARY_VISION_BASE_URL for OpenAI-compatible custom endpoints"
            ))
        })?;
        if cloud_escalation_is_never() && !is_strict_loopback_vision_url(&base_url) {
            return Err(ToolError::ExecutionFailed(format!(
                "Vision endpoint for provider `{provider}` blocked by cloud_escalation=never: non-loopback base_url is not allowed"
            )));
        }
        let api_key = env_nonempty(&["AUXILIARY_VISION_API_KEY", "VISION_API_KEY"])
            .or_else(|| provider_vision_api_key(&provider))
            .ok_or_else(|| {
                ToolError::ExecutionFailed(format!(
                    "No API key configured for vision provider `{provider}`; set AUXILIARY_VISION_API_KEY or the provider-specific key"
                ))
            })?;
        let model = if provider == "ollama" {
            env_nonempty(&["OLLAMA_VISION_MODEL"])
                .or_else(|| env_nonempty(&["AUXILIARY_VISION_MODEL", "VISION_MODEL"]))
                .or_else(|| default_vision_model(&provider).map(str::to_string))
        } else {
            env_nonempty(&["AUXILIARY_VISION_MODEL", "VISION_MODEL"])
                .or_else(|| default_vision_model(&provider).map(str::to_string))
        }
        .ok_or_else(|| {
            ToolError::ExecutionFailed(format!(
                "No vision model configured for provider `{provider}`; set AUXILIARY_VISION_MODEL"
            ))
        })?;
        Ok(Self {
            provider,
            api_key,
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
        })
    }
}

fn env_nonempty(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

fn canonical_vision_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "openrouter" | "open-router" => "openrouter".to_string(),
        "nous" | "nousresearch" | "nous-research" => "nous".to_string(),
        "google" | "google-ai-studio" | "google-gemini" => "gemini".to_string(),
        "custom" | "openai-compatible" | "openai-compatible-endpoint" => "custom".to_string(),
        "x-ai" | "grok" => "xai".to_string(),
        "z-ai" | "glm" => "zai".to_string(),
        "ollama" | "ollama-local" => "ollama".to_string(),
        other => other.to_string(),
    }
}

fn cloud_escalation_is_never() -> bool {
    env_nonempty(&["HERMES_CLOUD_ESCALATION"]).is_some_and(|raw| {
        matches!(
            raw.to_ascii_lowercase().as_str(),
            "never" | "ask" | "off" | "disabled" | "false" | "0"
        )
    })
}

fn is_strict_loopback_vision_url(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return false;
    }
    parsed.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

fn default_vision_base_url(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("https://api.openai.com/v1"),
        "openrouter" => Some("https://openrouter.ai/api/v1"),
        "nous" => Some("https://inference-api.nousresearch.com/v1"),
        "gemini" => Some("https://generativelanguage.googleapis.com/v1beta/openai"),
        "xai" => Some("https://api.x.ai/v1"),
        "zai" => Some("https://api.z.ai/api/paas/v4"),
        "gmi" => Some("https://api.gmi-serving.com/v1"),
        "huggingface" => Some("https://router.huggingface.co/v1"),
        "ollama" => Some("http://127.0.0.1:11434/v1"),
        "custom" => None,
        _ => None,
    }
}

fn default_vision_model(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" | "custom" => Some("gpt-4o"),
        "openrouter" => Some("openai/gpt-4o"),
        "nous" => Some("openai/gpt-4o"),
        "gemini" => Some("gemini-2.5-flash"),
        "xai" => Some("grok-2-vision-1212"),
        "zai" => Some("glm-4.5v"),
        "gmi" => Some("google/gemini-2.5-flash"),
        "ollama" => Some("llava"),
        "huggingface" => None,
        _ => None,
    }
}

fn provider_vision_api_key(provider: &str) -> Option<String> {
    if provider == "ollama" {
        return env_nonempty(&["OLLAMA_API_KEY"]).or_else(|| Some("ollama".to_string()));
    }
    let keys: &[&str] = match provider {
        "openai" | "custom" => &["HERMES_OPENAI_API_KEY", "OPENAI_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "nous" => &["NOUS_API_KEY", "HERMES_MOA_API_KEY"],
        "gemini" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "xai" => &["XAI_API_KEY"],
        "zai" => &["GLM_API_KEY", "ZAI_API_KEY", "Z_AI_API_KEY"],
        "gmi" => &["GMI_API_KEY"],
        "huggingface" => &["HF_TOKEN", "HUGGINGFACE_API_KEY"],
        _ => &[],
    };
    env_nonempty(keys)
}

pub(crate) fn determine_image_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|v| v.to_str())
        .map(|v| v.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        _ => "image/jpeg",
    }
}

fn is_blocked_image_host(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host == "metadata.google.internal"
        || host == "metadata.goog"
        || host == "metadata.internal"
    {
        return true;
    }
    host.parse::<IpAddr>()
        .is_ok_and(|ip| crate::tools::url_safety::is_blocked_ip(&ip))
}

pub(crate) fn validate_image_url_for_vision(image_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(image_url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    !is_blocked_image_host(host)
}

pub(crate) fn vision_response_content(data: &Value) -> String {
    data["choices"][0]["message"]["content"]
        .as_str()
        .map(str::trim)
        .filter(|content| !content.is_empty())
        .unwrap_or("No analysis available")
        .to_string()
}

#[async_trait]
impl VisionBackend for OpenAiVisionBackend {
    async fn analyze(&self, image_url: &str, question: &str) -> Result<String, ToolError> {
        let client = self
            .client
            .as_ref()
            .map_err(|msg| ToolError::ExecutionFailed(msg.clone()))?;
        let image_content = self.encode_image_if_local(image_url).await?;

        let body = json!({
            "model": self.model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": question},
                    image_content,
                ]
            }],
            "max_tokens": 1024,
        });

        let resp = client
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "Vision API request failed: {}",
                    e.without_url()
                ))
            })?;

        let status = resp.status();
        if !status.is_success() {
            // A provider may echo credentials or the input in its error body.
            return Err(ToolError::ExecutionFailed(format!(
                "Vision API error ({status})"
            )));
        }

        let text = resp.text().await.map_err(|e| {
            ToolError::ExecutionFailed(format!(
                "Failed to read vision response: {}",
                e.without_url()
            ))
        })?;

        let data: Value = serde_json::from_str(&text).map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to parse vision response: {}", e))
        })?;

        Ok(vision_response_content(&data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn vision_sends_a_local_image_as_a_data_url_and_decodes_the_response() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let fixture = tempfile::tempdir().unwrap();
        let image = fixture.path().join("pixel.gif");
        let encoded = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==";
        let pixels = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        std::fs::write(&image, pixels).unwrap();

        let api = MockServer::start().await;
        let image_url = format!("data:image/gif;base64,{encoded}");
        for (question, response) in [
            (
                "Describe the pixel",
                ResponseTemplate::new(200)
                    .set_body_json(json!({"choices": [{"message": {"content": "One pixel."}}]})),
            ),
            (
                "Read the pixel",
                ResponseTemplate::new(200).set_body_string("invalid response"),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .and(header("Authorization", "Bearer fixture"))
                .and(body_json(json!({
                    "model": "fixture-model",
                    "messages": [{
                        "role": "user",
                        "content": [
                            {"type": "text", "text": question},
                            {"type": "image_url", "image_url": {"url": image_url}},
                        ],
                    }],
                    "max_tokens": 1024,
                })))
                .respond_with(response)
                .expect(1)
                .mount(&api)
                .await;
        }
        let backend = OpenAiVisionBackend {
            client: Ok(Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(3))
                .build()
                .unwrap()),
            api_key: "fixture".into(),
            base_url: api.uri(),
            model: "fixture-model".into(),
        };
        let image_path = image.to_str().expect("UTF-8 fixture path");
        assert_eq!(
            backend
                .analyze(image_path, "Describe the pixel")
                .await
                .unwrap(),
            "One pixel."
        );
        assert!(matches!(
            backend.analyze(image_path, "Read the pixel").await,
            Err(ToolError::ExecutionFailed(message))
                if message.starts_with("Failed to parse vision response:")
        ));
        let missing = fixture.path().join("missing.gif");
        assert!(matches!(
            backend.analyze(missing.to_str().unwrap(), "Describe the pixel").await,
            Err(ToolError::ExecutionFailed(message))
                if message.starts_with("Failed to read image") && message.contains("missing.gif")
        ));
    }

    #[tokio::test]
    async fn vision_api_error_does_not_echo_provider_body() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let api = MockServer::start().await;
        let key = "croft-manor-vision-fixture";
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": {"message": format!("Incorrect API key provided: {key}")}
            })))
            .mount(&api)
            .await;
        let backend = OpenAiVisionBackend::new(key.into(), api.uri(), "fixture-model".into());

        let error = backend
            .analyze("https://example.com/fixture.png", "Describe this image")
            .await
            .expect_err("provider rejects key")
            .to_string();

        assert!(error.contains("401"), "{error}");
        assert!(!error.contains(key), "{error}");
    }

    pub(super) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(super) struct EnvGuard {
        previous: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        pub(super) fn clear(keys: &[&'static str]) -> Self {
            let previous = keys
                .iter()
                .map(|key| (*key, std::env::var(key).ok()))
                .collect::<Vec<_>>();
            for key in keys {
                std::env::remove_var(key);
            }
            Self { previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.previous.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn image_mime_type_matches_upstream_defaults() {
        assert_eq!(
            determine_image_mime_type(Path::new("photo.jpg")),
            "image/jpeg"
        );
        assert_eq!(
            determine_image_mime_type(Path::new("photo.jpeg")),
            "image/jpeg"
        );
        assert_eq!(
            determine_image_mime_type(Path::new("image.png")),
            "image/png"
        );
        assert_eq!(
            determine_image_mime_type(Path::new("anim.gif")),
            "image/gif"
        );
        assert_eq!(
            determine_image_mime_type(Path::new("modern.webp")),
            "image/webp"
        );
        assert_eq!(
            determine_image_mime_type(Path::new("unknown.bin")),
            "image/jpeg"
        );
    }

    #[test]
    fn image_url_validation_blocks_unsafe_schemes_and_hosts() {
        assert!(validate_image_url_for_vision(
            "https://example.com/image.jpg"
        ));
        assert!(validate_image_url_for_vision("http://cdn.example.org/pic"));
        assert!(!validate_image_url_for_vision(
            "ftp://example.com/image.jpg"
        ));
        assert!(!validate_image_url_for_vision("file:///etc/passwd"));
        assert!(!validate_image_url_for_vision(
            "http://localhost:8080/image.png"
        ));
        assert!(!validate_image_url_for_vision("http://127.0.0.1/admin"));
        assert!(!validate_image_url_for_vision(
            "http://169.254.169.254/latest"
        ));
        assert!(!validate_image_url_for_vision("http://[::1]/"));
    }

    #[test]
    fn image_url_validation_judges_ipv6_forms_by_the_ipv4_address_they_carry() {
        for url in [
            "http://[64:ff9b::7f00:1]/",
            "http://[64:ff9b::a9fe:a9fe]/latest",
            "http://[2002:c0a8:101::1]/",
            "http://[::a00:1]/",
        ] {
            assert!(
                !validate_image_url_for_vision(url),
                "{url} should be refused"
            );
        }
        assert!(validate_image_url_for_vision("http://[64:ff9b::808:808]/"));
    }

    #[test]
    fn vision_response_content_handles_null_and_empty_analysis() {
        assert_eq!(
            vision_response_content(&serde_json::json!({
                "choices": [{"message": {"content": null}}]
            })),
            "No analysis available"
        );
        assert_eq!(
            vision_response_content(&serde_json::json!({
                "choices": [{"message": {"content": "   "}}]
            })),
            "No analysis available"
        );
        assert_eq!(
            vision_response_content(&serde_json::json!({
                "choices": [{"message": {"content": "  The page shows a login form.  "}}]
            })),
            "The page shows a login form."
        );
    }

    #[test]
    fn vision_endpoint_defaults_to_legacy_openai_env() {
        let _lock = ENV_LOCK.lock().expect("env lock");
        let keys = [
            "AUXILIARY_VISION_PROVIDER",
            "AUXILIARY_VISION_BASE_URL",
            "AUXILIARY_VISION_API_KEY",
            "AUXILIARY_VISION_MODEL",
            "VISION_PROVIDER",
            "VISION_BASE_URL",
            "VISION_API_KEY",
            "VISION_MODEL",
            "HERMES_OPENAI_API_KEY",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "HERMES_CLOUD_ESCALATION",
        ];
        let _guard = EnvGuard::clear(&keys);
        std::env::set_var("HERMES_OPENAI_API_KEY", "sk-openai");
        std::env::set_var("OPENAI_BASE_URL", "https://openai.example/v1/");

        let cfg = VisionEndpointConfig::from_env().expect("vision config");

        assert_eq!(cfg.provider, "openai");
        assert_eq!(cfg.api_key, "sk-openai");
        assert_eq!(cfg.base_url, "https://openai.example/v1");
        assert_eq!(cfg.model, "gpt-4o");
    }

    #[test]
    fn vision_endpoint_accepts_any_openai_compatible_provider_model() {
        let _lock = ENV_LOCK.lock().expect("env lock");
        let keys = [
            "AUXILIARY_VISION_PROVIDER",
            "AUXILIARY_VISION_BASE_URL",
            "AUXILIARY_VISION_API_KEY",
            "AUXILIARY_VISION_MODEL",
            "OPENROUTER_API_KEY",
            "HERMES_CLOUD_ESCALATION",
        ];
        let _guard = EnvGuard::clear(&keys);
        std::env::set_var("AUXILIARY_VISION_PROVIDER", "openrouter");
        std::env::set_var("AUXILIARY_VISION_MODEL", "anthropic/claude-opus-4.8");
        std::env::set_var("OPENROUTER_API_KEY", "sk-or");

        let cfg = VisionEndpointConfig::from_env().expect("vision config");

        assert_eq!(cfg.provider, "openrouter");
        assert_eq!(cfg.api_key, "sk-or");
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.model, "anthropic/claude-opus-4.8");
    }

    #[test]
    fn vision_endpoint_base_url_promotes_custom_provider() {
        let _lock = ENV_LOCK.lock().expect("env lock");
        let keys = [
            "AUXILIARY_VISION_PROVIDER",
            "AUXILIARY_VISION_BASE_URL",
            "AUXILIARY_VISION_API_KEY",
            "AUXILIARY_VISION_MODEL",
            "HERMES_OPENAI_API_KEY",
            "OPENAI_API_KEY",
            "HERMES_CLOUD_ESCALATION",
        ];
        let _guard = EnvGuard::clear(&keys);
        std::env::set_var("AUXILIARY_VISION_BASE_URL", "https://vision.local/v1/");
        std::env::set_var("AUXILIARY_VISION_API_KEY", "sk-custom");
        std::env::set_var("AUXILIARY_VISION_MODEL", "local-vision-model");

        let cfg = VisionEndpointConfig::from_env().expect("vision config");

        assert_eq!(cfg.provider, "custom");
        assert_eq!(cfg.api_key, "sk-custom");
        assert_eq!(cfg.base_url, "https://vision.local/v1");
        assert_eq!(cfg.model, "local-vision-model");
    }

    const ISOLATED_DEFAULTS: &str = "HERMES_TEST_VISION_ISOLATED_DEFAULTS";

    #[test]
    fn vision_uses_provider_defaults_in_an_isolated_environment() {
        crate::teams_pipeline::run_exact_test_in_child(
            concat!(module_path!(), "::isolated_vision_provider_defaults"),
            |command| {
                command
                    .env_clear()
                    .env(ISOLATED_DEFAULTS, "1")
                    .envs(
                        ["LLVM_PROFILE_FILE", "SystemRoot", "WINDIR"]
                            .into_iter()
                            .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
                    )
                    .arg("--ignored");
            },
        );
    }

    #[test]
    #[ignore = "run with a clean environment by the parent test"]
    fn isolated_vision_provider_defaults() {
        assert_eq!(std::env::var(ISOLATED_DEFAULTS).as_deref(), Ok("1"));
        let providers = [
            (
                " Open_Router ",
                "OPENROUTER_API_KEY",
                "https://openrouter.ai/api/v1",
                "openai/gpt-4o",
            ),
            (
                "NousResearch",
                "HERMES_MOA_API_KEY",
                "https://inference-api.nousresearch.com/v1",
                "openai/gpt-4o",
            ),
            (
                "google_ai_studio",
                "GOOGLE_API_KEY",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "gemini-2.5-flash",
            ),
            (
                "grok",
                "XAI_API_KEY",
                "https://api.x.ai/v1",
                "grok-2-vision-1212",
            ),
            (
                "z_ai",
                "Z_AI_API_KEY",
                "https://api.z.ai/api/paas/v4",
                "glm-4.5v",
            ),
            (
                "gmi",
                "GMI_API_KEY",
                "https://api.gmi-serving.com/v1",
                "google/gemini-2.5-flash",
            ),
        ];
        for (provider, key, base_url, model) in providers {
            std::env::set_var("AUXILIARY_VISION_PROVIDER", provider);
            std::env::set_var(key, "vision-fixture-value");
            let backend = OpenAiVisionBackend::from_env().expect(provider);
            assert_eq!(backend.base_url, base_url, "{provider}");
            assert_eq!(backend.model, model, "{provider}");
            assert!(
                backend.api_key == "vision-fixture-value",
                "{provider} credential mismatch"
            );
            std::env::remove_var(key);
        }

        std::env::set_var("AUXILIARY_VISION_PROVIDER", "fixture-unknown");
        assert!(matches!(
            OpenAiVisionBackend::from_env(),
            Err(ToolError::ExecutionFailed(message)) if message.contains("Unsupported vision provider `fixture-unknown`")
        ));
        std::env::set_var("AUXILIARY_VISION_PROVIDER", "gemini");
        assert!(matches!(
            OpenAiVisionBackend::from_env(),
            Err(ToolError::ExecutionFailed(message)) if message.contains("No API key configured for vision provider `gemini`")
        ));
        std::env::set_var("AUXILIARY_VISION_PROVIDER", "huggingface");
        std::env::set_var("HUGGINGFACE_API_KEY", "vision-fixture-value");
        assert!(matches!(
            OpenAiVisionBackend::from_env(),
            Err(ToolError::ExecutionFailed(message)) if message.contains("No vision model configured for provider `huggingface`")
        ));
        assert!(build_vision_http_client("http://localhost:11434/v1").is_ok());
    }
}

#[cfg(test)]
#[path = "vision_ollama_tests.rs"]
mod ollama_tests;
