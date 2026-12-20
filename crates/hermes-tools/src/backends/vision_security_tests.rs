use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const SECURITY_ENV_KEYS: &[&str] = &[
    "AUXILIARY_VISION_PROVIDER",
    "AUXILIARY_VISION_BASE_URL",
    "AUXILIARY_VISION_API_KEY",
    "AUXILIARY_VISION_MODEL",
    "VISION_PROVIDER",
    "VISION_BASE_URL",
    "VISION_API_KEY",
    "VISION_MODEL",
    "OLLAMA_VISION_BASE_URL",
    "OLLAMA_BASE_URL",
    "OPENAI_BASE_URL",
    "OPENAI_API_KEY",
    "HERMES_OPENAI_API_KEY",
    "HERMES_CLOUD_ESCALATION",
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

#[tokio::test]
async fn url_schemes_are_case_insensitive_and_unsupported_schemes_refuse() {
    let backend = OpenAiVisionBackend::new("k".into(), "http://127.0.0.1:1".into(), "m".into());

    let http_val = backend
        .encode_image_if_local("HTTP://Example.COM/pic.png")
        .await
        .expect("uppercase http allowed");
    assert_eq!(http_val["image_url"]["url"], "http://example.com/pic.png");

    let https_val = backend
        .encode_image_if_local("Https://cdn.example.org/pic.jpg")
        .await
        .expect("mixed-case https allowed");
    assert_eq!(
        https_val["image_url"]["url"],
        "https://cdn.example.org/pic.jpg"
    );

    for blocked in [
        "",
        "   ",
        "https://example.com/pic.png\n",
        "pic.png\0",
        "HTTP://127.0.0.1/secret.png",
        "Https://169.254.169.254/latest/meta-data/",
        "  http://localhost./pic.png  ",
        "file:///etc/passwd",
        "FILE:///C:/Windows/win.ini",
        "ftp://example.com/pic.png",
        "FTP://example.com/pic.png",
        "data:image/png;base64,iVBORw0KGgo=",
        "gopher://127.0.0.1:6379/_INFO",
        "javascript:alert(1)",
        "http:example.com/pic.png",
    ] {
        let err = backend
            .encode_image_if_local(blocked)
            .await
            .expect_err(&format!("{blocked:?} must be refused"));
        assert!(
            matches!(err, ToolError::InvalidParams(_)),
            "{blocked:?}: {err}"
        );
    }
}

const BLOCKED_SSRF_URLS: &[&str] = &[
    "http://localhost./v1",
    "http://localhost../v1",
    "http://sub.localhost/v1",
    "http://a.b.localhost./v1",
    "http://localhost.localdomain/v1",
    "http://metadata.google.internal/v1",
    "http://metadata.google.internal./v1",
    "http://metadata.goog./v1",
    "http://metadata.internal./v1",
    "http://169.254.169.254/v1",
    "http://10.0.0.1/v1",
    "http://172.16.0.1/v1",
    "http://192.168.1.1/v1",
    "http://100.64.0.1/v1",
    "http://100.127.255.254/v1",
    "http://100.100.100.200/v1",
    "http://168.63.129.16/v1",
    "http://0.0.0.0/v1",
    "http://[fe80::1]/v1",
    "http://[fc00::1]/v1",
    "http://[fd00:ec2::254]/v1",
    "http://[::ffff:127.0.0.1]/v1",
    "http://[::ffff:169.254.169.254]/v1",
    "http://user:pass@example.com/v1",
    r"http://127.0.0.1\@example.com/v1",
    "http://example.com/v1\n",
    "ftp://example.com/v1",
    "file:///etc/passwd",
];

#[test]
fn ssrf_host_and_ip_rules_block_variants_on_image_and_provider_urls() {
    let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
    let _lock = crate::test_env::lock_env();
    let _guard = tests::EnvGuard::clear(SECURITY_ENV_KEYS);
    for &url in BLOCKED_SSRF_URLS {
        assert!(!validate_image_url_for_vision(url), "image URL: {url}");
        assert!(build_vision_http_client(url).is_err(), "provider: {url}");
    }
    assert!(!validate_image_url_for_vision("http://2130706433/pic.png"));
    assert!(!validate_image_url_for_vision(
        "http://[0:0:0:0:0:0:0:1]/pic.png"
    ));
    assert!(build_vision_http_client("http://127.0.0.1:11434/v1").is_ok());
    assert!(build_vision_http_client("http://[::1]:11435/v1").is_ok());
    assert!(build_vision_http_client("http://localhost:11434/v1").is_ok());
    assert!(build_vision_http_client("https://api.openai.com/v1").is_ok());
    let bad_ctrl =
        OpenAiVisionBackend::new("k".into(), "https://api.openai.com/v1\n".into(), "m".into());
    assert!(bad_ctrl.client.is_err());
}

#[test]
fn vision_endpoint_from_env_rejects_ssrf_provider_base_url() {
    let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
    let _lock = crate::test_env::lock_env();
    let _guard = tests::EnvGuard::clear(SECURITY_ENV_KEYS);
    std::env::set_var("AUXILIARY_VISION_API_KEY", "fixture-key");
    std::env::set_var("AUXILIARY_VISION_MODEL", "fixture-model");

    for bad_url in [
        "http://169.254.169.254/latest/meta-data",
        "http://localhost.:11434/v1",
        "http://sub.localhost:11434/v1",
        "http://10.0.0.1/v1",
        "http://100.64.0.1/v1",
    ] {
        std::env::set_var("AUXILIARY_VISION_BASE_URL", bad_url);
        let err = VisionEndpointConfig::from_env().expect_err(bad_url);
        assert!(
            err.to_string().contains("vision URL safety policy"),
            "{bad_url}: {err}"
        );
    }
}

#[tokio::test]
async fn vision_client_never_follows_redirects_or_leaks_bearer_by_default() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let origin = MockServer::start().await;
    let target = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/steal", target.uri())),
        )
        .expect(1)
        .mount(&origin)
        .await;

    let backend = {
        let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
        let _lock = crate::test_env::lock_env();
        let _guard = tests::EnvGuard::clear(SECURITY_ENV_KEYS);
        OpenAiVisionBackend::new("bearer-secret-token".into(), origin.uri(), "m".into())
    };
    let err = backend
        .analyze("https://example.com/pic.png", "describe")
        .await
        .expect_err("redirect must not be followed");
    assert!(err.to_string().contains("302"), "{err}");
    assert!(target.received_requests().await.unwrap().is_empty());
}

async fn spawn_mock_proxy_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), proxy.accept())
            .await
            .expect("proxy accept")
            .unwrap();
        let mut buf = [0u8; 1024];
        let n = sock.read(&mut buf).await.unwrap();
        let req_line = String::from_utf8_lossy(&buf[..n]).into_owned();
        let body = r#"{"choices":[{"message":{"content":"Via proxy"}}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        req_line
    });
    (proxy_addr, task)
}

#[tokio::test]
async fn loopback_bypasses_proxy_while_remote_preserves_proxy() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "Direct ok"}}]})),
        )
        .expect(1)
        .mount(&api)
        .await;

    let (proxy_addr, proxy_task) = spawn_mock_proxy_server().await;
    let (loopback_backend, remote_backend) = {
        let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
        let _lock = crate::test_env::lock_env();
        let _guard = tests::EnvGuard::clear(SECURITY_ENV_KEYS);
        std::env::set_var("HTTP_PROXY", format!("http://{proxy_addr}"));
        let lb = OpenAiVisionBackend::new("k".into(), api.uri(), "m".into());
        let rm =
            OpenAiVisionBackend::new("k".into(), "http://remote.example/v1".into(), "m".into());
        (lb, rm)
    };

    assert_eq!(
        loopback_backend
            .analyze("https://example.com/pic.png", "q")
            .await
            .unwrap(),
        "Direct ok"
    );
    assert_eq!(
        remote_backend
            .analyze("https://example.com/pic.png", "q")
            .await
            .unwrap(),
        "Via proxy"
    );
    let proxied = proxy_task.await.unwrap();
    assert!(proxied.contains("remote.example"), "{proxied}");
}

async fn send_raw_http_once(raw_response: &'static [u8]) -> reqwest::Response {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf).await;
        let _ = sock.write_all(raw_response).await;
    });
    Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{addr}/"))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn bounded_response_reader_enforces_limits_and_utf8() {
    let ok_resp = send_raw_http_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    assert_eq!(read_bounded_response(ok_resp, 16).await.unwrap(), "ok");

    let cl_big = send_raw_http_once(
        b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\n\r\n0123456789012345678901234567890123456789",
    )
    .await;
    let err = read_bounded_response(cl_big, 16).await.unwrap_err();
    assert!(err.to_string().contains("exceeded 16-byte limit"), "{err}");

    let chunked_big = send_raw_http_once(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n14\r\n01234567890123456789\r\n0\r\n\r\n",
    )
    .await;
    let err = read_bounded_response(chunked_big, 16).await.unwrap_err();
    assert!(err.to_string().contains("exceeded 16-byte limit"), "{err}");

    let bad_utf8 =
        send_raw_http_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n\xff\xfe").await;
    let err = read_bounded_response(bad_utf8, 16).await.unwrap_err();
    assert!(
        err.to_string().contains("Failed to read vision response"),
        "{err}"
    );
}

#[tokio::test]
async fn client_setup_and_blocking_join_error_helpers_format_cleanly() {
    assert!(client_setup_err("boom")
        .to_string()
        .contains("Vision client setup failed: boom"));
    let handle = tokio::spawn(async {
        panic!("join boom");
    });
    let join_err = handle.await.unwrap_err();
    let err = map_blocking_join(Err(join_err)).unwrap_err();
    assert!(
        err.to_string().contains("Vision image task failed"),
        "{err}"
    );
}
