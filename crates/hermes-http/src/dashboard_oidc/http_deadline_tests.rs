use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use http_body_util::BodyExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use super::http_client::{compute_deadline, OidcHttpPolicy};
use super::http_tests::{drain_http_request, make_oidc_config, spawn_raw_http_once};
use super::*;

struct CallbackPhases {
    disc_entered: Arc<Notify>,
    tok_entered: Arc<Notify>,
    jwks_entered: Arc<Notify>,
    jwks_hits: Arc<AtomicUsize>,
}

impl CallbackPhases {
    fn new() -> Self {
        Self {
            disc_entered: Arc::new(Notify::new()),
            tok_entered: Arc::new(Notify::new()),
            jwks_entered: Arc::new(Notify::new()),
            jwks_hits: Arc::new(AtomicUsize::new(0)),
        }
    }
}

async fn spawn_stalled_http_once(
    prefix: Vec<u8>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        drain_http_request(&mut sock).await;
        if !prefix.is_empty() {
            let _ = sock.write_all(&prefix).await;
            let _ = sock.flush().await;
        }
        entered.notify_one();
        release.notified().await;
        let _ = sock.shutdown().await;
    });
    (format!("http://{addr}"), handle)
}

fn slow_discovery_json(iss: &str) -> serde_json::Value {
    json!({
        "issuer": iss,
        "authorization_endpoint": format!("{iss}/auth"),
        "token_endpoint": format!("{iss}/token"),
        "jwks_uri": format!("{iss}/jwks"),
    })
}

async fn delayed_json_reply(
    entered: Arc<Notify>,
    delay: Duration,
    body: serde_json::Value,
) -> axum::Json<serde_json::Value> {
    entered.notify_one();
    tokio::time::sleep(delay).await;
    axum::Json(body)
}

async fn delayed_jwks_reply(
    hits: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    delay: Duration,
) -> axum::Json<serde_json::Value> {
    hits.fetch_add(1, Ordering::SeqCst);
    delayed_json_reply(entered, delay, json!({"keys": []})).await
}

async fn spawn_slow_callback_idp(
    delays: [Duration; 3],
) -> (String, CallbackPhases, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let phases = CallbackPhases::new();
    let disc_body = slow_discovery_json(&issuer);
    let (d_ref, t_ref) = (
        Arc::clone(&phases.disc_entered),
        Arc::clone(&phases.tok_entered),
    );
    let (j_ref, hits_ref) = (
        Arc::clone(&phases.jwks_entered),
        Arc::clone(&phases.jwks_hits),
    );
    let tok_body = json!({"id_token": "delayed-token"});
    let router = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum::routing::get(move || {
                delayed_json_reply(Arc::clone(&d_ref), delays[0], disc_body.clone())
            }),
        )
        .route(
            "/token",
            axum::routing::post(move || {
                delayed_json_reply(Arc::clone(&t_ref), delays[1], tok_body.clone())
            }),
        )
        .route(
            "/jwks",
            axum::routing::get(move || {
                delayed_jwks_reply(Arc::clone(&hits_ref), Arc::clone(&j_ref), delays[2])
            }),
        );
    let srv = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (issuer, phases, srv)
}

fn callback_test_login() -> LoginCookie {
    LoginCookie {
        state: "s".into(),
        nonce: "n".into(),
        code_verifier: "v".into(),
        return_to: "/".into(),
        exp: i64::MAX,
    }
}

#[tokio::test]
async fn cumulative_callback_delays_expire_at_token_exchange() {
    let policy = OidcHttpPolicy {
        total_timeout: Duration::from_millis(1500),
        ..OidcHttpPolicy::default()
    };
    let (iss, phases, srv) = spawn_slow_callback_idp([
        Duration::from_millis(850),
        Duration::from_millis(1000),
        Duration::ZERO,
    ])
    .await;
    let cfg = make_oidc_config(iss, HashSet::new());
    let cb = tokio::spawn(async move {
        complete_oidc_callback(&cfg, &callback_test_login(), "c", &policy).await
    });
    tokio::time::timeout(Duration::from_secs(5), phases.disc_entered.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), phases.tok_entered.notified())
        .await
        .unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(5), cb)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("OIDC token exchange timed out"));
    assert_eq!(phases.jwks_hits.load(Ordering::SeqCst), 0);
    srv.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
}

#[tokio::test]
async fn cumulative_callback_delays_expire_at_jwks_retrieval() {
    let policy = OidcHttpPolicy {
        total_timeout: Duration::from_millis(2000),
        ..OidcHttpPolicy::default()
    };
    let (iss, phases, srv) = spawn_slow_callback_idp([
        Duration::from_millis(750),
        Duration::from_millis(750),
        Duration::from_millis(900),
    ])
    .await;
    let cfg = make_oidc_config(iss, HashSet::new());
    let cb = tokio::spawn(async move {
        complete_oidc_callback(&cfg, &callback_test_login(), "c", &policy).await
    });
    for gate in [
        &phases.disc_entered,
        &phases.tok_entered,
        &phases.jwks_entered,
    ] {
        tokio::time::timeout(Duration::from_secs(5), gate.notified())
            .await
            .unwrap();
    }
    let resp = tokio::time::timeout(Duration::from_secs(5), cb)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("OIDC JWKS timed out"));
    assert_eq!(phases.jwks_hits.load(Ordering::SeqCst), 1);
    srv.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
}

#[tokio::test]
async fn zero_delay_callback_completes_jwks_fetch_before_token_validation() {
    let (iss, phases, srv) =
        spawn_slow_callback_idp([Duration::ZERO, Duration::ZERO, Duration::ZERO]).await;
    let resp = complete_oidc_callback(
        &make_oidc_config(iss, HashSet::new()),
        &callback_test_login(),
        "c",
        &OidcHttpPolicy::default(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("OIDC token header invalid"));
    assert_eq!(phases.jwks_hits.load(Ordering::SeqCst), 1);
    srv.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
}

#[tokio::test]
async fn header_stall_respects_deadline_after_request_entry() {
    let policy = OidcHttpPolicy {
        total_timeout: Duration::from_secs(1),
        ..OidcHttpPolicy::default()
    };
    let (entered, rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (url, srv) =
        spawn_stalled_http_once(Vec::new(), Arc::clone(&entered), Arc::clone(&rel)).await;
    let deadline = compute_deadline(policy.total_timeout).unwrap();
    let fetch = tokio::spawn(async move {
        discover_oidc_metadata_with_policy(&url, &HashSet::new(), &policy, deadline).await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), fetch)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(err, "OIDC discovery timed out");
    rel.notify_one();
    tokio::time::timeout(Duration::from_secs(2), srv)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn chunk_stall_respects_deadline_after_first_chunk_seen() {
    let seen = Arc::new(Notify::new());
    let policy = OidcHttpPolicy {
        total_timeout: Duration::from_secs(1),
        first_chunk_seen: Some(Arc::clone(&seen)),
        ..OidcHttpPolicy::default()
    };
    let (entered, rel) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let prefix = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n".to_vec();
    let (url, srv) = spawn_stalled_http_once(prefix, Arc::clone(&entered), Arc::clone(&rel)).await;
    let deadline = compute_deadline(policy.total_timeout).unwrap();
    let fetch = tokio::spawn(async move {
        discover_oidc_metadata_with_policy(&url, &HashSet::new(), &policy, deadline).await
    });
    tokio::time::timeout(Duration::from_secs(5), seen.notified())
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), fetch)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(err, "OIDC discovery timed out");
    rel.notify_one();
    tokio::time::timeout(Duration::from_secs(2), srv)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn truncated_stream_and_post_eof_recheck_fail_closed() {
    let trunc = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10\r\nabc".to_vec();
    let (t_url, t_srv) = spawn_raw_http_once(trunc).await;
    let d1 = compute_deadline(Duration::from_secs(5)).unwrap();
    assert_eq!(
        discover_oidc_metadata_with_policy(&t_url, &HashSet::new(), &OidcHttpPolicy::default(), d1)
            .await
            .unwrap_err(),
        "OIDC discovery request failed"
    );
    tokio::time::timeout(Duration::from_secs(2), t_srv)
        .await
        .unwrap()
        .unwrap();

    let ok_resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec();
    let (e_url, e_srv) = spawn_raw_http_once(ok_resp).await;
    let eof = Arc::new(Notify::new());
    let post_eof = OidcHttpPolicy {
        total_timeout: Duration::from_secs(1),
        post_eof_pause: Some(Duration::from_millis(1200)),
        eof_reached: Some(Arc::clone(&eof)),
        ..OidcHttpPolicy::default()
    };
    let d2 = compute_deadline(post_eof.total_timeout).unwrap();
    let fetch = tokio::spawn(async move {
        discover_oidc_metadata_with_policy(&e_url, &HashSet::new(), &post_eof, d2).await
    });
    tokio::time::timeout(Duration::from_secs(5), eof.notified())
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), fetch)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(err, "OIDC discovery timed out");
    tokio::time::timeout(Duration::from_secs(2), e_srv)
        .await
        .unwrap()
        .unwrap();
}
