use async_trait::async_trait;
use hermes_core::ToolError;
use reqwest::{redirect::Policy, Client, Response};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use url::Url;

use super::{env_optional_nonempty, ranked_search_results, search_result, source_quality_summary};
use crate::tools::web::WebSearchBackend;

const BASE_URL: &str = "https://api.keenable.ai";
const SEARCH_LIMIT: usize = 20;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_RAW_RESULTS: usize = 40;
const MAX_TITLE_CHARS: usize = 300;
const MAX_URL_BYTES: usize = 2048;
const MAX_DESCRIPTION_CHARS: usize = 2000;

pub(super) struct KeenableSearchBackend {
    client: Client,
    base_url: String,
    api_key: Option<String>,
    max_response_bytes: usize,
}

#[derive(Deserialize)]
struct SearchRow {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

fn is_allowed_result_url(raw: &str) -> bool {
    if raw.len() > MAX_URL_BYTES {
        return false;
    }
    Url::parse(raw)
        .map(|u| matches!(u.scheme(), "http" | "https"))
        .unwrap_or(false)
}

fn decode_search_results(body: &[u8]) -> Result<Vec<SearchRow>, ToolError> {
    let envelope: serde_json::Value = serde_json::from_slice(body).map_err(|e| {
        ToolError::ExecutionFailed(format!("Failed to decode Keenable search response: {e}"))
    })?;
    let results_val = envelope
        .as_object()
        .and_then(|obj| obj.get("results"))
        .ok_or_else(|| {
            ToolError::ExecutionFailed(
                "Failed to decode Keenable search response: missing results field in object envelope"
                    .to_string(),
            )
        })?;
    match results_val {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::Array(_) => serde_json::from_value(results_val.clone()).map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to decode Keenable search response: {e}"))
        }),
        _ => Err(ToolError::ExecutionFailed(
            "Failed to decode Keenable search response: results must be an array or null"
                .to_string(),
        )),
    }
}

async fn read_bounded_body(mut response: Response, max_bytes: usize) -> Result<Vec<u8>, ToolError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| {
        ToolError::ExecutionFailed(format!("Failed to read Keenable search response: {e}"))
    })? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ToolError::ExecutionFailed(format!(
                "Keenable search response exceeded {max_bytes}-byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn client_setup_error(err: impl std::fmt::Display) -> ToolError {
    ToolError::ExecutionFailed(format!("Keenable client setup failed: {err}"))
}

impl KeenableSearchBackend {
    pub(super) fn from_env() -> Result<Self, ToolError> {
        Self::new(BASE_URL, env_optional_nonempty("KEENABLE_API_KEY"))
    }

    fn new(base_url: &str, api_key: Option<String>) -> Result<Self, ToolError> {
        Self::with_limit(base_url, api_key, MAX_RESPONSE_BYTES)
    }

    fn with_limit(
        base_url: &str,
        api_key: Option<String>,
        max_response_bytes: usize,
    ) -> Result<Self, ToolError> {
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(client_setup_error)?;
        Ok(Self {
            client,
            base_url: base_url.to_owned(),
            api_key,
            max_response_bytes,
        })
    }
}

#[async_trait]
impl WebSearchBackend for KeenableSearchBackend {
    async fn search(
        &self,
        query: &str,
        num_results: usize,
        _category: Option<&str>,
    ) -> Result<String, ToolError> {
        let limit = num_results.clamp(1, SEARCH_LIMIT);
        let request = match &self.api_key {
            Some(key) => self
                .client
                .post(format!("{}/v1/search", self.base_url))
                .bearer_auth(key),
            None => self
                .client
                .post(format!("{}/v1/search/public", self.base_url))
                .header("X-Keenable-Title", "reformed-agent"),
        };
        let response = request
            .json(&json!({"query": query, "max_results": limit}))
            .send()
            .await
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("Keenable search request failed: {e}"))
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(ToolError::ExecutionFailed(format!(
                "Keenable search API returned HTTP {status}"
            )));
        }
        let body = read_bounded_body(response, self.max_response_bytes).await?;
        let raw_rows = decode_search_results(&body)?;
        let rows = raw_rows
            .into_iter()
            .take(MAX_RAW_RESULTS)
            .filter_map(|row| {
                let url = row.url.as_deref().map(str::trim).unwrap_or_default();
                if !is_allowed_result_url(url) {
                    return None;
                }
                let title =
                    truncate_chars(row.title.as_deref().unwrap_or_default(), MAX_TITLE_CHARS);
                let raw_desc = row
                    .snippet
                    .as_deref()
                    .filter(|snippet| !snippet.is_empty())
                    .or(row.description.as_deref())
                    .unwrap_or_default();
                let description = truncate_chars(raw_desc, MAX_DESCRIPTION_CHARS);
                Some((title, url.to_owned(), description))
            })
            .enumerate()
            .map(|(index, (title, url, description))| {
                search_result(title, url, description, None, index + 1)
            })
            .collect();
        let results: Vec<_> = ranked_search_results(rows)
            .into_iter()
            .take(limit)
            .collect();
        Ok(json!({
            "provider": "keenable",
            "source_quality_summary": source_quality_summary(&results),
            "results": results,
        })
        .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn keyed_search_sends_bearer_auth_and_normalizes_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .and(header("Authorization", "Bearer test-key"))
            .and(body_json(json!({"query": "rust", "max_results": 20})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
                {"url": "https://example.com/one", "title": "One", "snippet": "Excerpt", "description": "Unused"},
                {"url": "https://example.com/two", "title": "Two", "snippet": "", "description": "Fallback"},
                {"url": "javascript:alert(1)", "title": "Bad", "snippet": "Skipped"},
                {"url": "not a url", "title": "Malformed", "snippet": "Skipped"},
            ]})))
            .expect(1)
            .mount(&server)
            .await;

        let backend = KeenableSearchBackend::new(&server.uri(), Some("test-key".into())).unwrap();
        let output = backend.search("rust", 100, None).await.unwrap();
        let output: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(output["provider"], "keenable");
        assert_eq!(output["results"].as_array().unwrap().len(), 2);
        assert_eq!(output["results"][0]["title"], "One");
        assert_eq!(output["results"][0]["url"], "https://example.com/one");
        assert_eq!(output["results"][0]["description"], "Excerpt");
        assert_eq!(output["results"][1]["text"], "Fallback");
        assert_eq!(output["results"][1]["original_position"], 2);
        assert_eq!(output["source_quality_summary"]["secondary"], 2);
    }

    #[tokio::test]
    async fn keyless_search_uses_public_endpoint_and_app_title() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search/public"))
            .and(header("X-Keenable-Title", "reformed-agent"))
            .and(body_json(json!({"query": "rust", "max_results": 1})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": null})))
            .expect(1)
            .mount(&server)
            .await;

        let backend = KeenableSearchBackend::new(&server.uri(), None).unwrap();
        let output = backend.search("rust", 0, None).await.unwrap();
        let output: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(output["results"], json!([]));
        let requests = server.received_requests().await.unwrap();
        assert!(!requests[0].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn keyed_error_does_not_repeat_the_query_on_the_public_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .respond_with(ResponseTemplate::new(401).set_body_string("private query"))
            .expect(1)
            .mount(&server)
            .await;

        let backend = KeenableSearchBackend::new(&server.uri(), Some("test-key".into())).unwrap();
        let error = backend
            .search("private query", 1, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("401"));
        assert!(!error.contains("private query"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn redirects_are_rejected_without_contacting_destination() {
        let origin = MockServer::start().await;
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/search"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/stolen", target.uri())),
            )
            .expect(1)
            .mount(&origin)
            .await;

        let backend = KeenableSearchBackend::new(&origin.uri(), Some("secret-key".into())).unwrap();
        let err = backend
            .search("query", 2, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("302"));
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn oversized_response_is_rejected() {
        let server = MockServer::start().await;
        let payload = format!(
            r#"{{"results":[{{"url":"https://example.com","title":"{}"}}]}}"#,
            "a".repeat(256)
        );
        Mock::given(method("POST"))
            .and(path("/v1/search/public"))
            .respond_with(ResponseTemplate::new(200).set_body_string(payload))
            .mount(&server)
            .await;

        let backend = KeenableSearchBackend::with_limit(&server.uri(), None, 64).unwrap();
        let err = backend
            .search("query", 2, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeded 64-byte limit"));
    }

    #[tokio::test]
    async fn missing_results_field_and_invalid_json_are_rejected() {
        let server = MockServer::start().await;
        let backend = KeenableSearchBackend::new(&server.uri(), None).unwrap();
        for body in [
            r#"{"ok": true}"#,
            r#"[null]"#,
            r#"{"results": 42}"#,
            r#"{"results": ["not-an-object"]}"#,
            r#"{not-json"#,
        ] {
            server.reset().await;
            Mock::given(method("POST"))
                .and(path("/v1/search/public"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let err = backend
                .search("query", 2, None)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("Failed to decode Keenable search response"),
                "body={body} err={err}"
            );
        }
    }

    #[tokio::test]
    async fn excessive_rows_and_long_fields_are_bounded() {
        let server = MockServer::start().await;
        let long_title = "t".repeat(MAX_TITLE_CHARS + 50);
        let long_desc = "d".repeat(MAX_DESCRIPTION_CHARS + 50);
        // Supply > MAX_RAW_RESULTS (45) rows where rows 0..40 are invalid URLs and
        // rows 40..45 are valid; proving .take(MAX_RAW_RESULTS) stops before row 40.
        let mut raw_cap_rows: Vec<Value> = (0..MAX_RAW_RESULTS)
            .map(|i| json!({"url": format!("ftp://bad.example/{i}"), "title": "Skip"}))
            .collect();
        raw_cap_rows.push(json!({"url": "https://example.com/after-cap", "title": "AfterCap"}));
        Mock::given(method("POST"))
            .and(path("/v1/search/public"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"results": raw_cap_rows})),
            )
            .mount(&server)
            .await;
        let backend = KeenableSearchBackend::new(&server.uri(), None).unwrap();
        let cap_out: Value =
            serde_json::from_str(&backend.search("query", 20, None).await.unwrap()).unwrap();
        assert_eq!(cap_out["results"], json!([]));

        server.reset().await;
        let rows: Vec<Value> = (0..5)
            .map(|i| {
                json!({
                    "url": format!("https://example.com/{i}"),
                    "title": long_title,
                    "snippet": long_desc,
                })
            })
            .collect();
        Mock::given(method("POST"))
            .and(path("/v1/search/public"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": rows})))
            .mount(&server)
            .await;

        let output: Value =
            serde_json::from_str(&backend.search("query", 2, None).await.unwrap()).unwrap();
        let results = output["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["title"].as_str().unwrap().len(), MAX_TITLE_CHARS);
        assert_eq!(
            results[0]["description"].as_str().unwrap().len(),
            MAX_DESCRIPTION_CHARS
        );
        assert!(!is_allowed_result_url(&format!(
            "https://example.com/{}",
            "x".repeat(MAX_URL_BYTES)
        )));

        // Exercise client_setup_error, from_env, build_search_backend("keenable"), transport error and truncated chunk read.
        assert!(client_setup_error("tls")
            .to_string()
            .contains("Keenable client setup failed"));
        let _ = KeenableSearchBackend::from_env().unwrap();
        let _ = crate::test_env::with_env(
            &[(
                "HERMES_WEB_SEARCH_BACKEND",
                Some(std::path::Path::new("keenable")),
            )],
            crate::search_backend_from_env_or_fallback,
        );
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        let dead =
            KeenableSearchBackend::new(&format!("http://127.0.0.1:{closed_port}"), None).unwrap();
        assert!(dead.search("query", 1, None).await.is_err());

        let trunc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trunc_port = trunc.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = trunc.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
                .await;
        });
        let trunc_backend =
            KeenableSearchBackend::new(&format!("http://127.0.0.1:{trunc_port}"), None).unwrap();
        let trunc_err = trunc_backend.search("query", 1, None).await.unwrap_err();
        assert!(trunc_err.to_string().contains("Failed to read Keenable"));
        let _ = srv.await;
    }
}
