//! Cron completion → `webhooks.json` HTTP delivery (shared by gateway sidecar and tests).

use std::path::Path;
use std::time::Duration;

use hermes_core::AgentError;
use hermes_cron::CronCompletionEvent;
use serde::{Deserialize, Serialize};

/// Local webhook registry shape (same as `hermes webhook` CLI).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebhookStore {
    pub webhooks: Vec<WebhookRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookRecord {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub created_at: String,
}

pub fn load_webhook_store(path: &Path) -> Result<WebhookStore, AgentError> {
    if !path.exists() {
        return Ok(WebhookStore::default());
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| AgentError::Io(format!("read {}: {}", path.display(), e)))?;
    serde_json::from_str(&raw)
        .map_err(|e| AgentError::Io(format!("parse {}: {}", path.display(), e)))
}

pub fn save_webhook_store(path: &Path, store: &WebhookStore) -> Result<(), AgentError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| AgentError::Io(format!("mkdir: {}", e)))?;
    }
    let raw = serde_json::to_string_pretty(store)
        .map_err(|e| AgentError::Io(format!("serialize webhooks: {}", e)))?;
    std::fs::write(path, raw)
        .map_err(|e| AgentError::Io(format!("write {}: {}", path.display(), e)))
}

/// POST `event` as JSON to every URL in `webhooks.json` (best-effort; logs like the gateway loop).
pub async fn deliver_cron_completion_to_webhooks(
    webhooks_json: &Path,
    event: &CronCompletionEvent,
    client: &reqwest::Client,
) -> Result<(), AgentError> {
    let body =
        serde_json::to_value(event).map_err(|e| AgentError::Io(format!("webhook json: {e}")))?;

    let raw = tokio::fs::read_to_string(webhooks_json)
        .await
        .map_err(|e| AgentError::Io(format!("read {}: {}", webhooks_json.display(), e)))?;

    let store: WebhookStore = serde_json::from_str(&raw)
        .map_err(|e| AgentError::Io(format!("parse {}: {}", webhooks_json.display(), e)))?;

    if store.webhooks.is_empty() {
        let path = webhooks_json.display();
        tracing::debug!("no webhooks in {path}; skip HTTP delivery");
        return Ok(());
    }

    for w in store.webhooks {
        match client.post(&w.url).json(&body).send().await {
            Ok(resp) if resp.status().is_success() => {
                tracing::info!(url = %w.url, id = %w.id, "cron completion webhook delivered");
            }
            Ok(resp) => {
                let status = resp.status();
                tracing::warn!(url = %w.url, id = %w.id, status = %status, "cron completion webhook non-success response");
            }
            Err(e) => {
                tracing::warn!(
                    url = %w.url,
                    id = %w.id,
                    "cron completion webhook request failed: {e}"
                );
            }
        }
    }
    Ok(())
}

pub const WEBHOOK_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const WEBHOOK_REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
pub const WEBHOOK_TEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const WEBHOOK_TEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_WEBHOOK_TEST_RESPONSE_BYTES: usize = 64 * 1024;

fn build_no_redirect_client_from_builder(
    builder: reqwest::ClientBuilder,
    connect_timeout: Duration,
    request_timeout: Duration,
    no_proxy: bool,
) -> Result<reqwest::Client, AgentError> {
    let mut builder = builder
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .referer(false);
    if no_proxy {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| AgentError::Io(format!("webhook HTTP client: {e}")))
}

/// Default HTTP client for gateway cron webhook sidecar.
pub fn webhook_http_client() -> Result<reqwest::Client, AgentError> {
    build_no_redirect_client_from_builder(
        reqwest::Client::builder(),
        WEBHOOK_CONNECT_TIMEOUT,
        WEBHOOK_REQUEST_TIMEOUT,
        false,
    )
}

/// HTTP client for `reformed webhook test`: refuses redirects, sets explicit
/// connect/request timeouts, and bypasses system proxies for loopback targets.
pub fn webhook_test_http_client(target_url: &str) -> Result<reqwest::Client, AgentError> {
    build_no_redirect_client_from_builder(
        reqwest::Client::builder(),
        WEBHOOK_TEST_CONNECT_TIMEOUT,
        WEBHOOK_TEST_REQUEST_TIMEOUT,
        hermes_gateway::adapter::is_loopback_probe_url(target_url),
    )
}

/// Send a signed webhook test POST without following HTTP redirects.
pub async fn send_signed_webhook_test(
    target_url: &str,
    signature: &str,
    body: String,
) -> Result<(reqwest::StatusCode, String), AgentError> {
    let client = webhook_test_http_client(target_url)?;
    send_signed_webhook_test_with_client(&client, target_url, signature, body).await
}

async fn read_bounded_webhook_test_response(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, AgentError> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(AgentError::Io(format!(
            "webhook test response exceeded maximum size of {max_bytes} bytes"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| AgentError::Io(format!("webhook test response read: {}", e.without_url())))?
    {
        if chunk.len() > max_bytes.saturating_sub(buf.len()) {
            return Err(AgentError::Io(format!(
                "webhook test response exceeded maximum size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn send_signed_webhook_test_with_client(
    client: &reqwest::Client,
    target_url: &str,
    signature: &str,
    body: String,
) -> Result<(reqwest::StatusCode, String), AgentError> {
    let resp = client
        .post(target_url)
        .header("Content-Type", "application/json")
        .header("X-Hub-Signature-256", signature)
        .header("X-GitHub-Event", "test")
        .body(body)
        .send()
        .await
        .map_err(|e| AgentError::Io(format!("webhook test send: {}", e.without_url())))?;
    let status = resp.status();
    if status.is_redirection() {
        return Err(AgentError::Io(format!(
            "webhook test refused redirect ({status}) from {}",
            resp.url().origin().ascii_serialization()
        )));
    }
    let text = read_bounded_webhook_test_response(resp, MAX_WEBHOOK_TEST_RESPONSE_BYTES).await?;
    Ok((status, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_cron::CronJob;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sample_event() -> CronCompletionEvent {
        let job = CronJob::new("0 * * * *", "ping");
        CronCompletionEvent::new(&job, "schedule", Err("failed".into()))
    }

    #[test]
    fn save_webhook_store_rejects_uncreatable_parent_and_parentless_root() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        assert!(
            save_webhook_store(&blocker.join("webhooks.json"), &WebhookStore::default()).is_err()
        );
        assert!(save_webhook_store(Path::new("/"), &WebhookStore::default()).is_err());
    }

    #[tokio::test]
    async fn deliver_handles_empty_non_success_and_transport_error() {
        use tracing::instrument::WithSubscriber as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("webhooks.json");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let event = sample_event();

        let make_sub = || {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(std::io::sink)
                .finish()
        };

        save_webhook_store(&path, &WebhookStore::default()).unwrap();
        deliver_cron_completion_to_webhooks(&path, &event, &client)
            .with_subscriber(make_sub())
            .await
            .unwrap();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        let unused_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let store = WebhookStore {
            webhooks: vec![
                WebhookRecord {
                    id: "fail-status".into(),
                    url: format!("{}/hook", server.uri()),
                    created_at: String::new(),
                },
                WebhookRecord {
                    id: "fail-conn".into(),
                    url: format!("http://127.0.0.1:{unused_port}/hook"),
                    created_at: String::new(),
                },
            ],
        };
        save_webhook_store(&path, &store).unwrap();
        deliver_cron_completion_to_webhooks(&path, &event, &client)
            .with_subscriber(make_sub())
            .await
            .unwrap();
        server.verify().await;
    }
}

#[cfg(test)]
#[path = "webhook_delivery_tests.rs"]
mod redirect_tests;
