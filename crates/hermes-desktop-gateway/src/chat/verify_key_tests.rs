use std::env::VarError;
use std::ffi::OsString;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use hermes_config::GatewayConfig;
use hermes_provider_runtime::{ApiKeyVerificationStatus, CloudEscalationPolicy};
use serde_json::{json, Map, Value};

use super::verify_key::{
    map_verification_status, probe_unauthenticated_local_ollama_with_limit,
    resolve_effective_policy, verify_key_with_env, INVALID_PARAMS, LOCAL_ONLY, METHODS,
    POLICY_DENIED, POLICY_ERROR, PROVIDER_ERROR, RATE_LIMITED, TRANSPORT_ERROR,
};
use super::{Chat, Conn, Origin, Request};

fn params_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

pub(super) async fn spawn_mock_server(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[tokio::test]
async fn rejects_non_local_origins() {
    let dir = tempfile::tempdir().unwrap();
    let chat = Arc::new(Chat::new(GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    }));
    let handler = METHODS[0].1;
    for origin in [Origin::Remote, Origin::Webapp] {
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let mut conn = Conn::new(1, outbox, false);
        conn.origin = origin;
        let err = handler(Request {
            chat: Arc::clone(&chat),
            conn,
            params: params_map(json!({ "provider": "ollama" })),
        })
        .await
        .unwrap_err();
        assert_eq!(err.0, LOCAL_ONLY);
    }
    // Local origin passes the origin gate and reaches parameter validation.
    let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
    let mut conn = Conn::new(2, outbox, false);
    conn.origin = Origin::Local;
    let err = handler(Request {
        chat: Arc::clone(&chat),
        conn,
        params: params_map(json!({})),
    })
    .await
    .unwrap_err();
    assert_eq!(err.0, INVALID_PARAMS);
}

#[tokio::test]
async fn validates_params_and_forbids_arbitrary_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        json!({}),
        json!({ "provider": "   " }),
        json!({ "provider": 42 }),
        json!({ "provider": "openai", "api_key": 123 }),
        json!({ "provider": "openai", "api_key": "sk-test", "model": 99 }),
        json!({ "provider": "openai" }),
        json!({ "provider": "openai", "api_key": "  " }),
        json!({ "provider": "ollama", "base_url": "http://127.0.0.1:11434/v1" }),
        json!({ "provider": "openai", "api_key": "sk-test", "base_url": "https://evil.example/v1" }),
    ];
    for case in cases {
        let err = verify_key_with_env(
            dir.path(),
            &params_map(case.clone()),
            Err(VarError::NotPresent),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, INVALID_PARAMS, "case={case}");
    }
}

#[test]
fn resolves_effective_policy_fail_closed_and_rejects_invalid_values() {
    assert_eq!(
        resolve_effective_policy(None, Err(VarError::NotPresent)).unwrap(),
        CloudEscalationPolicy::Allow
    );
    assert_eq!(
        resolve_effective_policy(
            Some(&json!({ "safety": { "cloud_escalation": "allow" } })),
            Ok("allow".into())
        )
        .unwrap(),
        CloudEscalationPolicy::Allow
    );
    assert_eq!(
        resolve_effective_policy(
            Some(&json!({ "safety": { "cloud_escalation": "ask" } })),
            Err(VarError::NotPresent)
        )
        .unwrap(),
        CloudEscalationPolicy::Never
    );
    assert_eq!(
        resolve_effective_policy(
            Some(&json!({ "safety": { "cloud_escalation": "allow" } })),
            Ok("never".into())
        )
        .unwrap(),
        CloudEscalationPolicy::Never
    );
    for bad_cfg in [
        json!({ "safety": "not-an-object" }),
        json!({ "safety": { "cloud_escalation": null } }),
        json!({ "safety": { "cloud_escalation": "   " } }),
        json!({ "safety": { "cloud_escalation": "bogus" } }),
        json!({ "safety": { "cloud_escalation": 123 } }),
    ] {
        assert_eq!(
            resolve_effective_policy(Some(&bad_cfg), Err(VarError::NotPresent))
                .unwrap_err()
                .0,
            POLICY_ERROR,
            "bad_cfg={bad_cfg}"
        );
    }
    assert_eq!(
        resolve_effective_policy(None, Ok("".into())).unwrap_err().0,
        POLICY_ERROR
    );
    assert_eq!(
        resolve_effective_policy(None, Ok("invalid".into()))
            .unwrap_err()
            .0,
        POLICY_ERROR
    );
    assert_eq!(
        resolve_effective_policy(None, Err(VarError::NotUnicode(OsString::from("bad"))))
            .unwrap_err()
            .0,
        POLICY_ERROR
    );
}

#[tokio::test]
async fn malformed_config_yaml_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), "safety: [unclosed").unwrap();
    let err = verify_key_with_env(
        dir.path(),
        &params_map(json!({ "provider": "ollama" })),
        Err(VarError::NotPresent),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, POLICY_ERROR);
}

#[tokio::test]
async fn unauthenticated_ollama_rejects_non_loopback_and_checks_local_server() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "llm_providers:\n  ollama:\n    base_url: 'https://ollama.example.com/v1'\n",
    )
    .unwrap();
    let err = verify_key_with_env(
        dir.path(),
        &params_map(json!({ "provider": "ollama" })),
        Err(VarError::NotPresent),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, POLICY_DENIED);

    // 200 valid JSON -> valid: true
    let (base, server) =
        spawn_mock_server(Router::new().route("/api/tags", get(|| async { r#"{"models":[]}"# })))
            .await;
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("model:\n  provider: ollama\n  base_url: '{base}/v1'\n"),
    )
    .unwrap();
    let ok = verify_key_with_env(
        dir.path(),
        &params_map(json!({ "provider": "ollama" })),
        Ok("never".into()),
    )
    .await
    .unwrap();
    assert_eq!(ok, json!({ "valid": true }));

    // Also test localhost pinning branch and mismatched model.provider fallback.
    let localhost_base = base.replacen("127.0.0.1", "localhost", 1);
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("model:\n  provider: ollama\n  base_url: '{localhost_base}/v1'\n"),
    )
    .unwrap();
    let ok_localhost = verify_key_with_env(
        dir.path(),
        &params_map(json!({ "provider": "ollama" })),
        Err(VarError::NotPresent),
    )
    .await
    .unwrap();
    assert_eq!(ok_localhost, json!({ "valid": true }));
    server.abort();

    // Closed port -> TRANSPORT_ERROR
    let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("llm_providers:\n  ollama:\n    base_url: 'http://127.0.0.1:{closed_port}/v1'\n"),
    )
    .unwrap();
    assert_eq!(
        verify_key_with_env(
            dir.path(),
            &params_map(json!({ "provider": "ollama" })),
            Err(VarError::NotPresent),
        )
        .await
        .unwrap_err()
        .0,
        TRANSPORT_ERROR
    );

    // Mismatched model.provider does not leak base_url to another provider.
    std::fs::write(
        dir.path().join("config.yaml"),
        "model:\n  provider: openai\n  base_url: 'https://api.openai.com/v1'\nsafety:\n  cloud_escalation: never\n",
    )
    .unwrap();
    assert_eq!(
        verify_key_with_env(
            dir.path(),
            &params_map(json!({ "provider": "anthropic", "api_key": "sk-test" })),
            Err(VarError::NotPresent),
        )
        .await
        .unwrap_err()
        .0,
        POLICY_DENIED
    );

    // 401 -> valid: false
    let (base, server) = spawn_mock_server(Router::new().route(
        "/api/tags",
        get(|| async { (StatusCode::UNAUTHORIZED, "denied") }),
    ))
    .await;
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("llm_providers:\n  ollama:\n    base_url: '{base}/v1'\n"),
    )
    .unwrap();
    let rejected = verify_key_with_env(
        dir.path(),
        &params_map(json!({ "provider": "ollama" })),
        Err(VarError::NotPresent),
    )
    .await
    .unwrap();
    assert_eq!(rejected, json!({ "valid": false }));
    server.abort();

    // 429 -> RATE_LIMITED, 500 -> PROVIDER_ERROR, invalid JSON -> PROVIDER_ERROR
    let (base, server) = spawn_mock_server(Router::new().route(
        "/api/tags",
        get(|| async { (StatusCode::TOO_MANY_REQUESTS, "slow down") }),
    ))
    .await;
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("llm_providers:\n  ollama:\n    base_url: '{base}/v1'\n"),
    )
    .unwrap();
    assert_eq!(
        verify_key_with_env(
            dir.path(),
            &params_map(json!({ "provider": "ollama" })),
            Err(VarError::NotPresent),
        )
        .await
        .unwrap_err()
        .0,
        RATE_LIMITED
    );
    server.abort();

    let (base, server) = spawn_mock_server(Router::new().route(
        "/api/tags",
        get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "oops") }),
    ))
    .await;
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("llm_providers:\n  ollama:\n    base_url: '{base}/v1'\n"),
    )
    .unwrap();
    assert_eq!(
        verify_key_with_env(
            dir.path(),
            &params_map(json!({ "provider": "ollama" })),
            Err(VarError::NotPresent),
        )
        .await
        .unwrap_err()
        .0,
        PROVIDER_ERROR
    );
    server.abort();

    let (base, server) =
        spawn_mock_server(Router::new().route("/api/tags", get(|| async { "not-json" }))).await;
    assert_eq!(
        probe_unauthenticated_local_ollama_with_limit(&format!("{base}/v1"), 1024)
            .await
            .unwrap_err()
            .0,
        PROVIDER_ERROR
    );
    server.abort();

    // Valid JSON missing `models` array -> PROVIDER_ERROR.
    let (base, server) =
        spawn_mock_server(Router::new().route("/api/tags", get(|| async { r#"{"ok":true}"# })))
            .await;
    let err = probe_unauthenticated_local_ollama_with_limit(&format!("{base}/v1"), 1024)
        .await
        .unwrap_err();
    assert_eq!(err.0, PROVIDER_ERROR);
    assert!(err.1.contains("unexpected response structure"));
    server.abort();

    // Structurally valid Ollama payload succeeds under generous limit and fails under 4-byte limit.
    let (base, server) =
        spawn_mock_server(Router::new().route("/api/tags", get(|| async { r#"{"models":[]}"# })))
            .await;
    assert_eq!(
        probe_unauthenticated_local_ollama_with_limit(&format!("{base}/v1"), 1024)
            .await
            .unwrap(),
        json!({ "valid": true })
    );
    let oversized = probe_unauthenticated_local_ollama_with_limit(&format!("{base}/v1"), 4)
        .await
        .unwrap_err();
    assert_eq!(oversized.0, PROVIDER_ERROR);
    assert!(oversized.1.contains("size limit"));
    server.abort();

    // Redirect is rejected without contacting destination TCP listener.
    let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
    let loc = format!("http://127.0.0.1:{target_port}/stolen");
    let (redir_base, redir_srv) = spawn_mock_server(Router::new().route(
        "/api/tags",
        get(move || {
            let loc = loc.clone();
            async move { (StatusCode::FOUND, [("location", loc)]) }
        }),
    ))
    .await;
    assert_eq!(
        probe_unauthenticated_local_ollama_with_limit(&format!("{redir_base}/v1"), 1024)
            .await
            .unwrap_err()
            .0,
        PROVIDER_ERROR
    );
    assert!(tokio::time::timeout(
        std::time::Duration::from_millis(50),
        target_listener.accept()
    )
    .await
    .is_err());
    redir_srv.abort();
}

#[tokio::test]
async fn authenticated_provider_respects_policy_and_maps_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "safety:\n  cloud_escalation: ask\n",
    )
    .unwrap();
    let secret = ["sk-", "ant-", "verify-rpc-secret-998877"].concat();
    let err = verify_key_with_env(
        dir.path(),
        &params_map(json!({ "provider": "anthropic", "api_key": secret.as_str() })),
        Err(VarError::NotPresent),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, POLICY_DENIED);
    assert!(!err.1.contains(secret.as_str()));

    // Authenticated mock OpenAI endpoint returning 401 -> valid: false
    let (base, server) = spawn_mock_server(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::UNAUTHORIZED,
                r#"{"error":{"message":"bad key"}}"#,
            )
        }),
    ))
    .await;
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("llm_providers:\n  openai:\n    base_url: '{base}/v1'\n"),
    )
    .unwrap();
    let rejected = verify_key_with_env(
        dir.path(),
        &params_map(json!({ "provider": "openai", "api_key": secret, "model": "gpt-4o-mini" })),
        Err(VarError::NotPresent),
    )
    .await
    .unwrap();
    assert_eq!(rejected, json!({ "valid": false }));
    server.abort();

    // Provider 500 echoing the secret must never leak it at the RPC boundary.
    let secret_body = format!(r#"{{"error":"rejected {secret}"}}"#);
    let (base, server) = spawn_mock_server(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let body = secret_body.clone();
            async move { (StatusCode::INTERNAL_SERVER_ERROR, body) }
        }),
    ))
    .await;
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("llm_providers:\n  openai:\n    base_url: '{base}/v1'\n"),
    )
    .unwrap();
    let err = verify_key_with_env(
        dir.path(),
        &params_map(json!({ "provider": "openai", "api_key": secret, "model": "gpt-4o-mini" })),
        Err(VarError::NotPresent),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, PROVIDER_ERROR);
    assert!(!err.1.contains(secret.as_str()));
    server.abort();
}

#[test]
fn maps_all_verification_statuses() {
    assert_eq!(
        map_verification_status(ApiKeyVerificationStatus::Valid).unwrap(),
        json!({ "valid": true })
    );
    assert_eq!(
        map_verification_status(ApiKeyVerificationStatus::Unauthorized).unwrap(),
        json!({ "valid": false })
    );
    assert_eq!(
        map_verification_status(ApiKeyVerificationStatus::Forbidden).unwrap(),
        json!({ "valid": false })
    );
    for (status, code) in [
        (ApiKeyVerificationStatus::BlockedByPolicy, POLICY_DENIED),
        (ApiKeyVerificationStatus::InvalidInput, INVALID_PARAMS),
        (ApiKeyVerificationStatus::RateLimited, RATE_LIMITED),
        (ApiKeyVerificationStatus::NetworkError, TRANSPORT_ERROR),
        (ApiKeyVerificationStatus::ProviderError, PROVIDER_ERROR),
    ] {
        assert_eq!(map_verification_status(status).unwrap_err().0, code);
    }
}

#[tokio::test]
async fn covers_empty_safety_section_llm_provider_url_and_truncated_ollama_stream() {
    assert_eq!(
        resolve_effective_policy(Some(&json!({ "safety": {} })), Err(VarError::NotPresent))
            .unwrap(),
        CloudEscalationPolicy::Allow
    );
    assert_eq!(
        super::verify_key::configured_base_url(
            Some(&json!({
                "llm_providers": { "ollama": { "base_url": "http://127.0.0.1:11434" } }
            })),
            "ollama",
            "ollama"
        )
        .as_deref(),
        Some("http://127.0.0.1:11434")
    );
    assert!(super::verify_key::configured_base_url(
        Some(&json!({ "llm_providers": {} })),
        "ollama",
        "ollama"
    )
    .is_none());

    let trunc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = trunc.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = trunc.accept().await.unwrap();
        let mut req = [0u8; 512];
        let _ = stream.read(&mut req).await;
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
            .await;
    });
    let err =
        probe_unauthenticated_local_ollama_with_limit(&format!("http://127.0.0.1:{port}/v1"), 1024)
            .await
            .unwrap_err();
    assert_eq!(err.0, TRANSPORT_ERROR);
    let _ = srv.await;
}
