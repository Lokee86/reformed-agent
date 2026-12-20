use super::*;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn relay_client_credentials_preserves_trailing_slash_on_token_url() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"access_token": "slash-token"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "wrong"})))
        .expect(0)
        .mount(&server)
        .await;

    let token = relay_fetch_client_credentials_identity_token(&RelayIdentityProviderConfig::new(
        format!("{}/token/", server.uri()),
        "agent-client",
        "shh",
        "",
    ))
    .await
    .expect("token with trailing slash");

    assert_eq!(token, "slash-token");
    server.verify().await;
}

#[tokio::test]
async fn relay_client_credentials_refuses_http_redirects() {
    let server = MockServer::start().await;
    Mock::given(path("/redirected"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "leaked"})))
        .expect(0)
        .mount(&server)
        .await;

    for status in [302u16, 307, 308] {
        let route = format!("/token-{status}");
        Mock::given(method("POST"))
            .and(path(route.as_str()))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("location", format!("{}/redirected", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;

        let err = relay_fetch_client_credentials_identity_token(&RelayIdentityProviderConfig::new(
            format!("{}{route}", server.uri()),
            "agent-client",
            "shh",
            "",
        ))
        .await
        .expect_err("redirect must not be followed");

        let code = status.to_string();
        assert!(matches!(err, RelayIdentityTokenError::Request(ref msg) if msg.contains(&code)));
    }
    server.verify().await;
}

#[test]
fn relay_tls_or_loopback_enforces_transport_security_across_helpers() {
    assert!(require_tls_or_loopback_relay_url("   ").is_err());
    assert!(require_tls_or_loopback_relay_url("not a url").is_err());
    assert!(require_tls_or_loopback_relay_url("mailto:user@example.test").is_err());
    assert!(require_tls_or_loopback_relay_url("ftp://relay.example.test/relay").is_err());
    for non_loopback in [
        "ws://relay.example.test/relay",
        "http://[2001:db8::1]/relay",
        "ws://localhost@remote.test/relay",
        "ws://x.localhost/relay",
        "ws://[::ffff:192.0.2.1]/relay",
    ] {
        assert!(
            require_tls_or_loopback_relay_url(non_loopback)
                .unwrap_err()
                .contains("non-loopback"),
            "{non_loopback}"
        );
    }
    assert!(require_tls_or_loopback_relay_url("http://LOCALHOST./relay").is_ok());
    assert!(require_tls_or_loopback_relay_url("http://[::ffff:127.0.0.1]:8080/relay").is_ok());
    assert_eq!(
        require_tls_or_loopback_relay_url("https://idp.example.test/token?next=https://app.test/")
            .unwrap()
            .as_str(),
        "https://idp.example.test/token?next=https://app.test/"
    );
}

#[test]
fn relay_dial_and_media_urls_preserve_or_trim_trailing_slash() {
    assert_eq!(
        relay_dial_url("wss://relay.example.test/ws/").unwrap(),
        "wss://relay.example.test/ws/"
    );
    assert_eq!(
        relay_dial_url("ws://127.0.0.1:8080/ws").unwrap(),
        "ws://127.0.0.1:8080/ws"
    );
    assert!(relay_dial_url("https://relay.example.test/ws").is_err());
    assert!(relay_dial_url("ws://relay.example.test/ws").is_err());

    assert_eq!(
        relay_media_base_url("wss://relay.example.test/relay/").unwrap(),
        "https://relay.example.test/relay"
    );
    assert_eq!(
        relay_media_base_url("ws://127.0.0.1:8080/relay").unwrap(),
        "http://127.0.0.1:8080/relay"
    );
    assert!(relay_media_base_url("ws://relay.example.test/relay").is_err());
}

#[test]
fn relay_dial_redirect_hop_validates_target_and_blocks_downgrade() {
    let hop1 = validate_relay_dial_redirect_hop("wss://relay.example.test/ws", "/v2/").unwrap();
    assert_eq!(hop1, "wss://relay.example.test/v2/");
    assert_eq!(
        validate_relay_dial_redirect_hop(&hop1, "socket").unwrap(),
        "wss://relay.example.test/v2/socket"
    );
    assert_eq!(
        validate_relay_dial_redirect_hop(
            "wss://relay.example.test/ws",
            "wss://edge.example.test/ws"
        )
        .unwrap(),
        "wss://edge.example.test/ws"
    );
    assert_eq!(
        validate_relay_dial_redirect_hop("ws://127.0.0.1:8080/ws", "ws://localhost:8081/ws")
            .unwrap(),
        "ws://localhost:8081/ws"
    );
    assert!(
        validate_relay_dial_redirect_hop("ws://127.0.0.1:8080/ws", "ws://evil.example/ws")
            .unwrap_err()
            .contains("non-loopback")
    );
    assert!(validate_relay_dial_redirect_hop(
        "wss://relay.example.test/ws",
        "ws://127.0.0.1:8080/ws"
    )
    .unwrap_err()
    .contains("downgrade"));
    assert!(validate_relay_dial_redirect_hop(
        "wss://relay.example.test/ws",
        "https://relay.example.test/ws"
    )
    .is_err());
    assert!(validate_relay_dial_redirect_hop("wss://relay.example.test/ws", "  ").is_err());
    assert!(
        validate_relay_dial_redirect_hop("wss://relay.example.test/ws", "wss://[::1")
            .unwrap_err()
            .contains("invalid relay redirect location")
    );
    assert!(validate_relay_dial_redirect_hop("ws://evil.example/ws", "/v2").is_err());
}

#[tokio::test]
async fn relay_client_credentials_rejects_remote_plaintext_and_ws_token_urls() {
    let remote_http = RelayIdentityProviderConfig {
        token_url: "http://idp.example.test/token".into(),
        client_id: "cid".into(),
        client_secret: "csec".into(),
        scope: String::new(),
    };
    let err = relay_fetch_client_credentials_identity_token(&remote_http)
        .await
        .unwrap_err();
    assert!(
        matches!(err, RelayIdentityTokenError::Request(ref msg) if msg.contains("non-loopback"))
    );

    let ws_url = RelayIdentityProviderConfig {
        token_url: "wss://idp.example.test/token".into(),
        client_id: "cid".into(),
        client_secret: "csec".into(),
        scope: String::new(),
    };
    let err = relay_fetch_client_credentials_identity_token(&ws_url)
        .await
        .unwrap_err();
    assert!(matches!(err, RelayIdentityTokenError::Request(ref msg) if msg.contains("https")));
}
