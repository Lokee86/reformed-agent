use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::instrument::WithSubscriber;
use tracing_subscriber::layer::SubscriberExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MUTANT_USERS_PATH: &str = "/v1/apps/mutant-app/users";

struct EventCollector(String);

impl tracing::field::Visit for EventCollector {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

#[derive(Clone, Default)]
struct WarnCapture(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut collected = EventCollector(event.metadata().level().as_str().to_string());
        event.record(&mut collected);
        self.0.lock().unwrap().push(collected.0);
    }
}

fn default_provider(base_url: String) -> HonchoProvider {
    HonchoProvider::new(HonchoConfig {
        api_key: "mutant-fixture-key".into(),
        app_id: "mutant-app".into(),
        base_url: Some(base_url),
        auto_sync: true,
        prefetch: true,
    })
}

async fn capture_logs<F, T>(fut: F) -> (T, Vec<String>)
where
    F: Future<Output = T>,
{
    let captured = WarnCapture::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    let _keep_multi = tracing::Dispatch::new(tracing_subscriber::registry());
    let result = async {
        tracing::callsite::rebuild_interest_cache();
        fut.await
    }
    .with_subscriber(subscriber)
    .await;
    let logs = captured.0.lock().unwrap().clone();
    (result, logs)
}

async fn read_request_until_end(sock: &mut TcpStream) {
    let mut received = Vec::new();
    let mut chunk = [0u8; 512];
    while !received.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = tokio::time::timeout(IO_TIMEOUT, sock.read(&mut chunk))
            .await
            .expect("request read timed out")
            .expect("request read failed");
        assert!(n > 0);
        received.extend_from_slice(&chunk[..n]);
    }
}

async fn spawn_raw_parts(parts: Vec<Vec<u8>>) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(IO_TIMEOUT, listener.accept())
            .await
            .expect("listener accept timed out")
            .unwrap();
        read_request_until_end(&mut sock).await;
        for part in parts {
            let _ = tokio::time::timeout(IO_TIMEOUT, sock.write_all(&part)).await;
            let _ = sock.flush().await;
            tokio::task::yield_now().await;
        }
        let _ = sock.shutdown().await;
    });
    (addr, handle)
}

fn loopback_client() -> Client {
    build_honcho_http_client(true, Duration::from_secs(2), Duration::from_secs(2)).unwrap()
}

#[tokio::test]
async fn honcho_default_response_limit_allows_exact_2mib_and_rejects_one_over() {
    assert_eq!(HONCHO_MAX_RESPONSE_BYTES, 2_097_152);

    let payload = "a".repeat(2_097_152 - 14);
    let exact_body = format!(r#"{{"content":"{payload}"}}"#);
    assert_eq!(exact_body.len(), 2_097_152);
    let exact_raw = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{exact_body}",
        exact_body.len()
    );
    let (exact_addr, exact_task) = spawn_raw_parts(vec![exact_raw.into_bytes()]).await;
    let exact_provider = default_provider(format!("http://{exact_addr}/v1"));
    assert_eq!(exact_provider.max_response_bytes, 2_097_152);
    let got = exact_provider.prefetch_context("u1").await.unwrap();
    assert_eq!(got.as_deref(), Some(payload.as_str()));
    exact_task.await.unwrap();

    let over_raw =
        b"HTTP/1.1 200 OK\r\nContent-Length: 2097153\r\nConnection: close\r\n\r\n".to_vec();
    let (over_addr, over_task) = spawn_raw_parts(vec![over_raw]).await;
    let over_err = default_provider(format!("http://{over_addr}/v1"))
        .prefetch_context("u1")
        .await
        .unwrap_err()
        .to_string();
    assert!(over_err.contains("response exceeded maximum size of 2097152 bytes"));
    over_task.await.unwrap();
}

#[tokio::test]
async fn honcho_default_error_limit_allows_exact_4kib_and_truncates_one_over() {
    assert_eq!(HONCHO_MAX_ERROR_BODY_BYTES, 4_096);

    let server = MockServer::start().await;
    let provider = default_provider(format!("{}/v1", server.uri()));
    assert_eq!(provider.max_error_bytes, 4_096);

    let exact_detail = "e".repeat(4_096);
    let over_detail = "e".repeat(4_097);
    Mock::given(method("GET"))
        .and(path(format!("{MUTANT_USERS_PATH}/exact-err/metamemories")))
        .respond_with(ResponseTemplate::new(500).set_body_string(exact_detail.clone()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{MUTANT_USERS_PATH}/over-err/metamemories")))
        .respond_with(ResponseTemplate::new(500).set_body_string(over_detail))
        .expect(1)
        .mount(&server)
        .await;

    let (exact_res, exact_logs) = capture_logs(provider.prefetch_context("exact-err")).await;
    assert_eq!(exact_res.unwrap(), None);
    let expected_exact =
        format!("Honcho prefetch error (500 Internal Server Error): {exact_detail}");
    assert!(exact_logs
        .iter()
        .any(|line| line.contains(&expected_exact) && !line.contains("...[truncated]")));

    let (over_res, over_logs) = capture_logs(provider.prefetch_context("over-err")).await;
    assert_eq!(over_res.unwrap(), None);
    let expected_over = format!("{expected_exact}...[truncated]");
    assert!(over_logs.iter().any(|line| line.contains(&expected_over)));
    server.verify().await;
}

#[tokio::test]
async fn read_bounded_response_bytes_allows_exact_content_length_and_rejects_one_over() {
    let client = loopback_client();

    let exact_raw = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n{}",
        "x".repeat(32)
    );
    let (exact_addr, exact_task) = spawn_raw_parts(vec![exact_raw.into_bytes()]).await;
    let exact_resp = client
        .get(format!("http://{exact_addr}/exact"))
        .send()
        .await
        .unwrap();
    assert_eq!(exact_resp.content_length(), Some(32));
    let exact_bytes = read_bounded_response_bytes(exact_resp, 32, "Honcho test")
        .await
        .unwrap();
    assert_eq!(exact_bytes, vec![b'x'; 32]);
    exact_task.await.unwrap();

    let over_raw = b"HTTP/1.1 200 OK\r\nContent-Length: 33\r\nConnection: close\r\n\r\n".to_vec();
    let (over_addr, over_task) = spawn_raw_parts(vec![over_raw]).await;
    let over_resp = client
        .get(format!("http://{over_addr}/over"))
        .send()
        .await
        .unwrap();
    assert_eq!(over_resp.content_length(), Some(33));
    let over_err = read_bounded_response_bytes(over_resp, 32, "Honcho test")
        .await
        .unwrap_err()
        .to_string();
    assert!(over_err.contains("Honcho test: response exceeded maximum size of 32 bytes"));
    over_task.await.unwrap();
}

#[tokio::test]
async fn read_bounded_response_bytes_allows_exact_chunked_total_and_rejects_one_over() {
    let client = loopback_client();

    let exact_parts = vec![
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n{}\r\n",
            "a".repeat(16)
        )
        .into_bytes(),
        format!("10\r\n{}\r\n0\r\n\r\n", "b".repeat(16)).into_bytes(),
    ];
    let (exact_addr, exact_task) = spawn_raw_parts(exact_parts).await;
    let exact_resp = client
        .get(format!("http://{exact_addr}/chunked-ok"))
        .send()
        .await
        .unwrap();
    assert_eq!(exact_resp.content_length(), None);
    let exact_bytes = read_bounded_response_bytes(exact_resp, 32, "Honcho test")
        .await
        .unwrap();
    assert_eq!(exact_bytes, [vec![b'a'; 16], vec![b'b'; 16]].concat());
    exact_task.await.unwrap();

    let over_parts = vec![
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n{}\r\n",
            "a".repeat(16)
        )
        .into_bytes(),
        format!("11\r\n{}\r\n0\r\n\r\n", "b".repeat(17)).into_bytes(),
    ];
    let (over_addr, over_task) = spawn_raw_parts(over_parts).await;
    let over_resp = client
        .get(format!("http://{over_addr}/chunked-over"))
        .send()
        .await
        .unwrap();
    assert_eq!(over_resp.content_length(), None);
    let over_err = read_bounded_response_bytes(over_resp, 32, "Honcho test")
        .await
        .unwrap_err()
        .to_string();
    assert!(over_err.contains("Honcho test: response exceeded maximum size of 32 bytes"));
    over_task.await.unwrap();
}

#[tokio::test]
async fn read_bounded_error_body_keeps_exact_limit_untruncated_and_truncates_one_over() {
    let client = loopback_client();

    let exact_parts = vec![
        b"HTTP/1.1 502 Bad Gateway\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n8\r\n12345678\r\n".to_vec(),
        b"8\r\nabcdefgh\r\n0\r\n\r\n".to_vec(),
    ];
    let (exact_addr, exact_task) = spawn_raw_parts(exact_parts).await;
    let exact_resp = client
        .get(format!("http://{exact_addr}/err-exact"))
        .send()
        .await
        .unwrap();
    let exact_text = read_bounded_error_body(exact_resp, 16).await;
    assert_eq!(exact_text, "12345678abcdefgh");
    assert!(!exact_text.contains("...[truncated]"));
    exact_task.await.unwrap();

    let over_parts = vec![
        b"HTTP/1.1 502 Bad Gateway\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n8\r\n12345678\r\n".to_vec(),
        b"9\r\nabcdefgh!\r\n0\r\n\r\n".to_vec(),
    ];
    let (over_addr, over_task) = spawn_raw_parts(over_parts).await;
    let over_resp = client
        .get(format!("http://{over_addr}/err-over"))
        .send()
        .await
        .unwrap();
    let over_text = read_bounded_error_body(over_resp, 16).await;
    assert_eq!(over_text, "12345678abcdefgh...[truncated]");
    over_task.await.unwrap();
}

#[tokio::test]
async fn honcho_sync_turn_logs_only_non_success_statuses_and_formats_detail() {
    let server = MockServer::start().await;
    let provider = default_provider(format!("{}/v1", server.uri()));

    for (session, response) in [
        (
            "ok-200",
            ResponseTemplate::new(200).set_body_string("accepted"),
        ),
        ("err-empty", ResponseTemplate::new(503)),
        (
            "err-detail",
            ResponseTemplate::new(502).set_body_string("upstream timeout"),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(format!(
                "{MUTANT_USERS_PATH}/u1/sessions/{session}/messages"
            )))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
    }

    let (ok_res, ok_logs) = capture_logs(provider.sync_turn("u1", "ok-200", "user", "hi")).await;
    ok_res.unwrap();
    assert!(!ok_logs
        .iter()
        .any(|line| line.contains("Honcho sync error")));

    let (empty_res, empty_logs) =
        capture_logs(provider.sync_turn("u1", "err-empty", "user", "hi")).await;
    empty_res.unwrap();
    assert!(empty_logs.iter().any(|line| {
        line.contains("Honcho sync error (503 Service Unavailable)")
            && !line.contains("503 Service Unavailable):")
    }));

    let (detail_res, detail_logs) =
        capture_logs(provider.sync_turn("u1", "err-detail", "user", "hi")).await;
    detail_res.unwrap();
    assert!(detail_logs
        .iter()
        .any(|line| line.contains("Honcho sync error (502 Bad Gateway): upstream timeout")));

    server.verify().await;
}
