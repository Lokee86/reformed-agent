use std::time::Duration;

use reqwest::Url;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::http::{
    build_portal_endpoint, checked_next_body_len, fetch_jwks_with_limits, https_client_builder,
    loopback_client_builder, validate_configured_url, verify_built_endpoint, ChronosHttpClients,
    JWKS_MAX_BYTES,
};
use super::*;

pub(super) const TEST_TOKEN: &str = "chronos-secret-token-value";
pub(super) const CALLBACK: &str = "https://callback.example/fire";

fn userinfo_url(scheme: &str, user: &str, pass: Option<&str>, host: &str) -> String {
    let mut url = String::from(scheme);
    url.push_str("://");
    if !user.is_empty() {
        url.push_str(user);
    }
    if let Some(secret) = pass {
        url.push(':');
        url.push_str(secret);
    }
    url.push('@');
    url.push_str(host);
    url
}

pub(super) fn test_provider(portal_url: String, timeout: Duration) -> ChronosNasCronProvider {
    let config = ChronosConfig {
        provider: "chronos".into(),
        portal_url,
        callback_url: CALLBACK.into(),
        request_timeout_seconds: 2,
        ..ChronosConfig::default()
    };
    let clients = ChronosHttpClients::new(Duration::from_secs(2));
    ChronosNasCronProvider::with_test_overrides(
        config,
        clients,
        Some(TEST_TOKEN.into()),
        Some(timeout),
    )
}

pub(super) async fn read_request_head(reader: &mut BufReader<tokio::net::TcpStream>) -> String {
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let request_line = line.trim_end().to_string();
    let mut content_length = 0usize;
    loop {
        line.clear();
        let read = reader.read_line(&mut line).await.unwrap();
        if read == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap();
            }
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).await.unwrap();
    }
    request_line
}

fn assert_all_invalid(urls: &[String]) {
    for raw in urls {
        let err = validate_configured_url(raw, "Chronos JWKS fetch failed").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Scheduler error: Chronos JWKS fetch failed: invalid endpoint URL"
        );
    }
}

const MALFORMED_RAW_URLS: &[&str] = &[
    "",
    " https://portal.example",
    "https://portal.example ",
    "https://portal.example/\t",
    "https://portal.example/\n",
    "https://portal.example/\0",
    "https://portal.example/\u{00a0}",
    "https://portal.example/a\\b",
    "https:\\\\portal.example",
    "https:portal.example",
    "//portal.example",
    "ftp://portal.example",
    "https://",
    "https:///path",
    "https://portal%2eexample",
    "http://%6cocalhost:8080",
    "http://[::1%25lo0]:8080",
    "http://[::1",
    "http://[]",
    "http://[[::1]]",
    "http://[::1]extra",
    "http://[::1]:",
    "http://[::1]:0",
    "http://[::1]:65536",
    "https://[::g]",
    "http://host]",
    "http://ho[st",
    "https://:443",
    "https://portal.example:",
    "https://portal.example:0",
    "https://portal.example:0443",
    "https://portal.example:65536",
    "https://portal.example:abc",
    "https://portal.example:443:80",
    "https://portal.example?a=1",
    "https://portal.example#frag",
];

const TRAVERSAL_AND_NON_LOOPBACK_URLS: &[&str] = &[
    "https://portal.example/a//b",
    "https://portal.example/.",
    "https://portal.example/..",
    "https://portal.example/a/../b",
    "https://portal.example/a/./b",
    "https://portal.example/%2e",
    "https://portal.example/%2E",
    "https://portal.example/%2e%2e",
    "https://portal.example/.%2e",
    "https://portal.example/%2e.",
    "https://portal.example/%2f",
    "https://portal.example/%5c",
    "https://portal.example/%3f",
    "https://portal.example/%23",
    "https://portal.example/%00",
    "https://portal.example/%252e%252e",
    "https://portal.example/%2",
    "https://portal.example/%zz",
    "http://portal.example",
    "http://10.0.0.1:8080",
    "http://0.0.0.0:8080",
    "http://[::]:8080",
    "http://127..0.1:8080",
    "http://127.0.0.256:8080",
    "http://127.0.0.1.1:8080",
];

#[test]
fn rejects_malformed_and_ambiguous_raw_urls() {
    let mut invalid: Vec<String> = MALFORMED_RAW_URLS.iter().map(|s| (*s).into()).collect();
    invalid.push(userinfo_url("https", "", None, "portal.example"));
    invalid.push(userinfo_url("https", "acct", None, "portal.example"));
    invalid.push(userinfo_url(
        "https",
        "acct",
        Some("secret"),
        "portal.example",
    ));
    assert_all_invalid(&invalid);
}

#[test]
fn rejects_non_canonical_loopback_and_traversal_urls() {
    let mut invalid: Vec<String> = TRAVERSAL_AND_NON_LOOPBACK_URLS
        .iter()
        .map(|s| (*s).into())
        .collect();
    for scheme in ["http", "https"] {
        for host in [
            "127.1",
            "0177.0.0.1",
            "127.00.0.1",
            "2130706433",
            "0x7f000001",
            "[0:0:0:0:0:0:0:1]",
            "[::ffff:127.0.0.1]",
            "[::127.0.0.1]",
            "sub.localhost",
            "localhost.",
            "\u{ff4c}ocalhost",
        ] {
            invalid.push(format!("{scheme}://{host}:8443/jwks"));
        }
    }
    assert_all_invalid(&invalid);
}

#[test]
fn accepts_valid_targets_and_verifies_built_endpoint_invariants() {
    for (raw, expect_loopback) in [
        ("https://portal.example", false),
        ("https://portal.example/", false),
        ("https://portal.example/.well-known/jwks.json", false),
        ("https://portal.example/tenant%20a/v1", false),
        ("https://1.1.1.1:8443/jwks", false),
        ("https://[2606:4700:4700::1111]:8443/jwks", false),
        ("http://127.0.0.1:8080/", true),
        ("http://127.255.0.1:8080", true),
        ("https://127.0.0.1:8443", true),
        ("http://[::1]:8080/jwks", true),
        ("https://[::1]:8443", true),
        ("http://localhost:8080", true),
        ("http://LOCALHOST:8080", true),
        ("https://localhost:8443", true),
    ] {
        let endpoint = validate_configured_url(raw, "Chronos list failed").unwrap();
        assert_eq!(endpoint.is_loopback, expect_loopback);
    }
    let built = build_portal_endpoint(
        "https://portal.example/tenant/v2/",
        PROVISION_SEGMENTS,
        "Chronos provision failed",
    )
    .unwrap();
    assert_eq!(built.url.path(), "/tenant/v2/api/agent-cron/provision");
}

#[test]
fn verify_built_endpoint_and_checked_body_len_enforce_invariants() {
    let base = Url::parse("https://portal.example/v1").unwrap();
    let with_user = Url::parse(&userinfo_url(
        "https",
        "acct",
        None,
        "portal.example/v1/api",
    ))
    .unwrap();
    for bad in [
        Url::parse("https://other.example/v1/api").unwrap(),
        Url::parse("https://portal.example/v2/api").unwrap(),
        Url::parse("https://portal.example/v1/api?x=1").unwrap(),
        Url::parse("https://portal.example/v1/api#f").unwrap(),
        with_user,
    ] {
        assert!(verify_built_endpoint(&base, &bad, "/v1/api", "Chronos list failed").is_err());
    }
    assert_eq!(checked_next_body_len(usize::MAX, 1, usize::MAX), None);
    assert_eq!(checked_next_body_len(100, 0, 100), Some(100));
    assert_eq!(checked_next_body_len(100, 1, 100), None);
}

#[test]
fn debug_redacts_configured_urls_and_clamps_zero_timeout() {
    let config = ChronosConfig {
        provider: "chronos".into(),
        portal_url: "https://secret-portal.example/private".into(),
        callback_url: "https://secret-callback.example/hook".into(),
        expected_audience: "secret-aud-value".into(),
        nas_jwks_url: "https://secret-jwks.example/keys".into(),
        request_timeout_seconds: 0,
        ..ChronosConfig::default()
    };
    let provider = ChronosNasCronProvider::new(config.clone());
    assert_eq!(provider.config(), &config);
    assert_eq!(provider.request_timeout(), Duration::from_secs(1));

    let debug_cfg = format!("{config:?}");
    let debug_provider = format!("{provider:?}");
    let debug_clients = format!(
        "{:?}",
        ChronosHttpClients::new(Duration::from_secs(1)).unwrap()
    );
    let debug_endpoint = format!(
        "{:?}",
        validate_configured_url(&config.portal_url, "Chronos list failed").unwrap()
    );
    let claims = ChronosFireClaims {
        purpose: Some("cron_fire".into()),
        iss: Some("https://secret-portal.example/private".into()),
        aud: Some(serde_json::json!("secret-aud-value")),
        exp: Some(123),
        nbf: None,
    };
    let debug_claims = format!("{claims:?}");
    for needle in [
        "secret-portal.example",
        "secret-callback.example",
        "secret-aud-value",
        "secret-jwks.example",
    ] {
        assert!(!debug_cfg.contains(needle));
        assert!(!debug_provider.contains(needle));
        assert!(!debug_endpoint.contains(needle));
        assert!(!debug_claims.contains(needle));
    }
    assert!(debug_clients.contains("ChronosHttpClients"));
    assert!(debug_endpoint.contains("ValidatedEndpoint"));
    assert!(debug_claims.contains("ChronosFireClaims"));
}

#[test]
fn client_builder_errors_propagate_without_fallback() {
    let bad_https = ChronosHttpClients::from_builders(
        reqwest::Client::builder().user_agent("\r\n"),
        loopback_client_builder(Duration::from_secs(1)),
    );
    assert_eq!(bad_https.unwrap_err(), "HTTP client unavailable");
    let bad_loopback = ChronosHttpClients::from_builders(
        https_client_builder(Duration::from_secs(1)),
        reqwest::Client::builder().user_agent("\r\n"),
    );
    assert_eq!(bad_loopback.unwrap_err(), "HTTP client unavailable");
}

#[tokio::test]
async fn stored_client_build_failures_fail_closed_without_fallback() {
    let config = ChronosConfig {
        provider: "chronos".into(),
        portal_url: "https://portal.example".into(),
        callback_url: CALLBACK.into(),
        ..ChronosConfig::default()
    };
    let broken = ChronosNasCronProvider::with_test_overrides(
        config,
        Err("HTTP client unavailable"),
        Some(TEST_TOKEN.into()),
        Some(Duration::from_secs(1)),
    );
    let list_e = broken.list_armed().await.unwrap_err().to_string();
    let prov_e = broken
        .provision("j1", "2030-01-01T00:00:00Z", "k")
        .await
        .unwrap_err()
        .to_string();
    let canc_e = broken.cancel_one("j1").await.unwrap_err().to_string();
    let jwks_e = fetch_jwks_with_limits(
        "https://portal.example/jwks",
        &Err("HTTP client unavailable"),
        Duration::from_secs(1),
        JWKS_MAX_BYTES,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        list_e,
        "Scheduler error: Chronos list failed: HTTP client unavailable"
    );
    assert_eq!(
        prov_e,
        "Scheduler error: Chronos provision failed: HTTP client unavailable"
    );
    assert_eq!(
        canc_e,
        "Scheduler error: Chronos cancel failed: HTTP client unavailable"
    );
    assert_eq!(
        jwks_e,
        "Scheduler error: Chronos JWKS fetch failed: HTTP client unavailable"
    );
}

fn spawn_prefix_server(listener: TcpListener) -> tokio::task::JoinHandle<Vec<String>> {
    tokio::spawn(async move {
        let mut lines = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            for reply in [
                "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"armed\":[]}",
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                lines.push(read_request_head(&mut reader).await);
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        })
        .await
        .unwrap();
        lines
    })
}

#[tokio::test]
async fn portal_preserves_prefix_and_validates_url_before_reading_credentials() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = spawn_prefix_server(listener);

    let provider = test_provider(format!("http://{addr}/tenant/v2/"), Duration::from_secs(2));
    assert!(provider.list_armed().await.unwrap().is_empty());
    provider
        .provision("j1", "2030-01-01T00:00:00Z", "j1:2030")
        .await
        .unwrap();
    provider.cancel_one("j1").await.unwrap();
    assert_eq!(
        server.await.unwrap(),
        vec![
            "GET /tenant/v2/api/agent-cron/list HTTP/1.1",
            "POST /tenant/v2/api/agent-cron/provision HTTP/1.1",
            "POST /tenant/v2/api/agent-cron/cancel HTTP/1.1",
        ]
    );

    let untrusted = ChronosNasCronProvider::new(ChronosConfig {
        provider: "chronos".into(),
        portal_url: "http://untrusted.example/prefix".into(),
        callback_url: CALLBACK.into(),
        ..ChronosConfig::default()
    });
    let err = untrusted.list_armed().await.unwrap_err().to_string();
    assert!(err.contains("Chronos list failed: invalid endpoint URL"));
    assert!(!err.contains("untrusted.example"));
}

#[tokio::test]
async fn mutations_drop_stalled_success_bodies_unread() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let _ = read_request_head(&mut reader).await;
                let head = "HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n";
                reader.get_mut().write_all(head.as_bytes()).await.unwrap();
                reader.get_mut().flush().await.unwrap();
                held.push(reader);
            }
            let _ = release_rx.await;
        })
        .await
        .unwrap();
    });

    let provider = test_provider(format!("http://{addr}"), Duration::from_secs(2));
    tokio::time::timeout(
        Duration::from_millis(800),
        provider.provision("j1", "2030-01-01T00:00:00Z", "k1"),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::time::timeout(Duration::from_millis(800), provider.cancel_one("j1"))
        .await
        .unwrap()
        .unwrap();

    let _ = release_tx.send(());
    server.await.unwrap();
}
