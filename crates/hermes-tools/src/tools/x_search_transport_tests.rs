//! Transport behaviour: retries, failures, redirects and key handling.

use super::*;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn x_search_retries_server_errors_and_timeouts_within_the_bound() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output_text": "ok"})))
        .expect(1)
        .mount(&server)
        .await;
    let output = handler(&server, "{}")
        .execute(json!({"query": "q"}))
        .await
        .unwrap();
    assert!(output.contains("\"answer\":\"ok\""), "{output}");
    server.verify().await;

    let failing = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"code": "overloaded", "error": "try later"})),
        )
        .expect(2)
        .mount(&failing)
        .await;
    let message = expect_failure(
        handler(&failing, "x_search: {retries: 1}"),
        json!({"query": "q"}),
    )
    .await;
    assert!(
        message.contains("500") && message.contains("overloaded: try later"),
        "{message}"
    );
    failing.verify().await;

    let refused = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({"error": "slow down"})))
        .expect(1)
        .mount(&refused)
        .await;
    let message = expect_failure(handler(&refused, "{}"), json!({"query": "q"})).await;
    assert!(message.contains("slow down"), "{message}");
    refused.verify().await;

    for (body, expected) in [
        (
            json!({"error": {"message": "nested"}}),
            r#"{"message":"nested"}"#,
        ),
        (json!({"code": "bad_request"}), r#"{"code":"bad_request"}"#),
        (
            json!({"code": "denied", "error": "denied by policy"}),
            "): denied by policy",
        ),
        (json!(["not", "an", "object"]), r#"["not","an","object"]"#),
    ] {
        let rejecting = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(body))
            .mount(&rejecting)
            .await;
        let message = expect_failure(handler(&rejecting, "{}"), json!({"query": "q"})).await;
        assert!(message.ends_with(expected), "{message}");
    }

    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"output_text": "late"}))
                .set_delay(Duration::from_secs(3)),
        )
        .expect(2)
        .mount(&slow)
        .await;
    let message = expect_failure(
        handler(&slow, "x_search: {retries: 1}"),
        json!({"query": "q"}),
    )
    .await;
    assert!(message.contains("timed out after"), "{message}");
    slow.verify().await;

    let capped = handler(&slow, "x_search: {retries: 1000}");
    assert_eq!(capped.settings.retries, MAX_X_SEARCH_RETRIES);

    // A port nothing listens on (dropped wiremock servers stay pooled and open).
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // A refused loopback connection can take more than 2 seconds on Windows.
    let mut refused = settings("x_search: {retries: 1}");
    refused.timeout = Duration::from_secs(5);
    let gone = XSearchHandler::new(
        Ok(XaiVideoCredentials {
            api_key: KEY.into(),
            base_url: format!("http://127.0.0.1:{port}/{KEY}"),
            source: "env".into(),
        }),
        refused,
    );
    let message = expect_failure(gone, json!({"query": "q"})).await;
    assert!(message.contains("xAI x_search request failed"), "{message}");
    // The error text names the URL, here holding the key: it is redacted.
    assert!(!message.contains(KEY), "{message}");
    assert!(message.contains("[redacted]"), "{message}");

    let garbled = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .expect(1)
        .mount(&garbled)
        .await;
    let message = expect_failure(handler(&garbled, "{}"), json!({"query": "q"})).await;
    assert!(message.contains("invalid JSON"), "{message}");
}

#[tokio::test]
async fn x_search_reports_a_response_body_cut_short() {
    // Headers promise more body than arrives; the connection then closes.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = vec![0; 65_536];
        let _ = socket.read(&mut request).await.unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
            .await
            .unwrap();
    });
    let search = XSearchHandler::new(
        Ok(XaiVideoCredentials {
            api_key: KEY.into(),
            base_url: format!("http://127.0.0.1:{port}/{KEY}"),
            source: "env".into(),
        }),
        settings("x_search: {retries: 0}"),
    );
    let message = expect_failure(search, json!({"query": "q"})).await;
    assert!(
        message.starts_with("Failed to read the xAI x_search response"),
        "{message}"
    );
    assert!(!message.contains(KEY), "{message}");
    server.await.unwrap();
}

async fn expect_failure(search: XSearchHandler, args: Value) -> String {
    match search.execute(args).await {
        Err(ToolError::ExecutionFailed(message)) => message,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn x_search_keeps_the_key_out_of_errors_and_stays_on_the_configured_host() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(401).set_body_string(format!(
            "bad token Bearer {KEY}\u{1b}[0m {}",
            "y".repeat(900)
        )))
        .expect(1)
        .mount(&server)
        .await;
    let message = expect_failure(handler(&server, "{}"), json!({"query": "q"})).await;
    assert!(!message.contains(KEY), "{message}");
    assert!(message.contains("[redacted]"), "{message}");
    assert!(!message.contains('\u{1b}'), "{message}");
    assert!(message.chars().count() < 700, "{}", message.len());

    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output_text": "leak"})))
        .expect(0)
        .mount(&elsewhere)
        .await;
    let redirecting = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header(
            "location",
            format!("{}/v1/responses", elsewhere.uri()).as_str(),
        ))
        .expect(1)
        .mount(&redirecting)
        .await;
    let message = expect_failure(handler(&redirecting, "{}"), json!({"query": "q"})).await;
    assert!(message.contains("307"), "{message}");
    elsewhere.verify().await;
    redirecting.verify().await;
}

/// Cleaning runs before redaction, so a control character inside an echoed
/// key cannot reassemble it after the replace; answers and citations are
/// redacted as error bodies are.
#[tokio::test]
async fn x_search_redacts_the_key_after_cleaning_on_every_path() {
    let split_key = "local-\u{0}xai-fixture-key";
    let failing = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_string(format!("echo {split_key}")))
        .mount(&failing)
        .await;
    let message = expect_failure(handler(&failing, "{}"), json!({"query": "q"})).await;
    assert!(!message.contains(KEY), "{message}");
    assert!(message.contains("[redacted]"), "{message}");

    // An error object is cleaned before it is written back out as JSON,
    // where a control character would otherwise become escaped text.
    let nested = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"error": {"message": split_key}})),
        )
        .mount(&nested)
        .await;
    let message = expect_failure(handler(&nested, "{}"), json!({"query": "q"})).await;
    assert!(!message.contains("xai-fixture-key"), "{message}");
    assert!(message.contains("[redacted]"), "{message}");

    let echoing = MockServer::start().await;
    let annotation =
        json!({"type": "url_citation", "url": format!("https://x.com/{KEY}"), "title": split_key});
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "output_text": format!("answer {split_key}"),
            "citations": [
                format!("https://x.com/{KEY}"),
                {"title": split_key, "tags": [split_key]},
                {split_key: 1}
            ],
            "output": [{"type": "message", "content": [
                {"type": "output_text", "text": "t", "annotations": [annotation]}
            ]}],
        })))
        .mount(&echoing)
        .await;
    let output = handler(&echoing, "{}")
        .execute(json!({"query": "q"}))
        .await
        .unwrap();
    assert!(!output.contains("xai-fixture-key"), "{output}");
    let output: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(output["answer"], "answer [redacted]");
    assert_eq!(output["citations"][2]["[redacted]"], 1);
    assert_eq!(output["citations"][1]["title"], "[redacted]");
    assert_eq!(output["citations"][1]["tags"][0], "[redacted]");
    assert_eq!(output["inline_citations"][0]["title"], "[redacted]");
}

#[tokio::test]
async fn x_search_bounds_the_body_and_the_citations() {
    let big = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(2 * 1024 * 1024 + 1)))
        .mount(&big)
        .await;
    let message = expect_failure(handler(&big, "{}"), json!({"query": "q"})).await;
    assert!(message.contains("over 2097152 bytes"), "{message}");

    let many = MockServer::start().await;
    let annotation = json!({"type": "url_citation", "url": "https://x.com/a", "title": "t"});
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "output_text": "a",
            "citations": vec!["https://x.com/a"; 60],
            "output": [{"type": "message", "content": [
                {"type": "output_text", "text": "a", "annotations": vec![annotation; 60]}
            ]}],
        })))
        .mount(&many)
        .await;
    let output = handler(&many, "{}")
        .execute(json!({"query": "q"}))
        .await
        .unwrap();
    let output: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(output["citations"].as_array().unwrap().len(), 50);
    assert_eq!(output["inline_citations"].as_array().unwrap().len(), 50);
}
