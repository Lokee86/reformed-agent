use super::*;
use base64::Engine;
use std::path::Path;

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

fn test_loopback_backend(uri: String) -> OpenAiVisionBackend {
    OpenAiVisionBackend {
        client: Ok(Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap()),
        api_key: "fixture".into(),
        base_url: uri,
        model: "fixture-model".into(),
    }
}

async fn mount_pixel_mock(
    api: &wiremock::MockServer,
    question: &str,
    image_url: &str,
    response: wiremock::ResponseTemplate,
) {
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::Mock;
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
        .mount(api)
        .await;
}

#[tokio::test]
async fn vision_sends_a_local_image_as_a_data_url_and_decodes_the_response() {
    use wiremock::{MockServer, ResponseTemplate};

    let fixture = tempfile::tempdir().unwrap();
    let image = fixture.path().join("pixel.gif");
    let encoded = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==";
    let pixels = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    tokio::fs::write(&image, pixels).await.unwrap();

    let api = MockServer::start().await;
    let image_url = format!("data:image/gif;base64,{encoded}");
    mount_pixel_mock(
        &api,
        "Describe the pixel",
        &image_url,
        ResponseTemplate::new(200)
            .set_body_json(json!({"choices": [{"message": {"content": "One pixel."}}]})),
    )
    .await;
    mount_pixel_mock(
        &api,
        "Read the pixel",
        &image_url,
        ResponseTemplate::new(200).set_body_string("invalid response"),
    )
    .await;
    let backend = test_loopback_backend(api.uri());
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
        vision_response_content(&json!({"choices": [{"message": {"content": null}}]})),
        "No analysis available"
    );
    assert_eq!(
        vision_response_content(&json!({"choices": [{"message": {"content": "   "}}]})),
        "No analysis available"
    );
    assert_eq!(
        vision_response_content(
            &json!({"choices": [{"message": {"content": "  The page shows a login form.  "}}]})
        ),
        "The page shows a login form."
    );
}

#[test]
fn vision_endpoint_defaults_to_legacy_openai_env() {
    let _lock = crate::test_env::lock_env();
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
    let _lock = crate::test_env::lock_env();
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
    std::env::set_var("AUXILIARY_VISION_MODEL", "custom/vision-model-v1");
    std::env::set_var("OPENROUTER_API_KEY", "sk-or");

    let cfg = VisionEndpointConfig::from_env().expect("vision config");
    assert_eq!(cfg.provider, "openrouter");
    assert_eq!(cfg.api_key, "sk-or");
    assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
    assert_eq!(cfg.model, "custom/vision-model-v1");
}

#[test]
fn vision_endpoint_base_url_promotes_custom_provider() {
    let _lock = crate::test_env::lock_env();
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

const PROVIDER_DEFAULTS: &[(&str, &str, &str, &str)] = &[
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
    for &(provider, key, base_url, model) in PROVIDER_DEFAULTS {
        std::env::set_var("AUXILIARY_VISION_PROVIDER", provider);
        std::env::set_var(key, "vision-fixture-value");
        let backend = OpenAiVisionBackend::from_env().expect(provider);
        assert_eq!(backend.base_url, base_url, "{provider}");
        assert_eq!(backend.model, model, "{provider}");
        assert_eq!(backend.api_key, "vision-fixture-value", "{provider}");
        std::env::remove_var(key);
    }
    std::env::set_var("AUXILIARY_VISION_PROVIDER", "fixture-unknown");
    assert!(matches!(
        OpenAiVisionBackend::from_env(),
        Err(ToolError::ExecutionFailed(m)) if m.contains("Unsupported vision provider `fixture-unknown`")
    ));
    std::env::set_var("AUXILIARY_VISION_PROVIDER", "gemini");
    assert!(matches!(
        OpenAiVisionBackend::from_env(),
        Err(ToolError::ExecutionFailed(m)) if m.contains("No API key configured for vision provider `gemini`")
    ));
    std::env::set_var("AUXILIARY_VISION_PROVIDER", "huggingface");
    std::env::set_var("HUGGINGFACE_API_KEY", "vision-fixture-value");
    assert!(matches!(
        OpenAiVisionBackend::from_env(),
        Err(ToolError::ExecutionFailed(m)) if m.contains("No vision model configured for provider `huggingface`")
    ));
    assert!(build_vision_http_client("http://localhost:11434/v1").is_ok());
}

async fn spawn_truncated_http_server(
    timeout: std::time::Duration,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let trunc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trunc_addr = trunc.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(timeout, trunc.accept())
            .await
            .expect("trunc accept timed out")
            .unwrap();
        let mut buf = [0u8; 2048];
        let _ = tokio::time::timeout(timeout, sock.read(&mut buf)).await;
        let _ = tokio::time::timeout(
            timeout,
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhi",
            ),
        )
        .await;
    });
    (trunc_addr, task)
}

#[tokio::test]
async fn vision_url_validation_provider_fallbacks_and_transport_errors() {
    use tokio::net::TcpListener;

    assert_eq!(default_vision_model("unknown"), None);
    assert_eq!(provider_vision_api_key("unknown"), None);
    assert!(!validate_image_url_for_vision("not a url"));

    let backend = OpenAiVisionBackend::new("k".into(), "http://127.0.0.1:1".into(), "m".into());
    let err = backend
        .encode_image_if_local("http://127.0.0.1/secret.png")
        .await
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("blocked by vision URL safety policy"));

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let img_dir = tempfile::tempdir().unwrap();
    let img = img_dir.path().join("x.png");
    tokio::fs::write(&img, b"\x89PNG\r\n\x1a\n").await.unwrap();
    let err = OpenAiVisionBackend::new("k".into(), format!("http://{closed_addr}/v1"), "m".into())
        .analyze(img.to_str().unwrap(), "what?")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Vision API request failed"));

    let server_timeout = std::time::Duration::from_secs(5);
    let (trunc_addr, task) = spawn_truncated_http_server(server_timeout).await;
    let err = OpenAiVisionBackend::new("k".into(), format!("http://{trunc_addr}/v1"), "m".into())
        .analyze(img.to_str().unwrap(), "what?")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Failed to read vision response"));
    tokio::time::timeout(server_timeout, task)
        .await
        .expect("test server task timed out")
        .unwrap();
}

#[test]
fn env_guard_restores_previous_value() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    std::env::set_var("HERMES_VISION_TEST_RESTORE", "orig");
    {
        let _g = EnvGuard::clear(&["HERMES_VISION_TEST_RESTORE"]);
        assert!(std::env::var("HERMES_VISION_TEST_RESTORE").is_err());
    }
    assert_eq!(
        std::env::var("HERMES_VISION_TEST_RESTORE").as_deref(),
        Ok("orig")
    );
    std::env::remove_var("HERMES_VISION_TEST_RESTORE");
}
