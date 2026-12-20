//! Direct Perplexity Search API backend.
use async_trait::async_trait;
use hermes_core::ToolError;
use reqwest::{redirect::Policy, Client};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use url::Url;

use super::{env_optional_nonempty, ranked_search_results, search_result, source_quality_summary};
use crate::tools::web::WebSearchBackend;

const DEFAULT_BASE_URL: &str = "https://api.perplexity.ai";
const MAX_RESULTS: usize = 20;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

pub(super) struct PerplexitySearchBackend {
    client: Client,
    api_key: Option<String>,
    base_url: String,
}

#[derive(Deserialize)]
struct SearchResponse {
    results: Option<Vec<SearchRow>>,
}

#[derive(Deserialize)]
struct SearchRow {
    title: Option<String>,
    url: Option<String>,
    snippet: Option<String>,
}

impl PerplexitySearchBackend {
    pub(super) fn from_env() -> Result<Self, ToolError> {
        let base_url = env_optional_nonempty("PERPLEXITY_BASE_URL");
        Self::new(
            base_url.as_deref().unwrap_or(DEFAULT_BASE_URL),
            env_optional_nonempty("PERPLEXITY_API_KEY"),
        )
    }

    fn new(base_url: &str, api_key: Option<String>) -> Result<Self, ToolError> {
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(client_setup_error)?;
        Ok(Self {
            client,
            api_key,
            base_url: base_url.to_owned(),
        })
    }
}

fn client_setup_error(err: impl std::fmt::Display) -> ToolError {
    ToolError::ExecutionFailed(format!("Perplexity client setup failed: {err}"))
}

fn search_endpoint(base_url: &str) -> Result<Url, ToolError> {
    let parsed = Url::parse(base_url).ok().filter(|url| {
        let loopback = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    parsed
        .and_then(|url| Url::parse(&format!("{}/search", url.as_str().trim_end_matches('/'))).ok())
        .ok_or_else(|| ToolError::ExecutionFailed(
            "PERPLEXITY_BASE_URL must be an HTTPS URL (HTTP is allowed for loopback IPs), without credentials, a query, or a fragment".into()
        ))
}

#[async_trait]
impl WebSearchBackend for PerplexitySearchBackend {
    async fn search(
        &self,
        query: &str,
        num_results: usize,
        _category: Option<&str>,
    ) -> Result<String, ToolError> {
        let key = self.api_key.as_deref().ok_or_else(|| {
            ToolError::ExecutionFailed("Perplexity search requires PERPLEXITY_API_KEY".into())
        })?;
        let limit = num_results.clamp(1, MAX_RESULTS);
        let mut response = self
            .client
            .post(search_endpoint(&self.base_url)?)
            .bearer_auth(key)
            .json(&json!({
                "query": query,
                "max_results": limit,
                "max_tokens_per_page": 512,
            }))
            .send()
            .await
            .map_err(|err| {
                ToolError::ExecutionFailed(format!("Perplexity search request failed: {err}"))
            })?;
        let status = response.status();
        if !status.is_success() {
            // The remote response body is untrusted and could echo request data.
            return Err(ToolError::ExecutionFailed(format!(
                "Perplexity search API returned HTTP {status}"
            )));
        }

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|err| {
            ToolError::ExecutionFailed(format!("Failed to read Perplexity search response: {err}"))
        })? {
            if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(ToolError::ExecutionFailed(format!(
                    "Perplexity search response exceeded {MAX_RESPONSE_BYTES}-byte limit"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        let decoded: SearchResponse = serde_json::from_slice(&body).map_err(|_| {
            ToolError::ExecutionFailed("Failed to decode Perplexity search response".into())
        })?;
        let rows = decoded
            .results
            .unwrap_or_default()
            .into_iter()
            .take(MAX_RESULTS)
            .enumerate()
            .filter_map(|(index, row)| {
                let raw_url = row.url.as_deref()?.trim();
                let url = Url::parse(raw_url).ok()?;
                if !matches!(url.scheme(), "http" | "https") || raw_url.len() > 2048 {
                    return None;
                }
                Some(search_result(
                    row.title
                        .unwrap_or_default()
                        .chars()
                        .take(300)
                        .collect::<String>(),
                    raw_url,
                    row.snippet
                        .unwrap_or_default()
                        .chars()
                        .take(2000)
                        .collect::<String>(),
                    None,
                    index + 1,
                ))
            })
            .collect();
        let results: Vec<_> = ranked_search_results(rows)
            .into_iter()
            .take(limit)
            .collect();
        Ok(json!({
            "provider": "perplexity",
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
    async fn search_sends_direct_request_and_normalizes_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(header("Authorization", "Bearer mock"))
            .and(body_json(json!({
                "query": "Rust guide",
                "max_results": 20,
                "max_tokens_per_page": 512,
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
                {"url":"https://example.com/guide","title":"Guide","snippet":"Short excerpt"},
                {"url":"https://example.com/other","title":null,"snippet":null},
                {"url":"file:///notes","title":"Ignored"},
                {"url":null,"title":"Ignored"}
            ]})))
            .expect(1)
            .mount(&server)
            .await;

        let backend = PerplexitySearchBackend::new(&server.uri(), Some("mock".into())).unwrap();
        let output: Value =
            serde_json::from_str(&backend.search("Rust guide", 99, None).await.unwrap()).unwrap();
        assert_eq!(output["provider"], "perplexity");
        let rows = output["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["url"], "https://example.com/guide");
        assert_eq!(rows[0]["title"], "Guide");
        assert_eq!(rows[0]["description"], "Short excerpt");
        assert_eq!(rows[0]["position"], 1);
        assert_eq!(rows[0]["original_position"], 1);
        assert_eq!(rows[1]["original_position"], 2);
        assert_eq!(rows[1]["title"], "");
        assert_eq!(rows[1]["description"], "");
    }

    #[tokio::test]
    async fn accepts_exact_response_and_url_limits_and_discards_longer_urls() {
        let server = MockServer::start().await;
        let prefix = "https://example.com/";
        let url = format!("{prefix}{}", "a".repeat(2048 - prefix.len()));
        let mut body = json!({"results": [
            {"url": format!("{url}b")},
            {"url": url},
        ]})
        .to_string();
        body.push_str(&" ".repeat(524_288 - body.len()));
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let backend = PerplexitySearchBackend::new(&server.uri(), Some("mock".into())).unwrap();
        let output: Value =
            serde_json::from_str(&backend.search("Rust", 2, None).await.unwrap()).unwrap();
        let rows = output["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["url"], url);
        assert_eq!(rows[0]["original_position"], 2);
    }

    #[tokio::test]
    async fn search_reports_provider_errors_without_echoing_reply_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(429).set_body_string("remote response detail"))
            .expect(1)
            .mount(&server)
            .await;

        let backend = PerplexitySearchBackend::new(&server.uri(), Some("mock".into())).unwrap();
        let error = backend
            .search("Rust", 1, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("HTTP 429"));
        assert!(!error.contains("remote response detail"));
    }

    #[tokio::test]
    async fn rejects_bad_json_and_oversized_replies() {
        let server = MockServer::start().await;
        for (base_path, body, expected_error) in [
            ("invalid", "not json".into(), "Failed to decode"),
            (
                "wrong-type",
                r#"{"results":"private response detail"}"#.into(),
                "Failed to decode",
            ),
            ("oversized", "x".repeat(524_289), "byte limit"),
        ] {
            Mock::given(method("POST"))
                .and(path(format!("/{base_path}/search")))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let backend = PerplexitySearchBackend::new(
                &format!("{}/{base_path}", server.uri()),
                Some("mock".into()),
            )
            .unwrap();
            let error = backend
                .search("Rust", 1, None)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected_error), "{error}");
            assert!(!error.contains("private response detail"));
        }
    }

    #[tokio::test]
    async fn reports_unreachable_endpoint_and_partial_http_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let backend =
            PerplexitySearchBackend::new(&format!("http://{address}"), Some("mock".into()))
                .unwrap();
        let error = backend
            .search("Rust", 1, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("search request failed"), "{error}");

        let incomplete = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = incomplete.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = incomplete.accept().await.unwrap();
            // Wait for the whole request so closing the socket cannot race the POST.
            let mut request = Vec::new();
            loop {
                let mut chunk = [0; 512];
                let received = stream.read(&mut chunk).await.unwrap();
                assert!(
                    received > 0,
                    "client closed before sending the fixture query"
                );
                request.extend_from_slice(&chunk[..received]);
                if request.ends_with(b"}") {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
                .await
                .unwrap();
        });
        let backend =
            PerplexitySearchBackend::new(&format!("http://{address}"), Some("mock".into()))
                .unwrap();
        // Send enough data to force more than one read in the fixture above.
        let query = "Rust ".repeat(150);
        let error = backend
            .search(&query, 1, None)
            .await
            .unwrap_err()
            .to_string();
        server.await.unwrap();
        assert!(error.contains("Failed to read"), "{error}");
    }

    #[tokio::test]
    async fn missing_key_is_reported_without_a_request() {
        let server = MockServer::start().await;
        let backend = PerplexitySearchBackend::new(&server.uri(), None).unwrap();
        let error = backend
            .search("Rust", 1, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("PERPLEXITY_API_KEY"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn endpoint_keeps_proxy_path_and_rejects_plaintext_remote() {
        assert_eq!(
            search_endpoint("https://provider.example/api/")
                .unwrap()
                .as_str(),
            "https://provider.example/api/search",
        );
        assert!(search_endpoint("http://provider.example").is_err());
        assert!(search_endpoint("https://provider.example/?secret=value").is_err());
        assert!(search_endpoint("https://user:p@provider.example").is_err());
        assert!(search_endpoint("https://provider.example/#fragment").is_err());
        assert!(search_endpoint("http://[::1]:8080").is_ok());
        assert!(client_setup_error("TLS setup")
            .to_string()
            .contains("TLS setup"));
    }
}
