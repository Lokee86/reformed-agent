use async_trait::async_trait;
use hermes_core::ToolError;
use reqwest::{redirect::Policy, Client};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

use super::{env_optional_nonempty, ranked_search_results, search_result, source_quality_summary};
use crate::tools::web::WebSearchBackend;

const BASE_URL: &str = "https://api.keenable.ai";
const SEARCH_LIMIT: usize = 20;

pub(super) struct KeenableSearchBackend {
    client: Client,
    base_url: String,
    api_key: Option<String>,
}

#[derive(Deserialize)]
struct SearchResponse {
    results: Option<Vec<Value>>,
}

impl KeenableSearchBackend {
    pub(super) fn from_env() -> Result<Self, ToolError> {
        Self::new(BASE_URL, env_optional_nonempty("KEENABLE_API_KEY"))
    }

    fn new(base_url: &str, api_key: Option<String>) -> Result<Self, ToolError> {
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("Keenable client setup failed: {e}"))
            })?;
        Ok(Self {
            client,
            base_url: base_url.to_owned(),
            api_key,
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
        let response: SearchResponse = response.json().await.map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to decode Keenable search response: {e}"))
        })?;
        let rows = response
            .results
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let description = row["snippet"]
                    .as_str()
                    .filter(|snippet| !snippet.is_empty())
                    .or_else(|| row["description"].as_str())
                    .unwrap_or_default();
                search_result(
                    row["title"].as_str().unwrap_or_default(),
                    row["url"].as_str().unwrap_or_default(),
                    description,
                    None,
                    index + 1,
                )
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
            ]})))
            .expect(1)
            .mount(&server)
            .await;

        let backend = KeenableSearchBackend::new(&server.uri(), Some("test-key".into())).unwrap();
        let output = backend.search("rust", 100, None).await.unwrap();
        let output: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(output["provider"], "keenable");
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
}
