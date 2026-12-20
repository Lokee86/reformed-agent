use std::time::Duration;

use jsonwebtoken::AlgorithmFamily;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::http::{ChronosHttpClients, JWKS_MAX_BYTES, PORTAL_LIST_MAX_BYTES};
use super::http_security::{read_request_head, test_provider, CALLBACK, TEST_TOKEN};
use super::*;

pub(super) fn sample_jwks_json() -> String {
    json!({
        "keys": [{
            "kty": "OKP",
            "crv": "Ed25519",
            "kid": "k1",
            "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"
        }]
    })
    .to_string()
}

pub(super) fn provider_with_clients(
    portal_url: String,
    clients: ChronosHttpClients,
    timeout: Duration,
) -> ChronosNasCronProvider {
    let config = ChronosConfig {
        provider: "chronos".into(),
        portal_url,
        callback_url: CALLBACK.into(),
        request_timeout_seconds: 2,
        ..ChronosConfig::default()
    };
    ChronosNasCronProvider::with_test_overrides(
        config,
        Ok(clients),
        Some(TEST_TOKEN.into()),
        Some(timeout),
    )
}

pub(super) async fn consume_request_headers(socket: &mut tokio::net::TcpStream) -> String {
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let req_line = line.trim_end().to_string();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).await.unwrap();
        if read == 0 || line == "\r\n" {
            break;
        }
    }
    req_line
}

fn padded_json(prefix: &str, exact_len: usize) -> Vec<u8> {
    let mut out = prefix.as_bytes().to_vec();
    out.resize(exact_len, b' ');
    out
}

fn encode_chunked_response(payload: &[u8]) -> Vec<u8> {
    let mut wire =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    for chunk in payload.chunks(32 * 1024) {
        wire.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        wire.extend_from_slice(chunk);
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(b"0\r\n\r\n");
    wire
}

fn spawn_redirect_and_status_server(
    listener: TcpListener,
    foreign_addr: std::net::SocketAddr,
) -> tokio::task::JoinHandle<()> {
    let loc = format!("http://{foreign_addr}/steal?leak=loc-secret");
    let jwks = sample_jwks_json();
    let redir = format!(
        "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 16\r\nConnection: close\r\n\r\nsecret-body-leak"
    );
    let replies = [
        redir.clone(),
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /same-origin-secret\r\nContent-Length: 16\r\nConnection: close\r\n\r\nsecret-body-leak".to_string(),
        redir.clone(),
        "HTTP/1.1 409 Conflict\r\nContent-Length: 16\r\nConnection: close\r\n\r\nsecret-body-leak".to_string(),
        redir,
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{jwks}", jwks.len()),
    ];
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            for reply in replies {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let _ = read_request_head(&mut reader).await;
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        })
        .await
        .unwrap();
    })
}

fn assert_redacted_error(actual: &str, expected: &str, secrets: &[&str]) {
    assert!(actual.contains(expected));
    for secret in secrets {
        assert!(!actual.contains(secret));
    }
}

async fn collect_redirect_and_status_errors(
    provider: &ChronosNasCronProvider,
    jwks_url: &str,
) -> [(String, &'static str); 5] {
    let p = provider
        .provision("j1", "2030-01-01T00:00:00Z", "k")
        .await
        .unwrap_err()
        .to_string();
    let l = provider.list_armed().await.unwrap_err().to_string();
    let c1 = provider.cancel_one("j1").await.unwrap_err().to_string();
    let c2 = provider.cancel_one("j1").await.unwrap_err().to_string();
    let j = decoding_key_for_token(&Some("k1".into()), jwks_url)
        .await
        .unwrap_err()
        .to_string();
    [
        (
            p,
            "Chronos provision rejected: unexpected redirect status 302",
        ),
        (l, "Chronos list rejected: unexpected redirect status 307"),
        (
            c1,
            "Chronos cancel rejected: unexpected redirect status 302",
        ),
        (c2, "Chronos cancel rejected: HTTP 409"),
        (j, "Chronos JWKS rejected: unexpected redirect status 302"),
    ]
}

#[tokio::test]
async fn redirects_and_error_statuses_never_follow_and_redact_sensitive_details() {
    let foreign = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let foreign_addr = foreign.local_addr().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = spawn_redirect_and_status_server(listener, foreign_addr);

    let provider = test_provider(format!("http://{addr}"), Duration::from_secs(2));
    let jwks_url = format!("http://{addr}/jwks");
    let addr_s = addr.to_string();
    let foreign_s = foreign_addr.to_string();
    let secrets = [
        "loc-secret",
        "same-origin-secret",
        "secret-body-leak",
        TEST_TOKEN,
        addr_s.as_str(),
        foreign_s.as_str(),
    ];
    for (actual, expected) in collect_redirect_and_status_errors(&provider, &jwks_url).await {
        assert_redacted_error(&actual, expected, &secrets);
    }

    let ok_key = decoding_key_for_token(&Some("k1".into()), &jwks_url)
        .await
        .unwrap();
    assert_eq!(ok_key.family(), AlgorithmFamily::Ed);
    server.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), foreign.accept())
            .await
            .is_err()
    );
}

fn spawn_cap_boundary_server(listener: TcpListener) -> tokio::task::JoinHandle<()> {
    let jwks_exact = padded_json(&sample_jwks_json(), JWKS_MAX_BYTES);
    let list_exact = padded_json(r#"{"armed":[]}"#, PORTAL_LIST_MAX_BYTES);
    let jwks_chunked = encode_chunked_response(&vec![b' '; JWKS_MAX_BYTES + 1]);
    let list_chunked = encode_chunked_response(&vec![b' '; PORTAL_LIST_MAX_BYTES + 1]);
    let ok_reply = |body: Vec<u8>| {
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        [hdr.into_bytes(), body].concat()
    };
    let over_hdr = |len: usize| {
        format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
            .into_bytes()
    };
    let replies = [
        ok_reply(jwks_exact),
        over_hdr(JWKS_MAX_BYTES + 1),
        jwks_chunked,
        ok_reply(list_exact),
        over_hdr(PORTAL_LIST_MAX_BYTES + 1),
        list_chunked,
    ];
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async {
            for reply in replies {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = consume_request_headers(&mut s).await;
                let _ = s.write_all(&reply).await;
            }
        })
        .await
        .unwrap();
    })
}

#[tokio::test]
async fn jwks_and_portal_list_enforce_exact_cap_and_reject_cap_plus_one() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = spawn_cap_boundary_server(listener);

    let url = format!("http://{addr}/jwks");
    let key = decoding_key_for_token(&Some("k1".into()), &url)
        .await
        .unwrap();
    assert_eq!(key.family(), AlgorithmFamily::Ed);
    for _ in 0..2 {
        let err = decoding_key_for_token(&Some("k1".into()), &url)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Chronos JWKS fetch failed: response exceeds size limit"));
    }

    let clients = ChronosHttpClients::new(Duration::from_secs(2)).unwrap();
    let provider = provider_with_clients(format!("http://{addr}"), clients, Duration::from_secs(5));
    assert!(provider.list_armed().await.unwrap().is_empty());
    for _ in 0..2 {
        let err = provider.list_armed().await.unwrap_err().to_string();
        assert!(err.contains("Chronos list failed: response exceeds size limit"));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn truncated_bodies_and_bad_json_fail_closed_without_body_echo() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let payloads = [
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"armed\":[]}",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\n{\"k\":\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 21\r\nConnection: close\r\n\r\nsecret-parse-body-err",
        ];
        tokio::time::timeout(Duration::from_secs(5), async {
            for payload in payloads {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = consume_request_headers(&mut s).await;
                s.write_all(payload.as_bytes()).await.unwrap();
                s.shutdown().await.unwrap();
            }
        })
        .await
        .unwrap();
    });

    let clients = ChronosHttpClients::new(Duration::from_secs(2)).unwrap();
    let provider = provider_with_clients(format!("http://{addr}"), clients, Duration::from_secs(2));
    assert!(provider
        .list_armed()
        .await
        .unwrap_err()
        .to_string()
        .contains("Chronos list failed: response body truncated"));
    assert!(
        decoding_key_for_token(&Some("k1".into()), &format!("http://{addr}/jwks"))
            .await
            .unwrap_err()
            .to_string()
            .contains("Chronos JWKS fetch failed: response body truncated")
    );

    let parse_err = provider.list_armed().await.unwrap_err().to_string();
    assert_eq!(
        parse_err,
        "Scheduler error: Chronos list parse failed: invalid JSON"
    );
    assert!(!parse_err.contains("secret-parse-body-err"));
    server.await.unwrap();
}

#[test]
fn env_and_yaml_raw_loaders_preserve_whitespace_and_retain_blank_fallback() {
    let _lock = crate::test_env_lock();
    let yaml = Some(json!({
        "cron": {
            "chronos": {
                "portal_url": " https://yaml-portal.example\n",
                "nas_jwks_url": "  ",
                "num_field": 42
            }
        }
    }));
    assert_eq!(
        yaml_raw_string(&yaml, &["cron", "chronos", "portal_url"]).as_deref(),
        Some(" https://yaml-portal.example\n")
    );
    assert_eq!(
        yaml_raw_string(&yaml, &["cron", "chronos", "nas_jwks_url"]),
        None
    );
    assert_eq!(
        yaml_raw_string(&yaml, &["cron", "chronos", "num_field"]),
        None
    );
    assert_eq!(yaml_raw_string(&None, &["cron"]), None);
    assert_eq!(yaml_raw_string(&yaml, &["cron", "missing"]), None);

    let env = super::tests::EnvGuard::new(&[
        "HERMES_HOME",
        "HERMES_MANAGED_DIR",
        "HERMES_CRON_PROVIDER",
        "HERMES_CHRONOS_PORTAL_URL",
        "HERMES_CHRONOS_NAS_JWKS_URL",
    ]);
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "cron:\n  provider: chronos\n  chronos:\n    portal_url: \" https://yaml-portal.example \"\n    nas_jwks_url: \" https://yaml-jwks.example\\n\"\n",
    )
    .unwrap();
    env.set("HERMES_HOME", home.path());
    env.set("HERMES_CHRONOS_PORTAL_URL", "   ");
    env.set("HERMES_CHRONOS_NAS_JWKS_URL", " https://env-jwks.example\n");

    let cfg = ChronosConfig::load();
    assert_eq!(cfg.portal_url, " https://yaml-portal.example ");
    assert_eq!(cfg.nas_jwks_url, " https://env-jwks.example\n");
    assert!(!cfg.can_provision());
}

#[tokio::test]
async fn public_reconcile_and_cancel_gate_credential_peek_on_url_validation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let peeks = Arc::new(AtomicUsize::new(0));
    let invalid_cfg = ChronosConfig {
        provider: "chronos".into(),
        portal_url: " http://untrusted.example ".into(),
        callback_url: CALLBACK.into(),
        ..ChronosConfig::default()
    };
    let invalid = ChronosNasCronProvider::new(invalid_cfg).with_counted_peek(Arc::clone(&peeks));
    assert!(!invalid.is_available());
    invalid.reconcile(Vec::new()).await.unwrap();
    invalid.cancel("j1").await.unwrap();
    assert_eq!(peeks.load(Ordering::SeqCst), 0);

    let valid_cfg = ChronosConfig {
        provider: "chronos".into(),
        portal_url: "https://portal.example".into(),
        callback_url: CALLBACK.into(),
        ..ChronosConfig::default()
    };
    let valid = ChronosNasCronProvider::new(valid_cfg).with_counted_peek(Arc::clone(&peeks));
    assert!(!valid.is_available());
    assert_eq!(peeks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn timeout_overflow_and_hostile_jwt_diagnostics_fail_closed() {
    let overflow_provider = ChronosNasCronProvider::new(ChronosConfig {
        provider: "chronos".into(),
        portal_url: "https://portal.example".into(),
        callback_url: CALLBACK.into(),
        request_timeout_seconds: u64::MAX,
        ..ChronosConfig::default()
    });
    assert!(overflow_provider
        .list_armed()
        .await
        .unwrap_err()
        .to_string()
        .contains("Chronos list failed: invalid timeout configuration"));
    assert!(overflow_provider
        .provision("j1", "2030-01-01T00:00:00Z", "k")
        .await
        .unwrap_err()
        .to_string()
        .contains("Chronos provision failed: invalid timeout configuration"));
    assert!(overflow_provider
        .cancel_one("j1")
        .await
        .unwrap_err()
        .to_string()
        .contains("Chronos cancel failed: invalid timeout configuration"));

    let clients = ChronosHttpClients::new(Duration::from_secs(1));
    let jwks_ovf = super::http::fetch_jwks_with_limits(
        "https://portal.example/jwks",
        &clients,
        Duration::MAX,
        JWKS_MAX_BYTES,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(jwks_ovf.contains("Chronos JWKS fetch failed: invalid timeout configuration"));

    let cfg = ChronosConfig {
        provider: "chronos".into(),
        portal_url: "https://portal.example".into(),
        expected_audience: "aud".into(),
        nas_jwks_url: sample_jwks_json(),
        ..ChronosConfig::default()
    };
    let hdr_err = verify_nas_fire_token("not-a-jwt", &cfg)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(hdr_err, "Scheduler error: Chronos token header invalid");
    let kid_err = decoding_key_for_token(
        &Some("https://evil.example/kid\ninject".into()),
        &sample_jwks_json(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        kid_err,
        "Scheduler error: Chronos JWKS did not contain matching kid"
    );
    assert!(!kid_err.contains("evil.example") && !kid_err.contains('\n'));
}
