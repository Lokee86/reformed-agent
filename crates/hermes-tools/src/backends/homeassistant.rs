//! Real Home Assistant backend: REST API calls.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, Response};
use serde_json::{json, Value};

use super::delegation::{
    build_backend_http_client, read_bounded_error_body, read_bounded_response_bytes,
    validate_backend_http_url,
};
use crate::tools::homeassistant::HomeAssistantBackend;
use hermes_core::ToolError;

const BLOCKED_SERVICE_DOMAINS: &[&str] = &["shell_command", "python_script", "hassio"];
const HA_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HA_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HA_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const HA_MAX_ERROR_BODY_BYTES: usize = 4 * 1024;

/// Home Assistant backend using the REST API.
pub struct HaRestBackend {
    transport: Result<(Client, String), String>,
    token: String,
    max_response_bytes: usize,
    max_error_bytes: usize,
}

impl HaRestBackend {
    pub fn new(base_url: String, token: String) -> Self {
        Self::with_limits(
            base_url,
            token,
            HA_CONNECT_TIMEOUT,
            HA_REQUEST_TIMEOUT,
            HA_MAX_RESPONSE_BYTES,
            HA_MAX_ERROR_BODY_BYTES,
        )
    }

    fn with_limits(
        base_url: String,
        token: String,
        connect_timeout: Duration,
        request_timeout: Duration,
        max_response_bytes: usize,
        max_error_bytes: usize,
    ) -> Self {
        let transport = validate_backend_http_url(&base_url, "Home Assistant base", false)
            .and_then(|(url, is_loopback)| {
                let normalized = url.as_str().trim_end_matches('/').to_string();
                build_backend_http_client(
                    is_loopback,
                    connect_timeout,
                    request_timeout,
                    "Home Assistant",
                )
                .map(|client| (client, normalized))
            });
        Self {
            transport,
            token,
            max_response_bytes,
            max_error_bytes,
        }
    }

    pub fn from_env() -> Result<Self, ToolError> {
        let base_url = std::env::var("HASS_URL").map_err(|_| {
            ToolError::ExecutionFailed("HASS_URL environment variable not set".into())
        })?;
        let token = std::env::var("HASS_TOKEN").map_err(|_| {
            ToolError::ExecutionFailed("HASS_TOKEN environment variable not set".into())
        })?;
        let backend = Self::new(base_url, token);
        if let Err(err) = &backend.transport {
            return Err(ToolError::ExecutionFailed(err.clone()));
        }
        Ok(backend)
    }

    fn require_transport(&self) -> Result<(&Client, &str), ToolError> {
        self.transport
            .as_ref()
            .map(|(client, base_url)| (client, base_url.as_str()))
            .map_err(|e| ToolError::ExecutionFailed(e.clone()))
    }

    async fn parse_response(&self, resp: Response) -> Result<Value, ToolError> {
        let status = resp.status();
        if status.is_redirection() {
            return Err(ToolError::ExecutionFailed(format!(
                "HA API redirect blocked ({status})"
            )));
        }
        if !status.is_success() {
            let text = read_bounded_error_body(resp, self.max_error_bytes).await;
            return Err(ToolError::ExecutionFailed(format!(
                "HA API error ({status}): {text}"
            )));
        }
        let body = read_bounded_response_bytes(
            resp,
            self.max_response_bytes,
            "Failed to read HA response",
        )
        .await?;
        serde_json::from_slice(&body)
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse HA response: {e}")))
    }

    async fn get(&self, path: &str) -> Result<Value, ToolError> {
        let (client, base_url) = self.require_transport()?;
        let resp = client
            .get(format!("{base_url}{path}"))
            .header("Authorization", format!("Bearer {}", self.token))
            .send()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("HA API request failed: {e}")))?;
        self.parse_response(resp).await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, ToolError> {
        let (client, base_url) = self.require_transport()?;
        let resp = client
            .post(format!("{base_url}{path}"))
            .header("Authorization", format!("Bearer {}", self.token))
            .json(body)
            .send()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("HA API request failed: {e}")))?;
        self.parse_response(resp).await
    }
}

fn is_valid_ha_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn parse_entity_id(entity_id: &str) -> Result<(&str, &str), ToolError> {
    let trimmed = entity_id.trim();
    let (domain, object_id) = trimmed.split_once('.').ok_or_else(|| {
        ToolError::InvalidParams(format!(
            "Invalid entity_id '{}': expected format 'domain.object_id'",
            entity_id
        ))
    })?;
    if !is_valid_ha_component(domain) || !is_valid_ha_component(object_id) {
        return Err(ToolError::InvalidParams(format!(
            "Invalid entity_id '{}': only lowercase letters, digits, and '_' are allowed",
            entity_id
        )));
    }
    Ok((domain, object_id))
}

fn parse_service(domain_hint: &str, service: &str) -> Result<(String, String), ToolError> {
    let trimmed = service.trim();
    let (domain, action) = if let Some((d, s)) = trimmed.split_once('.') {
        (d, s)
    } else {
        (domain_hint, trimmed)
    };
    if !is_valid_ha_component(domain) || !is_valid_ha_component(action) {
        return Err(ToolError::InvalidParams(format!(
            "Invalid service '{}': use 'domain.service' with lowercase alnum/underscore",
            service
        )));
    }
    Ok((domain.to_string(), action.to_string()))
}

fn validate_service_domain(domain: &str) -> Result<(), ToolError> {
    if BLOCKED_SERVICE_DOMAINS.contains(&domain) {
        return Err(ToolError::InvalidParams(format!(
            "Service domain '{}' is blocked for safety",
            domain
        )));
    }
    Ok(())
}

#[async_trait]
impl HomeAssistantBackend for HaRestBackend {
    async fn list_entities(&self, domain: Option<&str>) -> Result<String, ToolError> {
        if let Some(d) = domain {
            if !is_valid_ha_component(d) {
                return Err(ToolError::InvalidParams(format!(
                    "Invalid domain '{}': use lowercase alnum/underscore",
                    d
                )));
            }
        }
        let states: Value = self.get("/api/states").await?;
        let empty = vec![];
        let entities = states.as_array().unwrap_or(&empty);

        let filtered: Vec<Value> = entities
            .iter()
            .filter(|e| {
                if let Some(d) = domain {
                    e.get("entity_id")
                        .and_then(|id| id.as_str())
                        .map(|id| id.starts_with(&format!("{}.", d)))
                        .unwrap_or(false)
                } else {
                    true
                }
            })
            .map(|e| {
                json!({
                    "entity_id": e.get("entity_id").and_then(|v| v.as_str()).unwrap_or(""),
                    "state": e.get("state").and_then(|v| v.as_str()).unwrap_or(""),
                    "friendly_name": e.get("attributes")
                        .and_then(|a| a.get("friendly_name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or(""),
                })
            })
            .collect();

        Ok(json!({"entities": filtered, "total": filtered.len()}).to_string())
    }

    async fn get_state(&self, entity_id: &str) -> Result<String, ToolError> {
        let (domain, object_id) = parse_entity_id(entity_id)?;
        let state: Value = self
            .get(&format!("/api/states/{domain}.{object_id}"))
            .await?;
        Ok(format!("{state:#}"))
    }

    async fn list_services(&self, domain: Option<&str>) -> Result<String, ToolError> {
        if let Some(d) = domain {
            if !is_valid_ha_component(d) {
                return Err(ToolError::InvalidParams(format!(
                    "Invalid domain '{}': use lowercase alnum/underscore",
                    d
                )));
            }
            validate_service_domain(d)?;
        }
        let services: Value = self.get("/api/services").await?;
        let empty = vec![];
        let all = services.as_array().unwrap_or(&empty);

        let filtered: Vec<&Value> = match domain {
            Some(d) => all
                .iter()
                .filter(|s| s.get("domain").and_then(|v| v.as_str()) == Some(d))
                .collect(),
            None => all.iter().collect(),
        };

        Ok(json!({"services": filtered, "total": filtered.len()}).to_string())
    }

    async fn call_service(
        &self,
        service: &str,
        entity_id: &str,
        data: Option<&Value>,
    ) -> Result<String, ToolError> {
        let (entity_domain, entity_object_id) = parse_entity_id(entity_id)?;
        // Parse service as "domain.service" or just "service" with domain from entity_id.
        let (domain, svc) = parse_service(entity_domain, service)?;
        validate_service_domain(&domain)?;

        let mut body = data.cloned().unwrap_or(json!({}));
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "entity_id".to_string(),
                json!(format!("{entity_domain}.{entity_object_id}")),
            );
        }

        let result = self
            .post(&format!("/api/services/{}/{}", domain, svc), &body)
            .await?;
        Ok(json!({"status": "ok", "result": result}).to_string())
    }
}

#[cfg(test)]
#[path = "homeassistant_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "homeassistant_mutants_tests.rs"]
mod mutants_tests;
