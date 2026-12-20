use super::{Duration, HashSet, McpClient, McpError};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

impl McpClient {
    /// One deadline covers every page. Return only complete inventories so
    /// a failed refresh cannot replace a working cache with a partial list.
    pub(super) async fn list_pages<T: DeserializeOwned>(
        &mut self,
        method: &str,
        field: &str,
        timeout: Duration,
    ) -> Result<Vec<T>, McpError> {
        const MAX_PAGES: usize = 256;
        let started = tokio::time::Instant::now();
        let timed_out = || {
            McpError::ConnectionError(format!(
                "MCP {method} timed out after {:.1}s",
                timeout.as_secs_f64()
            ))
        };
        let mut params = json!({});
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for _ in 0..MAX_PAGES {
            let remaining = timeout
                .checked_sub(started.elapsed())
                .ok_or_else(timed_out)?;
            let mut page = if self.uses_modern_protocol() {
                // Keep the transport's cancellation and partial-write handling.
                self.send_modern_request(method, params, remaining).await?
            } else {
                tokio::time::timeout(remaining, self.send_legacy_request(method, params))
                    .await
                    .map_err(|_| timed_out())??
            };
            let values = page.get_mut(field).ok_or_else(|| {
                McpError::Serialization(format!("MCP {method} response missing {field}"))
            })?;
            items.extend(
                serde_json::from_value::<Vec<T>>(values.take())
                    .map_err(|e| McpError::Serialization(e.to_string()))?,
            );
            match page.get("nextCursor") {
                None | Some(Value::Null) => return Ok(items),
                Some(Value::String(cursor)) if seen.insert(cursor.clone()) => {
                    params = json!({ "cursor": cursor });
                }
                _ => {
                    return Err(McpError::Serialization(format!(
                        "MCP {method} returned an invalid or repeated cursor"
                    )))
                }
            }
        }
        Err(McpError::Serialization(format!(
            "MCP {method} exceeded {MAX_PAGES} pages"
        )))
    }
}
