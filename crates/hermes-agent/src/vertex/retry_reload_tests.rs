use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hermes_core::AgentError;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::layer::SubscriberExt;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::concurrency_tests::{
    auth_for_adc, auth_for_adc_with_waiter, write_adc_file, CaptureLayer,
};
use super::hardening_tests::drain_http_request;
use super::http_client::VertexHttpPolicy;
use super::metadata::{metadata_get, metadata_server_available};
use super::validate::validate_metadata_host_authority;
use super::*;

#[tokio::test]
async fn oauth_failure_logs_and_auth_error_redact_canaries() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "secret-err-canary",
            "error_description": "secret-desc-canary"
        })))
        .mount(&server)
        .await;
    let adc = write_adc_file(dir.path(), "adc.json", "refresh-fail-canary");
    let auth = auth_for_adc(adc, &format!("{}/token", server.uri()), None);
    let captured = CaptureLayer::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    let _keep_multi = tracing::Dispatch::new(tracing_subscriber::registry());
    let err = async {
        tracing::callsite::rebuild_interest_cache();
        auth.access().await.err().unwrap()
    }
    .with_subscriber(subscriber)
    .await;
    assert!(matches!(err, AgentError::AuthFailed(_)));
    let msg = err.to_string();
    let logs = captured.0.lock().unwrap().join("\n");
    assert!(msg.contains("token endpoint returned HTTP 400"));
    assert!(logs.contains("token endpoint returned HTTP 400"));
    for canary in [
        "secret-err-canary",
        "secret-desc-canary",
        "client-secret-canary",
        "refresh-fail-canary",
    ] {
        assert!(!msg.contains(canary) && !logs.contains(canary));
    }
}

#[tokio::test]
async fn mtls_failure_logs_and_auth_error_redact_canaries() {
    let captured = CaptureLayer::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    let _keep_multi = tracing::Dispatch::new(tracing_subscriber::registry());
    let mtls_auth = VertexAuth::with_env(Arc::new(|k| match k {
        "GCE_METADATA_MTLS_MODE" => Some("mtls-secret-canary".into()),
        "CLOUDSDK_CONFIG" => Some("/nonexistent-vertex-mtls-cfg".into()),
        _ => None,
    }));
    let mtls_err = async {
        tracing::callsite::rebuild_interest_cache();
        mtls_auth.access().await.err().unwrap()
    }
    .with_subscriber(subscriber)
    .await;
    assert!(matches!(mtls_err, AgentError::AuthFailed(_)));
    let mtls_msg = mtls_err.to_string();
    let logs = captured.0.lock().unwrap().join("\n");
    assert!(mtls_msg.contains("GCE_METADATA_MTLS_MODE requires mutual TLS"));
    assert!(logs.contains("GCE_METADATA_MTLS_MODE requires mutual TLS"));
    assert!(!mtls_msg.contains("mtls-secret-canary") && !logs.contains("mtls-secret-canary"));
}

pub(super) async fn spawn_gated_two_step_token_server(
    entered: Arc<Notify>,
    release: Arc<Notify>,
    responses: [&'static str; 2],
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        for (idx, resp) in responses.into_iter().enumerate() {
            let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            hits_ref.fetch_add(1, Ordering::SeqCst);
            let _ = drain_http_request(&mut sock).await;
            if idx == 0 {
                entered.notify_one();
                tokio::time::timeout(Duration::from_secs(5), release.notified())
                    .await
                    .unwrap();
            }
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}/token"), hits, handle)
}

#[tokio::test]
async fn competing_failed_refreshes_coalesce_to_single_request() {
    let dir = tempfile::tempdir().unwrap();
    let (entered, release, waiter_reg) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    );
    let err_resp =
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 25\r\n\r\n{\"error\":\"invalid_grant\"}";
    let ok_resp = "HTTP/1.1 200 OK\r\nContent-Length: 47\r\n\r\n{\"access_token\":\"stub-retry\",\"expires_in\":3600}";
    let (url, hits, srv) = spawn_gated_two_step_token_server(
        Arc::clone(&entered),
        Arc::clone(&release),
        [err_resp, ok_resp],
    )
    .await;
    let adc = write_adc_file(dir.path(), "adc.json", "rt-fail-coal");
    let auth = auth_for_adc_with_waiter(adc, &url, Arc::clone(&waiter_reg));
    let (a1, a2) = (Arc::clone(&auth), Arc::clone(&auth));
    let t1 = tokio::spawn(async move { a1.access().await });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let t2 = tokio::spawn(async move { a2.access().await });
    tokio::time::timeout(Duration::from_secs(5), waiter_reg.notified())
        .await
        .unwrap();
    release.notify_one();
    let e1 = t1.await.unwrap().err().unwrap().to_string();
    let e2 = t2.await.unwrap().err().unwrap().to_string();
    assert_eq!(e1, e2);
    assert!(e1.contains("invalid_grant"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(auth.access().await.unwrap().token, "stub-retry");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    tokio::time::timeout(Duration::from_secs(5), srv)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cancelled_refresh_leader_hands_off_to_waiting_caller() {
    let dir = tempfile::tempdir().unwrap();
    let (entered, release, waiter_reg) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    );
    let ok_resp = "HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{\"access_token\":\"stub-takeover\",\"expires_in\":3600}";
    let (url, hits, srv) = spawn_gated_two_step_token_server(
        Arc::clone(&entered),
        Arc::clone(&release),
        [ok_resp, ok_resp],
    )
    .await;
    let adc = write_adc_file(dir.path(), "adc.json", "rt-handoff");
    let auth = auth_for_adc_with_waiter(adc, &url, Arc::clone(&waiter_reg));
    let (a1, a2) = (Arc::clone(&auth), Arc::clone(&auth));
    let t1 = tokio::spawn(async move { a1.access().await });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let t2 = tokio::spawn(async move { a2.access().await });
    tokio::time::timeout(Duration::from_secs(5), waiter_reg.notified())
        .await
        .unwrap();
    t1.abort();
    assert!(t1.await.is_err());
    release.notify_one();
    let access = tokio::time::timeout(Duration::from_secs(5), t2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(access.token, "stub-takeover");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    tokio::time::timeout(Duration::from_secs(5), srv)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn expires_in_float_above_cap_and_overflow_string_preserve_rotation_without_caching() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-float"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-half-over", "expires_in": 86400.5
        })))
        .expect(2)
        .mount(&server)
        .await;
    let adc_float = write_adc_file(dir.path(), "float.json", "rt-float");
    let auth_float = auth_for_adc(adc_float, &format!("{}/token", server.uri()), None);
    assert_eq!(auth_float.access().await.unwrap().token, "stub-half-over");
    assert_eq!(auth_float.access().await.unwrap().token, "stub-half-over");

    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-overflow-init"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-overflow-1",
            "expires_in": "99999999999999999999999999999",
            "refresh_token": "rt-overflow-rotated"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-overflow-rotated"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-overflow-2", "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;
    let adc_over = write_adc_file(dir.path(), "over.json", "rt-overflow-init");
    let auth_over = auth_for_adc(adc_over, &format!("{}/token", server.uri()), None);
    assert_eq!(auth_over.access().await.unwrap().token, "stub-overflow-1");
    assert_eq!(auth_over.access().await.unwrap().token, "stub-overflow-2");
}

#[tokio::test]
async fn permanent_invalid_grant_reloads_updated_adc_with_monotonic_generation() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-old"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-v1", "expires_in": 3600
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-old"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-new"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-v2", "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;
    let adc = write_adc_file(dir.path(), "adc.json", "rt-old");
    let auth = auth_for_adc(adc, &format!("{}/token", server.uri()), None);
    let first = auth.access().await.unwrap();
    assert_eq!(first.token, "stub-v1");
    auth.invalidate_token(&first.source, first.generation);
    assert!(auth.access().await.is_err());
    let _ = write_adc_file(dir.path(), "adc.json", "rt-new");
    let second = auth.access().await.unwrap();
    assert_eq!(second.token, "stub-v2");
    assert!(second.generation > first.generation);
}

async fn spawn_stall_then_ok_metadata(
    body: &'static str,
    release_first: Arc<Notify>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut first, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let _ = drain_http_request(&mut first).await;
        let (mut second, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let _ = drain_http_request(&mut second).await;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = second.write_all(resp.as_bytes()).await;
        let _ = second.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), release_first.notified()).await;
        let _ = first.shutdown().await;
    });
    (addr.to_string(), handle)
}

#[tokio::test]
async fn metadata_per_attempt_timeout_allows_retry_after_first_attempt_stall() {
    let rel1 = Arc::new(Notify::new());
    let (get_addr, get_srv) =
        spawn_stall_then_ok_metadata("recovered-proj", Arc::clone(&rel1)).await;
    let ep = validate_metadata_host_authority(&get_addr, "GCE_METADATA_HOST").unwrap();
    let policy = VertexHttpPolicy {
        metadata_get_cap: Duration::from_secs(3),
        backoff_base: Duration::from_millis(5),
        ..VertexHttpPolicy::default()
    };
    let (status, text) = metadata_get(&ep, Duration::from_millis(150), &policy)
        .await
        .unwrap();
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(text, "recovered-proj");
    rel1.notify_one();
    tokio::time::timeout(Duration::from_secs(5), get_srv)
        .await
        .unwrap()
        .unwrap();

    let rel2 = Arc::new(Notify::new());
    let (probe_addr, probe_srv) = spawn_stall_then_ok_metadata("ok", Arc::clone(&rel2)).await;
    let env: EnvLookup = Arc::new(move |k| match k {
        "GCE_METADATA_IP" | "GCE_METADATA_HOST" => Some(probe_addr.clone()),
        "GCE_METADATA_TIMEOUT" => Some("1".into()),
        "GCE_METADATA_DETECT_RETRIES" => Some("2".into()),
        _ => None,
    });
    let detect_policy = VertexHttpPolicy {
        metadata_detect_cap: Duration::from_secs(5),
        backoff_base: Duration::from_millis(5),
        gce_product_name_override: Some(false),
        ..VertexHttpPolicy::default()
    };
    assert!(metadata_server_available(&env, &detect_policy)
        .await
        .unwrap()
        .is_some());
    rel2.notify_one();
    tokio::time::timeout(Duration::from_secs(5), probe_srv)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn failed_refresh_preserves_rotated_refresh_token() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-initial"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-first", "expires_in": 3600, "refresh_token": "rt-rotated"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-rotated"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "rate_limit"})))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-rotated"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-recovered", "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;
    let adc = write_adc_file(dir.path(), "adc.json", "rt-initial");
    let auth = auth_for_adc(adc, &format!("{}/token", server.uri()), None);
    let first = auth.access().await.unwrap();
    auth.invalidate_token(&first.source, first.generation);
    assert!(auth.access().await.is_err());
    assert_eq!(auth.access().await.unwrap().token, "stub-recovered");
}

#[tokio::test]
async fn closed_port_metadata_probe_honors_gce_product_name_fallback() {
    let closed_addr = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let closed_ip = closed_addr.clone();
    let env: EnvLookup = Arc::new(move |k| match k {
        "GCE_METADATA_IP" | "GCE_METADATA_HOST" => Some(closed_ip.clone()),
        "GCE_METADATA_DETECT_RETRIES" => Some("2".into()),
        _ => None,
    });
    let base = VertexHttpPolicy {
        backoff_base: Duration::from_millis(5),
        metadata_detect_cap: Duration::from_secs(2),
        metadata_get_cap: Duration::from_secs(2),
        ..VertexHttpPolicy::default()
    };
    let _ = metadata_server_available(&env, &base).await.unwrap();
    let gce_false = VertexHttpPolicy {
        gce_product_name_override: Some(false),
        ..base
    };
    assert!(metadata_server_available(&env, &gce_false)
        .await
        .unwrap()
        .is_none());
    let gce_true = VertexHttpPolicy {
        gce_product_name_override: Some(true),
        ..gce_false
    };
    assert!(metadata_server_available(&env, &gce_true)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn closed_port_metadata_get_backoff_is_bounded() {
    let closed_addr = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let closed_ep = validate_metadata_host_authority(&closed_addr, "GCE_METADATA_HOST").unwrap();
    let fast_policy = VertexHttpPolicy {
        backoff_base: Duration::from_millis(5),
        metadata_get_cap: Duration::from_secs(2),
        ..VertexHttpPolicy::default()
    };
    let err = metadata_get(&closed_ep, Duration::from_secs(1), &fast_policy)
        .await
        .unwrap_err();
    assert!(err.contains("metadata server is unavailable"));
    let tight_backoff = VertexHttpPolicy {
        backoff_base: Duration::from_secs(5),
        metadata_get_cap: Duration::from_secs(4),
        ..VertexHttpPolicy::default()
    };
    let err = metadata_get(&closed_ep, Duration::from_secs(3), &tight_backoff)
        .await
        .unwrap_err();
    assert!(err.contains("transport error"));
}
