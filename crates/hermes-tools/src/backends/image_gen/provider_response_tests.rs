use super::*;
use wiremock::matchers::{body_json, body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn backend(base_url: String, cache: PathBuf) -> OpenAiImageGenBackend {
    OpenAiImageGenBackend {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        config: OpenAiImageGenConfig {
            api_key: Some("local-image-fixture".into()),
            base_url,
            tier_id: "gpt-image-2-low".into(),
            quality: "low".into(),
            output_dir: cache,
        },
    }
}

fn request(prompt: &str) -> ImageGenerateRequest {
    ImageGenerateRequest {
        prompt: prompt.into(),
        size: None,
        style: None,
        n: None,
        image_url: None,
        reference_image_urls: Vec::new(),
    }
}

#[test]
fn local_image_references_distinguish_missing_files_from_read_errors() {
    let fixture = tempfile::tempdir().unwrap();
    let missing = fixture.path().join("missing.gif");
    let unreadable = fixture.path().join("directory.gif");
    std::fs::create_dir(&unreadable).unwrap();
    let image = fixture.path().join("fixture.GIF");
    std::fs::write(&image, b"GIF89a").unwrap();
    let openrouter = openrouter_compat_image_url_part;
    let codex = codex_image_reference_part;
    for (resolve, expected_error) in [
        (
            openrouter as fn(&str) -> Result<Option<String>, ToolError>,
            "Could not read reference image",
        ),
        (codex, "Could not read Codex source image"),
    ] {
        assert!(resolve("  ").unwrap().is_none());
        assert!(resolve(missing.to_str().unwrap()).unwrap().is_none());
        assert!(matches!(
            resolve(unreadable.to_str().unwrap()),
            Err(ToolError::ExecutionFailed(detail)) if detail.contains(expected_error)
        ));
        assert_eq!(
            resolve(image.to_str().unwrap()).unwrap().as_deref(),
            Some("data:image/gif;base64,R0lGODlh")
        );
    }
    assert!(matches!(
        codex("data:;base64,R0lGODlh"),
        Err(ToolError::InvalidParams(detail)) if detail.contains("must include a raster image media type")
    ));
}

#[test]
fn krea_error_bodies_keep_messages_and_bound_unstructured_fallbacks() {
    for (body, expected) in [
        (
            r#"{"error":{"message":" fixture problem "},"detail":"fallback"}"#,
            "fixture problem",
        ),
        (r#"{"error":" fixture rejection "}"#, "fixture rejection"),
        (r#"{"message":" fixture message "}"#, "fixture message"),
        (r#"{"detail":" fixture detail "}"#, "fixture detail"),
        (r#"{"detail":" "}"#, r#"{"detail":" "}"#),
    ] {
        assert_eq!(krea_error_message(body), expected);
    }
    let long = "é".repeat(501);
    assert_eq!(krea_error_message(&long), "é".repeat(500));
}

fn compatible_backend(base_url: String, cache: PathBuf) -> OpenRouterCompatImageGenBackend {
    OpenRouterCompatImageGenBackend {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        config: OpenRouterCompatImageGenConfig {
            provider: OpenRouterCompatImageProviderKind::Nous,
            api_key: Some("local-compatible-fixture".into()),
            base_url,
            model: "fixture-image-model".into(),
            output_dir: cache,
        },
    }
}

#[tokio::test]
async fn compatible_image_failures_leave_the_cache_untouched() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("compatible-cache");
    let mut backend = compatible_backend(server.uri(), cache.clone());
    assert!(matches!(
        backend.generate(request("  ")).await,
        Err(ToolError::InvalidParams(_))
    ));
    assert!(!cache.exists());
    let key = backend.config.api_key.take();
    assert!(matches!(
        backend.generate(request("missing credentials")).await,
        Err(ToolError::ExecutionFailed(detail)) if detail.contains("requires credentials")
    ));
    assert!(!cache.exists());
    backend.config.api_key = key;
    assert!(server.received_requests().await.unwrap().is_empty());

    for (prompt, reply, expected) in [
        (
            "rejected fixture",
            ResponseTemplate::new(422)
                .set_body_json(json!({"error": {"message": "fixture validation failed"}})),
            "image generation failed (422 Unprocessable Entity): fixture validation failed",
        ),
        (
            "malformed fixture response",
            ResponseTemplate::new(200).set_body_string("invalid fixture JSON"),
            "returned invalid JSON",
        ),
        (
            "text-only fixture response",
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "text only", "images": []}}]
            })),
            "returned no image. Ensure the model 'fixture-image-model' supports image output",
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("authorization", "Bearer local-compatible-fixture"))
            .and(body_partial_json(json!({"messages": [
                {"role": "user", "content": [{"type": "text", "text": prompt}]}
            ]})))
            .respond_with(reply)
            .expect(1)
            .mount(&server)
            .await;
        let error = backend.generate(request(prompt)).await.unwrap_err();
        assert!(matches!(error, ToolError::ExecutionFailed(_)));
        assert!(error.to_string().contains(expected), "{error}");
        assert!(!cache.exists());
    }
    server.verify().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn compatible_image_diagnostics_distinguish_timeout_and_connection_failure() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("compatible-cache");
    let mut backend = compatible_backend(server.uri(), cache.clone());
    backend.client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
        .expect(1)
        .mount(&server)
        .await;
    let error = backend.generate(request("Slow fixture")).await.unwrap_err();
    assert!(matches!(
        error,
        ToolError::ExecutionFailed(detail) if detail.contains("image generation timed out")
    ));
    server.verify().await;

    backend.config.base_url = "http://127.0.0.1:0".into();
    let error = backend
        .generate(request("Unavailable fixture"))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ToolError::ExecutionFailed(detail) if detail.contains("image generation connection error")
    ));
    assert!(!cache.exists());
}

#[tokio::test]
async fn image_provider_timeouts_identify_the_operation() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let mut openai = backend(server.uri(), cache.clone());
    openai.client = client.clone();
    let mut xai = xai_backend(server.uri(), cache.clone());
    xai.client = client.clone();
    let mut krea = krea_backend(
        KreaTransport::Direct {
            api_key: "local-krea-fixture".into(),
            base_url: server.uri(),
        },
        cache.clone(),
    );
    krea.client = client;

    for endpoint in [
        "/images/generations",
        "/images/edits",
        "/v1/images/generations",
        "/generate/image/krea/krea-2/medium",
    ] {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
            .expect(1)
            .mount(&server)
            .await;
    }
    let reference = directory.path().join("reference.png");
    std::fs::write(&reference, b"local-reference-data").unwrap();
    let mut edit = request("Edit the fixture");
    edit.image_url = Some(reference.to_string_lossy().into_owned());
    let (generation, edit, xai, krea) = tokio::join!(
        openai.generate(request("Generate the fixture")),
        openai.generate(edit),
        xai.generate(request("Generate the fixture")),
        krea.generate(request("Generate the fixture")),
    );
    for (result, expected) in [
        (generation, "OpenAI image generation timed out"),
        (edit, "OpenAI image edit timed out"),
        (xai, "xAI image generation timed out"),
        (krea, "Krea submit timed out"),
    ] {
        assert!(
            matches!(&result, Err(ToolError::ExecutionFailed(detail)) if detail.starts_with(expected)),
            "expected {expected:?}, got {result:?}"
        );
    }
    server.verify().await;
    assert!(!cache.exists());
}

#[tokio::test]
async fn image_provider_failures_distinguish_credentials_and_connection_errors() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut openai = backend(server.uri(), cache.clone());
    let fixture_key = openai.config.api_key.take();
    assert!(matches!(
        openai.generate(request("Fixture")).await,
        Err(ToolError::ExecutionFailed(detail)) if detail.starts_with("OpenAI image generation requires credentials")
    ));
    let mut krea = krea_backend(
        KreaTransport::Direct {
            api_key: String::new(),
            base_url: server.uri(),
        },
        cache.clone(),
    );
    assert!(matches!(
        krea.generate(request(" ")).await,
        Err(ToolError::InvalidParams(detail)) if detail.starts_with("Prompt is required")
    ));
    assert!(matches!(
        krea.generate(request("Fixture")).await,
        Err(ToolError::ExecutionFailed(detail)) if detail.starts_with("Krea image generation requires credentials")
    ));
    assert!(matches!(
        krea.poll_krea_job("fixture-job").await,
        Err(ToolError::ExecutionFailed(detail)) if detail.contains("requires credentials during poll")
    ));
    assert!(server.received_requests().await.unwrap().is_empty());

    let unavailable = "http://127.0.0.1:0";
    openai.config.api_key = fixture_key;
    openai.config.base_url = unavailable.into();
    let mut xai = xai_backend(server.uri(), cache.clone());
    xai.config.base_url = unavailable.into();
    krea.config.transport = KreaTransport::Direct {
        api_key: "local-krea-fixture".into(),
        base_url: unavailable.into(),
    };
    let reference = directory.path().join("reference.png");
    std::fs::write(&reference, b"local-reference-data").unwrap();
    let mut edit = request("Edit the fixture");
    edit.image_url = Some(reference.to_string_lossy().into_owned());
    let (generation, edit, xai_result, krea_result) = tokio::join!(
        openai.generate(request("Generate the fixture")),
        openai.generate(edit),
        xai.generate(request("Generate the fixture")),
        krea.generate(request("Generate the fixture")),
    );
    for (result, expected) in [
        (generation, "OpenAI image generation failed:"),
        (edit, "OpenAI image edit failed:"),
        (xai_result, "xAI connection error:"),
        (krea_result, "Krea connection error:"),
    ] {
        assert!(
            matches!(&result, Err(ToolError::ExecutionFailed(detail)) if detail.starts_with(expected)),
            "expected {expected:?}, got {result:?}"
        );
    }
    let image_url = format!("{unavailable}/result.png");
    assert!(matches!(
        save_openrouter_compat_remote_image(&openai.client, &image_url, &cache, "openai").await,
        Err(ToolError::ExecutionFailed(detail))
            if detail.starts_with(&format!("Could not download generated image {image_url}:"))
    ));
    krea.config.poll_timeout = Duration::ZERO;
    assert!(matches!(
        krea.poll_krea_job("fixture-job").await,
        Err(ToolError::ExecutionFailed(detail))
            if detail.starts_with("Krea poll timed out for job fixture-job:")
    ));
    assert!(!cache.exists());
}

#[tokio::test]
async fn image_providers_report_incomplete_response_bodies_without_caching() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let serve = async move {
        for (method, route) in [
            ("POST", "/images/generations"),
            ("POST", "/responses"),
            ("POST", "/chat/completions"),
            ("POST", "/v1/images/generations"),
            ("POST", "/generate/image/krea/krea-2/medium"),
            ("GET", "/result.png"),
            ("GET", "/jobs/fixture-job"),
        ] {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream.take(8192));
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line, format!("{method} {route} HTTP/1.1\r\n"));
            let mut body_length = 0;
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        body_length = value.trim().parse::<usize>().unwrap();
                    }
                }
            }

            if method == "POST" {
                assert!((1..=4096).contains(&body_length));
                stream.read_exact(&mut vec![0; body_length]).await.unwrap();
            } else {
                assert_eq!(body_length, 0);
            }
            let mut stream = stream.into_inner().into_inner();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n{")
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        }
    };
    let server = tokio::spawn(tokio::time::timeout(Duration::from_secs(15), serve));

    let compatible = compatible_backend(base_url.clone(), cache.clone());
    let codex = OpenAICodexImageGenBackend {
        client: compatible.client.clone(),
        config: OpenAICodexImageGenConfig {
            // The token is a placeholder sent only to the loopback listener above.
            access_token: Some("fixture-only".into()), // nosemgrep: codacy.yaml.security.hard-coded-tokens
            base_url: base_url.clone(),
            chat_model: "fixture-chat-model".into(),
            tier_id: "gpt-image-2-low".into(),
            quality: "low".into(),
            output_dir: cache.clone(),
        },
    };
    let krea = krea_backend(
        KreaTransport::Direct {
            api_key: "local-krea-fixture".into(),
            base_url: base_url.clone(),
        },
        cache.clone(),
    );
    let krea_poll = KreaImageGenBackend {
        client: krea.client.clone(),
        config: krea.config.clone(),
    };
    let cases: [(ImageGenRuntimeBackend, &str); 5] = [
        (
            backend(base_url.clone(), cache.clone()).into(),
            "Failed to read OpenAI image response:",
        ),
        (codex.into(), "Failed to read Codex image response:"),
        (
            compatible.into(),
            "Failed to read Nous Portal image response:",
        ),
        (
            xai_backend(base_url.clone(), cache.clone()).into(),
            "Failed to read xAI image response:",
        ),
        (krea.into(), "Failed to read Krea submit response:"),
    ];
    for (provider, expected) in cases {
        let error = provider
            .generate(request("Fixture image"))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ToolError::ExecutionFailed(detail) if detail.starts_with(expected)),
            "expected {expected:?}, got {error}"
        );
        assert!(!cache.exists());
    }
    let image_url = format!("{base_url}/result.png");
    assert!(matches!(
        save_openrouter_compat_remote_image(&krea_poll.client, &image_url, &cache, "openai").await,
        Err(ToolError::ExecutionFailed(detail))
            if detail.starts_with(&format!("Could not read generated image {image_url}:"))
    ));
    assert!(matches!(
        krea_poll.poll_krea_job("fixture-job").await,
        Err(ToolError::ExecutionFailed(detail))
            if detail.starts_with("Failed to read Krea poll response:")
    ));
    assert!(!cache.exists());
    server.await.unwrap().expect("response fixtures timed out");
}

#[test]
fn fal_custom_text_endpoint_preserves_legacy_request_shape() {
    let model = "fixture/unlisted-model";
    let backend = FalImageGenBackend::new("fixture-only".into()).with_model_path(model);
    let mut input = request("  Draw a blue square.  ");

    for (size, count, pixels, expected_count) in [
        (None, None, 1024, 1),
        (Some(" 256x256 "), Some(2), 256, 2),
        (Some("512x512"), Some(3), 512, 3),
    ] {
        input.size = size.map(str::to_owned);
        input.n = count;
        let prepared = backend.prepare_request(&input).unwrap();
        assert_eq!(prepared.endpoint, model);
        assert_eq!(prepared.modality, "text");
        assert_eq!(
            prepared.body,
            json!({
                "prompt": "Draw a blue square.",
                "image_size": {"width": pixels, "height": pixels},
                "num_images": expected_count,
            })
        );
    }
}

#[test]
fn fal_text_payload_applies_only_supported_style_and_count() {
    let mut input = request("Draw a blue square.");
    input.style = Some("  DESIGN  ".to_string());
    input.n = Some(2);

    for (model, style, count) in [
        ("fal-ai/ideogram/v3", Some(json!("DESIGN")), None),
        ("fal-ai/gpt-image-2", None, Some(json!(2))),
    ] {
        let backend = FalImageGenBackend::new("fixture-only".into()).with_model_path(model);
        let payload = backend.prepare_request(&input).unwrap().body;
        assert_eq!(payload.get("style"), style.as_ref());
        assert_eq!(payload.get("num_images"), count.as_ref());
    }
}

#[test]
fn fal_request_validation_rejects_empty_prompts_and_undeclared_edit_models() {
    let model = "fixture/unlisted-model";
    let backend = FalImageGenBackend::new("fixture-only".into()).with_model_path(model);
    assert!(matches!(
        backend.prepare_request(&request("  ")),
        Err(ToolError::InvalidParams(detail)) if detail.contains("Prompt is required")
    ));

    let mut edit = request("Edit the fixture");
    edit.image_url = Some("https://example.test/reference.png".into());
    assert!(matches!(
        backend.prepare_request(&edit),
        Err(ToolError::InvalidParams(detail))
            if detail.contains(model) && detail.contains("not declared as image-to-image capable")
    ));
}

#[tokio::test]
async fn compatible_image_edits_forward_the_reference_and_cache_the_download() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("compatible-cache");
    let reference = format!("data:image/png;base64,{}", STANDARD.encode(b"reference"));
    let generated = format!("{}/generated", server.uri());
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer local-compatible-fixture"))
        .and(body_partial_json(json!({
            "model": "fixture-image-model",
            "modalities": ["image", "text"],
            "image_config": {"aspect_ratio": "9:16"},
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "Edit the fixture"},
                {"type": "image_url", "image_url": {"url": &reference}}
            ]}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"images": [
                {"type": "image_url", "image_url": {"url": &generated}}
            ]}}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/generated"))
        .and(|req: &wiremock::Request| !req.headers.contains_key("authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("generated fixture", "image/jpeg"))
        .expect(1)
        .mount(&server)
        .await;

    let backend = ImageGenRuntimeBackend::from(compatible_backend(server.uri(), cache.clone()));
    assert_eq!(backend.capabilities().provider.as_deref(), Some("nous"));
    let mut edit = request("  Edit the fixture  ");
    edit.size = Some("portrait".into());
    edit.image_url = Some(reference);
    let output: Value = serde_json::from_str(&backend.generate(edit).await.unwrap()).unwrap();
    assert_eq!(output["modality"], "image");
    assert_eq!(output["source_images"], 1);
    assert_eq!(output["images"][0]["source_url"], generated);
    let image = Path::new(output["image"].as_str().unwrap());
    assert_eq!(image.parent(), Some(cache.as_path()));
    assert_eq!(image.extension().unwrap(), "jpg");
    assert_eq!(std::fs::read(image).unwrap(), b"generated fixture");
    server.verify().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

fn krea_backend(transport: KreaTransport, cache: PathBuf) -> KreaImageGenBackend {
    KreaImageGenBackend {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        config: KreaImageGenConfig {
            transport,
            model: "krea-2-medium".into(),
            creativity: "medium".into(),
            output_dir: cache,
            poll_initial_interval: Duration::ZERO,
            poll_max_interval: Duration::ZERO,
            poll_timeout: Duration::from_secs(5),
        },
    }
}

#[tokio::test]
async fn krea_submit_errors_preserve_transport_context_and_stop_before_polling() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("krea-cache");
    let direct = krea_backend(
        KreaTransport::Direct {
            api_key: "local-krea-fixture".into(),
            base_url: server.uri(),
        },
        cache.clone(),
    );
    let managed = krea_backend(
        KreaTransport::Managed {
            gateway_origin: server.uri(),
            nous_token: "local-managed-fixture".into(),
        },
        cache.clone(),
    );
    for (backend, bearer, prompt, response, expected) in [
        (
            &direct,
            "Bearer local-krea-fixture",
            "direct rejection",
            ResponseTemplate::new(422).set_body_json(json!({"error": "fixture rejected"})),
            "Krea image generation failed (422 Unprocessable Entity): fixture rejected",
        ),
        (
            &managed,
            "Bearer local-managed-fixture",
            "managed capacity",
            ResponseTemplate::new(429).set_body_json(json!({"error": "fixture busy"})),
            "concurrency cap was hit",
        ),
        (
            &managed,
            "Bearer local-managed-fixture",
            "managed model disabled",
            ResponseTemplate::new(403).set_body_json(json!({"error": "fixture model disabled"})),
            "krea-2-medium' may not be enabled",
        ),
        (
            &direct,
            "Bearer local-krea-fixture",
            "malformed submit response",
            ResponseTemplate::new(200).set_body_string("invalid fixture JSON"),
            "Krea returned invalid JSON on submit",
        ),
        (
            &direct,
            "Bearer local-krea-fixture",
            "empty job identifier",
            ResponseTemplate::new(200).set_body_json(json!({"job_id": "  "})),
            "Krea submit response missing job_id",
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/generate/image/krea/krea-2/medium"))
            .and(header("authorization", bearer))
            .and(body_partial_json(json!({"prompt": prompt})))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let error = backend.generate(request(prompt)).await.unwrap_err();
        assert!(matches!(error, ToolError::ExecutionFailed(_)));
        assert!(error.to_string().contains(expected), "{error}");
    }
    server.verify().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 5);
    assert!(!cache.exists());
}

#[tokio::test]
async fn krea_poll_reports_terminal_jobs_and_keeps_an_unavailable_image_url() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("krea-cache");
    let backend = krea_backend(
        KreaTransport::Direct {
            api_key: "local-krea-fixture".into(),
            base_url: server.uri(),
        },
        cache.clone(),
    );
    let image_url = format!("{}/fixture.png", server.uri());
    let job = "cache-fallback";
    Mock::given(method("GET"))
        .and(path(format!("/jobs/{job}")))
        .and(header("authorization", "Bearer local-krea-fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_string("invalid fixture JSON"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/fixture.png"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    for (job, result, expected_error) in [
        (
            "fixture-failed",
            json!({"status": "failed", "result": {"error": "fixture rejected"}}),
            Some("Krea job fixture-failed failed: fixture rejected"),
        ),
        (
            "fixture-cancelled",
            json!({"status": "cancelled"}),
            Some("Krea job fixture-cancelled was cancelled"),
        ),
        (
            "missing-image",
            json!({"status": "completed", "result": {"urls": []}}),
            Some("Krea result contained no image URL"),
        ),
        (
            job,
            json!({"completed_at": "2026-01-01T00:00:00Z", "result": {"urls": [&image_url]}}),
            None,
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/generate/image/krea/krea-2/medium"))
            .and(header("authorization", "Bearer local-krea-fixture"))
            .and(body_partial_json(json!({"prompt": job})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"job_id": job})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/jobs/{job}")))
            .and(header("authorization", "Bearer local-krea-fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(result))
            .expect(1)
            .mount(&server)
            .await;
        let result = backend.generate(request(job)).await;
        if let Some(expected) = expected_error {
            let error = result.unwrap_err();
            assert!(matches!(error, ToolError::ExecutionFailed(_)));
            assert!(error.to_string().contains(expected), "{error}");
        } else {
            let payload: Value = serde_json::from_str(&result.unwrap()).unwrap();
            assert_eq!(payload["job_id"], job);
            assert_eq!(payload["image"], image_url);
            assert_eq!(payload["images"][0]["source_url"], image_url);
        }
    }
    server.verify().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 10);
    assert!(!cache.exists() || cache.read_dir().unwrap().next().is_none());
}

#[tokio::test]
async fn krea_poll_reports_last_status_when_its_deadline_expires() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("krea-cache");
    let mut backend = krea_backend(
        KreaTransport::Direct {
            api_key: "local-krea-fixture".into(),
            base_url: server.uri(),
        },
        cache.clone(),
    );
    backend.config.poll_timeout = Duration::ZERO;
    for (job, reply, diagnostic) in [
        (
            "waiting-fixture",
            ResponseTemplate::new(200).set_body_json(json!({"status": "waiting"})),
            "last status: waiting",
        ),
        (
            "unknown-fixture",
            ResponseTemplate::new(200).set_body_json(json!({})),
            "last status: unknown",
        ),
        (
            "bad-json-fixture",
            ResponseTemplate::new(200).set_body_string("invalid fixture JSON"),
            "poll returned invalid JSON",
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/jobs/{job}")))
            .respond_with(reply)
            .expect(1)
            .mount(&server)
            .await;
        let error = backend.poll_krea_job(job).await.unwrap_err();
        assert!(matches!(error, ToolError::ExecutionFailed(detail) if detail.contains(diagnostic)));
    }
    server.verify().await;
    assert!(!cache.exists());
}

#[tokio::test]
async fn krea_poll_retries_rate_limit_and_stops_on_permanent_failure() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let backend = krea_backend(
        KreaTransport::Direct {
            api_key: "local-krea-fixture".into(),
            base_url: server.uri(),
        },
        directory.path().join("krea-cache"),
    );
    Mock::given(method("GET"))
        .and(path("/jobs/fixture-job"))
        .and(header("authorization", "Bearer local-krea-fixture"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/jobs/fixture-job"))
        .and(header("authorization", "Bearer local-krea-fixture"))
        .respond_with(
            ResponseTemplate::new(410).set_body_json(json!({"message": "fixture removed"})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let error = backend.poll_krea_job("fixture-job").await.unwrap_err();
    assert!(matches!(
        error,
        ToolError::ExecutionFailed(detail)
            if detail == "Krea poll failed (410 Gone) for job fixture-job: fixture removed"
    ));
    server.verify().await;
}

#[tokio::test]
async fn managed_image_generation_normalises_images_and_reports_rejected_responses() {
    let server = MockServer::start().await;
    let image_url = format!("{}/fixture-artifact.png", server.uri());
    let provider = FalImageGenBackend {
        client: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        transport: FalTransport::Managed {
            gateway_origin: server.uri(),
            nous_token: "fixture-managed-image".into(),
        },
        model_path: DEFAULT_FAL_MODEL_PATH.into(),
    };
    let endpoint = format!("/run/{DEFAULT_FAL_MODEL_PATH}");
    for (prompt, response, expected_error) in [
        (
            "fixture image",
            ResponseTemplate::new(200).set_body_json(json!({
                "images": [{"url": &image_url, "width": 512, "height": 384}, {}]
            })),
            None,
        ),
        (
            "fixture empty",
            ResponseTemplate::new(200).set_body_json(json!({})),
            None,
        ),
        (
            "fixture bad body",
            ResponseTemplate::new(200).set_body_string("fixture is not JSON"),
            Some("Failed to parse"),
        ),
        (
            "fixture rejected",
            ResponseTemplate::new(422).set_body_string("fixture was rejected"),
            Some("fixture was rejected"),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(endpoint.as_str()))
            .and(header("authorization", "Bearer fixture-managed-image"))
            .and(body_partial_json(json!({"prompt": prompt})))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let result = provider.generate(request(prompt)).await;
        if let Some(expected) = expected_error {
            assert!(matches!(
                result, Err(ToolError::ExecutionFailed(message)) if message.contains(expected)
            ));
            continue;
        }
        let result: Value = serde_json::from_str(&result.unwrap()).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["transport"], "managed");
        assert_eq!(result["modality"], "text");
        assert_eq!(result["endpoint"], DEFAULT_FAL_MODEL_PATH);
        assert_eq!(result["source_images"], 0);
        if prompt == "fixture image" {
            assert_eq!(result["image"], image_url);
            assert_eq!(
                result["images"],
                json!([{"url": &image_url, "width": 512, "height": 384},
                       {"url": "", "width": 0, "height": 0}])
            );
        } else {
            assert!(result["image"].is_null());
            assert_eq!(result["images"], json!([]));
        }
    }
    server.verify().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn malformed_provider_responses_do_not_create_an_image() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let backend = backend(server.uri(), cache.clone());

    for (prompt, response, expected) in [
        (
            "fixture rejected",
            ResponseTemplate::new(422)
                .set_body_json(json!({"error": {"message": "fixture validation failure"}})),
            "fixture validation failure",
        ),
        (
            "fixture invalid JSON",
            ResponseTemplate::new(200).set_body_string("invalid json"),
            "returned invalid JSON",
        ),
        (
            "fixture no image",
            ResponseTemplate::new(200).set_body_json(json!({"data": []})),
            "returned no image data",
        ),
        (
            "fixture no data",
            ResponseTemplate::new(200).set_body_json(json!({"data": [{}]})),
            "contained neither b64_json nor URL",
        ),
        (
            "fixture malformed base64",
            ResponseTemplate::new(200).set_body_json(json!({"data": [{"b64_json": "%"}]})),
            "was not valid base64",
        ),
        (
            "fixture missing data URI payload",
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": [{"url": "data:image/png;base64"}]})),
            "did not contain base64 data",
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/images/generations"))
            .and(header("authorization", "Bearer local-image-fixture"))
            .and(body_partial_json(json!({"prompt": prompt})))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let error = backend.generate(request(prompt)).await.unwrap_err();
        assert!(matches!(error, ToolError::ExecutionFailed(_)));
        assert!(error.to_string().contains(expected), "{error}");
        assert!(!cache.exists());
    }
    server.verify().await;
}

#[tokio::test]
async fn openai_caches_a_nested_image_url_and_reports_a_blocked_cache() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let download = format!("{}/result", server.uri());
    let image = b"RIFF\x04\0\0\0WEBP";
    Mock::given(method("POST"))
        .and(path("/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "b64_json": " ",
                "url": " ",
                "file_output": {"public_url": download}
            }]
        })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/result"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(image.as_slice(), "image/webp"))
        .expect(2)
        .mount(&server)
        .await;

    let input = request("Sketch the library at Croft Manor");
    let output = backend(server.uri(), cache.clone())
        .generate(input.clone())
        .await
        .unwrap();
    let output: Value = serde_json::from_str(&output).unwrap();
    let saved = Path::new(output["image"].as_str().unwrap());
    assert_eq!(saved.parent(), Some(cache.as_path()));
    assert_eq!(saved.extension().and_then(|ext| ext.to_str()), Some("webp"));
    assert_eq!(std::fs::read(saved).unwrap(), image);

    let obstruction = directory.path().join("existing-file");
    std::fs::write(&obstruction, b"keep this file").unwrap();
    let blocked_cache = obstruction.join("cache");
    let error = backend(server.uri(), blocked_cache.clone())
        .generate(input)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ToolError::ExecutionFailed(detail)
            if detail.starts_with(&format!("Could not create image cache directory {}:", blocked_cache.display()))
    ));
    assert_eq!(std::fs::read(obstruction).unwrap(), b"keep this file");
    server.verify().await;
}

#[test]
fn codex_image_events_ignore_keepalives_and_reject_invalid_data() {
    let heartbeat = ": keep-alive\r\n\r\n";
    assert!(collect_codex_image_b64_from_sse(heartbeat)
        .unwrap()
        .is_none());
    let broken =
        format!("{heartbeat}event: response.output_item.done\r\ndata: malformed JSON\r\n\r\n");
    assert!(matches!(
        collect_codex_image_b64_from_sse(&broken),
        Err(ToolError::ExecutionFailed(detail)) if detail.starts_with("Failed to parse Codex image SSE payload:")
    ));
}

#[test]
fn krea_poll_backoff_scales_and_caps_delays() {
    let cap = Duration::from_secs(5);
    for (current, next) in [
        (Duration::ZERO, Duration::ZERO),
        (Duration::from_secs(2), Duration::from_secs(3)),
        (Duration::from_secs(4), cap),
    ] {
        assert_eq!(scale_duration(current, 1.5, cap), next, "{current:?}");
    }
}

#[tokio::test]
async fn codex_generation_reports_failures_without_creating_an_image() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("codex-cache");
    let mut backend = OpenAICodexImageGenBackend {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        config: OpenAICodexImageGenConfig {
            access_token: None,
            base_url: server.uri(),
            chat_model: "fixture-chat-model".into(),
            tier_id: "gpt-image-2-low".into(),
            quality: "low".into(),
            output_dir: cache.clone(),
        },
    };

    let error = backend
        .generate(request("Fixture image"))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ToolError::ExecutionFailed(detail) if detail.contains("requires Codex OAuth credentials")
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
    backend.config.access_token = Some("fixture-only".into());

    for (reply, expected) in [
        (
            ResponseTemplate::new(422).set_body_string("fixture rejected"),
            "Codex Responses API returned HTTP 422 Unprocessable Entity: fixture rejected",
        ),
        (
            ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            "Codex response contained no image_generation_call result",
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(header("authorization", "Bearer fixture-only"))
            .respond_with(reply)
            .expect(1)
            .mount(&server)
            .await;
        let error = backend
            .generate(request("Fixture image"))
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::ExecutionFailed(detail) if detail == expected));
        server.verify().await;
        server.reset().await;
    }
    backend.config.base_url = "http://127.0.0.1:0".into();
    let error = backend
        .generate(request("Fixture image"))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ToolError::ExecutionFailed(detail) if detail.starts_with("Codex image generation request failed:")
    ));
    assert!(!cache.exists());
}

#[tokio::test]
async fn multipart_edit_loads_local_and_remote_input_and_saves_the_result() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let local_reference = directory.path().join("reference-local.png");
    let output_dir = directory.path().join("cache");
    std::fs::write(&local_reference, b"local-reference-data").unwrap();

    Mock::given(method("GET"))
        .and(path("/reference-remote.jpg"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("remote-reference-data", "image/jpeg"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/result"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("fixture-result-data", "image/webp"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/images/edits"))
        .and(header("authorization", "Bearer local-image-fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"file_output": {"public_url": format!("{}/result", server.uri())}}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let backend = backend(server.uri(), output_dir.clone());
    let mut edit = request("fixture multipart edit");
    edit.image_url = Some(format!("{}/reference-remote.jpg", server.uri()));
    edit.reference_image_urls = vec![local_reference.to_string_lossy().into_owned()];
    let output: Value = serde_json::from_str(&backend.generate(edit).await.unwrap()).unwrap();
    assert_eq!(output["source_images"], 2);
    assert_eq!(output["modality"], "image");
    let saved = Path::new(output["image"].as_str().unwrap());
    assert_eq!(saved.parent(), Some(output_dir.as_path()));
    assert_eq!(saved.extension(), Some(std::ffi::OsStr::new("webp")));
    assert_eq!(std::fs::read(saved).unwrap(), b"fixture-result-data");

    let requests = server.received_requests().await.unwrap();
    let multipart = requests
        .iter()
        .find(|request| request.url.path() == "/images/edits")
        .unwrap();
    let body = std::str::from_utf8(&multipart.body).unwrap();
    assert_eq!(body.matches("name=\"image[]\"").count(), 2);
    let media_type = multipart
        .headers
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    let (_, boundary) = media_type
        .split_once("boundary=")
        .expect("multipart boundary");
    let delimiter = format!("--{boundary}");
    for (filename, mime, data) in [
        (
            "reference-remote.jpg",
            "image/jpeg",
            "remote-reference-data",
        ),
        ("reference-local.png", "image/png", "local-reference-data"),
    ] {
        let filename_field = format!("filename=\"{filename}\"");
        let part = body
            .split(&delimiter)
            .find(|part| part.contains(&filename_field))
            .expect("multipart file");
        let (headers, payload) = part.split_once("\r\n\r\n").expect("multipart headers");
        assert!(headers.contains("name=\"image[]\""), "{headers}");
        assert!(headers.contains(mime), "{headers}");
        assert_eq!(payload.trim_end_matches("\r\n"), data);
    }
    server.verify().await;
}

fn xai_backend(base_url: String, cache: PathBuf) -> XaiImageGenBackend {
    let mut backend = XaiImageGenBackend::new(XaiImageGenConfig {
        api_key: Some("local-image-fixture".into()),
        base_url: format!("{base_url}/v1/"),
        source: "env".into(),
        model: "fixture-image-model".into(),
        resolution: "2k".into(),
        storage: XaiImagineStorage { plan: Ok(None) },
        output_dir: cache,
    });
    backend.client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    backend
}

#[tokio::test]
async fn image_runtime_reports_each_provider_model_and_reference_limit() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("images");
    let openai = ImageGenRuntimeBackend::OpenAi(backend(server.uri(), cache.clone()));
    let xai = ImageGenRuntimeBackend::Xai(xai_backend(server.uri(), cache.clone()));
    let mut krea = krea_backend(
        KreaTransport::Direct {
            api_key: "local-krea-fixture".into(),
            base_url: server.uri(),
        },
        cache,
    );
    // Unrecognised model IDs fall back to the supported default.
    krea.config.model = "fixture-unknown-model".into();
    let krea = ImageGenRuntimeBackend::Krea(krea);

    for (runtime, provider, model, max_references) in [
        (openai, "openai", "gpt-image-2-low", 16),
        (xai, "xai", "fixture-image-model", 2),
        (krea, "krea", "krea-2-medium", 10),
    ] {
        let capabilities = runtime.capabilities();
        assert_eq!(capabilities.provider.as_deref(), Some(provider));
        assert_eq!(capabilities.model.as_deref(), Some(model));
        assert_eq!(capabilities.modalities, ["text", "image"]);
        assert_eq!(capabilities.max_reference_images, max_references);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn xai_generation_returns_provider_url_and_edit_saves_the_base64_result() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let backend = xai_backend(server.uri(), cache.clone());
    let public_url = format!("{}/public/image.png", server.uri());
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .and(header("authorization", "Bearer local-image-fixture"))
        .and(body_json(json!({
            "model": "fixture-image-model",
            "prompt": "Fixture landscape",
            "aspect_ratio": "16:9",
            "resolution": "2k"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"file_output": {"public_url": public_url}}],
            "usage": {"images": 1}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let mut generation = request("  Fixture landscape  ");
    generation.size = Some("Landscape".into());
    let output: Value = serde_json::from_str(&backend.generate(generation).await.unwrap()).unwrap();
    assert_eq!(output["image"], public_url);
    assert_eq!(output["public_url"], public_url);
    assert_eq!(output["usage"]["images"], 1);
    assert_eq!(output["resolution"], "2k");
    assert_eq!(output["transport"], "direct");
    assert_eq!(output["modality"], "text");
    assert!(!cache.exists());

    let local_reference = directory.path().join("reference.png");
    std::fs::write(&local_reference, b"reference").unwrap();
    Mock::given(method("POST"))
        .and(path("/v1/images/edits"))
        .and(header("authorization", "Bearer local-image-fixture"))
        .and(body_json(json!({
            "model": DEFAULT_XAI_IMAGE_EDIT_MODEL,
            "prompt": "Edit the fixture",
            "image": {"type": "image_url", "url": "data:image/png;base64,cmVmZXJlbmNl"}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"b64_json": "aW1hZ2U="}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let mut edit = request("Edit the fixture");
    edit.image_url = Some(local_reference.to_string_lossy().into_owned());
    let output: Value = serde_json::from_str(&backend.generate(edit).await.unwrap()).unwrap();
    assert_eq!(output["modality"], "image");
    assert_eq!(output["source_images"], 1);
    assert_eq!(output["model"], DEFAULT_XAI_IMAGE_EDIT_MODEL);
    assert!(output["resolution"].is_null());
    let saved = Path::new(output["image"].as_str().unwrap());
    assert_eq!(saved.parent(), Some(cache.as_path()));
    assert_eq!(std::fs::read(saved).unwrap(), b"image");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn xai_validation_and_bad_responses_leave_no_cached_image() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut backend = xai_backend(server.uri(), cache.clone());
    assert!(matches!(
        backend.generate(request(" ")).await,
        Err(ToolError::InvalidParams(reason)) if reason.contains("Prompt is required")
    ));
    let fixture_key = backend.config.api_key.take();
    assert!(matches!(
        backend.generate(request("Fixture image")).await,
        Err(ToolError::ExecutionFailed(reason)) if reason.contains("No xAI credentials")
    ));
    backend.config.api_key = fixture_key;
    let mut too_many = request("Fixture edit");
    too_many.reference_image_urls = (0..=XAI_MAX_SOURCE_IMAGES)
        .map(|index| format!("{}/fixture-{index}.png", server.uri()))
        .collect();
    assert!(matches!(
        backend.generate(too_many).await,
        Err(ToolError::InvalidParams(reason)) if reason.contains("source images")
    ));
    assert!(server.received_requests().await.unwrap().is_empty());

    let rejection = format!(
        "{}): fixture rejected",
        reqwest::StatusCode::UNPROCESSABLE_ENTITY
    );
    for (index, (response, expected)) in [
        (
            ResponseTemplate::new(422)
                .set_body_json(json!({"error": {"message": "fixture rejected"}})),
            rejection.as_str(),
        ),
        (
            ResponseTemplate::new(200).set_body_string("invalid json"),
            "returned invalid JSON",
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"data": []})),
            "returned no image data",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let prompt = format!("Bad provider fixture {index}");
        Mock::given(method("POST"))
            .and(path("/v1/images/generations"))
            .and(body_partial_json(json!({"prompt": prompt})))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            backend.generate(request(&prompt)).await,
            Err(ToolError::ExecutionFailed(reason)) if reason.contains(expected)
        ));
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    assert!(!cache.exists());
}
