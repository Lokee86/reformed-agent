//! `x_search`: read-only search of public X posts through the `x_search` tool
//! of xAI's Responses API (upstream `plugins/web/xai/x_search.py`).
//!
//! Filters are checked before any request, because xAI accepts malformed
//! dates silently and bills the call. Everything the service returns is
//! untrusted: control characters are removed and the answer is capped.

use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use reqwest::{redirect, Client};
use serde_json::{json, Value};

use crate::backends::video_gen::{XaiVideoCredentials, NO_XAI_CREDENTIALS};
use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};

#[path = "x_search_filters.rs"]
mod filters;
use filters::x_search_tool_def;

const DEFAULT_X_SEARCH_MODEL: &str = "grok-4.5";
const DEFAULT_X_SEARCH_TIMEOUT_SECS: u64 = 180;
const MIN_X_SEARCH_TIMEOUT_SECS: u64 = 30;
const DEFAULT_X_SEARCH_RETRIES: u32 = 2;
/// Upstream sets no ceiling on `x_search.retries`; each retry is a billed call.
const MAX_X_SEARCH_RETRIES: u32 = 5;
const X_SEARCH_REASONING_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
const MAX_HANDLES: usize = 10;
const MAX_ANSWER_CHARS: usize = 20_000;
const MAX_FIELD_CHARS: usize = 2_048;
const MAX_ERROR_CHARS: usize = 500;
/// Response bodies past this are refused, not parsed.
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Per channel (`citations`, `inline_citations`).
const MAX_CITATIONS: usize = 50;
const TRUNCATED_MARKER: &str = " [truncated]";

/// The `x_search` section of config.yaml.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XSearchSettings {
    model: String,
    /// Lower-cased as configured; checked on each call, as upstream does.
    reasoning_effort: Option<String>,
    timeout: Duration,
    retries: u32,
    /// The wait before retry `n` is `backoff * n`, at most 5 seconds.
    backoff: Duration,
}

impl XSearchSettings {
    fn from_config_root(root: Option<&serde_yaml::Value>) -> Self {
        let section = root
            .and_then(|root| root.get("x_search"))
            .filter(|section| section.is_mapping());
        let field = |key: &str| section.and_then(|section| section.get(key));
        let model = field("model")
            .and_then(serde_yaml::Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .unwrap_or(DEFAULT_X_SEARCH_MODEL);
        let reasoning_effort = field("reasoning_effort")
            .filter(|value| !value.is_null())
            .map(|value| match value.as_str() {
                Some(text) => text.trim().to_lowercase(),
                None => serde_yaml::to_string(value)
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase(),
            })
            .filter(|effort| !effort.is_empty());
        let timeout = yaml_whole_number(field("timeout_seconds"))
            .map_or(DEFAULT_X_SEARCH_TIMEOUT_SECS, |secs| {
                secs.max(MIN_X_SEARCH_TIMEOUT_SECS as i64) as u64
            });
        let retries = yaml_whole_number(field("retries")).map_or(DEFAULT_X_SEARCH_RETRIES, |n| {
            n.clamp(0, i64::from(MAX_X_SEARCH_RETRIES)) as u32
        });
        Self {
            model: model.to_string(),
            reasoning_effort,
            timeout: Duration::from_secs(timeout),
            retries,
            backoff: Duration::from_millis(1_500),
        }
    }
}

/// Python's `int(value)` for a YAML number or numeric string.
fn yaml_whole_number(value: Option<&serde_yaml::Value>) -> Option<i64> {
    match value? {
        serde_yaml::Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        serde_yaml::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// The `x_search` tool over the xAI Responses API.
pub struct XSearchHandler {
    client: Client,
    /// The credentials, or why there are none (reported on each call).
    credentials: Result<XaiVideoCredentials, String>,
    settings: XSearchSettings,
}

impl XSearchHandler {
    /// Credentials come from the shared xAI lookup (API key first, then the
    /// signed-in auth store); settings from config.yaml.
    pub fn from_env() -> Self {
        Self::new(
            crate::backends::video_gen::resolve_xai_video_credentials(),
            XSearchSettings::from_config_root(
                crate::backends::image_gen::load_config_yaml_root().as_ref(),
            ),
        )
    }

    fn new(credentials: Result<XaiVideoCredentials, String>, settings: XSearchSettings) -> Self {
        // No redirects: the query and key go to the configured base URL only.
        // Like `Client::new`, this panics only if the TLS backend cannot start.
        let client = Client::builder()
            .redirect(redirect::Policy::none())
            .build()
            .expect("the HTTP client builds");
        Self {
            client,
            credentials,
            settings,
        }
    }

    /// True once a key is found, even with a refused base URL, so the call can
    /// say what to fix.
    pub fn is_configured(&self) -> bool {
        self.credentials.as_ref().err().map(String::as_str) != Some(NO_XAI_CREDENTIALS)
    }

    async fn post_with_retries(
        &self,
        credentials: &XaiVideoCredentials,
        payload: &Value,
    ) -> Result<String, ToolError> {
        let url = format!("{}/responses", credentials.base_url);
        let mut attempt = 0;
        loop {
            let sent = self
                .client
                .post(&url)
                .bearer_auth(&credentials.api_key)
                .header("User-Agent", "hermes-agent/x_search")
                .timeout(self.settings.timeout)
                .json(payload)
                .send()
                .await;
            let retryable = match &sent {
                Ok(response) => response.status().is_server_error(),
                Err(err) => err.is_timeout() || err.is_connect(),
            };
            if retryable && attempt < self.settings.retries {
                attempt += 1;
                // Status or error kind only: response bodies and headers stay out of logs.
                let cause = match &sent {
                    Ok(response) => response.status().to_string(),
                    Err(_) => "timeout or connection error".to_string(),
                };
                let attempts = self.settings.retries + 1;
                tracing::warn!("x_search attempt {attempt}/{attempts} failed ({cause}); retrying");
                let wait = (self.settings.backoff * attempt).min(Duration::from_secs(5));
                tokio::time::sleep(wait).await;
                continue;
            }
            let redact = |text: String| scrub(&text, &credentials.api_key);
            let mut response = sent.map_err(|err| {
                ToolError::ExecutionFailed(if err.is_timeout() {
                    format!(
                        "xAI x_search timed out after {} seconds",
                        self.settings.timeout.as_secs()
                    )
                } else {
                    redact(format!("xAI x_search request failed: {err}"))
                })
            })?;
            let status = response.status();
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|err| {
                ToolError::ExecutionFailed(redact(format!(
                    "Failed to read the xAI x_search response: {err}"
                )))
            })? {
                if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return Err(ToolError::ExecutionFailed(format!(
                        "xAI x_search response ({status}) is over {MAX_RESPONSE_BYTES} bytes"
                    )));
                }
                body.extend_from_slice(&chunk);
            }
            let text = String::from_utf8_lossy(&body).into_owned();
            if !status.is_success() {
                let message = capped(
                    redact(http_error_message(&text, &credentials.api_key)),
                    MAX_ERROR_CHARS,
                );
                return Err(ToolError::ExecutionFailed(format!(
                    "xAI x_search failed ({status}): {message}"
                )));
            }
            return Ok(text);
        }
    }
}

/// Upstream's `_http_error_message`: `code: error` from a JSON body, else the
/// text. A JSON body is scrubbed before any part of it is written back out.
fn http_error_message(text: &str, api_key: &str) -> String {
    let Ok(Value::Object(body)) =
        serde_json::from_str::<Value>(text).map(|body| clean_value(&body, api_key))
    else {
        return if text.trim().is_empty() {
            "empty response body".to_string()
        } else {
            text.trim().to_string()
        };
    };
    let field = |key: &str| match body.get(key) {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let (code, error) = (field("code"), field("error"));
    let message = if error.is_empty() {
        Value::Object(body.clone()).to_string()
    } else {
        error
    };
    if !code.is_empty() && !message.contains(&code) {
        format!("{code}: {message}")
    } else {
        message
    }
}

/// Untrusted text with control characters other than newline and tab removed.
fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// Cleaned, then the key replaced: in this order a control character inside
/// an echoed key cannot reassemble it after the replace.
fn scrub(text: &str, key: &str) -> String {
    clean(text).replace(key, "[redacted]")
}

fn capped(text: String, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}{TRUNCATED_MARKER}", &text[..end]),
        None => text,
    }
}

/// Every string inside an untrusted value, scrubbed and capped.
fn clean_value(value: &Value, api_key: &str) -> Value {
    match value {
        Value::String(text) => Value::String(capped(scrub(text, api_key), MAX_FIELD_CHARS)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| clean_value(item, api_key))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (scrub(key, api_key), clean_value(value, api_key)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParams(message.into())
}

fn message_contents(data: &Value) -> impl Iterator<Item = &Value> {
    data.get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
}

fn response_text(data: &Value) -> String {
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let output_text = text(data.get("output_text"));
    if !output_text.is_empty() {
        return output_text;
    }
    message_contents(data)
        .filter(|content| {
            matches!(
                content.get("type").and_then(Value::as_str),
                Some("output_text" | "text")
            )
        })
        .map(|content| text(content.get("text")))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn inline_citations(data: &Value, api_key: &str) -> Vec<Value> {
    message_contents(data)
        .filter_map(|content| content.get("annotations").and_then(Value::as_array))
        .flatten()
        .filter(|annotation| annotation.get("type").and_then(Value::as_str) == Some("url_citation"))
        .take(MAX_CITATIONS)
        .map(|annotation| {
            let field = |key: &str| annotation.get(key).cloned().unwrap_or(Value::Null);
            clean_value(
                &json!({
                    "url": annotation.get("url").cloned().unwrap_or(json!("")),
                    "title": annotation.get("title").cloned().unwrap_or(json!("")),
                    "start_index": field("start_index"),
                    "end_index": field("end_index"),
                }),
                api_key,
            )
        })
        .collect()
}

#[async_trait]
impl ToolHandler for XSearchHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .ok_or_else(|| invalid("query is required for x_search"))?;
        let credentials = self
            .credentials
            .as_ref()
            .map_err(|reason| ToolError::ExecutionFailed(reason.clone()))?;
        let (tool, active_filters) = x_search_tool_def(&params)?;
        if let Some(effort) = &self.settings.reasoning_effort {
            if !X_SEARCH_REASONING_EFFORTS.contains(&effort.as_str()) {
                return Err(invalid(format!(
                    "x_search.reasoning_effort must be one of: {} (got {:?})",
                    X_SEARCH_REASONING_EFFORTS.join(", "),
                    clean(effort)
                )));
            }
        }

        let mut payload = json!({
            "model": self.settings.model,
            "input": [{"role": "user", "content": query}],
            "tools": [tool],
            "store": false,
        });
        if let Some(effort) = &self.settings.reasoning_effort {
            payload["reasoning"] = json!({"effort": effort});
        }
        let text = self.post_with_retries(credentials, &payload).await?;
        let data: Value = serde_json::from_str(&text).map_err(|err| {
            ToolError::ExecutionFailed(format!("xAI x_search returned invalid JSON: {err}"))
        })?;
        let key = credentials.api_key.as_str();
        let citations: Vec<Value> = data
            .get("citations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(MAX_CITATIONS)
            .map(|citation| clean_value(citation, key))
            .collect();
        let inline = inline_citations(&data, key);
        // xAI answers 200 from model knowledge when no post matches the
        // filters; with no citation in either channel, say so.
        let degraded = !active_filters.is_empty() && citations.is_empty() && inline.is_empty();
        Ok(json!({
            "success": true,
            "provider": "xai",
            // The auth-store source is a file path; keep it out of the result.
            "credential_source": if credentials.source == "env" { "env" } else { "auth-store" },
            "tool": "x_search",
            "model": self.settings.model,
            "query": query,
            "answer": capped(scrub(&response_text(&data), key), MAX_ANSWER_CHARS),
            "citations": citations,
            "inline_citations": inline,
            "degraded": degraded,
            "degraded_reason": degraded.then(|| format!(
                "no citations returned despite filters: {}",
                active_filters.join(", ")
            )),
        })
        .to_string())
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "query".into(),
            json!({"type": "string", "description": "What to look up on X."}),
        );
        for (key, description) in [
            (
                "allowed_x_handles",
                "Optional list of X handles to include exclusively (max 10).",
            ),
            (
                "excluded_x_handles",
                "Optional list of X handles to exclude (max 10).",
            ),
        ] {
            props.insert(
                key.into(),
                json!({"type": "array", "items": {"type": "string"}, "description": description}),
            );
        }
        for (key, description) in [
            ("from_date", "Optional start date in YYYY-MM-DD format."),
            ("to_date", "Optional end date in YYYY-MM-DD format."),
        ] {
            props.insert(
                key.into(),
                json!({"type": "string", "description": description}),
            );
        }
        for (key, description) in [
            (
                "enable_image_understanding",
                "Whether xAI should analyze images attached to matching X posts.",
            ),
            (
                "enable_video_understanding",
                "Whether xAI should analyze videos attached to matching X posts.",
            ),
        ] {
            props.insert(
                key.into(),
                json!({"type": "boolean", "description": description, "default": false}),
            );
        }
        tool_schema(
            "x_search",
            "Search X (Twitter) posts, profiles and threads via xAI's built-in X Search. \
             Read-only discovery only: use this for current discussion, reactions, or claims \
             on public X rather than general web pages. Do not use it to post, reply, like, DM, \
             upload media, delete, or inspect the user's authenticated X account; those require \
             a separate authenticated X API surface outside this tool. Available when xAI \
             credentials are configured (SuperGrok OAuth or XAI_API_KEY).",
            JsonSchema::object(props, vec!["query".into()]),
        )
    }
}

#[cfg(test)]
#[path = "x_search_tests.rs"]
mod tests;
