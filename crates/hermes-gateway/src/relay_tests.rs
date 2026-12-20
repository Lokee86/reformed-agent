use super::*;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
fn passthrough_forward_decodes_exact_body_and_headers() {
    let body = b"{\"type\":2,\"data\":{\"name\":\"ship\"}}";
    let frame = json!({
        "type": "passthrough_forward",
        "bufferId": "buf-1",
        "forward": {
            "platform": "discord",
            "botId": "bot-7",
            "method": "POST",
            "path": "/interactions",
            "headers": [["content-type", "application/json"], ["x-extra", "1"]],
            "bodyB64": general_purpose::STANDARD.encode(body),
        }
    });
    let forward = relay_passthrough_forward_from_frame(&frame).expect("forward");
    assert_eq!(forward.platform, "discord");
    assert_eq!(forward.bot_id, "bot-7");
    assert_eq!(forward.body, body);
    assert_eq!(forward.body_b64(), general_purpose::STANDARD.encode(body));
    assert_eq!(forward.buffer_id.as_deref(), Some("buf-1"));
    assert_eq!(
        forward.headers,
        vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-extra".to_string(), "1".to_string())
        ]
    );
}

#[test]
fn passthrough_forward_tolerates_malformed_body() {
    let frame = json!({
        "type": "passthrough_forward",
        "forward": {"platform": "discord", "bodyB64": "not-base64!!!"}
    });
    let forward = relay_passthrough_forward_from_frame(&frame).expect("forward");
    assert!(forward.body.is_empty());
}

#[test]
fn relay_control_frames_match_connector_contract() {
    assert_eq!(relay_going_idle_frame(), json!({"type": "going_idle"}));
    assert_eq!(
        relay_inbound_ack_frame(" buf-9 ").unwrap(),
        json!({"type": "inbound_ack", "bufferId": "buf-9"})
    );
    assert!(relay_inbound_ack_frame("   ").is_none());
}

#[test]
fn relay_identity_token_mode_defaults_to_nous_portal() {
    let cfg = RelayIdentityProviderConfig::default();
    assert_eq!(
        relay_identity_token_mode(&cfg),
        RelayIdentityTokenMode::NousPortal
    );
}

#[test]
fn relay_identity_provider_env_token_url_wins_over_config() {
    let env = RelayIdentityProviderConfig::new(
        " https://env-idp.example/token ",
        "env-client",
        "env-secret",
        "env.scope",
    );
    let config = RelayIdentityProviderConfig::new(
        "https://cfg-idp.example/token",
        "cfg-client",
        "cfg-secret",
        "cfg.scope",
    );

    let resolved = relay_identity_provider_config_from_sources(env, config);

    assert_eq!(resolved.token_url, "https://env-idp.example/token");
    assert_eq!(resolved.client_id, "env-client");
    assert_eq!(resolved.client_secret, "env-secret");
    assert_eq!(resolved.scope, "env.scope");
    assert_eq!(
        relay_identity_token_mode(&resolved),
        RelayIdentityTokenMode::GenericOidcClientCredentials
    );
}

#[test]
fn relay_identity_provider_config_fills_from_config_and_env_overrides_creds() {
    let env = RelayIdentityProviderConfig::new("", "env-client", "", "env.scope");
    let config = RelayIdentityProviderConfig::new(
        "https://cfg-idp.example/token",
        "cfg-client",
        "cfg-secret",
        "cfg.scope",
    );

    let resolved = relay_identity_provider_config_from_sources(env, config);

    assert_eq!(resolved.token_url, "https://cfg-idp.example/token");
    assert_eq!(resolved.client_id, "env-client");
    assert_eq!(resolved.client_secret, "cfg-secret");
    assert_eq!(resolved.scope, "env.scope");
}

#[test]
fn relay_client_credentials_form_matches_oidc_contract() {
    let form = relay_client_credentials_form(&RelayIdentityProviderConfig::new(
        "https://idp.example/token",
        "agent-client",
        "shh",
        "connector.provision",
    ))
    .expect("form");

    assert_eq!(
        form,
        vec![
            ("grant_type".to_string(), "client_credentials".to_string()),
            ("client_id".to_string(), "agent-client".to_string()),
            ("client_secret".to_string(), "shh".to_string()),
            ("scope".to_string(), "connector.provision".to_string()),
        ]
    );
}

#[test]
fn relay_client_credentials_form_fails_closed_without_secret() {
    let err = relay_client_credentials_form(&RelayIdentityProviderConfig::new(
        "https://idp.example/token",
        "agent-client",
        "",
        "",
    ))
    .expect_err("missing secret");

    assert_eq!(err, RelayIdentityTokenError::MissingClientCredentials);
    assert!(err.to_string().contains("client_id/client_secret missing"));
}

#[tokio::test]
async fn relay_client_credentials_fetch_posts_form_and_returns_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(header("accept", "application/json"))
        .and(body_string_contains("grant_type=client_credentials"))
        .and(body_string_contains("client_id=agent-client"))
        .and(body_string_contains("client_secret=shh"))
        .and(body_string_contains("scope=connector.provision"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "idp-workload-token",
            "token_type": "Bearer",
        })))
        .expect(1)
        .mount(&server)
        .await;

    let token = relay_fetch_client_credentials_identity_token(&RelayIdentityProviderConfig::new(
        format!("{}/token", server.uri()),
        "agent-client",
        "shh",
        "connector.provision",
    ))
    .await
    .expect("token");

    assert_eq!(token, "idp-workload-token");
    server.verify().await;
}

#[tokio::test]
async fn relay_client_credentials_fetch_requires_access_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"token_type":"Bearer"})))
        .mount(&server)
        .await;

    let err = relay_fetch_client_credentials_identity_token(&RelayIdentityProviderConfig::new(
        format!("{}/token", server.uri()),
        "c",
        "s",
        "",
    ))
    .await
    .expect_err("missing token");

    assert_eq!(err, RelayIdentityTokenError::MissingAccessToken);
}

#[test]
fn relay_scope_id_prefers_canonical_and_falls_back_to_guild_alias() {
    assert_eq!(
        relay_scope_id_from_source(&json!({"scope_id": "S1", "guild_id": "G1"})).as_deref(),
        Some("S1")
    );
    assert_eq!(
        relay_scope_id_from_source(&json!({"guild_id": "G1"})).as_deref(),
        Some("G1")
    );
    assert!(relay_scope_id_from_source(&json!({"scope_id": "  "})).is_none());
}

#[test]
fn relay_scope_id_dual_writes_canonical_and_legacy_keys() {
    let mut source = json!({"platform": "discord", "chat_id": "C1"});
    assert!(relay_dual_write_scope_id(&mut source, "S1"));
    assert_eq!(source["scope_id"], "S1");
    assert_eq!(source["guild_id"], "S1");
    assert!(!relay_dual_write_scope_id(&mut source, " "));
    let mut non_object = json!(null);
    assert!(!relay_dual_write_scope_id(&mut non_object, "S1"));
}

#[test]
fn terminal_4401_after_handshake_maps_to_disabled_not_retrying() {
    assert_eq!(
        relay_close_disposition(Some(RELAY_UNAUTHORIZED_CLOSE_CODE), true),
        RelayCloseDisposition::Disabled
    );
    assert_eq!(
        relay_platform_state_for_close(Some(RELAY_UNAUTHORIZED_CLOSE_CODE), true),
        "disabled"
    );
    assert_eq!(
        relay_close_disposition(Some(RELAY_UNAUTHORIZED_CLOSE_CODE), false),
        RelayCloseDisposition::Retryable
    );
    assert_eq!(relay_platform_state_for_close(Some(1006), true), "retrying");
}

#[test]
fn relay_policy_url_maps_ws_to_http_management_plane() {
    assert_eq!(
        relay_policy_url("wss://relay.example.test/relay/").as_deref(),
        Some("https://relay.example.test/relay/policy")
    );
    assert_eq!(
        relay_policy_url("ws://127.0.0.1:8080/relay").as_deref(),
        Some("http://127.0.0.1:8080/relay/policy")
    );
    assert_eq!(
        relay_policy_url("ws://localhost:8080/relay").as_deref(),
        Some("http://localhost:8080/relay/policy")
    );
    assert_eq!(
        relay_policy_url("ws://[::1]:8080/relay").as_deref(),
        Some("http://[::1]:8080/relay/policy")
    );
    assert!(relay_policy_url("ws://relay.example.test/relay").is_none());
    assert!(relay_policy_url("http://relay.example.test/relay").is_none());
    assert!(relay_policy_url("ws://10.0.0.5:8080/relay").is_none());
    assert!(relay_policy_url("file:///tmp/relay").is_none());
}

#[test]
fn wake_url_prefers_env_and_trims_trailing_slash() {
    assert_eq!(
        relay_wake_url_from_sources(
            Some(" https://wake.example.test/ "),
            Some("https://config.example.test/")
        )
        .as_deref(),
        Some("https://wake.example.test")
    );
    assert_eq!(
        relay_wake_url_from_sources(Some(" "), Some("https://config.example.test/")).as_deref(),
        Some("https://config.example.test")
    );
    assert!(relay_wake_url_from_sources(Some(" "), Some(" ")).is_none());
}

#[test]
fn relevance_policy_projects_platform_knobs() {
    assert!(relay_relevance_policy(None, Vec::<String>::new(), None).is_none());
    let policy =
        relay_relevance_policy(Some(true), ["chan-a, chan-b", "thread-1"], Some("mentions"))
            .expect("policy");
    assert_eq!(policy.require_address, Some(true));
    assert_eq!(
        policy.free_response_scopes,
        vec![
            "chan-a".to_string(),
            "chan-b".to_string(),
            "thread-1".to_string()
        ]
    );
    assert!(policy.allow_other_bots);
    assert_eq!(
        serde_json::to_value(&policy).unwrap(),
        json!({
            "requireAddress": true,
            "freeResponseScopes": ["chan-a", "chan-b", "thread-1"],
            "allowOtherBots": true
        })
    );
}

#[tokio::test]
async fn relay_identity_token_error_display_and_passthrough_edge_cases() {
    assert!(RelayIdentityTokenError::Request("boom".into())
        .to_string()
        .contains("boom"));
    assert!(RelayIdentityTokenError::MissingAccessToken
        .to_string()
        .contains("no access_token"));
    assert!(relay_passthrough_forward_from_frame(&json!({"type": "other"})).is_none());
    let forward = relay_passthrough_forward_from_frame(&json!({
        "type": "passthrough_forward",
        "forward": {
            "platform": "discord",
            "botId": "b1",
            "method": "POST",
            "path": "/hook",
            "headers": [["bad-pair"], ["x-ok", "1"]],
            "bodyB64": ""
        }
    }))
    .expect("forward");
    assert_eq!(forward.headers, vec![("x-ok".to_string(), "1".to_string())]);

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let cfg = RelayIdentityProviderConfig {
        token_url: server.uri(),
        client_id: "cid".into(),
        client_secret: "csec".into(),
        scope: String::new(),
    };
    let err = relay_fetch_client_credentials_identity_token(&cfg)
        .await
        .unwrap_err();
    assert!(matches!(err, RelayIdentityTokenError::Request(ref msg) if msg.contains("500")));
}
