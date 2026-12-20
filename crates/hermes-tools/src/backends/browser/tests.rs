use super::*;
use hermes_config::managed_gateway::test_lock;

#[path = "command_contracts.rs"]
mod command_contracts;

pub(crate) struct EnvScope {
    original: Vec<(&'static str, Option<String>)>,
    _g: std::sync::MutexGuard<'static, ()>,
    _terminal: std::sync::MutexGuard<'static, ()>,
}

impl EnvScope {
    pub(crate) fn new() -> Self {
        let g = test_lock::lock();
        // The terminal and registration tests set TERMINAL_ENV under this
        // lock alone; clearing it without the lock let a concurrent test see
        // the local backend instead of the one it set.
        let terminal = crate::test_env::lock_env();
        let keys = [
            "HERMES_BROWSER_BACKEND",
            "BROWSER_CLOUD_PROVIDER",
            "BROWSER_PROVIDER",
            "BROWSERBASE_API_KEY",
            "BROWSERBASE_PROJECT_ID",
            "BROWSERBASE_BASE_URL",
            "BROWSERBASE_PROXIES",
            "BROWSERBASE_ADVANCED_STEALTH",
            "BROWSERBASE_KEEP_ALIVE",
            "BROWSERBASE_SESSION_TIMEOUT",
            "BROWSER_USE_API_KEY",
            "BROWSER_USE_GATEWAY_URL",
            "FIRECRAWL_API_KEY",
            "FIRECRAWL_API_URL",
            "FIRECRAWL_BROWSER_TTL",
            "HERMES_ENABLE_NOUS_MANAGED_TOOLS",
            "HERMES_TASK_ID",
            "HERMES_HOME",
            "REFORMED_AGENT_HOME",
            "TOOL_GATEWAY_USER_TOKEN",
            "TOOL_GATEWAY_DOMAIN",
            "TOOL_GATEWAY_SCHEME",
            "CAMOFOX_URL",
            "CAMOFOX_CDP_URL",
            "CAMOFOX_PROFILE",
            "CHROME_CDP_URL",
            "BROWSER_CDP_URL",
            "CAMOFOX_REWRITE_LOOPBACK_URLS",
            "CAMOFOX_LOOPBACK_HOST_ALIAS",
            "HERMES_BROWSER_COMMAND_TIMEOUT_SECONDS",
            "BROWSER_COMMAND_TIMEOUT",
            "TERMINAL_ENV",
            "TERMINAL_BACKEND",
        ];
        let original = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        for k in &keys {
            std::env::remove_var(k);
        }
        Self {
            original,
            _g: g,
            _terminal: terminal,
        }
    }
}

impl Drop for EnvScope {
    fn drop(&mut self) {
        for (k, v) in &self.original {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[test]
fn camofox_mode_env_honors_cdp_override() {
    let _scope = EnvScope::new();
    std::env::set_var("CAMOFOX_URL", "http://localhost:9377");
    assert!(camofox_mode_enabled_from_env());
    assert_eq!(browser_backend_choice_from_env(), "camofox");

    std::env::set_var(
        "BROWSER_CDP_URL",
        "ws://127.0.0.1:9222/devtools/browser/abc",
    );
    assert!(!camofox_mode_enabled_from_env());
    assert_eq!(browser_backend_choice_from_env(), "cdp");

    std::env::set_var("BROWSER_CDP_URL", "  ");
    assert!(camofox_mode_enabled_from_env());
}

#[test]
fn camofox_identity_is_profile_scoped_and_task_stable() {
    let profile_a = tempfile::tempdir().expect("profile a");
    let profile_b = tempfile::tempdir().expect("profile b");

    assert_eq!(
        camofox_state_dir_for_home(profile_a.path()),
        profile_a.path().join("browser_auth").join("camofox")
    );
    let first = camofox_identity_for_home(profile_a.path(), Some("task-1"));
    let second = camofox_identity_for_home(profile_a.path(), Some("task-1"));
    let other_task = camofox_identity_for_home(profile_a.path(), Some("task-2"));
    let other_profile = camofox_identity_for_home(profile_b.path(), Some("task-1"));

    assert_eq!(first, second);
    assert!(first.user_id.starts_with("hermes_"));
    assert!(first.session_key.starts_with("task_"));
    assert_eq!(first.user_id, other_task.user_id);
    assert_ne!(first.session_key, other_task.session_key);
    assert_ne!(first.user_id, other_profile.user_id);
}

#[test]
fn camofox_from_env_uses_cdp_endpoint_and_named_profile() {
    let _scope = EnvScope::new();
    std::env::set_var(
        "CAMOFOX_CDP_URL",
        "http://127.0.0.1:9333/devtools/browser/local",
    );
    std::env::set_var("CAMOFOX_PROFILE", "qa-profile");

    let backend = CamoFoxBrowserBackend::from_env();

    assert_eq!(
        backend.inner.endpoint,
        "http://127.0.0.1:9333/devtools/browser/local"
    );
    assert_eq!(backend.profile, "qa-profile");
}

#[test]
fn camofox_loopback_rewrite_is_opt_in_and_preserves_url_parts() {
    let (unchanged, metadata) = rewrite_loopback_url_for_camofox(
        "http://127.0.0.1:8766/#settings",
        false,
        "host.docker.internal",
    );
    assert_eq!(unchanged, "http://127.0.0.1:8766/#settings");
    assert!(metadata.is_none());

    let (rewritten, metadata) = rewrite_loopback_url_for_camofox(
        "http://127.0.0.1:8766/path?q=1#settings",
        true,
        "host.docker.internal",
    );
    let metadata = metadata.expect("rewrite metadata");
    assert_eq!(
        rewritten,
        "http://host.docker.internal:8766/path?q=1#settings"
    );
    assert_eq!(metadata.from, "127.0.0.1");
    assert_eq!(metadata.to, "host.docker.internal");
    assert_eq!(
        metadata.original_url,
        "http://127.0.0.1:8766/path?q=1#settings"
    );
    assert_eq!(metadata.rewritten_url, rewritten);

    let (rewritten_v6, metadata_v6) =
        rewrite_loopback_url_for_camofox("http://[::1]:8080/path", true, "192.168.1.10");
    assert_eq!(rewritten_v6, "http://192.168.1.10:8080/path");
    assert_eq!(metadata_v6.expect("v6 rewrite").from, "::1");

    let (public_url, public_metadata) = rewrite_loopback_url_for_camofox(
        "https://example.com:8443/path?q=1#top",
        true,
        "host.docker.internal",
    );
    assert_eq!(public_url, "https://example.com:8443/path?q=1#top");
    assert!(public_metadata.is_none());
}

#[test]
fn browser_url_secret_exfiltration_guard_blocks_sensitive_query_params() {
    let err = validate_url_does_not_exfiltrate_secret(
        "https://example.com/callback?api_key=sk-abcdef1234567890",
    )
    .expect_err("api key should be blocked");
    assert!(err.to_string().contains("api_key"));
    assert!(err.to_string().contains("API key or token"));

    let err = validate_url_does_not_exfiltrate_secret(
        "https://openrouter.ai/callback?token=or-abcdef1234567890",
    )
    .expect_err("token should be blocked");
    assert!(err.to_string().contains("token"));

    validate_url_does_not_exfiltrate_secret("https://example.com/search?q=api_key docs")
        .expect("normal search URL should be allowed");
}

#[test]
fn browser_observation_redaction_removes_secret_values() {
    let redacted = redact_browser_observation(
        "Dashboard api_key = FAKESECRETVALUE1234567890 token: ghp_fakeToken1234567890 Authorization: Bearer abcdefghijklmnop",
    );
    assert!(!redacted.contains("FAKESECRETVALUE1234567890"));
    assert!(!redacted.contains("ghp_fakeToken1234567890"));
    assert!(!redacted.contains("abcdefghijklmnop"));
    assert!(redacted.contains("Dashboard"));
    assert!(redacted.contains("[REDACTED]"));
}

#[test]
fn browser_cloud_fallback_response_preserves_local_success_with_metadata() {
    let local = json!({
        "status": "navigated",
        "url": "https://example.com",
        "features": {"local": true}
    })
    .to_string();
    let rendered = browser_fallback_response(local, "BrowserUseProvider", "401 Unauthorized");
    let value: Value = serde_json::from_str(&rendered).expect("fallback json");

    assert_eq!(value["status"], "navigated");
    assert_eq!(value["fallback_from_cloud"], true);
    assert_eq!(value["fallback_provider"], "BrowserUseProvider");
    assert_eq!(value["fallback_reason"], "401 Unauthorized");
    assert_eq!(value["features"]["local"], true);
}

#[test]
fn browser_cdp_override_bypasses_auto_cloud_provider_detection() {
    let _scope = EnvScope::new();
    std::env::set_var("BROWSER_USE_API_KEY", "direct-key");
    assert_eq!(browser_backend_choice_from_env(), "browser-use");

    std::env::set_var("CHROME_CDP_URL", "ws://host:9222/devtools/browser/abc");
    assert_eq!(browser_backend_choice_from_env(), "cdp");

    std::env::set_var("HERMES_BROWSER_BACKEND", "browser-use");
    assert_eq!(browser_backend_choice_from_env(), "browser-use");
}

#[test]
fn browser_use_config_prefers_direct_key_unless_gateway_is_requested() {
    let _scope = EnvScope::new();
    std::env::set_var("BROWSER_USE_API_KEY", "direct-key");
    std::env::set_var("HERMES_ENABLE_NOUS_MANAGED_TOOLS", "1");
    std::env::set_var("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    std::env::set_var("BROWSER_USE_GATEWAY_URL", "http://127.0.0.1:3009/");
    std::env::set_var("HERMES_TASK_ID", "task-browser-use");

    let cfg = BrowserUseConfig::from_env().expect("browser use direct config");

    assert_eq!(cfg.api_key, "direct-key");
    assert_eq!(cfg.base_url(), BROWSER_USE_BASE_URL_DEFAULT);
    assert!(!cfg.managed_mode());
    assert_eq!(cfg.task_id, "task-browser-use");
}

#[test]
fn browser_use_config_honors_browser_use_gateway_preference() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::fs::write(
        home.path().join("config.yaml"),
        "browser:\n  cloud_provider: browser-use\n  use_gateway: true\n",
    )
    .expect("write config");
    std::env::set_var("HERMES_HOME", home.path());
    std::env::set_var("BROWSER_USE_API_KEY", "direct-key");
    std::env::set_var("HERMES_ENABLE_NOUS_MANAGED_TOOLS", "1");
    std::env::set_var("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    std::env::set_var("BROWSER_USE_GATEWAY_URL", "http://127.0.0.1:3009/");

    let cfg = BrowserUseConfig::from_env().expect("browser use managed config");

    assert_eq!(cfg.api_key, "nous-token");
    assert_eq!(cfg.base_url(), "http://127.0.0.1:3009");
    assert!(cfg.managed_mode());
}

#[test]
fn browser_use_availability_accepts_expired_cached_nous_token() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::fs::write(
        home.path().join("auth.json"),
        serde_json::to_vec_pretty(&json!({
            "providers": {"nous": {
                "access_token": "expired-but-present",
                "expires_at": "2000-01-01T00:00:00Z",
            }}
        }))
        .expect("auth json serializes"),
    )
    .expect("write auth.json");
    std::env::set_var("HERMES_HOME", home.path());
    std::env::set_var("HERMES_ENABLE_NOUS_MANAGED_TOOLS", "1");

    assert!(BrowserUseConfig::is_configured_from_env_or_managed());
    assert_eq!(browser_backend_choice_from_env(), "browser-use");
}

#[test]
fn browser_use_payload_and_idempotency_rules_match_provider_contract() {
    let cfg = BrowserUseConfig {
        api_key: "key".into(),
        base_url: BROWSER_USE_BASE_URL_DEFAULT.into(),
        managed_mode: true,
        task_id: "task".into(),
    };

    assert_eq!(browser_use_session_payload(false), json!({}));
    assert_eq!(
        browser_use_session_payload(true),
        json!({"timeout": 5, "proxyCountryCode": "us"})
    );
    assert_eq!(
        browser_use_headers(&cfg, Some("browser-use-session-create:abc")),
        vec![
            ("Content-Type", "application/json".to_string()),
            ("X-Browser-Use-API-Key", "key".to_string()),
            (
                "X-Idempotency-Key",
                "browser-use-session-create:abc".to_string()
            ),
        ]
    );
    assert!(browser_use_should_preserve_pending_create_key(
        reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        ""
    ));
    assert!(browser_use_should_preserve_pending_create_key(
        reqwest::StatusCode::CONFLICT,
        r#"{"error":{"message":"Managed Browser Use session creation is already in progress"}}"#
    ));
    assert!(!browser_use_should_preserve_pending_create_key(
        reqwest::StatusCode::BAD_REQUEST,
        r#"{"error":{"message":"bad request"}}"#
    ));
}

#[tokio::test]
async fn managed_browser_session_reuses_attempt_id_until_creation_is_rejected() {
    use std::sync::atomic::AtomicUsize;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::start().await;
    let attempts = AtomicUsize::new(0);
    let cdp_url = "ws://127.0.0.1:9/cdp-fixture";
    Mock::given(method("POST"))
        .and(path("/browsers"))
        .and(header("X-Browser-Use-API-Key", "fixture-key"))
        .and(body_json(json!({"timeout":5,"proxyCountryCode":"us"})))
        .respond_with(
            move |_: &Request| match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(503).set_body_string("fixture service unavailable"),
                1 => ResponseTemplate::new(409).set_body_json(
                    json!({"error":{"message":"Managed session creation already in progress"}}),
                ),
                2 => ResponseTemplate::new(400).set_body_string("fixture request rejected"),
                3 => ResponseTemplate::new(409).set_body_string("fixture unknown conflict"),
                4 => ResponseTemplate::new(201).set_body_string("{"),
                5 => ResponseTemplate::new(201).set_body_json(json!({"cdpUrl":cdp_url})),
                6 => ResponseTemplate::new(201).set_body_json(json!({"id":"fixture"})),
                _ => ResponseTemplate::new(201)
                    .set_body_json(json!({"id":"fixture","cdpUrl":cdp_url})),
            },
        )
        .expect(8)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/browsers/fixture"))
        .and(header("X-Browser-Use-API-Key", "fixture-key"))
        .and(body_json(json!({"action":"stop"})))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let mut backend = BrowserUseBrowserBackend::new(BrowserUseConfig {
        api_key: "fixture-key".into(),
        base_url: server.uri(),
        managed_mode: true,
        task_id: "fixture-task".into(),
    });
    backend.client = reqwest::Client::builder().no_proxy().build().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        for (context, detail) in [
            ("503", "fixture service unavailable"),
            ("409", "already in progress"),
            ("400", "fixture request rejected"),
            ("409", "fixture unknown conflict"),
            ("Failed to parse Browser Use response:", "EOF"),
            ("Browser Use response", "missing session id"),
            ("Browser Use response", "missing cdpUrl"),
        ] {
            let result = backend.session_cdp_url().await;
            assert!(
                matches!(&result, Err(ToolError::ExecutionFailed(message))
                    if message.contains(context) && message.contains(detail)),
                "{result:?}",
            );
            assert!(backend.session.lock().await.is_none());
        }
        assert_eq!(backend.session_cdp_url().await.unwrap(), cdp_url);
        assert_eq!(backend.session_cdp_url().await.unwrap(), cdp_url);
        assert!(backend.close_active_session().await.unwrap());
        assert!(!backend.close_active_session().await.unwrap());
    })
    .await
    .expect("managed session lifecycle deadline");

    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 9);
    let key = |index: usize| {
        requests[index]
            .headers
            .get("x-idempotency-key")
            .expect("create idempotency key")
    };
    assert_eq!(key(0), key(1));
    assert_eq!(key(1), key(2));
    assert_ne!(key(2), key(3));
    assert_ne!(key(3), key(4));
    assert_eq!(key(4), key(5));
    // A parseable reply completes an attempt even when its fields are incomplete.
    assert_ne!(key(5), key(6));
    assert_ne!(key(6), key(7));
    assert!(requests[8].headers.get("x-idempotency-key").is_none());
    server.verify().await;
}

#[tokio::test]
async fn browser_use_create_session_sends_managed_gateway_contract() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let addr = listener.local_addr().expect("server addr");
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 1024];
        loop {
            let n = stream.read(&mut tmp).await.expect("read request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let text = String::from_utf8_lossy(&buf);
            if text.contains("\r\n\r\n") && text.contains(r#""proxyCountryCode":"us""#) {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buf).to_string();
        let _ = tx.send(request);
        let body =
            r#"{"id":"bu_local_session_1","connectUrl":"wss://browser-use.example/session"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nx-external-call-id: call-browser-use-1\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write response");
    });

    let cfg = BrowserUseConfig {
        api_key: "nous-token".into(),
        base_url: format!("http://{addr}"),
        managed_mode: true,
        task_id: "task-browser-use-managed".into(),
    };
    let backend = BrowserUseBrowserBackend::new(cfg);
    let session = backend.create_session().await.expect("create session");
    let request = rx.await.expect("captured request").to_ascii_lowercase();

    assert!(request.starts_with("post /browsers "));
    assert!(request.contains("x-browser-use-api-key: nous-token"));
    assert!(request.contains("x-idempotency-key: browser-use-session-create:"));
    assert!(request.contains(r#""timeout":5"#));
    assert!(request.contains(r#""proxycountrycode":"us""#));
    assert_eq!(session.bb_session_id, "bu_local_session_1");
    assert_eq!(session.cdp_url, "wss://browser-use.example/session");
}

#[tokio::test]
async fn browser_use_close_session_sends_stop_patch() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let addr = listener.local_addr().expect("server addr");
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 1024];
        loop {
            let n = stream.read(&mut tmp).await.expect("read request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let text = String::from_utf8_lossy(&buf);
            if text.contains("\r\n\r\n") && text.contains(r#""action":"stop""#) {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buf).to_string();
        let _ = tx.send(request);
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("write response");
    });

    let cfg = BrowserUseConfig {
        api_key: "direct-key".into(),
        base_url: format!("http://{addr}"),
        managed_mode: false,
        task_id: "task-browser-use-close".into(),
    };
    let backend = BrowserUseBrowserBackend::new(cfg);

    assert!(BrowserUseBrowserBackend::request_close(
        &backend.client,
        &backend.config,
        "bu_local_session_close"
    )
    .await
    .expect("close session"));
    let request = rx.await.expect("captured request").to_ascii_lowercase();
    assert!(request.starts_with("patch /browsers/bu_local_session_close "));
    assert!(request.contains("x-browser-use-api-key: direct-key"));
    assert!(request.contains(r#""action":"stop""#));
}

#[test]
fn browser_backend_choice_accepts_browser_use_env_and_config() {
    let _scope = EnvScope::new();
    std::env::set_var("BROWSER_CLOUD_PROVIDER", "browser_use");
    assert_eq!(browser_backend_choice_from_env(), "browser-use");

    std::env::remove_var("BROWSER_CLOUD_PROVIDER");
    let home = tempfile::tempdir().expect("temp hermes home");
    std::fs::write(
        home.path().join("config.yaml"),
        "browser:\n  cloud_provider: managed-browser\n",
    )
    .expect("write config");
    std::env::set_var("HERMES_HOME", home.path());
    assert_eq!(browser_backend_choice_from_env(), "browser-use");
}

#[test]
fn browser_backend_choice_accepts_firecrawl_env_and_config() {
    let _scope = EnvScope::new();
    std::env::set_var("BROWSER_CLOUD_PROVIDER", "firecrawl");
    assert_eq!(browser_backend_choice_from_env(), "firecrawl");

    std::env::remove_var("BROWSER_CLOUD_PROVIDER");
    std::env::set_var("FIRECRAWL_API_KEY", "fc-key");
    assert_eq!(browser_backend_choice_from_env(), "cdp");

    std::env::remove_var("FIRECRAWL_API_KEY");
    let home = tempfile::tempdir().expect("temp hermes home");
    std::fs::write(
        home.path().join("config.yaml"),
        "browser:\n  cloud_provider: firecrawl\n",
    )
    .expect("write config");
    std::env::set_var("HERMES_HOME", home.path());
    assert_eq!(browser_backend_choice_from_env(), "firecrawl");
}

#[test]
fn firecrawl_browser_config_from_env_matches_provider_contract() {
    let _scope = EnvScope::new();
    std::env::set_var("FIRECRAWL_API_KEY", "fc-key");
    std::env::set_var("FIRECRAWL_API_URL", "https://firecrawl.example.com/");
    std::env::set_var("FIRECRAWL_BROWSER_TTL", "900");
    std::env::set_var("HERMES_TASK_ID", "task-firecrawl");

    let cfg = FirecrawlBrowserConfig::from_env().expect("firecrawl config");

    assert_eq!(cfg.api_key, "fc-key");
    assert_eq!(cfg.base_url(), "https://firecrawl.example.com");
    assert_eq!(cfg.ttl_secs, 900);
    assert_eq!(cfg.task_id, "task-firecrawl");
    assert_eq!(firecrawl_browser_session_payload(&cfg), json!({"ttl": 900}));
}

#[tokio::test]
async fn firecrawl_browser_create_session_sends_v2_browser_contract() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let addr = listener.local_addr().expect("server addr");
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 1024];
        loop {
            let n = stream.read(&mut tmp).await.expect("read request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let text = String::from_utf8_lossy(&buf);
            if text.contains("\r\n\r\n") && text.contains(r#""ttl":450"#) {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buf).to_string();
        let _ = tx.send(request);
        let body = r#"{"id":"fc_session_1","cdpUrl":"wss://firecrawl.example/session"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write response");
    });

    let cfg = FirecrawlBrowserConfig {
        api_key: "fc-key".into(),
        base_url: format!("http://{addr}"),
        ttl_secs: 450,
        task_id: "task-firecrawl-create".into(),
    };
    let backend = FirecrawlBrowserBackend::new(cfg);
    let session = backend.create_session().await.expect("create session");
    let request = rx.await.expect("captured request").to_ascii_lowercase();

    assert!(request.starts_with("post /v2/browser "));
    assert!(request.contains("authorization: bearer fc-key"));
    assert!(request.contains("content-type: application/json"));
    assert!(request.contains(r#""ttl":450"#));
    assert_eq!(session.bb_session_id, "fc_session_1");
    assert_eq!(session.cdp_url, "wss://firecrawl.example/session");
}

#[tokio::test]
async fn firecrawl_browser_close_session_uses_delete_endpoint() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let addr = listener.local_addr().expect("server addr");
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 1024];
        loop {
            let n = stream.read(&mut tmp).await.expect("read request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buf).to_string();
        let _ = tx.send(request);
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("write response");
    });

    let cfg = FirecrawlBrowserConfig {
        api_key: "fc-key".into(),
        base_url: format!("http://{addr}"),
        ttl_secs: 300,
        task_id: "task-firecrawl-close".into(),
    };
    let backend = FirecrawlBrowserBackend::new(cfg);

    assert!(FirecrawlBrowserBackend::request_close(
        &backend.client,
        &backend.config,
        "fc_session_close"
    )
    .await
    .expect("close session"));
    let request = rx.await.expect("captured request").to_ascii_lowercase();
    assert!(request.starts_with("delete /v2/browser/fc_session_close "));
    assert!(request.contains("authorization: bearer fc-key"));
}

#[test]
fn browserbase_config_from_env_normalizes_base_url_and_timeout() {
    let _scope = EnvScope::new();
    std::env::set_var("BROWSERBASE_API_KEY", "bb-key");
    std::env::set_var("BROWSERBASE_PROJECT_ID", "proj");
    std::env::set_var("BROWSERBASE_BASE_URL", "https://proxy.example.com/");
    std::env::set_var("BROWSERBASE_SESSION_TIMEOUT", "30000");
    std::env::set_var("HERMES_TASK_ID", "task-42");

    let cfg = BrowserbaseConfig::from_env().expect("browserbase config");

    assert_eq!(cfg.api_key, "bb-key");
    assert_eq!(cfg.project_id, "proj");
    assert_eq!(cfg.base_url(), "https://proxy.example.com");
    assert_eq!(
        cfg.session_timeout_secs,
        Some(BROWSERBASE_MAX_SESSION_TIMEOUT_SECS)
    );
    assert_eq!(cfg.task_id, "task-42");
}

#[test]
fn browserbase_payload_matches_provider_feature_knobs() {
    let mut cfg = BrowserbaseConfig::new("key".into(), "proj".into());
    cfg.session_timeout_secs = Some(120);
    cfg.advanced_stealth = true;

    assert_eq!(
        browserbase_session_payload(&cfg, false, false),
        json!({
            "projectId": "proj",
            "keepAlive": true,
            "timeout": 120,
            "proxies": true,
            "browserSettings": {"advancedStealth": true},
        })
    );
    assert_eq!(
        browserbase_session_payload(&cfg, true, true),
        json!({
            "projectId": "proj",
            "timeout": 120,
            "browserSettings": {"advancedStealth": true},
        })
    );
}

#[test]
fn browser_backend_choice_prefers_explicit_provider_then_browserbase_creds() {
    let _scope = EnvScope::new();
    assert_eq!(browser_backend_choice_from_env(), "cdp");

    std::env::set_var("BROWSERBASE_API_KEY", "bb-key");
    std::env::set_var("BROWSERBASE_PROJECT_ID", "proj");
    assert_eq!(browser_backend_choice_from_env(), "browserbase");

    std::env::set_var("HERMES_BROWSER_BACKEND", "camofox");
    assert_eq!(browser_backend_choice_from_env(), "camofox");

    std::env::set_var("BROWSER_CLOUD_PROVIDER", "browserbase");
    assert_eq!(browser_backend_choice_from_env(), "camofox");
}

#[test]
fn browser_backend_choice_accepts_browser_cloud_provider() {
    let _scope = EnvScope::new();
    std::env::set_var("BROWSER_CLOUD_PROVIDER", "browserbase");
    assert_eq!(browser_backend_choice_from_env(), "browserbase");
}

#[test]
fn browser_cdp_open_timeout_uses_first_open_floor_and_env_ceiling() {
    let _scope = EnvScope::new();

    std::env::set_var("HERMES_BROWSER_COMMAND_TIMEOUT_SECONDS", "30");
    assert_eq!(
        cdp_open_timeout(true),
        std::time::Duration::from_secs(MIN_FIRST_CDP_OPEN_TIMEOUT_SECS)
    );
    assert_eq!(
        cdp_open_timeout(false),
        std::time::Duration::from_secs(MIN_CDP_OPEN_TIMEOUT_SECS)
    );

    std::env::set_var("HERMES_BROWSER_COMMAND_TIMEOUT_SECONDS", "180");
    assert_eq!(cdp_open_timeout(true), std::time::Duration::from_secs(180));
    assert_eq!(cdp_open_timeout(false), std::time::Duration::from_secs(180));
}

#[test]
fn browser_cdp_timeout_error_includes_actionable_hints() {
    let rendered = format_cdp_timeout_error(
        "Page.navigate",
        "http://127.0.0.1:9222",
        std::time::Duration::from_secs(120),
    );

    assert!(rendered.contains("timed out after 120 seconds"));
    assert!(rendered.contains("http://127.0.0.1:9222"));
    assert!(rendered.contains("--remote-debugging-port=9222"));
    assert!(rendered.contains("first browser open"));
}

#[test]
fn browser_cdp_command_error_includes_sandbox_hint_when_relevant() {
    let err = format_cdp_command_error(
        "Page.navigate",
        "http://127.0.0.1:9222",
        ToolError::ExecutionFailed("No usable sandbox!".to_string()),
    );
    let rendered = err.to_string();

    assert!(rendered.contains("No usable sandbox"));
    assert!(rendered.contains("--no-sandbox,--disable-dev-shm-usage"));
}

#[tokio::test]
async fn browser_cdp_timeout_path_surfaces_endpoint_and_hints() {
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.expect("accept");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    });

    let backend = CdpBrowserBackend::new(format!("http://{addr}"));
    let err = backend
        .cdp_call(
            "Page.navigate",
            json!({"url": "https://example.com"}),
            &[],
            std::time::Duration::from_millis(25),
        )
        .await
        .expect_err("timeout");
    let rendered = err.to_string();

    assert!(rendered.contains("timed out after 0.025 seconds"));
    assert!(rendered.contains(&addr.to_string()));
    assert!(rendered.contains("--remote-debugging-port=9222"));
}

#[tokio::test]
async fn browser_navigate_failure_is_labeled_failed_to_open() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);

    let backend = CdpBrowserBackend::new(format!("http://{addr}"));
    let err = backend
        .navigate("https://example.com")
        .await
        .expect_err("closed CDP endpoint");
    let rendered = err.to_string();

    assert!(rendered.contains("Failed to open https://example.com"));
    assert!(rendered.contains("--remote-debugging-port=9222"));
    assert!(!backend.first_navigation.load(Ordering::SeqCst));
    // Nothing reached the page, so there was nothing to clear.
    assert!(!rendered.contains("retired"), "{rendered}");
    assert!(!backend.retired.load(Ordering::SeqCst));
}

#[tokio::test]
async fn explicit_browserbase_without_credentials_fails_at_runtime() {
    let _scope = EnvScope::new();
    std::env::set_var("HERMES_BROWSER_BACKEND", "browserbase");
    let backend = browser_backend_from_env();
    let err = backend.navigate("https://example.com").await.unwrap_err();
    assert!(err
        .to_string()
        .contains("BROWSERBASE_API_KEY and BROWSERBASE_PROJECT_ID"));
}

#[tokio::test]
async fn configured_browserbase_without_credentials_fails_at_runtime() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::fs::write(
        home.path().join("config.yaml"),
        "browser:\n  cloud_provider: browserbase\n",
    )
    .expect("write config");
    std::env::set_var("HERMES_HOME", home.path());

    let backend = browser_backend_from_env();
    let err = backend.navigate("https://example.com").await.unwrap_err();
    assert!(err
        .to_string()
        .contains("BROWSERBASE_API_KEY and BROWSERBASE_PROJECT_ID"));
}

/// Frames a fixture WebSocket sends back for one command, after an unrelated
/// event and a reply to another id. A `{"delay_ms": n}` frame waits instead of
/// being sent. `None` leaves the command unanswered.
pub(crate) type CdpResponder = std::sync::Arc<dyn Fn(&Value) -> Option<Vec<Value>> + Send + Sync>;

/// The response to `command` carrying `result`, routed back to the same
/// flattened session.
fn cdp_result(command: &Value, result: Value) -> Value {
    let mut reply = json!({"id": command["id"], "result": result});
    if let Some(session_id) = command.get("sessionId") {
        reply["sessionId"] = session_id.clone();
    }
    reply
}

fn answer_all(result: Value) -> CdpResponder {
    std::sync::Arc::new(move |command| Some(vec![cdp_result(command, result.clone())]))
}

/// Loopback WebSocket that accepts any number of connections and records
/// each command it receives with the index of its connection.
pub(crate) async fn spawn_cdp_websocket(
    responder: CdpResponder,
) -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<(usize, Value)>,
) {
    spawn_cdp_websocket_recording(responder, |_| true).await
}

/// [`spawn_cdp_websocket`], recording only the commands `record` accepts.
async fn spawn_cdp_websocket_recording(
    responder: CdpResponder,
    record: fn(&Value) -> bool,
) -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<(usize, Value)>,
) {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind websocket");
    let addr = listener.local_addr().expect("websocket addr");
    let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut next_index = 0;
        while let Ok((stream, _)) = listener.accept().await {
            let index = next_index;
            next_index += 1;
            let responder = responder.clone();
            let command_tx = command_tx.clone();
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream)
                    .await
                    .expect("websocket handshake");
                while let Some(Ok(frame)) = socket.next().await {
                    let text = match frame {
                        Message::Text(text) => text,
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    let command: Value = serde_json::from_str(text.as_str()).expect("command json");
                    if record(&command) {
                        let _ = command_tx.send((index, command.clone()));
                    }
                    let Some(frames) = responder(&command) else {
                        continue;
                    };
                    let preamble = [
                        json!({"method": "Page.frameNavigated", "params": {"frame": {"id": "F1"}}}),
                        json!({"id": 9_999, "result": {"stale": true}}),
                    ];
                    for message in preamble.into_iter().chain(frames) {
                        if let Some(ms) = message["delay_ms"].as_u64() {
                            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                            continue;
                        }
                        if socket
                            .send(Message::text(message.to_string()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            });
        }
    });
    (addr, command_rx)
}

/// Loopback stand-in for a local Chrome: `/json/version` gives the browser
/// WebSocket, whose first page answers through `page` once attached. Only
/// the page's commands are recorded.
async fn spawn_local_cdp(
    page: CdpResponder,
) -> (
    wiremock::MockServer,
    tokio::sync::mpsc::UnboundedReceiver<(usize, Value)>,
) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let (ws_addr, commands) = spawn_cdp_websocket_recording(attachable_browser(page), |command| {
        command.get("sessionId").is_some()
    })
    .await;
    let http = MockServer::builder().start().await;
    Mock::given(method("GET"))
        .and(path("/json/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"webSocketDebuggerUrl": format!("ws://{ws_addr}/devtools/browser/B")}),
        ))
        .mount(&http)
        .await;
    (http, commands)
}

/// A browser endpoint that lists a service worker before its first page, as
/// Chrome can, attaches to that page as session `S1` and passes every other
/// command to `page`.
fn attachable_browser(page: CdpResponder) -> CdpResponder {
    std::sync::Arc::new(move |command: &Value| match command["method"].as_str() {
        Some("Target.getTargets") => Some(vec![cdp_result(
            command,
            json!({"targetInfos": [
                {"targetId": "SW", "type": "service_worker"},
                {"targetId": "P1", "type": "page"},
            ]}),
        )]),
        Some("Target.attachToTarget") => {
            Some(vec![cdp_result(command, json!({"sessionId": "S1"}))])
        }
        _ => page(command),
    })
}

/// Every command recorded so far, without its connection index.
pub(crate) fn drain_commands(
    commands: &mut tokio::sync::mpsc::UnboundedReceiver<(usize, Value)>,
) -> Vec<Value> {
    std::iter::from_fn(|| commands.try_recv().ok().map(|(_, command)| command)).collect()
}

#[tokio::test]
async fn cdp_command_sends_over_websocket_and_returns_matching_result() {
    let (http, mut commands) = spawn_local_cdp(answer_all(
        json!({"result": {"type": "number", "value": 2}}),
    ))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let result = backend
        .cdp_command("Runtime.evaluate", json!({"expression": "1 + 1"}))
        .await
        .expect("cdp result");

    assert_eq!(result, json!({"result": {"type": "number", "value": 2}}));
    let (_, command) = commands.recv().await.expect("command reached the browser");
    assert_eq!(command["method"], "Runtime.evaluate");
    assert_eq!(command["params"], json!({"expression": "1 + 1"}));
    assert!(command["id"].is_u64());
}

#[tokio::test]
async fn cdp_command_maps_protocol_error_to_tool_error() {
    let (http, _commands) = spawn_local_cdp(std::sync::Arc::new(|command: &Value| {
        Some(vec![json!({
            "id": command["id"],
            "error": {"code": -32_000, "message": "Cannot navigate to invalid URL"},
        })])
    }))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let err = backend
        .cdp_command("Page.navigate", json!({"url": "nonsense"}))
        .await
        .expect_err("cdp error");
    let rendered = err.to_string();

    assert!(rendered.contains("Cannot navigate to invalid URL"));
    assert!(rendered.contains("-32000"));
    assert!(rendered.contains("Page.navigate"));
}

#[tokio::test]
async fn cdp_command_without_page_target_fails() {
    let (ws_addr, _commands) = spawn_cdp_websocket(std::sync::Arc::new(|command: &Value| {
        Some(vec![cdp_result(
            command,
            json!({"targetInfos": [{"targetId": "SW", "type": "service_worker"}]}),
        )])
    }))
    .await;
    let backend = CdpBrowserBackend::new(format!("ws://{ws_addr}/devtools/browser/B"));

    let err = backend
        .cdp_command("Runtime.evaluate", json!({"expression": "1"}))
        .await
        .expect_err("no page target");

    assert!(err.to_string().contains("has no page target"), "{err}");
}

/// A loopback address with nothing listening on it.
async fn closed_addr() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    listener.local_addr().expect("addr")
}

/// Fail when `rendered` quotes the user info, path or query of a CDP endpoint.
fn assert_no_endpoint_secret(rendered: &str) {
    for secret in ["cdp-user", "cdp-pass", "cdp-path-secret", "cdp-secret"] {
        assert!(!rendered.contains(secret), "{rendered}");
    }
}

#[tokio::test]
async fn local_cdp_http_endpoint_secret_stays_out_of_errors() {
    let closed = closed_addr().await;
    let backend = CdpBrowserBackend::new(format!(
        "http://cdp-user:cdp-pass@{closed}/cdp-path-secret?token=cdp-secret"
    ));
    let err = backend
        .navigate("https://example.com")
        .await
        .expect_err("closed CDP endpoint");
    let rendered = err.to_string();
    assert!(rendered.contains(&format!("http://{closed}")), "{rendered}");
    assert_no_endpoint_secret(&rendered);

    let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let silent_addr = silent.local_addr().expect("addr");
    tokio::spawn(async move {
        let (_stream, _) = silent.accept().await.expect("accept");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    });
    let backend = CdpBrowserBackend::new(format!(
        "http://cdp-user:cdp-pass@{silent_addr}/cdp-path-secret?token=cdp-secret"
    ));
    let err = backend
        .cdp_call(
            "Runtime.evaluate",
            json!({"expression": "1"}),
            &[],
            std::time::Duration::from_millis(25),
        )
        .await
        .expect_err("timeout");
    let rendered = err.to_string();
    assert!(
        rendered.contains(&format!("http://{silent_addr}")),
        "{rendered}"
    );
    assert_no_endpoint_secret(&rendered);
}

#[tokio::test]
async fn local_cdp_http_error_does_not_echo_reason_phrase() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut request = [0; 1024];
        let _ = stream.read(&mut request).await.expect("read request");
        stream
            .write_all(b"HTTP/1.1 401 Unauthorized token=cdp-secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("write response");
    });
    let backend = CdpBrowserBackend::new(format!("http://{address}/?token=cdp-secret"));

    let error = backend
        .snapshot()
        .await
        .expect_err("HTTP error")
        .to_string();

    assert!(error.contains("401"), "{error}");
    assert_no_endpoint_secret(&error);
}

#[tokio::test]
async fn local_cdp_websocket_endpoint_secret_stays_out_of_errors() {
    let closed = closed_addr().await;
    let backend = CdpBrowserBackend::new(format!(
        "ws://cdp-user:cdp-pass@{closed}/devtools/browser/cdp-path-secret?token=cdp-secret"
    ));

    let err = backend.snapshot().await.expect_err("closed CDP endpoint");

    let rendered = err.to_string();
    assert!(rendered.contains(&format!("ws://{closed}")), "{rendered}");
    assert_no_endpoint_secret(&rendered);
}

#[tokio::test]
async fn local_cdp_websocket_endpoint_runs_commands_on_the_first_page() {
    let (ws_addr, mut commands) = spawn_cdp_websocket(remote_browser(
        |_| json!({"result": {"type": "number", "value": 2}}),
    ))
    .await;
    let backend = CdpBrowserBackend::new(format!("ws://{ws_addr}/devtools/browser/B"));

    let result = backend
        .cdp_command("Runtime.evaluate", json!({"expression": "1 + 1"}))
        .await
        .expect("cdp result over a WebSocket endpoint");

    assert_eq!(result, json!({"result": {"type": "number", "value": 2}}));
    let sent: Vec<(Value, Value)> = drain_commands(&mut commands)
        .into_iter()
        .map(|command| (command["method"].clone(), command["sessionId"].clone()))
        .collect();
    assert_eq!(
        sent,
        vec![
            (json!("Target.getTargets"), Value::Null),
            (json!("Target.attachToTarget"), Value::Null),
            (json!("Runtime.evaluate"), json!("S1")),
        ]
    );
}

#[tokio::test]
async fn cdp_command_times_out_when_browser_never_answers() {
    let (http, mut commands) = spawn_local_cdp(std::sync::Arc::new(|_: &Value| None)).await;
    let backend = CdpBrowserBackend::new(http.uri());

    let err = backend
        .cdp_call(
            "Runtime.evaluate",
            json!({"expression": "1"}),
            &[],
            std::time::Duration::from_millis(500),
        )
        .await
        .expect_err("silent browser");

    assert!(err.to_string().contains("timed out after 0.500 seconds"));
    let (_, command) = commands.recv().await.expect("command reached the browser");
    assert_eq!(command["method"], "Runtime.evaluate");
}

#[tokio::test]
async fn cdp_navigate_reports_page_navigation_error_text() {
    let (http, _commands) = spawn_local_cdp(answer_all(
        json!({"frameId": "F1", "loaderId": "L1", "errorText": "net::ERR_NAME_NOT_RESOLVED"}),
    ))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let err = backend
        .navigate("https://missing.invalid/")
        .await
        .expect_err("failed navigation");
    let rendered = err.to_string();

    assert!(rendered.contains("Failed to open https://missing.invalid/"));
    assert!(rendered.contains("net::ERR_NAME_NOT_RESOLVED"));
    // about:blank fails the same way, so the page is retired and the error
    // says so.
    assert!(
        rendered.contains("could not be cleared") && rendered.contains("retired"),
        "{rendered}"
    );
}

#[tokio::test]
async fn a_navigation_that_was_never_sent_leaves_the_browser_usable() {
    // The first connection cannot attach, so Page.navigate is never sent.
    let attaches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let browser = attachable_browser(history_after_reset(json!([{"url": "about:blank"}])));
    let (ws_addr, mut commands) = spawn_cdp_websocket_recording(
        Arc::new(move |command: &Value| {
            if command["method"] == "Target.getTargets"
                && attaches.fetch_add(1, Ordering::SeqCst) == 0
            {
                return Some(vec![cdp_result(command, json!({"targetInfos": []}))]);
            }
            browser(command)
        }),
        |command| command.get("sessionId").is_some(),
    )
    .await;
    let http = wiremock::MockServer::builder().start().await;
    wiremock::Mock::given(wiremock::matchers::path("/json/version"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
            json!({"webSocketDebuggerUrl": format!("ws://{ws_addr}/devtools/browser/B")}),
        ))
        .mount(&http)
        .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let err = backend
        .navigate("https://example.com/")
        .await
        .expect_err("no page to attach to")
        .to_string();

    assert!(
        err.contains("no page target") && !err.contains("retired"),
        "{err}"
    );
    assert!(page_methods(&mut commands).is_empty());
    backend
        .navigate("https://example.com/")
        .await
        .expect("the next navigation works");
}

#[tokio::test]
async fn a_failed_navigation_blanks_the_page() {
    // A redirect may have reached an unchecked page before the navigation
    // failed.
    let (http, mut commands) = spawn_local_cdp(Arc::new(|command: &Value| {
        let result = match command["method"].as_str() {
            Some("Page.navigate") if command["params"]["url"] != "about:blank" => {
                json!({"frameId": "F1", "errorText": "net::ERR_CONNECTION_REFUSED"})
            }
            Some("Page.getNavigationHistory") => {
                json!({"currentIndex": 0, "entries": [{"url": "about:blank"}]})
            }
            _ => json!({}),
        };
        Some(vec![cdp_result(command, result)])
    }))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let err = backend
        .navigate("https://example.com/redirect")
        .await
        .expect_err("failed navigation")
        .to_string();

    assert!(
        err.contains("Failed to open https://example.com/redirect: net::ERR_CONNECTION_REFUSED")
            && !err.contains("retired"),
        "{err}"
    );
    let mut expected = vec![(
        json!("Page.navigate"),
        json!("https://example.com/redirect"),
    )];
    expected.extend(blanking_commands());
    assert_eq!(page_methods(&mut commands), expected);
}

#[tokio::test]
async fn cdp_navigate_reports_the_page_it_landed_on() {
    let (http, _commands) = spawn_local_cdp(std::sync::Arc::new(|command: &Value| {
        let result = if command["method"] == "Page.getNavigationHistory" {
            json!({"currentIndex": 1, "entries": [
                {"url": "about:blank"},
                {"url": "http://192.168.1.1/internal"},
            ]})
        } else {
            json!({"frameId": "F1", "loaderId": "L1"})
        };
        Some(vec![cdp_result(command, result)])
    }))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let opened: Value = serde_json::from_str(
        &backend
            .navigate("https://example.com/redirect")
            .await
            .expect("navigated"),
    )
    .expect("navigate json");

    assert_eq!(opened["url"], "http://192.168.1.1/internal");
}

/// The page commands `commands` recorded, as method and URL parameter.
fn page_methods(
    commands: &mut tokio::sync::mpsc::UnboundedReceiver<(usize, Value)>,
) -> Vec<(Value, Value)> {
    drain_commands(commands)
        .into_iter()
        .map(|command| (command["method"].clone(), command["params"]["url"].clone()))
        .collect()
}

/// The command sequence that blanks the page and clears its history.
fn blanking_commands() -> Vec<(Value, Value)> {
    vec![
        (json!("Page.navigate"), json!("about:blank")),
        (json!("Page.resetNavigationHistory"), Value::Null),
        (json!("Page.getNavigationHistory"), Value::Null),
    ]
}

#[tokio::test]
async fn cdp_navigate_blanks_the_page_when_the_landed_page_is_unknown() {
    let (http, mut commands) =
        spawn_local_cdp(answer_all(json!({"frameId": "F1", "loaderId": "L1"}))).await;
    let backend = CdpBrowserBackend::new(http.uri());

    let err = backend
        .navigate("https://example.com/")
        .await
        .expect_err("no history entry");

    assert!(
        err.to_string().contains("could not read the page URL")
            && err.to_string().contains("retired"),
        "{err}"
    );
    let mut expected = vec![
        (json!("Page.navigate"), json!("https://example.com/")),
        (json!("Page.getNavigationHistory"), Value::Null),
    ];
    expected.extend(blanking_commands());
    assert_eq!(page_methods(&mut commands), expected);
}

/// A browser whose history after a reset is `entries`.
fn history_after_reset(entries: Value) -> CdpResponder {
    std::sync::Arc::new(move |command: &Value| {
        let result = if command["method"] == "Page.getNavigationHistory" {
            json!({"currentIndex": 0, "entries": entries.clone()})
        } else {
            json!({})
        };
        Some(vec![cdp_result(command, result)])
    })
}

#[tokio::test]
async fn cdp_blank_page_clears_the_history_so_back_cannot_reopen_the_page() {
    let (http, mut commands) =
        spawn_local_cdp(history_after_reset(json!([{"url": "about:blank"}]))).await;
    let backend = CdpBrowserBackend::new(http.uri());

    backend.blank_page().await.expect("blanked");

    assert_eq!(page_methods(&mut commands), blanking_commands());
}

/// Fail unless `backend` refuses to go back or read the page.
async fn assert_retired(backend: &CdpBrowserBackend) {
    for err in [
        backend
            .go_back()
            .await
            .expect_err("back after a failed clear"),
        backend
            .snapshot()
            .await
            .expect_err("snapshot after a failed clear"),
    ] {
        assert!(
            err.to_string()
                .contains("This browser was retired because a refused page could not be cleared."),
            "{err}"
        );
    }
}

#[tokio::test]
async fn local_browser_refuses_every_command_once_a_page_could_not_be_cleared() {
    // The history still holds the refused page after the reset.
    let (http, mut commands) = spawn_local_cdp(history_after_reset(json!([
        {"url": "http://192.168.1.1/internal"},
        {"url": "about:blank"},
    ])))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());
    let err = backend
        .blank_page()
        .await
        .expect_err("the refused page is still one entry back");
    assert!(
        err.to_string().contains("still holds") && err.to_string().contains("retired"),
        "{err}"
    );
    assert_retired(&backend).await;
    assert_eq!(page_methods(&mut commands), blanking_commands());

    // The browser could not open about:blank.
    let (http, mut commands) = spawn_local_cdp(answer_all(
        json!({"frameId": "F1", "errorText": "net::ERR_ABORTED"}),
    ))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());
    let err = backend
        .blank_page()
        .await
        .expect_err("blank navigation failed");
    assert!(err.to_string().contains("ERR_ABORTED"), "{err}");
    assert_retired(&backend).await;
    assert_eq!(
        page_methods(&mut commands),
        [(json!("Page.navigate"), json!("about:blank"))]
    );
}

/// A page that refuses the first `refusals` of each command other than
/// `Page.navigate` with `CDP_NOT_ATTACHED`, as Chrome does whilst the page is
/// between documents. Its history holds a redirect target, or only
/// `about:blank` after navigating there.
fn reattaching_browser(refusals: usize) -> CdpResponder {
    let seen = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
        String,
        usize,
    >::new()));
    let blank = Arc::new(std::sync::atomic::AtomicBool::new(false));
    Arc::new(move |command: &Value| {
        let method = command["method"].as_str().unwrap_or_default().to_string();
        if method == "Page.navigate" {
            blank.store(command["params"]["url"] == "about:blank", Ordering::SeqCst);
            return Some(vec![cdp_result(command, json!({"frameId": "F1"}))]);
        }
        let mut seen = seen.lock().unwrap();
        let count = seen.entry(method.clone()).or_default();
        *count += 1;
        if *count <= refusals {
            return Some(vec![json!({
                "id": command["id"],
                "sessionId": command["sessionId"],
                "error": {"code": -32_000, "message": CDP_NOT_ATTACHED},
            })]);
        }
        let result = match method.as_str() {
            "Page.getNavigationHistory" if blank.load(Ordering::SeqCst) => {
                json!({"currentIndex": 0, "entries": [{"url": "about:blank"}]})
            }
            "Page.getNavigationHistory" => json!({"currentIndex": 1, "entries": [
                {"url": "about:blank"},
                {"url": "http://192.168.1.1/landed"},
            ]}),
            _ => json!({}),
        };
        Some(vec![cdp_result(command, result)])
    })
}

#[tokio::test]
async fn page_commands_are_resent_whilst_the_page_reattaches() {
    let (http, mut commands) = spawn_local_cdp(reattaching_browser(3)).await;
    let backend = CdpBrowserBackend::new(http.uri());

    let opened: Value = serde_json::from_str(
        &backend
            .navigate("https://example.com/redirect")
            .await
            .expect("navigated"),
    )
    .expect("navigate json");
    backend.blank_page().await.expect("blanked");

    assert_eq!(opened["url"], "http://192.168.1.1/landed");
    let sent = drain_commands(&mut commands);
    let count = |method: &str| sent.iter().filter(|c| c["method"] == method).count();
    // 3 refusals and an answer for the landed URL, then one for the check.
    assert_eq!(count("Page.getNavigationHistory"), 5);
    assert_eq!(count("Page.resetNavigationHistory"), 4);
}

#[tokio::test]
async fn a_page_still_detached_at_the_deadline_fails_navigation_and_retires_the_browser() {
    let (http, _commands) = spawn_local_cdp(reattaching_browser(usize::MAX)).await;
    let backend = CdpBrowserBackend::new(http.uri());
    let started = std::time::Instant::now();

    let err = backend
        .navigate("https://example.com/")
        .await
        .expect_err("the page never reattached")
        .to_string();

    // The history read and then the reset each wait out the deadline.
    assert!(
        started.elapsed() >= 2 * CDP_REATTACH_DEADLINE,
        "{:?}",
        started.elapsed()
    );
    assert!(
        err.contains("could not read the page URL")
            && err.contains(CDP_NOT_ATTACHED)
            && err.contains("retired"),
        "{err}"
    );
    assert_retired(&backend).await;
}

/// A page that refuses every command with `code` and `message`.
fn refusing_page(code: i64, message: &'static str) -> CdpResponder {
    Arc::new(move |command: &Value| {
        Some(vec![json!({
            "id": command["id"],
            "sessionId": command["sessionId"],
            "error": {"code": code, "message": message},
        })])
    })
}

#[tokio::test]
async fn only_history_reads_and_resets_are_resent_whilst_the_page_reattaches() {
    // A refused navigation, script or snapshot might have run, so none is
    // sent again.
    let (http, mut commands) = spawn_local_cdp(refusing_page(-32_000, CDP_NOT_ATTACHED)).await;
    let backend = CdpBrowserBackend::new(http.uri());

    for err in [
        backend.snapshot().await.expect_err("snapshot refused"),
        backend
            .cdp_command("Runtime.evaluate", json!({"expression": "1"}))
            .await
            .expect_err("script refused"),
    ] {
        assert!(err.to_string().contains(CDP_NOT_ATTACHED), "{err}");
    }
    let err = backend
        .navigate("https://example.com/")
        .await
        .expect_err("navigation refused")
        .to_string();

    assert!(
        err.contains(CDP_NOT_ATTACHED) && err.contains("retired"),
        "{err}"
    );
    assert_eq!(
        page_methods(&mut commands),
        [
            (json!("Accessibility.getFullAXTree"), Value::Null),
            (json!("Runtime.evaluate"), Value::Null),
            (json!("Page.navigate"), json!("https://example.com/")),
            (json!("Page.navigate"), json!("about:blank")),
        ]
    );
}

#[tokio::test]
async fn only_the_exact_detached_refusal_is_resent() {
    for (code, message) in [
        (-32_000, "Not attached to an active page: frame detached"),
        (-32_601, CDP_NOT_ATTACHED),
    ] {
        let (http, mut commands) = spawn_local_cdp(refusing_page(code, message)).await;
        let backend = CdpBrowserBackend::new(http.uri());

        let err = backend
            .cdp_command("Page.getNavigationHistory", json!({}))
            .await
            .expect_err("history read refused");

        assert!(err.to_string().contains(message), "{err}");
        assert_eq!(page_methods(&mut commands).len(), 1, "{code} {message}");
    }
}

#[tokio::test]
async fn no_resend_starts_after_the_deadline() {
    // The refusal arrives 10 ms before the deadline, so a resend after the
    // interval would start after it.
    let early_ms = u64::try_from(CDP_REATTACH_DEADLINE.as_millis()).expect("deadline ms") - 10;
    let (addr, mut commands) = spawn_cdp_websocket(Arc::new(move |command: &Value| {
        let mut frames = vec![json!({"delay_ms": early_ms})];
        frames.extend(refusing_page(-32_000, CDP_NOT_ATTACHED)(command)?);
        Some(frames)
    }))
    .await;
    let mut connection = CdpConnection::open(&format!("ws://{addr}"))
        .await
        .unwrap_or_else(|failure| panic!("connect: {}", failure.message()));
    // The clock moves only when every task waits, so the timing is exact.
    tokio::time::pause();

    let outcome = connection
        .call("Page.getNavigationHistory", json!({}), &[])
        .await;

    assert!(
        matches!(&outcome, Err(CdpFailure::Detached(detail)) if detail.contains(CDP_NOT_ATTACHED)),
        "{:?}",
        outcome.map_err(CdpFailure::message)
    );
    assert_eq!(drain_commands(&mut commands).len(), 1);
}

#[tokio::test]
async fn cloud_browser_releases_its_session_once_a_page_could_not_be_cleared() {
    let (backend, api, _commands) =
        browserbase_on(remote_browser(|command| match command["method"].as_str() {
            Some("Page.getNavigationHistory") => json!({"currentIndex": 1, "entries": [
                {"url": "http://192.168.1.1/internal"},
                {"url": "about:blank"},
            ]}),
            _ => json!({}),
        }))
        .await;

    let err = backend
        .blank_page()
        .await
        .expect_err("the refused page is still one entry back");

    assert!(err.to_string().contains("retired"), "{err}");
    assert!(backend.session.lock().await.is_none());
    api.verify().await;
}

#[test]
fn only_a_default_browser_beside_a_local_terminal_is_local() {
    let _scope = EnvScope::new();
    assert!(CdpBrowserBackend::from_env().is_local_backend());
    assert!(CamoFoxBrowserBackend::from_env().is_local_backend());
    assert!(!CdpBrowserBackend::new("http://localhost:9222".into()).is_local_backend());

    // Upstream counts Camofox as local whatever the terminal; here a
    // container or remote terminal makes it remote, as it does plain CDP.
    std::env::set_var("TERMINAL_ENV", "docker");
    assert!(!CdpBrowserBackend::from_env().is_local_backend());
    assert!(!CamoFoxBrowserBackend::from_env().is_local_backend());

    // TERMINAL_BACKEND alone chooses the terminal too.
    std::env::remove_var("TERMINAL_ENV");
    std::env::set_var("TERMINAL_BACKEND", "docker");
    assert!(!CdpBrowserBackend::from_env().is_local_backend());
    assert!(!CamoFoxBrowserBackend::from_env().is_local_backend());
    // A blank TERMINAL_ENV is unset to the loader, which then reads TERMINAL_BACKEND.
    std::env::set_var("TERMINAL_ENV", "  ");
    assert!(!CamoFoxBrowserBackend::from_env().is_local_backend());
    std::env::set_var("TERMINAL_ENV", "local");
    assert!(CamoFoxBrowserBackend::from_env().is_local_backend());

    std::env::remove_var("TERMINAL_BACKEND");
    std::env::set_var("CHROME_CDP_URL", "ws://10.0.0.9:9222/devtools/browser/B");
    assert!(!CdpBrowserBackend::from_env().is_local_backend());
    assert!(!CamoFoxBrowserBackend::from_env().is_local_backend());

    std::env::remove_var("CHROME_CDP_URL");
    std::env::set_var("HERMES_BROWSER_BACKEND", "browserbase");
    std::env::set_var("BROWSERBASE_API_KEY", "bb-key");
    std::env::set_var("BROWSERBASE_PROJECT_ID", "proj");
    assert!(!browser_backend_from_env().is_local_backend());
}

#[tokio::test]
async fn cdp_click_reports_script_exception() {
    let (http, _commands) = spawn_local_cdp(answer_all(json!({
        "result": {"type": "object", "subtype": "error"},
        "exceptionDetails": {
            "text": "Uncaught",
            "exception": {"description": "SyntaxError: '##' is not a valid selector"},
        },
    })))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let err = backend.click("##").await.expect_err("script exception");

    assert!(err.to_string().contains("'##' is not a valid selector"));
}

#[tokio::test]
async fn cdp_click_reports_missing_element() {
    let (http, mut commands) = spawn_local_cdp(answer_all(
        json!({"result": {"type": "string", "value": "not found"}}),
    ))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let err = backend.click("#absent").await.expect_err("missing element");

    assert!(matches!(err, ToolError::NotFound(_)));
    assert!(err.to_string().contains("#absent"));
    let (_, command) = commands.recv().await.expect("command reached the browser");
    let expression = command["params"]["expression"]
        .as_str()
        .expect("expression");
    assert!(expression.contains(r##"document.querySelector("#absent")"##));
}

#[tokio::test]
async fn cdp_screenshot_saves_png_under_hermes_cache() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::env::set_var("HERMES_HOME", home.path());
    let (http, mut commands) = spawn_local_cdp(answer_all(json!({"data": "iVBORw0KGgo="}))).await;
    let backend = CdpBrowserBackend::new(http.uri());

    let raw = backend.screenshot().await.expect("screenshot");
    let value: Value = serde_json::from_str(&raw).expect("screenshot json");

    let path = std::path::PathBuf::from(value["screenshot_path"].as_str().expect("path"));
    assert!(path.starts_with(home.path().join("cache").join("screenshots")));
    assert_eq!(std::fs::read(&path).expect("saved"), b"\x89PNG\r\n\x1a\n");
    assert!(!raw.contains("iVBORw0KGgo="));
    let (_, command) = commands.recv().await.expect("command reached the browser");
    assert_eq!(command["method"], "Page.captureScreenshot");
}

#[tokio::test]
async fn cdp_screenshot_rejects_missing_or_invalid_data() {
    for (reply, reason) in [
        (json!({}), "returned no data"),
        (json!({"data": "not base64!"}), "returned invalid base64"),
    ] {
        let (http, mut commands) = spawn_local_cdp(answer_all(reply)).await;
        let backend = CdpBrowserBackend::new(http.uri());

        let error = backend
            .screenshot()
            .await
            .expect_err("invalid screenshot reply");

        assert!(
            matches!(&error, ToolError::ExecutionFailed(message) if message.contains(reason)),
            "{error}"
        );
        let (_, command) = commands.recv().await.expect("screenshot command");
        assert_eq!(command["method"], "Page.captureScreenshot");
    }
}

#[tokio::test]
async fn cdp_screenshot_accepts_a_reply_larger_than_16_mib() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::env::set_var("HERMES_HOME", home.path());
    let data = "A".repeat(17 * 1024 * 1024);
    let (http, _commands) = spawn_local_cdp(answer_all(json!({"data": data}))).await;
    let backend = CdpBrowserBackend::new(http.uri());

    let raw = backend.screenshot().await.expect("large screenshot");
    let value: Value = serde_json::from_str(&raw).expect("screenshot json");

    let path = value["screenshot_path"].as_str().expect("path");
    let saved = std::fs::metadata(path).expect("saved screenshot").len();
    assert_eq!(saved, (data.len() / 4 * 3) as u64);
}

#[tokio::test]
async fn cdp_screenshot_prunes_screenshots_older_than_a_day() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::env::set_var("HERMES_HOME", home.path());
    let dir = home.path().join("cache").join("screenshots");
    std::fs::create_dir_all(&dir).expect("screenshot dir");
    let hours_ago =
        |hours: u64| std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600);
    let file_aged = |name: &str, modified: std::time::SystemTime| {
        let path = dir.join(name);
        std::fs::File::create(&path)
            .expect("create file")
            .set_modified(modified)
            .expect("set modified time");
        path
    };
    let old = file_aged("browser_screenshot_old.png", hours_ago(25));
    let recent = file_aged("browser_screenshot_recent.png", hours_ago(23));
    let unrelated = file_aged("notes.png", hours_ago(25));
    let (http, _commands) = spawn_local_cdp(answer_all(json!({"data": "iVBORw0KGgo="}))).await;

    let raw = CdpBrowserBackend::new(http.uri())
        .screenshot()
        .await
        .expect("screenshot");

    let value: Value = serde_json::from_str(&raw).expect("screenshot json");
    assert!(std::path::Path::new(value["screenshot_path"].as_str().expect("path")).exists());
    assert!(!old.exists(), "a screenshot older than a day is removed");
    assert!(recent.exists());
    assert!(unrelated.exists());
}

#[tokio::test]
async fn cdp_selector_and_text_are_spliced_as_string_literals() {
    let (http, mut commands) = spawn_local_cdp(answer_all(
        json!({"result": {"type": "string", "value": "typed"}}),
    ))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());
    let selector = "a[title='it\\'s']\n>b";
    let text = "say \"hi\"\\n'\nbye";

    backend.r#type(selector, text).await.expect("typed");
    backend.get_images(Some(selector)).await.expect("images");

    let sent = drain_commands(&mut commands);
    let expressions: Vec<&str> = sent
        .iter()
        .map(|command| {
            command["params"]["expression"]
                .as_str()
                .expect("expression")
        })
        .collect();
    let selector_literal = serde_json::to_string(selector).expect("selector literal");
    let text_literal = serde_json::to_string(text).expect("text literal");
    assert_eq!(expressions.len(), 2);
    assert!(expressions[0].contains(&format!("document.querySelector({selector_literal})")));
    assert!(expressions[0].contains(&format!("el.value = {text_literal};")));
    assert!(expressions[1].contains(&format!("document.querySelectorAll({selector_literal})")));
    assert!(expressions
        .iter()
        .all(|expression| !expression.contains('\n')));
}

#[tokio::test]
async fn cdp_press_sends_key_down_then_key_up() {
    let (http, mut commands) = spawn_local_cdp(answer_all(json!({}))).await;
    let backend = CdpBrowserBackend::new(http.uri());

    for key in ["Enter", "Tab", "ArrowDown", "a"] {
        backend.press(key).await.expect("key press");
    }
    let err = backend.press("NoSuchKey").await.expect_err("unknown key");

    assert!(matches!(err, ToolError::InvalidParams(_)));
    let sent: Vec<Value> = drain_commands(&mut commands)
        .into_iter()
        .inspect(|command| assert_eq!(command["method"], "Input.dispatchKeyEvent"))
        .map(|command| command["params"].clone())
        .collect();
    assert_eq!(
        sent,
        vec![
            json!({"type": "keyDown", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": "\r"}),
            json!({"type": "keyUp", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13}),
            json!({"type": "rawKeyDown", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}),
            json!({"type": "keyUp", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}),
            json!({"type": "rawKeyDown", "key": "ArrowDown", "code": "ArrowDown", "windowsVirtualKeyCode": 40}),
            json!({"type": "keyUp", "key": "ArrowDown", "code": "ArrowDown", "windowsVirtualKeyCode": 40}),
            json!({"type": "keyDown", "key": "a", "text": "a"}),
            json!({"type": "keyUp", "key": "a"}),
        ]
    );
}

#[tokio::test]
async fn cdp_console_read_returns_replayed_messages() {
    let (http, mut commands) = spawn_local_cdp(std::sync::Arc::new(|command: &Value| {
        let mut frames = Vec::new();
        if command["method"] == "Runtime.enable" {
            frames.push(json!({
                "method": "Runtime.executionContextCreated",
                "sessionId": command["sessionId"],
                "params": {"context": {"id": 1}},
            }));
            frames.push(json!({
                "method": "Runtime.consoleAPICalled",
                "sessionId": command["sessionId"],
                "params": {
                    "type": "log",
                    "args": [
                        {"type": "string", "value": "hello"},
                        {"type": "number", "value": 2},
                        {"type": "number", "unserializableValue": "NaN"},
                        {"type": "object", "description": "FixtureObject"},
                        {"type": "undefined"},
                    ],
                },
            }));
            frames.push(json!({
                "method": "Runtime.exceptionThrown",
                "sessionId": command["sessionId"],
                "params": {
                    "exceptionDetails": {"text": "Uncaught", "exception": {"description": "Error: boom"}},
                },
            }));
            for details in [json!({"text": "Uncaught fixture error"}), json!({})] {
                frames.push(json!({
                    "method": "Runtime.exceptionThrown",
                    "sessionId": command["sessionId"],
                    "params": {"exceptionDetails": details},
                }));
            }
        }
        frames.push(cdp_result(command, json!({})));
        Some(frames)
    }))
    .await;
    let backend = CdpBrowserBackend::new(http.uri());

    let raw = backend.console("read").await.expect("console read");
    let value: Value = serde_json::from_str(&raw).expect("console json");

    assert_eq!(value["status"], "console_read");
    assert_eq!(
        value["messages"],
        json!([
            {"type": "log", "text": "hello 2 NaN FixtureObject undefined"},
            {"type": "exception", "text": "Error: boom"},
            {"type": "exception", "text": "Uncaught fixture error"},
            {"type": "exception", "text": "unknown exception"},
        ])
    );
    let methods: Vec<Value> = drain_commands(&mut commands)
        .into_iter()
        .map(|command| command["method"].clone())
        .collect();
    assert_eq!(
        methods,
        vec![json!("Runtime.enable"), json!("Runtime.disable")]
    );
}

/// A remote browser endpoint with one page target that answers through its
/// flattened session; `page` gives each page command's result.
pub(crate) fn remote_browser(page: fn(&Value) -> Value) -> CdpResponder {
    attachable_browser(std::sync::Arc::new(move |command: &Value| {
        if command["sessionId"] == "S1" {
            return Some(vec![cdp_result(command, page(command))]);
        }
        Some(vec![json!({
            "id": command["id"],
            "error": {"code": -32_601, "message": "not attached to a page"},
        })])
    }))
}

/// Vendor API stub that creates one session whose CDP URL is `cdp_url`.
// The mock servers in these tests are not pooled: a cloud backend dropped
// after its server releases its session, and that request must find the
// port closed rather than a pooled server another test has taken.
async fn vendor_api(route: &str, cdp_url: String) -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"id": "vendor_session_1", "connectUrl": cdp_url, "cdpUrl": cdp_url}),
        ))
        .mount(&api)
        .await;
    api
}

#[tokio::test]
async fn browserbase_commands_share_one_attached_connection() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::env::set_var("HERMES_HOME", home.path());
    let (ws_addr, mut commands) =
        spawn_cdp_websocket(remote_browser(|command| match command["method"].as_str() {
            Some("Page.captureScreenshot") => json!({"data": "iVBORw0KGgo="}),
            _ => json!({"nodes": []}),
        }))
        .await;
    let api = vendor_api("/v1/sessions", format!("ws://{ws_addr}/devtools/browser/B")).await;
    let mut cfg = BrowserbaseConfig::new("bb-key".into(), "proj".into());
    cfg.base_url = api.uri();
    let backend = BrowserbaseBrowserBackend::new(cfg);

    let raw = backend.screenshot().await.expect("screenshot");
    backend.snapshot().await.expect("snapshot");

    let value: Value = serde_json::from_str(&raw).expect("screenshot json");
    let path = value["screenshot_path"].as_str().expect("path");
    assert_eq!(std::fs::read(path).expect("saved"), b"\x89PNG\r\n\x1a\n");
    let mut summary = Vec::new();
    while let Ok((index, command)) = commands.try_recv() {
        assert_eq!(index, 0, "every command uses the first connection");
        summary.push((
            command["method"].clone(),
            command["params"].clone(),
            command["sessionId"].clone(),
        ));
    }
    assert_eq!(
        summary,
        vec![
            (json!("Target.getTargets"), json!({}), Value::Null),
            (
                json!("Target.attachToTarget"),
                json!({"targetId": "P1", "flatten": true}),
                Value::Null
            ),
            (
                json!("Page.captureScreenshot"),
                json!({"format": "png"}),
                json!("S1")
            ),
            (json!("Accessibility.getFullAXTree"), json!({}), json!("S1")),
        ]
    );
}

#[tokio::test]
async fn browser_use_navigate_reports_page_navigation_error_text() {
    let (ws_addr, _commands) = spawn_cdp_websocket(remote_browser(
        |_| json!({"frameId": "F1", "errorText": "net::ERR_CONNECTION_REFUSED"}),
    ))
    .await;
    let api = vendor_api("/browsers", format!("ws://{ws_addr}/devtools/browser/B")).await;
    let mut cfg = BrowserUseConfig::new_direct("bu-key".into());
    cfg.base_url = api.uri();
    let backend = BrowserUseBrowserBackend::new(cfg);

    let err = backend
        .navigate("https://example.com/")
        .await
        .expect_err("failed navigation");

    let rendered = err.to_string();
    assert!(rendered.contains("Failed to open https://example.com/"));
    assert!(rendered.contains("net::ERR_CONNECTION_REFUSED"));
}

#[tokio::test]
async fn firecrawl_click_reports_missing_element() {
    let (ws_addr, _commands) = spawn_cdp_websocket(remote_browser(
        |_| json!({"result": {"type": "string", "value": "not found"}}),
    ))
    .await;
    let api = vendor_api("/v2/browser", format!("ws://{ws_addr}/devtools/browser/B")).await;
    let backend = FirecrawlBrowserBackend::new(FirecrawlBrowserConfig {
        api_key: "fc-key".into(),
        base_url: api.uri(),
        ttl_secs: 300,
        task_id: "task-firecrawl-click".into(),
    });

    let err = backend.click("#absent").await.expect_err("missing element");

    assert!(matches!(err, ToolError::NotFound(_)));
}

#[tokio::test]
async fn browserbase_lost_connection_releases_the_session() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let closed_addr = closed.local_addr().expect("addr");
    drop(closed);
    let api = vendor_api(
        "/v1/sessions",
        format!("ws://{closed_addr}/devtools/browser/B"),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/v1/sessions/vendor_session_1"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&api)
        .await;
    let mut cfg = BrowserbaseConfig::new("bb-key".into(), "proj".into());
    cfg.base_url = api.uri();
    let backend = BrowserbaseBrowserBackend::new(cfg);

    let err = backend.snapshot().await.expect_err("unreachable browser");

    assert!(err.to_string().contains("Browserbase browser CDP command"));
    assert!(backend.session.lock().await.is_none());
    api.verify().await;
}

/// Browserbase backend on a vendor stub whose sessions use `browser` and
/// whose session release is expected exactly once.
async fn browserbase_on(
    browser: CdpResponder,
) -> (
    BrowserbaseBrowserBackend,
    wiremock::MockServer,
    tokio::sync::mpsc::UnboundedReceiver<(usize, Value)>,
) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let (ws_addr, commands) = spawn_cdp_websocket(browser).await;
    let api = vendor_api("/v1/sessions", format!("ws://{ws_addr}/devtools/browser/B")).await;
    Mock::given(method("POST"))
        .and(path("/v1/sessions/vendor_session_1"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&api)
        .await;
    let mut cfg = BrowserbaseConfig::new("bb-key".into(), "proj".into());
    cfg.base_url = api.uri();
    (BrowserbaseBrowserBackend::new(cfg), api, commands)
}

/// How many sessions the vendor stub was asked to create at `route`.
pub(crate) async fn session_creations(api: &wiremock::MockServer, route: &str) -> usize {
    api.received_requests()
        .await
        .expect("recorded requests")
        .iter()
        .filter(|request| request.method.as_str() == "POST" && request.url.path() == route)
        .count()
}

#[tokio::test]
async fn cloud_lost_page_session_reconnects_on_the_next_action() {
    // Chrome answers a command for a detached session with -32001 (see
    // `DevToolsSession` in Chromium's content/browser/devtools).
    let attaches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let browser: CdpResponder = {
        let attaches = attaches.clone();
        Arc::new(move |command: &Value| {
            let reply = match command["method"].as_str() {
                Some("Target.getTargets") => cdp_result(
                    command,
                    json!({"targetInfos": [{"targetId": "P1", "type": "page"}]}),
                ),
                Some("Target.attachToTarget") => {
                    let n = attaches.fetch_add(1, Ordering::SeqCst) + 1;
                    cdp_result(command, json!({"sessionId": format!("S{n}")}))
                }
                _ if command["sessionId"] == "S1" => json!({
                    "id": command["id"],
                    "error": {"code": -32_001, "message": "Session with given id not found."},
                }),
                _ => cdp_result(command, json!({"nodes": []})),
            };
            Some(vec![reply])
        })
    };
    let (backend, api, mut commands) = browserbase_on(browser).await;

    let err = backend.snapshot().await.expect_err("page target gone");
    assert!(err.to_string().contains("-32001"), "{err}");
    backend
        .snapshot()
        .await
        .expect("the next action re-attaches");

    assert_eq!(attaches.load(Ordering::SeqCst), 2);
    let page_sessions: Vec<Value> = drain_commands(&mut commands)
        .into_iter()
        .filter(|command| command["method"] == "Accessibility.getFullAXTree")
        .map(|command| command["sessionId"].clone())
        .collect();
    assert_eq!(page_sessions, vec![json!("S1"), json!("S2")]);
    assert_eq!(session_creations(&api, "/v1/sessions").await, 2);
    api.verify().await;
}

#[tokio::test]
async fn queued_cloud_action_waits_for_lost_page_cleanup() {
    use std::sync::atomic::AtomicUsize;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let created = Arc::new(AtomicUsize::new(0));
    let page_lost = Arc::new(AtomicBool::new(false));
    let browser_created = created.clone();
    let (ws_addr, mut commands) = spawn_cdp_websocket(Arc::new(move |command: &Value| {
        let first_session = browser_created.load(Ordering::SeqCst) == 1;
        let result = match command["method"].as_str() {
            Some("Target.getTargets") if first_session && page_lost.load(Ordering::SeqCst) => {
                cdp_result(command, json!({"targetInfos": []}))
            }
            Some("Target.getTargets") => cdp_result(
                command,
                json!({"targetInfos": [{"targetId": "P1", "type": "page"}]}),
            ),
            Some("Target.attachToTarget") => cdp_result(command, json!({"sessionId": "S1"})),
            _ if first_session => {
                page_lost.store(true, Ordering::SeqCst);
                json!({"id": command["id"], "error": {"code": -32_001, "message": "Session not found"}})
            }
            _ => cdp_result(command, json!({"nodes": []})),
        };
        Some(vec![result])
    }))
    .await;
    let api = MockServer::builder().start().await;
    let vendor_created = created.clone();
    Mock::given(method("POST"))
        .and(path("/v1/sessions"))
        .respond_with(move |_: &Request| {
            let id = vendor_created.fetch_add(1, Ordering::SeqCst) + 1;
            ResponseTemplate::new(200).set_body_json(json!({
                "id": format!("vendor_session_{id}"),
                "connectUrl": format!("ws://{ws_addr}/devtools/browser/B"),
            }))
        })
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/sessions/vendor_session_1"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&api)
        .await;
    let mut config = BrowserbaseConfig::new("bb-key".into(), "project".into());
    config.base_url = api.uri();
    let local = CdpBrowserBackend::new(format!("http://{}", closed_addr().await));
    let backend = CloudFallbackBrowserBackend {
        provider: "BrowserbaseProvider",
        cloud: BrowserbaseBrowserBackend::new(config),
        local,
        fallback_reason: Mutex::new(None),
    };
    cloud_connect(&backend.cloud)
        .await
        .expect("initial session");

    let mut first = backend.snapshot();
    let mut queued = backend.snapshot();
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut queued).is_pending());
    let (first, queued) = tokio::join!(first, queued);

    assert!(first.expect_err("lost page").to_string().contains("-32001"));
    queued.expect("the queued action attaches to a fresh cloud session");
    assert_eq!(created.load(Ordering::SeqCst), 2);
    let snapshots = drain_commands(&mut commands)
        .into_iter()
        .filter(|command| command["method"] == "Accessibility.getFullAXTree")
        .count();
    assert_eq!(snapshots, 2, "the lost action was not replayed");
}

#[tokio::test]
async fn cloud_rejected_attach_releases_the_session() {
    let (backend, api, _commands) = browserbase_on(Arc::new(|command: &Value| {
        let reply = match command["method"].as_str() {
            Some("Target.getTargets") => cdp_result(
                command,
                json!({"targetInfos": [{"targetId": "P1", "type": "page"}]}),
            ),
            _ => json!({
                "id": command["id"],
                "error": {"code": -32_602, "message": "No target with given id found"},
            }),
        };
        Some(vec![reply])
    }))
    .await;

    let err = backend.snapshot().await.expect_err("attach rejected");

    assert!(
        err.to_string().contains("No target with given id found"),
        "{err}"
    );
    assert!(backend.session.lock().await.is_none());
    api.verify().await;
}

#[tokio::test]
async fn cloud_wss_endpoint_attempts_a_tls_handshake() {
    // A TCP listener that drops each connection: the handshake fails, but
    // only after the client has tried TLS.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let api = vendor_api("/v1/sessions", format!("wss://{addr}/devtools/browser/B")).await;
    let mut cfg = BrowserbaseConfig::new("bb-key".into(), "proj".into());
    cfg.base_url = api.uri();
    let backend = BrowserbaseBrowserBackend::new(cfg);

    let err = backend.snapshot().await.expect_err("no TLS server");

    let rendered = err.to_string();
    assert!(rendered.contains("Failed to open the CDP WebSocket"));
    assert!(!rendered.contains("TLS support not compiled in"));
}

#[tokio::test]
async fn cloud_fallback_returns_cloud_page_error_without_touching_local() {
    let (ws_addr, _cloud_commands) = spawn_cdp_websocket(remote_browser(
        |_| json!({"result": {"type": "string", "value": "not found"}}),
    ))
    .await;
    let api = vendor_api("/v2/browser", format!("ws://{ws_addr}/devtools/browser/B")).await;
    let (local_http, mut local_commands) = spawn_local_cdp(answer_all(
        json!({"result": {"type": "string", "value": "clicked"}}),
    ))
    .await;
    let backend = CloudFallbackBrowserBackend {
        provider: "FirecrawlBrowserProvider",
        cloud: FirecrawlBrowserBackend::new(FirecrawlBrowserConfig {
            api_key: "fc-key".into(),
            base_url: api.uri(),
            ttl_secs: 300,
            task_id: "task-fallback-page-error".into(),
        }),
        local: CdpBrowserBackend::new(local_http.uri()),
        fallback_reason: Mutex::new(None),
    };

    let err = backend
        .click("#absent")
        .await
        .expect_err("cloud page error");

    assert!(matches!(err, ToolError::NotFound(_)), "{err}");
    assert!(drain_commands(&mut local_commands).is_empty());
    let local_requests = local_http.received_requests().await.expect("recorded");
    assert!(local_requests.is_empty());
}

#[tokio::test]
async fn cloud_fallback_uses_local_when_cloud_connection_fails() {
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let closed_addr = closed.local_addr().expect("addr");
    drop(closed);
    let api = vendor_api(
        "/v2/browser",
        format!("ws://{closed_addr}/devtools/browser/B"),
    )
    .await;
    let (local_http, mut local_commands) = spawn_local_cdp(answer_all(
        json!({"result": {"type": "string", "value": "clicked"}}),
    ))
    .await;
    let backend = CloudFallbackBrowserBackend {
        provider: "FirecrawlBrowserProvider",
        cloud: FirecrawlBrowserBackend::new(FirecrawlBrowserConfig {
            api_key: "fc-key".into(),
            base_url: api.uri(),
            ttl_secs: 300,
            task_id: "task-fallback-connection".into(),
        }),
        local: CdpBrowserBackend::new(local_http.uri()),
        fallback_reason: Mutex::new(None),
    };

    let raw = backend.click("#ok").await.expect("local fallback");
    let value: Value = serde_json::from_str(&raw).expect("fallback json");

    assert_eq!(value["status"], "clicked");
    assert_eq!(value["fallback_from_cloud"], true);
    assert_eq!(value["fallback_provider"], "FirecrawlBrowserProvider");
    let sent = drain_commands(&mut local_commands);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["method"], "Runtime.evaluate");
}

#[tokio::test]
async fn cloud_fallback_stays_local_after_the_cloud_connection_fails() {
    let closed = closed_addr().await;
    let api = vendor_api("/v2/browser", format!("ws://{closed}/devtools/browser/B")).await;
    let (local_http, mut local_commands) = spawn_local_cdp(answer_all(
        json!({"result": {"type": "string", "value": "clicked"}}),
    ))
    .await;
    let backend = CloudFallbackBrowserBackend {
        provider: "FirecrawlBrowserProvider",
        cloud: FirecrawlBrowserBackend::new(FirecrawlBrowserConfig {
            api_key: "fc-key".into(),
            base_url: api.uri(),
            ttl_secs: 300,
            task_id: "task-fallback-sticks".into(),
        }),
        local: CdpBrowserBackend::new(local_http.uri()),
        fallback_reason: Mutex::new(None),
    };

    for _ in 0..2 {
        let raw = backend.click("#ok").await.expect("local fallback");
        let value: Value = serde_json::from_str(&raw).expect("fallback json");
        assert_eq!(value["fallback_from_cloud"], true, "{raw}");
    }

    assert_eq!(session_creations(&api, "/v2/browser").await, 1);
    assert_eq!(drain_commands(&mut local_commands).len(), 2);
}

#[tokio::test]
async fn concurrent_browser_actions_share_one_cloud_failure() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v2/browser"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&api)
        .await;
    let (local_http, mut local_commands) = spawn_local_cdp(answer_all(
        json!({"result": {"type": "string", "value": "clicked"}}),
    ))
    .await;
    let backend = CloudFallbackBrowserBackend {
        provider: "FirecrawlBrowserProvider",
        cloud: FirecrawlBrowserBackend::new(FirecrawlBrowserConfig {
            api_key: "fc-key".into(),
            base_url: api.uri(),
            ttl_secs: 300,
            task_id: "task-parallel-fallback".into(),
        }),
        local: CdpBrowserBackend::new(local_http.uri()),
        fallback_reason: Mutex::new(None),
    };

    let (first, second) = tokio::join!(backend.click("#first"), backend.click("#second"));

    for result in [first, second] {
        let raw = result.expect("local fallback");
        let value: Value = serde_json::from_str(&raw).expect("fallback json");
        assert_eq!(value["fallback_from_cloud"], true, "{raw}");
    }
    assert_eq!(session_creations(&api, "/v2/browser").await, 1);
    assert_eq!(drain_commands(&mut local_commands).len(), 2);
}

/// DevTools discovery stub: `/json/version` answers with `status` and `body`.
async fn cdp_discovery(status: u16, body: Value) -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let discovery = MockServer::builder().start().await;
    Mock::given(method("GET"))
        .and(path("/json/version"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .expect(1)
        .mount(&discovery)
        .await;
    discovery
}

#[tokio::test]
async fn cdp_discovery_resolves_a_bare_websocket_endpoint_over_http() {
    let expected = "ws://127.0.0.1:9222/devtools/browser/PUBLIC-example";
    let discovery = cdp_discovery(200, json!({"webSocketDebuggerUrl": expected})).await;
    let endpoint = discovery.uri().replacen("http://", "ws://", 1);
    let client = reqwest::Client::new();

    let resolved = resolve_cdp_ws_url(&client, &endpoint)
        .await
        .map_err(CdpFailure::message)
        .expect("browser WebSocket from discovery");

    assert_eq!(resolved, expected);
    discovery.verify().await;
}

#[tokio::test]
async fn cdp_discovery_rejects_a_blank_websocket_url() {
    let discovery = cdp_discovery(200, json!({"webSocketDebuggerUrl": " \t "})).await;
    let client = reqwest::Client::new();

    let error = resolve_cdp_ws_url(&client, &discovery.uri())
        .await
        .expect_err("blank WebSocket discovery result");

    assert!(error.message().contains("no webSocketDebuggerUrl"));
    discovery.verify().await;
}

#[tokio::test]
async fn browser_use_resolves_http_discovery_url_before_connecting() {
    let (ws_addr, mut commands) =
        spawn_cdp_websocket(remote_browser(|_| json!({"nodes": []}))).await;
    let discovery = cdp_discovery(
        200,
        json!({"webSocketDebuggerUrl": format!("ws://{ws_addr}/devtools/browser/B")}),
    )
    .await;
    let api = vendor_api("/browsers", discovery.uri()).await;
    let mut cfg = BrowserUseConfig::new_direct("bu-key".into());
    cfg.base_url = api.uri();
    let backend = BrowserUseBrowserBackend::new(cfg);

    backend
        .snapshot()
        .await
        .expect("snapshot over resolved URL");

    let methods: Vec<Value> = drain_commands(&mut commands)
        .into_iter()
        .map(|command| command["method"].clone())
        .collect();
    assert_eq!(
        methods,
        vec![
            json!("Target.getTargets"),
            json!("Target.attachToTarget"),
            json!("Accessibility.getFullAXTree"),
        ]
    );
    discovery.verify().await;
}

#[tokio::test]
async fn browser_use_failed_discovery_counts_as_unavailable() {
    let discovery = cdp_discovery(500, json!({"error": "down"})).await;
    let api = vendor_api("/browsers", discovery.uri()).await;
    let mut cfg = BrowserUseConfig::new_direct("bu-key".into());
    cfg.base_url = api.uri();
    let (local_http, mut local_commands) = spawn_local_cdp(answer_all(json!({"nodes": []}))).await;
    let backend = CloudFallbackBrowserBackend {
        provider: "BrowserUseProvider",
        cloud: BrowserUseBrowserBackend::new(cfg),
        local: CdpBrowserBackend::new(local_http.uri()),
        fallback_reason: Mutex::new(None),
    };

    let raw = backend.snapshot().await.expect("local fallback");
    let value: Value = serde_json::from_str(&raw).expect("fallback json");

    assert_eq!(value["fallback_from_cloud"], true);
    let reason = value["fallback_reason"].as_str().expect("reason");
    assert!(reason.contains("CDP discovery"), "{reason}");
    assert!(reason.contains("/json/version"), "{reason}");
    assert_eq!(drain_commands(&mut local_commands).len(), 1);
    discovery.verify().await;
}

#[tokio::test]
async fn browser_use_discovery_sends_the_url_query_and_keeps_it_out_of_the_failure() {
    let discovery = cdp_discovery(500, json!({"error": "down"})).await;
    let api = vendor_api(
        "/browsers",
        format!("{}?apiKey=cdp-secret", discovery.uri()),
    )
    .await;
    let mut cfg = BrowserUseConfig::new_direct("bu-key".into());
    cfg.base_url = api.uri();
    let (local_http, _local_commands) = spawn_local_cdp(answer_all(json!({"nodes": []}))).await;
    let backend = CloudFallbackBrowserBackend {
        provider: "BrowserUseProvider",
        cloud: BrowserUseBrowserBackend::new(cfg),
        local: CdpBrowserBackend::new(local_http.uri()),
        fallback_reason: Mutex::new(None),
    };

    let raw = backend.snapshot().await.expect("local fallback");

    assert!(raw.contains("/json/version"), "{raw}");
    assert!(!raw.contains("cdp-secret"), "{raw}");
    let requests = discovery.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/json/version");
    assert_eq!(requests[0].url.query(), Some("apiKey=cdp-secret"));
}

/// A PNG signature: enough for the tests to check the saved bytes.
const TEST_PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";

/// Vision backend stub that records what it was asked and answers `answer`.
struct StubVision {
    answer: &'static str,
    seen: std::sync::Mutex<Vec<(String, String, Vec<u8>)>>,
}

#[async_trait]
impl crate::tools::vision::VisionBackend for StubVision {
    async fn analyze(&self, image_url: &str, question: &str) -> Result<String, ToolError> {
        let bytes = std::fs::read(image_url).expect("screenshot exists when analysed");
        self.seen.lock().expect("stub lock").push((
            image_url.to_string(),
            question.to_string(),
            bytes,
        ));
        Ok(self.answer.to_string())
    }
}

fn vision_handler(
    backend: Arc<dyn BrowserBackend>,
    vision: Result<Arc<dyn crate::tools::vision::VisionBackend>, String>,
) -> crate::tools::browser::BrowserVisionHandler {
    crate::tools::browser::BrowserVisionHandler::new(
        crate::tools::browser::SharedBrowser::new(backend),
        vision,
    )
}

/// Run `browser_vision` against a local fixture whose screenshot is `TEST_PNG`.
async fn run_browser_vision(
    vision: Result<Arc<dyn crate::tools::vision::VisionBackend>, String>,
) -> (String, Value) {
    use hermes_core::ToolHandler;

    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, TEST_PNG);
    let (http, _commands) = spawn_local_cdp(answer_all(json!({"data": encoded}))).await;
    let handler = vision_handler(Arc::new(CdpBrowserBackend::new(http.uri())), vision);
    let raw = handler
        .execute(json!({"instruction": "Is there a login form?"}))
        .await
        .expect("browser_vision result");
    let value: Value = serde_json::from_str(&raw).expect("vision json");
    (raw, value)
}

#[tokio::test]
async fn browser_vision_returns_analysis_and_saved_screenshot_path() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::env::set_var("HERMES_HOME", home.path());
    let stub = Arc::new(StubVision {
        answer: "A login form with two fields.",
        seen: std::sync::Mutex::new(Vec::new()),
    });

    let (raw, value) = run_browser_vision(Ok(stub.clone())).await;

    assert_eq!(value["success"], true, "{raw}");
    assert_eq!(value["analysis"], "A login form with two fields.");
    let path = std::path::PathBuf::from(value["screenshot_path"].as_str().expect("path"));
    assert!(path.starts_with(home.path().join("cache").join("screenshots")));
    assert!(path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("browser_screenshot_") && name.ends_with(".png")));
    assert_eq!(std::fs::read(&path).expect("saved screenshot"), TEST_PNG);
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, TEST_PNG);
    assert!(!raw.contains(&encoded));
    let seen = stub.seen.lock().expect("stub lock");
    assert_eq!(seen.len(), 1);
    assert_eq!(std::path::Path::new(&seen[0].0), path);
    assert!(seen[0].1.contains("Is there a login form?"));
    assert_eq!(seen[0].2, TEST_PNG);
}

#[tokio::test]
async fn browser_vision_without_vision_model_returns_path_and_note() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::env::set_var("HERMES_HOME", home.path());

    let (raw, value) = run_browser_vision(Err(
        "No API key configured for vision provider `openai`".to_string(),
    ))
    .await;

    assert_eq!(value["success"], false, "{raw}");
    assert!(value["error"]
        .as_str()
        .is_some_and(|error| error.contains("No API key configured for vision provider")));
    assert!(value["note"]
        .as_str()
        .is_some_and(|note| note.contains("MEDIA:<path>")));
    let path = std::path::PathBuf::from(value["screenshot_path"].as_str().expect("path"));
    assert_eq!(std::fs::read(&path).expect("saved screenshot"), TEST_PNG);
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, TEST_PNG);
    assert!(!raw.contains(&encoded));
    assert!(!raw.contains("requires LLM integration"));
}

/// Each cloud backend releases its session when dropped, as at the end of
/// the tool registry or the process, since a keepAlive session is billed
/// until it times out. A backend without a session sends nothing.
#[tokio::test]
async fn dropping_a_cloud_backend_releases_its_session() {
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/sessions/bb_held"))
        .and(header("X-BB-API-Key", "bb-key"))
        .and(body_partial_json(
            json!({"projectId": "proj", "status": "REQUEST_RELEASE"}),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/browsers/bu_held"))
        .and(header("X-Browser-Use-API-Key", "bu-key"))
        .and(body_partial_json(json!({"action": "stop"})))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/v2/browser/fc_held"))
        .and(header("Authorization", "Bearer fc-key"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let mut browserbase = BrowserbaseConfig::new("bb-key".into(), "proj".into());
    browserbase.base_url = server.uri();
    drop(BrowserbaseBrowserBackend::new(browserbase.clone()));
    let backend = BrowserbaseBrowserBackend::new(browserbase);
    *backend.session.lock().await = Some(BrowserbaseSession {
        bb_session_id: "bb_held".into(),
        cdp_url: "wss://browserbase.example/held".into(),
    });
    drop(backend);

    let backend = BrowserUseBrowserBackend::new(BrowserUseConfig {
        api_key: "bu-key".into(),
        base_url: server.uri(),
        managed_mode: false,
        task_id: "task-drop".into(),
    });
    *backend.session.lock().await = Some(BrowserUseSession {
        bb_session_id: "bu_held".into(),
        cdp_url: "wss://browser-use.example/held".into(),
    });
    drop(backend);

    let backend = FirecrawlBrowserBackend::new(FirecrawlBrowserConfig {
        api_key: "fc-key".into(),
        base_url: server.uri(),
        ttl_secs: 300,
        task_id: "task-drop".into(),
    });
    *backend.session.lock().await = Some(FirecrawlBrowserSession {
        bb_session_id: "fc_held".into(),
        cdp_url: "wss://firecrawl.example/held".into(),
    });
    drop(backend);

    server.verify().await;
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 3, "only the 3 held sessions are released");
}

#[tokio::test]
async fn dropping_a_cloud_backend_retries_a_transient_release_once() {
    use std::sync::atomic::AtomicUsize;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::builder().start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let responses = attempts.clone();
    Mock::given(method("POST"))
        .and(path("/v1/sessions/retry_fixture"))
        .and(body_partial_json(json!({"status": "REQUEST_RELEASE"})))
        .respond_with(move |_: &Request| {
            let attempt = responses.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(if attempt == 0 { 503 } else { 200 })
        })
        .mount(&server)
        .await;

    let mut config = BrowserbaseConfig::new("fixture-key".into(), "fixture-project".into());
    config.base_url = server.uri();
    let backend = BrowserbaseBrowserBackend::new(config);
    *backend.session.lock().await = Some(BrowserbaseSession {
        bb_session_id: "retry_fixture".into(),
        cdp_url: "wss://browserbase.example/fixture".into(),
    });
    drop(backend);

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cloud_release_retries_the_same_session_after_a_timeout() {
    use std::sync::atomic::AtomicUsize;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::builder().start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let responses = attempts.clone();
    Mock::given(method("PATCH"))
        .and(path("/browsers/timeout_fixture"))
        .and(body_partial_json(json!({"action": "stop"})))
        .respond_with(move |_: &Request| {
            let response = ResponseTemplate::new(204);
            if responses.fetch_add(1, Ordering::SeqCst) == 0 {
                return response.set_delay(RELEASE_ATTEMPT_TIMEOUT + Duration::from_secs(1));
            }
            response
        })
        .mount(&server)
        .await;
    let backend = BrowserUseBrowserBackend::new(BrowserUseConfig {
        api_key: "fixture-key".into(),
        base_url: server.uri(),
        managed_mode: false,
        task_id: "fixture-task".into(),
    });
    *backend.session.lock().await = Some(BrowserUseSession {
        bb_session_id: "timeout_fixture".into(),
        cdp_url: "wss://browser-use.example/fixture".into(),
    });

    assert!(backend.close_active_session().await.unwrap());
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cloud_release_retries_request_timeout_and_rate_limit_without_retry_after() {
    use std::sync::atomic::AtomicUsize;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let mut results = Vec::new();
    for status in [408, 429] {
        let server = MockServer::builder().start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let responses = attempts.clone();
        Mock::given(method("DELETE"))
            .and(path("/v2/browser/transient_fixture"))
            .respond_with(move |_: &Request| {
                let attempt = responses.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(if attempt == 0 { status } else { 204 })
            })
            .mount(&server)
            .await;

        let backend = firecrawl_release_fixture(server.uri(), "transient_fixture").await;
        let released = backend.close_active_session().await.unwrap();
        results.push((status, released, attempts.load(Ordering::SeqCst)));
    }
    assert_eq!(results, [(408, true, 2), (429, true, 2)]);
}

#[tokio::test]
async fn cloud_release_retries_when_the_server_closes_before_answering() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for round in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            assert!(reader.read_line(&mut request).await.unwrap() > 0);
            requests.push(request);
            loop {
                let mut header = String::new();
                assert!(reader.read_line(&mut header).await.unwrap() > 0);
                if header == "\r\n" {
                    break;
                }
            }
            if round == 1 {
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
            // The first connection closes after the complete request.
        }
        requests
    });

    let backend = firecrawl_release_fixture(format!("http://{address}"), "closed_fixture").await;
    assert!(backend.close_active_session().await.unwrap());
    let requests = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server did not see both attempts")
        .unwrap();
    assert_eq!(
        requests,
        ["DELETE /v2/browser/closed_fixture HTTP/1.1\r\n"; 2]
    );
}

async fn firecrawl_release_fixture(base_url: String, id: &str) -> FirecrawlBrowserBackend {
    let backend = FirecrawlBrowserBackend::new(FirecrawlBrowserConfig {
        api_key: "fixture-key".into(),
        base_url,
        ttl_secs: 300,
        task_id: "fixture-task".into(),
    });
    *backend.session.lock().await = Some(FirecrawlBrowserSession {
        bb_session_id: id.into(),
        cdp_url: "wss://firecrawl.example/fixture".into(),
    });
    backend
}

#[tokio::test]
async fn cloud_release_honours_retry_after_and_permanent_refusal() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::builder().start().await;
    for (id, response) in [
        (
            "retry_later",
            ResponseTemplate::new(503).insert_header("retry-after", "60"),
        ),
        (
            "rate_limit",
            ResponseTemplate::new(429).insert_header("retry-after", "60"),
        ),
        ("denied", ResponseTemplate::new(403)),
        ("not_implemented", ResponseTemplate::new(501)),
    ] {
        Mock::given(method("DELETE"))
            .and(path(format!("/v2/browser/{id}")))
            .respond_with(response)
            .mount(&server)
            .await;
        let backend = firecrawl_release_fixture(server.uri(), id).await;
        assert!(!backend.close_active_session().await.unwrap());
    }

    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 4);
}

/// A local CDP backend at the fixture WebSocket `addr`, in its own context.
fn isolated_backend(addr: std::net::SocketAddr) -> CdpBrowserBackend {
    let mut backend = CdpBrowserBackend::new(format!("ws://{addr}/devtools/browser/B"));
    backend.isolated = true;
    backend
}

/// The methods of `commands`, in order.
fn methods(commands: &[Value]) -> Vec<&str> {
    commands
        .iter()
        .map(|command| command["method"].as_str().unwrap_or_default())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_cdp_backend_uses_only_its_own_tab_and_disposes_its_context() {
    let (addr, mut commands) =
        spawn_cdp_websocket(attachable_browser(Arc::new(|command: &Value| {
            let result = match command["method"].as_str() {
                Some("Target.createBrowserContext") => json!({"browserContextId": "C1"}),
                Some("Target.createTarget") => json!({"targetId": "T1"}),
                _ => json!({"nodes": []}),
            };
            Some(vec![cdp_result(command, result)])
        })))
        .await;
    let backend = isolated_backend(addr);

    backend.snapshot().await.expect("first snapshot");
    backend.snapshot().await.expect("second snapshot");
    let used = drain_commands(&mut commands);
    tokio::task::spawn_blocking(move || drop(backend))
        .await
        .expect("drop");
    let disposed = drain_commands(&mut commands);

    assert_eq!(
        methods(&used),
        [
            "Target.createBrowserContext",
            "Target.createTarget",
            "Target.attachToTarget",
            "Accessibility.getFullAXTree",
            "Target.attachToTarget",
            "Accessibility.getFullAXTree",
        ],
        "the backend reached a page other than its own"
    );
    assert_eq!(
        used[1]["params"],
        json!({"url": "about:blank", "browserContextId": "C1"})
    );
    assert_eq!(used[2]["params"]["targetId"], "T1");
    assert_eq!(used[4]["params"]["targetId"], "T1");
    assert_eq!(methods(&disposed), ["Target.disposeBrowserContext"]);
    assert_eq!(disposed[0]["params"], json!({"browserContextId": "C1"}));
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_cdp_backend_fails_closed_when_the_browser_refuses_a_context() {
    let (addr, mut commands) = spawn_cdp_websocket(attachable_browser(Arc::new(
        |command: &Value| match command["method"].as_str() {
            Some("Target.createBrowserContext") => Some(vec![json!({
                "id": command["id"],
                "error": {"code": -32_000, "message": "Failed to create browser context."},
            })]),
            _ => Some(vec![cdp_result(command, json!({"nodes": []}))]),
        },
    )))
    .await;
    let backend = isolated_backend(addr);

    for _ in 0..2 {
        let err = backend.snapshot().await.unwrap_err().to_string();
        assert!(err.contains("refused a private browser context"), "{err}");
    }

    assert_eq!(
        methods(&drain_commands(&mut commands)),
        ["Target.createBrowserContext", "Target.createBrowserContext"],
        "a refused backend reached the browser's first page"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_cdp_backend_replaces_a_tab_that_has_gone() {
    let contexts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let browser: CdpResponder = Arc::new(move |command: &Value| {
        let params = &command["params"];
        let result = match command["method"].as_str() {
            Some("Target.createBrowserContext") => {
                let n = contexts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                json!({"browserContextId": format!("C{n}")})
            }
            Some("Target.createTarget") => {
                let context = params["browserContextId"].as_str().unwrap_or_default();
                json!({"targetId": context.replace('C', "T")})
            }
            // Tab T1 has closed, as when Chrome restarts.
            Some("Target.attachToTarget") if params["targetId"] == "T1" => {
                return Some(vec![json!({
                    "id": command["id"],
                    "error": {"code": -32_602, "message": "No target with given id found"},
                })]);
            }
            Some("Target.attachToTarget") => json!({"sessionId": "S2"}),
            _ => json!({"nodes": []}),
        };
        Some(vec![cdp_result(command, result)])
    });
    let (addr, mut commands) = spawn_cdp_websocket(browser).await;
    let backend = isolated_backend(addr);

    backend.snapshot().await.expect_err("the tab is gone");
    backend.snapshot().await.expect("a new tab");

    let used = drain_commands(&mut commands);
    assert_eq!(
        methods(&used),
        [
            "Target.createBrowserContext",
            "Target.createTarget",
            "Target.attachToTarget",
            "Target.disposeBrowserContext",
            "Target.createBrowserContext",
            "Target.createTarget",
            "Target.attachToTarget",
            "Accessibility.getFullAXTree",
        ]
    );
    assert_eq!(used[3]["params"], json!({"browserContextId": "C1"}));
    assert_eq!(used[6]["params"]["targetId"], "T2");
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_cdp_backend_disposes_a_context_after_target_creation_is_cancelled() {
    let contexts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let browser = Arc::new(move |command: &Value| {
        let result = match command["method"].as_str() {
            Some("Target.createBrowserContext") => {
                let next = contexts.fetch_add(1, Ordering::SeqCst) + 1;
                json!({"browserContextId": format!("C{next}")})
            }
            Some("Target.createTarget") if command["params"]["browserContextId"] == "C1" => {
                return None;
            }
            Some("Target.createTarget") => json!({"targetId": "T2"}),
            Some("Target.attachToTarget") => json!({"sessionId": "S2"}),
            _ => json!({"nodes": []}),
        };
        Some(vec![cdp_result(command, result)])
    });
    let (addr, mut commands) = spawn_cdp_websocket(browser).await;
    let backend = isolated_backend(addr);
    let reached_target_creation = async {
        let (_, context) = commands.recv().await.expect("context request");
        assert_eq!(context["method"], "Target.createBrowserContext");
        let (_, tab) = commands.recv().await.expect("target request");
        assert_eq!(tab["method"], "Target.createTarget");
        assert_eq!(tab["params"]["browserContextId"], "C1");
    };
    tokio::select! {
        result = backend.snapshot() => panic!("snapshot finished before the target replied: {result:?}"),
        reached = tokio::time::timeout(Duration::from_secs(5), reached_target_creation) => {
            reached.expect("target creation was reached");
        }
    }

    backend.snapshot().await.expect("fresh isolated tab");
    drop(backend);
    let used = drain_commands(&mut commands);
    assert_eq!(
        methods(&used),
        [
            "Target.disposeBrowserContext",
            "Target.createBrowserContext",
            "Target.createTarget",
            "Target.attachToTarget",
            "Accessibility.getFullAXTree",
            "Target.disposeBrowserContext",
        ]
    );
    assert_eq!(used[0]["params"]["browserContextId"], "C1");
    assert_eq!(used[5]["params"]["browserContextId"], "C2");
}

#[tokio::test]
async fn isolated_context_disposal_accepts_absence_only_from_a_valid_context_list() {
    for (ids, absent) in [
        (json!(["unrelated"]), true),
        (json!(["owned", "unrelated"]), false),
        (json!([null]), false),
    ] {
        let (addr, mut commands) = spawn_cdp_websocket(Arc::new(move |command| {
            let response = match command["method"].as_str() {
                Some("Target.disposeBrowserContext") => json!({
                    "id": command["id"],
                    "error": {"code": -32_000, "message": "cannot dispose context"},
                }),
                Some("Target.getBrowserContexts") => {
                    cdp_result(command, json!({"browserContextIds": ids}))
                }
                other => panic!("unexpected command {other:?}"),
            };
            Some(vec![response])
        }))
        .await;
        let mut connection = CdpConnection::open(&format!("ws://{addr}/devtools/browser/B"))
            .await
            .map_err(CdpFailure::message)
            .expect("fixture connection");
        let disposed = connection.dispose_owned_context("owned").await;
        assert_eq!(disposed.is_ok(), absent);
        let used = drain_commands(&mut commands);
        assert_eq!(
            methods(&used),
            ["Target.disposeBrowserContext", "Target.getBrowserContexts"]
        );
        assert_eq!(used[0]["params"]["browserContextId"], "owned");
    }
}

/// How many cookies `backend`'s tab holds for `https://example.com/`.
async fn example_cookies(backend: &CdpBrowserBackend) -> usize {
    backend
        .cdp_command(
            "Network.getCookies",
            json!({"urls": ["https://example.com/"]}),
        )
        .await
        .expect("cookies")["cookies"]
        .as_array()
        .map_or(0, Vec::len)
}

/// However the environment selects a local backend, the isolated factory
/// gives it a context of its own: plain CDP, CamoFox and the local browser a
/// cloud backend falls back to.
#[tokio::test(flavor = "multi_thread")]
async fn the_isolated_factory_isolates_every_local_backend() {
    let _scope = EnvScope::new();
    let (addr, mut commands) =
        spawn_cdp_websocket(attachable_browser(Arc::new(|command: &Value| {
            let result = match command["method"].as_str() {
                Some("Target.createBrowserContext") => json!({"browserContextId": "C1"}),
                Some("Target.createTarget") => json!({"targetId": "T1"}),
                _ => json!({"nodes": []}),
            };
            Some(vec![cdp_result(command, result)])
        })))
        .await;
    let endpoint = format!("ws://{addr}/devtools/browser/B");
    let unreachable = format!("http://{}", closed_addr().await);
    let cases = [
        ("plain CDP", vec![("CHROME_CDP_URL", endpoint.as_str())]),
        (
            "CamoFox",
            vec![
                ("HERMES_BROWSER_BACKEND", "camofox"),
                ("CAMOFOX_CDP_URL", endpoint.as_str()),
            ],
        ),
        (
            "cloud fallback",
            vec![
                ("HERMES_BROWSER_BACKEND", "browserbase"),
                ("BROWSERBASE_API_KEY", "bb-key"),
                ("BROWSERBASE_PROJECT_ID", "proj"),
                ("BROWSERBASE_BASE_URL", unreachable.as_str()),
                ("CHROME_CDP_URL", endpoint.as_str()),
            ],
        ),
    ];
    for (case, env) in cases {
        for (key, value) in &env {
            std::env::set_var(key, value);
        }
        let backend = isolated_browser_backend_from_env();
        backend
            .snapshot()
            .await
            .unwrap_or_else(|err| panic!("{case}: {err}"));
        tokio::task::spawn_blocking(move || drop(backend))
            .await
            .expect("drop");
        let used = drain_commands(&mut commands);
        let used = methods(&used);
        assert_eq!(
            used.iter().take(2).copied().collect::<Vec<_>>(),
            ["Target.createBrowserContext", "Target.createTarget"],
            "{case} did not open a context of its own"
        );
        assert!(
            !used.contains(&"Target.getTargets"),
            "{case} reached the browser's first page"
        );
        for (key, _) in &env {
            std::env::remove_var(key);
        }
    }
}

/// The context and tab of an isolated backend that has been used.
async fn tab_ids(backend: &CdpBrowserBackend) -> (String, String) {
    let tab = backend.tab.lock().await;
    let tab = tab.as_ref().expect("the backend has a tab");
    (
        tab.context_id.clone(),
        tab.target_id.clone().expect("the tab has a target"),
    )
}

/// Against a real Chrome or Chromium, for example
/// `chromium --headless=new --remote-debugging-port=9222` and
/// `CHROME_CDP_URL=http://127.0.0.1:9222 cargo test -p hermes-tools --lib isolated_cdp_backends_on_a_real_chrome -- --ignored`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Chrome at CHROME_CDP_URL"]
async fn isolated_cdp_backends_on_a_real_chrome_keep_apart_and_clean_up() {
    let endpoint = std::env::var("CHROME_CDP_URL").expect("CHROME_CDP_URL");
    let isolated = || {
        let mut backend = CdpBrowserBackend::new(endpoint.clone());
        backend.isolated = true;
        backend
    };
    let (a, b) = (isolated(), isolated());

    a.cdp_command(
        "Network.setCookie",
        json!({"name": "hermes_isolation", "value": "a", "url": "https://example.com/"}),
    )
    .await
    .expect("set a cookie in a");
    assert_eq!(
        example_cookies(&a).await,
        1,
        "a lost its cookie between calls"
    );
    assert_eq!(example_cookies(&b).await, 0, "b sees a's cookie");
    let (a_context, a_target) = tab_ids(&a).await;
    let (b_context, b_target) = tab_ids(&b).await;
    assert_ne!(a_context, b_context);
    assert_ne!(a_target, b_target);

    tokio::task::spawn_blocking(move || drop((a, b)))
        .await
        .expect("drop");

    let client = reqwest::Client::new();
    let ws_url = resolve_cdp_ws_url(&client, &endpoint)
        .await
        .map_err(CdpFailure::message)
        .expect("browser WebSocket");
    let mut connection = CdpConnection::open(&ws_url)
        .await
        .map_err(CdpFailure::message)
        .expect("connection");
    let (contexts, _) = connection
        .call("Target.getBrowserContexts", json!({}), &[])
        .await
        .map_err(CdpFailure::message)
        .expect("contexts");
    connection.close().await;
    let remaining = contexts["browserContextIds"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !remaining.contains(&json!(a_context)) && !remaining.contains(&json!(b_context)),
        "contexts left after drop: {remaining:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn pruning_screenshots_keeps_a_file_a_credential_store_links_to() {
    let _scope = EnvScope::new();
    let home = tempfile::tempdir().expect("temp hermes home");
    std::env::set_var("HERMES_HOME", home.path());
    let dir = home.path().join("cache").join("screenshots");
    std::fs::create_dir_all(&dir).expect("screenshot dir");
    let old = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
    let linked = dir.join("browser_screenshot_linked.png");
    let stale = dir.join("browser_screenshot_stale.png");
    for path in [&linked, &stale] {
        let file = std::fs::File::create(path).expect("screenshot");
        file.set_modified(old).expect("age the screenshot");
    }
    std::os::unix::fs::symlink(&linked, home.path().join("mem0.json")).expect("store link");

    prune_old_screenshots(&dir).await;

    assert!(linked.exists(), "the store's target was deleted");
    assert!(!stale.exists(), "an old screenshot was kept");
}

#[tokio::test]
async fn pruning_screenshots_skips_entries_whose_mtime_lookup_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let shot = dir.path().join("browser_screenshot_unreadable.png");
    std::fs::write(&shot, b"png").expect("write screenshot");

    prune_old_screenshots_with_modified(dir.path(), |_| async {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    })
    .await;

    assert!(shot.exists());
}
