use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use hermes_core::{AgentError, LlmProvider, Message};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::layer::SubscriberExt;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::hardening_tests::drain_http_request;
use super::validate::validate_oauth_endpoint_url;
use super::*;

struct FieldVisitor(String);

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

#[derive(Clone, Default)]
pub(super) struct CaptureLayer(pub(super) Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureLayer {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut v = FieldVisitor(format!("span:{}", attrs.metadata().name()));
        attrs.record(&mut v);
        self.0.lock().unwrap().push(v.0);
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut v = FieldVisitor(format!("event:{}", event.metadata().name()));
        event.record(&mut v);
        self.0.lock().unwrap().push(v.0);
    }
}

pub(super) fn write_adc_file(dir: &Path, name: &str, refresh_token: &str) -> String {
    let file = dir.join(name);
    std::fs::write(
        &file,
        serde_json::to_vec(&json!({
            "type": "authorized_user",
            "client_id": "client-id-canary",
            "client_secret": "client-secret-canary",
            "refresh_token": refresh_token
        }))
        .unwrap(),
    )
    .unwrap();
    file.to_string_lossy().into_owned()
}

pub(super) fn auth_for_adc(
    adc_path: String,
    token_url: &str,
    api_origin: Option<String>,
) -> Arc<VertexAuth> {
    let vars: HashMap<String, String> = HashMap::from([
        ("NO_GCE_CHECK".into(), "true".into()),
        ("GOOGLE_APPLICATION_CREDENTIALS".into(), adc_path),
        ("GOOGLE_CLOUD_PROJECT".into(), "proj-conc".into()),
    ]);
    let mut auth = VertexAuth::with_env(Arc::new(move |k| vars.get(k).cloned()));
    auth.google_token_endpoint = validate_oauth_endpoint_url(token_url).unwrap();
    auth.api_origin_override = api_origin;
    auth.http_policy.backoff_base = Duration::from_millis(5);
    Arc::new(auth)
}

pub(super) fn auth_for_adc_with_waiter(
    adc_path: String,
    token_url: &str,
    waiter: Arc<Notify>,
) -> Arc<VertexAuth> {
    let vars: HashMap<String, String> = HashMap::from([
        ("NO_GCE_CHECK".into(), "true".into()),
        ("GOOGLE_APPLICATION_CREDENTIALS".into(), adc_path),
        ("GOOGLE_CLOUD_PROJECT".into(), "proj-conc".into()),
    ]);
    let mut auth = VertexAuth::with_env(Arc::new(move |k| vars.get(k).cloned()));
    auth.google_token_endpoint = validate_oauth_endpoint_url(token_url).unwrap();
    auth.http_policy.backoff_base = Duration::from_millis(5);
    auth.http_policy.waiter_registered = Some(waiter);
    Arc::new(auth)
}

#[tokio::test]
async fn competing_refreshes_on_same_source_coalesce_to_one_token_request() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&hits);
    let (entered, release, waiter_reg) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    );
    let (entered_tx, release_rx) = (Arc::clone(&entered), Arc::clone(&release));
    let srv = tokio::spawn(async move {
        let (mut sock, _) = wait_5s(listener.accept()).await.unwrap();
        hits_ref.fetch_add(1, Ordering::SeqCst);
        let _ = drain_http_request(&mut sock).await;
        entered_tx.notify_one();
        wait_5s(release_rx.notified()).await;
        let body = r#"{"access_token":"stub-coalesced","expires_in":3600}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
    });
    let adc = write_adc_file(dir.path(), "adc.json", "rt-coalesce");
    let auth = auth_for_adc_with_waiter(
        adc,
        &format!("http://{addr}/token"),
        Arc::clone(&waiter_reg),
    );
    let (a1, a2) = (Arc::clone(&auth), Arc::clone(&auth));
    let t1 = tokio::spawn(async move { a1.access().await.unwrap().token });
    wait_5s(entered.notified()).await;
    let t2 = tokio::spawn(async move { a2.access().await.unwrap().token });
    wait_5s(waiter_reg.notified()).await;
    release.notify_one();
    assert_eq!(wait_5s(t1).await.unwrap(), "stub-coalesced");
    assert_eq!(wait_5s(t2).await.unwrap(), "stub-coalesced");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    wait_5s(srv).await.unwrap();
}

async fn spawn_parallel_token_server(
    entered: Arc<Notify>,
    release: Arc<Notify>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut conns = Vec::new();
        for _ in 0..2 {
            let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
            conns.push(tokio::spawn(async move {
                let raw = drain_http_request(&mut sock).await;
                let req = String::from_utf8_lossy(&raw);
                let token = if req.contains("rt-a") {
                    entered.notify_one();
                    tokio::time::timeout(Duration::from_secs(5), release.notified())
                        .await
                        .unwrap();
                    "stub-source-a"
                } else {
                    "stub-source-b"
                };
                let body = format!(r#"{{"access_token":"{token}","expires_in":3600}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }));
        }
        for c in conns {
            tokio::time::timeout(Duration::from_secs(5), c)
                .await
                .unwrap()
                .unwrap();
        }
    });
    (format!("http://{addr}/token"), handle)
}

async fn wait_5s<F: std::future::Future>(fut: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .unwrap()
}

async fn mount_token_seq(server: &MockServer, token: &str, times: u64, priority: u8) {
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": token, "expires_in": 3600
        })))
        .up_to_n_times(times)
        .with_priority(priority)
        .mount(server)
        .await;
}

#[tokio::test]
async fn unrelated_sources_refresh_independently_and_generation_invalidation_is_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (tok_url, srv) =
        spawn_parallel_token_server(Arc::clone(&entered), Arc::clone(&release)).await;
    let adc_a = write_adc_file(dir.path(), "a.json", "rt-a");
    let adc_b = write_adc_file(dir.path(), "b.json", "rt-b");
    let active_path = Arc::new(Mutex::new(adc_a.clone()));
    let active_ref = Arc::clone(&active_path);
    let mut auth = VertexAuth::with_env(Arc::new(move |k| match k {
        "NO_GCE_CHECK" => Some("true".into()),
        "GOOGLE_APPLICATION_CREDENTIALS" => Some(active_ref.lock().unwrap().clone()),
        "GOOGLE_CLOUD_PROJECT" => Some("proj-conc".into()),
        _ => None,
    }));
    auth.google_token_endpoint = validate_oauth_endpoint_url(&tok_url).unwrap();
    let auth = Arc::new(auth);
    let a_auth = Arc::clone(&auth);
    let a_task = tokio::spawn(async move { a_auth.access().await.unwrap() });
    wait_5s(entered.notified()).await;
    auth.invalidate_token(
        &CredentialSource::ServiceAccount(PathBuf::from("missing")),
        1,
    );
    *active_path.lock().unwrap() = adc_b.clone();
    assert_eq!(auth.access().await.unwrap().token, "stub-source-b");
    release.notify_one();
    let gen_a = wait_5s(a_task).await.unwrap();
    assert_eq!(gen_a.token, "stub-source-a");
    auth.invalidate_token(&gen_a.source, 999);
    *active_path.lock().unwrap() = adc_a;
    assert_eq!(auth.access().await.unwrap().token, "stub-source-a");
    auth.invalidate_token(&gen_a.source, gen_a.generation);
    *active_path.lock().unwrap() = adc_b;
    assert_eq!(auth.access().await.unwrap().token, "stub-source-b");
    wait_5s(srv).await.unwrap();
}

#[tokio::test]
async fn exact_401_retry_caps_at_one_and_never_retries_4010() {
    assert!(is_unauthorized(&AgentError::LlmApi("API error 401".into())));
    assert!(is_unauthorized(&AgentError::LlmApi(
        "API error 401: expired".into()
    )));
    for non_401 in [
        AgentError::LlmApi("API error 4010: custom".into()),
        AgentError::LlmApi("API error 403: forbidden".into()),
        AgentError::AuthFailed("API error 401".into()),
    ] {
        assert!(!is_unauthorized(&non_401));
    }
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    mount_token_seq(&server, "stub-always-401", 2, 1).await;
    mount_token_seq(&server, "stub-after-401", 1, 2).await;
    Mock::given(method("POST"))
        .and(path(CONC_CHAT_PATH))
        .and(header("authorization", "Bearer stub-always-401"))
        .respond_with(ResponseTemplate::new(401).set_body_string("still unauthorized"))
        .expect(2)
        .mount(&server)
        .await;
    let adc = write_adc_file(dir.path(), "adc.json", "rt-401");
    let auth = auth_for_adc(adc, &format!("{}/token", server.uri()), Some(server.uri()));
    let provider = VertexProvider::with_auth(Arc::clone(&auth), "google/gemini-2.5-flash");
    let err = provider
        .chat_completion(&[Message::user("hi")], &[], None, None, None, None)
        .await
        .unwrap_err();
    assert!(is_unauthorized(&err));
    assert_eq!(auth.access().await.unwrap().token, "stub-after-401");
}

#[tokio::test]
async fn tracing_captures_telemetry_and_never_logs_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-secret-access-canary", "expires_in": 3600
        })))
        .mount(&server)
        .await;
    let adc = write_adc_file(dir.path(), "adc.json", "refresh-secret-canary");
    let auth = auth_for_adc(adc, &format!("{}/token", server.uri()), None);
    let captured = CaptureLayer::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    let _keep_multi = tracing::Dispatch::new(tracing_subscriber::registry());
    let access = async {
        tracing::callsite::rebuild_interest_cache();
        auth.access().await
    }
    .with_subscriber(subscriber)
    .await
    .unwrap();
    assert_eq!(access.token, "stub-secret-access-canary");
    let logs = captured.0.lock().unwrap().join("\n");
    assert!(logs.contains("minted a Vertex AI access token"), "{logs}");
    assert!(logs.contains("span:"), "{logs}");
    for canary in [
        "client-secret-canary",
        "refresh-secret-canary",
        "stub-secret-access-canary",
    ] {
        assert!(!logs.contains(canary));
    }
}

#[tokio::test]
async fn stream_401_retries_once_and_retryable_oauth_error_code_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(json!({"error": "temporarily_unavailable"})),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    mount_token_seq(&server, "stub-stream-401", 2, 2).await;
    mount_token_seq(&server, "stub-stream-after-401", 1, 3).await;
    Mock::given(method("POST"))
        .and(path(CONC_CHAT_PATH))
        .respond_with(ResponseTemplate::new(401))
        .expect(2)
        .mount(&server)
        .await;
    let adc = write_adc_file(dir.path(), "adc.json", "rt-s401");
    let auth = auth_for_adc(adc, &format!("{}/token", server.uri()), Some(server.uri()));
    let provider = VertexProvider::with_auth(Arc::clone(&auth), "google/gemini-2.5-flash");
    let items: Vec<_> = provider
        .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
        .collect()
        .await;
    assert_eq!(items.len(), 1);
    assert!(is_unauthorized(items[0].as_ref().unwrap_err()));
    assert_eq!(auth.access().await.unwrap().token, "stub-stream-after-401");
}

const CONC_CHAT_PATH: &str =
    "/v1beta1/projects/proj-conc/locations/global/endpoints/openapi/chat/completions";

#[tokio::test]
async fn stream_auth_errors_propagate_without_retrying() {
    let dir = tempfile::tempdir().unwrap();
    let empty_cfg = dir.path().join("empty").to_string_lossy().into_owned();
    let missing = VertexAuth::with_env(Arc::new(move |k| match k {
        "NO_GCE_CHECK" => Some("true".into()),
        "CLOUDSDK_CONFIG" => Some(empty_cfg.clone()),
        _ => None,
    }));
    let fail = VertexProvider::with_auth(Arc::new(missing), "google/gemini-2.5-flash");
    let init: Vec<_> = fail
        .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
        .collect()
        .await;
    assert!(matches!(init[0], Err(AgentError::AuthFailed(_))));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-once", "expires_in": 3600
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(CONC_CHAT_PATH))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let adc = write_adc_file(dir.path(), "adc.json", "rt-retry-fail");
    let auth = auth_for_adc(adc, &format!("{}/token", server.uri()), Some(server.uri()));
    let provider = VertexProvider::with_auth(auth, "google/gemini-2.5-flash");
    let retry: Vec<_> = provider
        .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
        .collect()
        .await;
    assert!(matches!(retry[0], Err(AgentError::AuthFailed(_))));
}

async fn spawn_truncated_sse_server() -> (
    String,
    Arc<AtomicUsize>,
    Arc<Notify>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(Notify::new());
    let (hits_ref, stop_ref) = (Arc::clone(&hits), Arc::clone(&stop));
    let handle = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = tokio::select! {
                _ = stop_ref.notified() => break,
                res = wait_5s(listener.accept()) => res.unwrap(),
            };
            hits_ref.fetch_add(1, Ordering::SeqCst);
            let _ = drain_http_request(&mut sock).await;
            let sse = format!(
                "data: {}\n\n",
                json!({"choices": [{"index": 0, "delta": {"content": "part1"}}]})
            );
            let payload = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{sse}\r\n10\r\npartial",
                sse.len()
            );
            let _ = sock.write_all(payload.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), hits, stop, handle)
}

#[tokio::test]
async fn stream_after_first_chunk_never_retries_on_midstream_abort() {
    let dir = tempfile::tempdir().unwrap();
    let tok_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "stub-stream-ok", "expires_in": 3600
        })))
        .expect(1)
        .mount(&tok_srv)
        .await;
    let (api_url, hits, stop, api_srv) = spawn_truncated_sse_server().await;
    let adc = write_adc_file(dir.path(), "adc.json", "rt-midstream");
    let auth = auth_for_adc(adc, &format!("{}/token", tok_srv.uri()), Some(api_url));
    let provider = VertexProvider::with_auth(auth, "google/gemini-2.5-flash");
    let items: Vec<_> = wait_5s(
        provider
            .chat_completion_stream(&[Message::user("hi")], &[], None, None, None, None)
            .collect(),
    )
    .await;
    assert_eq!(items.len(), 2);
    assert!(items[0].is_ok());
    assert!(items[1].is_err());
    stop.notify_one();
    wait_5s(api_srv).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
