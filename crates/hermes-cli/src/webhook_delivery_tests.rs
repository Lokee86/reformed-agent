use std::time::Duration;

use hermes_cron::{CronCompletionEvent, CronJob};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{
    build_no_redirect_client_from_builder, deliver_cron_completion_to_webhooks, save_webhook_store,
    send_signed_webhook_test, send_signed_webhook_test_with_client, webhook_http_client,
    webhook_test_http_client, WebhookRecord, WebhookStore, MAX_WEBHOOK_TEST_RESPONSE_BYTES,
    WEBHOOK_CONNECT_TIMEOUT, WEBHOOK_REQUEST_TIMEOUT, WEBHOOK_TEST_CONNECT_TIMEOUT,
    WEBHOOK_TEST_REQUEST_TIMEOUT,
};

const WEBHOOK_PROXY_CHILD_ENV: &str = "HERMES_WEBHOOK_TEST_PROXY_CHILD";
const WEBHOOK_PROXY_CHILD_OK: &str = "WEBHOOK_TEST_PROXY_OK";

async fn mount_redirect_trap(
    status: u16,
    origin_path: &str,
    signature_header: Option<&str>,
) -> (MockServer, MockServer) {
    let trap = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&trap)
        .await;

    let origin = MockServer::start().await;
    let mut mock = Mock::given(method("POST")).and(path(origin_path));
    if let Some(sig) = signature_header {
        mock = mock
            .and(header("x-hub-signature-256", sig))
            .and(header("x-github-event", "test"));
    }
    mock.respond_with(
        ResponseTemplate::new(status).insert_header("location", format!("{}/capture", trap.uri())),
    )
    .expect(1)
    .mount(&origin)
    .await;
    (origin, trap)
}

#[test]
fn webhook_client_timeouts_and_builder_errors_are_enforced() {
    assert_eq!(WEBHOOK_CONNECT_TIMEOUT, Duration::from_secs(10));
    assert_eq!(WEBHOOK_REQUEST_TIMEOUT, Duration::from_secs(45));
    assert_eq!(WEBHOOK_TEST_CONNECT_TIMEOUT, Duration::from_secs(5));
    assert_eq!(WEBHOOK_TEST_REQUEST_TIMEOUT, Duration::from_secs(15));

    let err = build_no_redirect_client_from_builder(
        reqwest::Client::builder().user_agent("\n"),
        WEBHOOK_CONNECT_TIMEOUT,
        WEBHOOK_REQUEST_TIMEOUT,
        false,
    )
    .expect_err("invalid user-agent must fail client build");
    assert!(err.to_string().contains("webhook HTTP client"), "{err}");

    assert!(webhook_test_http_client("https://example.invalid/webhooks/test").is_ok());
}

#[tokio::test]
async fn cron_webhook_delivery_refuses_redirects_with_webhook_http_client() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("webhooks.json");
    let (origin, trap) = mount_redirect_trap(307, "/hook", None).await;

    let store = WebhookStore {
        webhooks: vec![WebhookRecord {
            id: "redir-check".into(),
            url: format!("{}/hook", origin.uri()),
            created_at: String::new(),
        }],
    };
    save_webhook_store(&store_path, &store).expect("save webhooks");

    let job = CronJob::new("0 * * * *", "check");
    let event = CronCompletionEvent::new(&job, "schedule", Err("fail".into()));
    let client = webhook_http_client().expect("build webhook client");
    deliver_cron_completion_to_webhooks(&store_path, &event, &client)
        .await
        .expect("delivery loop finishes");

    origin.verify().await;
    trap.verify().await;
}

#[tokio::test]
async fn signed_webhook_test_refuses_redirects() {
    let (origin, trap) = mount_redirect_trap(302, "/webhooks/redir", Some("sha256=deadbeef")).await;
    let redir_err = send_signed_webhook_test(
        &format!("{}/webhooks/redir?token=fixture-query-secret", origin.uri()),
        "sha256=deadbeef",
        r#"{"test":true}"#.to_string(),
    )
    .await
    .expect_err("redirect must be refused")
    .to_string();
    assert!(
        redir_err.ends_with(&format!(
            "refused redirect (302 Found) from {}",
            origin.uri()
        )),
        "{redir_err}"
    );
    assert!(!redir_err.contains("fixture-query-secret"), "{redir_err}");
    origin.verify().await;
    trap.verify().await;
}

#[tokio::test]
async fn signed_webhook_test_delivers_valid_post() {
    let origin = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhooks/ok"))
        .and(header("x-hub-signature-256", "sha256=deadbeef"))
        .respond_with(ResponseTemplate::new(200).set_body_string("accepted"))
        .expect(1)
        .mount(&origin)
        .await;

    let (status, text) = send_signed_webhook_test(
        &format!("{}/webhooks/ok", origin.uri()),
        "sha256=deadbeef",
        r#"{"test":true}"#.to_string(),
    )
    .await
    .expect("200 OK delivery");
    assert_eq!(status.as_u16(), 200);
    assert_eq!(text, "accepted");
    origin.verify().await;
}

#[tokio::test]
async fn signed_webhook_test_enforces_timeout_on_stalled_server() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let _hold = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.expect("accept");
        std::future::pending::<()>().await;
    });

    let client = build_no_redirect_client_from_builder(
        reqwest::Client::builder(),
        Duration::from_secs(1),
        Duration::from_millis(80),
        true,
    )
    .expect("short-timeout client");
    let err = tokio::time::timeout(
        Duration::from_secs(3),
        send_signed_webhook_test_with_client(
            &client,
            &format!("http://{addr}/webhooks/slow?token=fixture-query-param"),
            "sha256=deadbeef",
            r#"{"test":true}"#.to_string(),
        ),
    )
    .await
    .expect("send must end through its own request timeout")
    .expect_err("stalled webhook test must time out");
    let msg = err.to_string();
    assert!(msg.contains("webhook test send:"), "{msg}");
    assert!(
        !msg.contains("fixture-query-param"),
        "transport error must strip URL via without_url(): {msg}"
    );
}

async fn spawn_raw_http_reply(reply: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind raw server");
    let addr = listener.local_addr().expect("raw addr");
    let task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut req = [0_u8; 1024];
        let _ = sock.read(&mut req).await;
        let _ = sock.write_all(&reply).await;
        let _ = sock.shutdown().await;
    });
    (format!("http://{addr}/webhooks/raw"), task)
}

#[tokio::test]
async fn signed_webhook_test_caps_oversized_and_truncated_responses() {
    let over_body = "x".repeat(MAX_WEBHOOK_TEST_RESPONSE_BYTES + 1);
    let cl_reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{over_body}",
        over_body.len()
    );
    let (cl_url, cl_task) = spawn_raw_http_reply(cl_reply.into_bytes()).await;
    let cl_err = send_signed_webhook_test(&cl_url, "sha256=0123", "{}".to_string())
        .await
        .expect_err("oversized Content-Length response must fail closed");
    assert!(
        cl_err.to_string().contains("exceeded maximum size"),
        "{cl_err}"
    );
    cl_task.await.expect("cl task");

    let chunk_hex = format!("{:x}", over_body.len());
    let chunked_reply = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunk_hex}\r\n{over_body}\r\n0\r\n\r\n"
    );
    let (ch_url, ch_task) = spawn_raw_http_reply(chunked_reply.into_bytes()).await;
    let ch_err = send_signed_webhook_test(&ch_url, "sha256=0123", "{}".to_string())
        .await
        .expect_err("oversized chunked response must fail closed");
    assert!(
        ch_err.to_string().contains("exceeded maximum size"),
        "{ch_err}"
    );
    ch_task.await.expect("ch task");

    let truncated =
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort".to_vec();
    let (tr_url, tr_task) = spawn_raw_http_reply(truncated).await;
    let tr_err = send_signed_webhook_test(&tr_url, "sha256=0123", "{}".to_string())
        .await
        .expect_err("truncated response body must report read error");
    assert!(
        tr_err.to_string().contains("webhook test response read:"),
        "{tr_err}"
    );
    tr_task.await.expect("tr task");
}

#[tokio::test]
async fn signed_webhook_test_accepts_response_of_exactly_the_limit() {
    // 64 KiB written out, so a changed limit cannot pass by matching itself.
    let body = "x".repeat(64 * 1024);
    let replies = [
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        ),
    ];
    for reply in replies {
        let (url, task) = spawn_raw_http_reply(reply.into_bytes()).await;
        let (status, text) = send_signed_webhook_test(&url, "sha256=0123", "{}".to_string())
            .await
            .expect("response of exactly the limit must be accepted");
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(text.len(), 64 * 1024);
        task.await.expect("server task");
    }
}

async fn run_webhook_proxy_child_post() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhooks/local"))
        .respond_with(ResponseTemplate::new(200).set_body_string("direct-ok"))
        .expect(1)
        .mount(&server)
        .await;
    let url = format!("{}/webhooks/local", server.uri());
    let (status, body) = send_signed_webhook_test(&url, "sha256=0123", "{}".to_string())
        .await
        .expect("loopback send bypasses proxy");
    assert_eq!(status.as_u16(), 200);
    assert_eq!(body, "direct-ok");
    server.verify().await;
    println!("{WEBHOOK_PROXY_CHILD_OK}");
}

#[tokio::test]
async fn webhook_test_client_bypasses_ambient_proxy_for_loopback() {
    if std::env::var_os(WEBHOOK_PROXY_CHILD_ENV).is_some() {
        run_webhook_proxy_child_post().await;
        return;
    }

    let dead = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let dead_proxy = format!(
        "http://127.0.0.1:{}",
        dead.local_addr().expect("addr").port()
    );
    drop(dead);

    // nosemgrep: rust.lang.security.current-exe.current-exe
    let exe = std::env::current_exe().expect("test binary");
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args([
        "--exact",
        "webhook_delivery::redirect_tests::webhook_test_client_bypasses_ambient_proxy_for_loopback",
        "--nocapture",
        "--color=never",
    ])
    .env(WEBHOOK_PROXY_CHILD_ENV, "1")
    .env("HTTP_PROXY", &dead_proxy)
    .env("http_proxy", &dead_proxy)
    .env("NO_PROXY", "")
    .env("no_proxy", "")
    .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .expect("child timeout")
        .expect("child output");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains(WEBHOOK_PROXY_CHILD_OK),
        "child failed: {stdout}\n{stderr}"
    );
}
