// ---------------------------------------------------------------------------
// AnthropicProvider
// ---------------------------------------------------------------------------

/// Usage from an Anthropic `usage` object. Its `input_tokens` leaves out the
/// prompt tokens read from or written to the cache, so the prompt is the sum
/// of the 3 counts.
fn anthropic_usage(u: &Value) -> UsageStats {
    let count = |key: &str| u.get(key).and_then(Value::as_u64).unwrap_or(0);
    let cache_read_tokens = count("cache_read_input_tokens");
    let cache_write_tokens = count("cache_creation_input_tokens");
    let prompt_tokens = count("input_tokens") + cache_read_tokens + cache_write_tokens;
    let completion_tokens = count("output_tokens");
    UsageStats {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens + completion_tokens,
        estimated_cost: None,
        cache_read_tokens,
        cache_write_tokens,
    }
}

/// The usage of a whole streamed message from its `message_delta` usage,
/// which may carry the output count alone, and the prompt's counts from
/// `message_start`. The agent keeps a stream's last usage, so this one must
/// be complete.
fn anthropic_final_usage(start: &UsageStats, delta: &Value) -> UsageStats {
    let mut usage = anthropic_usage(delta);
    if usage.prompt_tokens == 0 {
        usage.prompt_tokens = start.prompt_tokens;
        usage.cache_read_tokens = start.cache_read_tokens;
        usage.cache_write_tokens = start.cache_write_tokens;
    }
    usage.total_tokens = usage.prompt_tokens + usage.completion_tokens;
    usage
}

/// Anthropic's only cache breakpoint type.
fn anthropic_cache_control() -> Value {
    serde_json::json!({"type": "ephemeral"})
}

/// Keep every system instruction authoritative. Split it into wire blocks so
/// changing context after the leading instructions leaves their prefix reusable.
fn anthropic_system_param(messages: &[Message], system_text: &str, cache: bool) -> Value {
    let systems = messages.iter().filter(|m| m.role == MessageRole::System);
    if !cache && !systems.clone().any(|m| m.cache_control.is_some()) {
        return serde_json::json!(system_text);
    }
    let blocks: Vec<Value> = systems
        .map(|msg| {
            let mut block =
                serde_json::json!({"type": "text", "text": msg.content.as_deref().unwrap_or("")});
            if msg.cache_control.is_some() {
                block["cache_control"] = anthropic_cache_control();
            }
            block
        })
        .collect();
    Value::Array(blocks)
}

/// Put the marker on the last legal content block without replacing an override.
fn mark_last_cacheable_block(blocks: &mut [Value]) -> bool {
    if let Some(block) = blocks
        .iter_mut()
        .rev()
        .find(|block| {
            !matches!(
                block.get("type").and_then(Value::as_str),
                Some("thinking" | "redacted_thinking")
            )
        })
        .filter(|block| block.get("cache_control").is_none())
    {
        block["cache_control"] = anthropic_cache_control();
        return true;
    }
    false
}

/// With the 1-hour tier requested in `extra_body`, put `ttl: "1h"` on every
/// marker without a `ttl`. All markers share the tier, so no 1-hour entry
/// follows a 5-minute one. A body whose markers the caller supplied (through
/// `extra_body`) is left alone.
fn apply_anthropic_cache_ttl(body: &mut Value, extra_body: Option<&Value>) {
    let one_hour = extra_body
        .and_then(|extra| extra.get(PROMPT_CACHE_TTL_KEY))
        .and_then(Value::as_str)
        == Some("1h");
    let caller_markers = extra_body.is_some_and(|extra| {
        extra.get("cache_control").is_some()
            || extra.get("messages").is_some()
            || extra.get("system").is_some()
    });
    if !one_hour || caller_markers {
        return;
    }
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                if let Some(Value::Object(marker)) = map.get_mut("cache_control") {
                    marker
                        .entry("ttl")
                        .or_insert_with(|| Value::String("1h".to_string()));
                }
                map.values_mut().for_each(walk);
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    for key in ["system", "tools", "messages"] {
        if let Some(part) = body.get_mut(key) {
            walk(part);
        }
    }
}

fn add_anthropic_cache_breakpoints(
    body: &mut Value,
    messages: &[Message],
    extra_body: Option<&Value>,
) {
    if body.get("cache_control").is_some()
        || extra_body
            .is_some_and(|extra| extra.get("messages").is_some() || extra.get("system").is_some())
    {
        return;
    }
    let explicit = ["system", "tools"]
        .into_iter()
        .filter_map(|key| body[key].as_array())
        .flatten()
        .chain(
            body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|message| message["content"].as_array())
                .flatten(),
        )
        .filter(|block| block.get("cache_control").is_some())
        .count();
    let mut budget = 4_usize.saturating_sub(explicit);
    let leading_system = messages
        .iter()
        .take_while(|msg| msg.role == MessageRole::System)
        .count();
    if budget > 0
        && leading_system > 0
        && body["system"]
            .as_array_mut()
            .and_then(|blocks| blocks.get_mut(..leading_system))
            .is_some_and(mark_last_cacheable_block)
    {
        budget -= 1;
    }
    if let Some(wire_messages) = body["messages"].as_array_mut() {
        for message in wire_messages.iter_mut().rev().take(3) {
            if budget == 0 {
                break;
            }
            if message["content"]
                .as_array_mut()
                .is_some_and(|blocks| mark_last_cacheable_block(blocks))
            {
                budget -= 1;
            }
        }
    }
}

/// Anthropic API provider with native Messages API support.
///
/// Uses Anthropic's own message format rather than OpenAI-compatible format:
/// - System message goes in `system` parameter, not in messages array
/// - Uses `x-api-key` header instead of `Authorization: Bearer`
/// - Content blocks use array format with typed blocks
/// - Tool use returns `type: "tool_use"` content blocks
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    /// Base URL for the Anthropic API.
    pub base_url: String,
    /// API key for authentication.
    pub api_key: String,
    /// Default model identifier.
    pub model: String,
    /// HTTP client.
    client: Arc<Mutex<Client>>,
    /// Optional total request timeout applied to newly-built clients.
    request_timeout: Option<Duration>,
    /// Last time we rebuilt the client transport.
    client_refreshed_at: Arc<Mutex<Instant>>,
    transport_policy: HttpTransportPolicy,
    /// Optional custom headers to send with every request.
    pub extra_headers: Vec<(String, String)>,
    /// Anthropic API version header.
    pub api_version: String,
    /// Optional rate limit tracker.
    pub rate_limiter: Option<Arc<RateLimitTracker>>,
    /// Optional credential pool.
    pub credential_pool: Option<Arc<CredentialPool>>,
    /// The credential that replaced `api_key` after a refresh, shared by clones.
    replaced_api_key: ReplacedKey,
    /// Whether `api_key` was loaded from the OAuth token store.
    credential_from_oauth_store: bool,
}

impl AnthropicProvider {
    /// Create a new Anthropic provider with the given API key.
    pub fn new(api_key: impl Into<String>) -> Self {
        let request_timeout = None;
        Self {
            base_url: "https://api.anthropic.com".to_string(),
            api_key: api_key.into(),
            model: "claude-3-5-sonnet-20241022".to_string(),
            client: Arc::new(Mutex::new(build_same_origin_provider_http_client(
                request_timeout,
            ))),
            request_timeout,
            client_refreshed_at: Arc::new(Mutex::new(Instant::now())),
            transport_policy: HttpTransportPolicy::SameOriginRedirect,
            extra_headers: Vec::new(),
            api_version: "2023-06-01".to_string(),
            rate_limiter: None,
            credential_pool: None,
            replaced_api_key: ReplacedKey::default(),
            credential_from_oauth_store: false,
        }
    }

    /// Record whether this provider's credential came from the OAuth store.
    pub fn with_oauth_store_credential(mut self, from_oauth_store: bool) -> Self {
        self.credential_from_oauth_store = from_oauth_store;
        self
    }

    /// Set the default model.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Add a custom header to be sent with every request.
    pub fn with_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((key.into(), value.into()));
        self
    }

    /// Set a custom base URL.
    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    /// Set an optional total request timeout used by this provider and rebuilds.
    pub fn with_optional_request_timeout_seconds(mut self, seconds: Option<f64>) -> Self {
        self.request_timeout = request_timeout_duration(seconds);
        if let (Ok(new_client), Ok(mut client)) = (
            build_provider_http_client_with_policy(self.request_timeout, self.transport_policy),
            self.client.lock(),
        ) {
            *client = new_client;
        }
        self
    }

    /// Apply a transport-level isolation policy (e.g. `LocalOnly` or `NoRedirect`).
    ///
    /// `Default` stays upgraded to `SameOriginRedirect` so Anthropic credentials never
    /// cross origins on redirects.
    pub fn with_transport_policy(mut self, policy: HttpTransportPolicy) -> Result<Self, AgentError> {
        self.transport_policy = match policy {
            HttpTransportPolicy::Default => HttpTransportPolicy::SameOriginRedirect,
            other => other,
        };
        let new_client =
            build_provider_http_client_with_policy(self.request_timeout, self.transport_policy)?;
        self.client = Arc::new(Mutex::new(new_client));
        Ok(self)
    }

    /// Set a total request timeout in seconds.
    pub fn with_request_timeout_seconds(self, seconds: f64) -> Self {
        self.with_optional_request_timeout_seconds(Some(seconds))
    }

    #[cfg(test)]
    pub(crate) fn configured_request_timeout(&self) -> Option<Duration> {
        self.request_timeout
    }

    /// Attach a rate limit tracker.
    pub fn with_rate_limiter(mut self, tracker: Arc<RateLimitTracker>) -> Self {
        self.rate_limiter = Some(tracker);
        self
    }

    /// Attach a credential pool.
    pub fn with_credential_pool(mut self, pool: Arc<CredentialPool>) -> Self {
        self.credential_pool = Some(pool);
        self
    }

    fn effective_api_key(&self) -> String {
        self.replaced_api_key
            .effective(self.credential_pool.as_deref(), &self.api_key)
    }

    async fn check_rate_limit(&self) {
        if let Some(ref tracker) = self.rate_limiter {
            if let Some(wait_duration) = tracker.should_wait() {
                tracing::info!("Rate limited, waiting {:?}", wait_duration);
                tokio::time::sleep(wait_duration).await;
            }
        }
    }

    fn update_rate_limit(&self, headers: &reqwest::header::HeaderMap) {
        if let Some(ref tracker) = self.rate_limiter {
            tracker.update_from_headers(headers);
        }
    }

    fn current_client(&self) -> Client {
        self.client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn refresh_client(&self, reason: &str) {
        tracing::warn!("rebuilding anthropic HTTP client: {}", reason);
        if let (Ok(new_client), Ok(mut c)) = (
            build_provider_http_client_with_policy(self.request_timeout, self.transport_policy),
            self.client.lock(),
        ) {
            *c = new_client;
        }
        if let Ok(mut t) = self.client_refreshed_at.lock() {
            *t = Instant::now();
        }
    }

    async fn maybe_refresh_stale_client(&self, probe_url: &str) {
        const STALE_CLIENT_REFRESH_SECS: u64 = 300;
        let stale_after = Duration::from_secs(STALE_CLIENT_REFRESH_SECS);
        let should_refresh = self
            .client_refreshed_at
            .lock()
            .map(|t| t.elapsed() >= stale_after)
            .unwrap_or(false);
        if !should_refresh {
            return;
        }
        let probe_client = self.current_client();
        match probe_client
            .get(probe_url)
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            Ok(_) => {
                if let Ok(mut t) = self.client_refreshed_at.lock() {
                    *t = Instant::now();
                }
            }
            Err(e) => {
                if GenericProvider::is_connection_recoverable(&e) {
                    self.refresh_client(&format!("stale connection probe failed: {e}"));
                } else if let Ok(mut t) = self.client_refreshed_at.lock() {
                    *t = Instant::now();
                }
            }
        }
    }

    fn build_request(
        &self,
        client: &Client,
        url: &str,
        api_key: &str,
        body: &Value,
    ) -> reqwest::RequestBuilder {
        let base_url = self.base_url.as_str();
        let native_oauth = !is_third_party_endpoint(Some(base_url)) && is_oauth_token(api_key);
        let bearer_auth = native_oauth || requires_bearer_auth(Some(base_url));
        let beta_header = default_anthropic_beta_header_value(Some(base_url), native_oauth);

        let mut request = client
            .post(url)
            .header("anthropic-version", &self.api_version)
            .header("Content-Type", "application/json")
            .header("anthropic-beta", beta_header)
            .json(body);

        if bearer_auth {
            request = request.header("Authorization", format!("Bearer {api_key}"));
        } else {
            request = request.header("x-api-key", api_key);
        }
        if native_oauth {
            request = request
                .header("user-agent", "claude-cli/2.1.74 (external, cli)")
                .header("x-app", "cli");
        }
        for (key, value) in &self.extra_headers {
            request = request.header(key.as_str(), value.as_str());
        }
        request
    }

    fn messages_url(&self) -> String {
        Self::messages_url_for_base_url(&self.base_url)
    }

    fn messages_url_for_base_url(base_url: &str) -> String {
        let trimmed = base_url.trim().trim_end_matches('/');
        if let Ok(mut url) = reqwest::Url::parse(trimmed) {
            let mut path = url.path().trim_end_matches('/').to_string();
            if path.is_empty() {
                path.push_str("/v1/messages");
            } else if path.ends_with("/v1") {
                path.push_str("/messages");
            } else {
                path.push_str("/v1/messages");
            }
            url.set_path(&path);
            if is_azure_anthropic_endpoint(Some(trimmed))
                && !url
                    .query_pairs()
                    .any(|(key, _)| key.eq_ignore_ascii_case("api-version"))
            {
                url.query_pairs_mut()
                    .append_pair("api-version", "2025-04-15");
            }
            return url.to_string();
        }

        format!("{trimmed}/v1/messages")
    }

    fn strip_unsupported_anthropic_controls(body: &mut Value, model: &str) {
        let Some(obj) = body.as_object_mut() else {
            return;
        };
        if forbids_sampling_params(model) {
            obj.remove("temperature");
            obj.remove("top_p");
            obj.remove("top_k");
        }
        if obj.get("speed").and_then(Value::as_str) == Some("fast") && !supports_fast_mode(model) {
            obj.remove("speed");
        }
    }

    async fn send_with_dead_connection_recovery(
        &self,
        url: &str,
        api_key: &str,
        body: &Value,
    ) -> Result<reqwest::Response, AgentError> {
        self.maybe_refresh_stale_client(url).await;
        let client = self.current_client();
        match self.build_request(&client, url, api_key, body).send().await {
            Ok(resp) => Ok(resp),
            Err(e) => {
                if !GenericProvider::is_connection_recoverable(&e) {
                    return Err(AgentError::LlmApi(format!(
                        "HTTP request failed: {}",
                        format_reqwest_error(&e)
                    )));
                }
                self.refresh_client(&format!("recoverable transport error: {e}"));
                let retry_client = self.current_client();
                self.build_request(&retry_client, url, api_key, body)
                    .send()
                    .await
                    .map_err(|e2| {
                        AgentError::LlmApi(format!(
                            "HTTP request failed after reconnect retry: {}",
                            format_reqwest_error(&e2)
                        ))
                    })
            }
        }
    }

    fn is_kimi_coding_endpoint(base_url: Option<&str>) -> bool {
        let Some(url) = base_url else {
            return false;
        };
        let lower = url.to_lowercase();
        lower.contains("api.kimi.com")
            || lower.contains("moonshot.ai")
            || lower.contains("moonshot.cn")
    }

    /// Resolve Anthropic Messages `max_tokens` to a strictly positive value.
    ///
    /// `Some(0)` is treated as invalid and falls back to the model ceiling,
    /// preventing avoidable 400s from upstream APIs.
    fn resolve_messages_max_tokens(requested: Option<u32>, model: &str) -> u32 {
        if let Some(value) = requested.filter(|v| *v > 0) {
            return value;
        }
        get_anthropic_max_output(model).max(1)
    }

    /// Convert internal messages to Anthropic format, extracting system message.
    fn convert_messages(
        messages: &[Message],
        base_url: Option<&str>,
    ) -> (Option<String>, Vec<Value>) {
        let mut system_text: Option<String> = None;
        let mut anthropic_messages: Vec<Value> = Vec::new();
        let is_kimi_endpoint = Self::is_kimi_coding_endpoint(base_url);

        for msg in messages {
            match msg.role {
                MessageRole::System => {
                    let content = msg.content.as_deref().unwrap_or("");
                    system_text = Some(match system_text {
                        Some(existing) => format!("{existing}\n\n{content}"),
                        None => content.to_string(),
                    });
                }
                MessageRole::User => {
                    let mut content_blocks = Vec::new();
                    if let Some(ref text) = msg.content {
                        if let Some(parts) = parse_acp_multimodal_parts(text) {
                            content_blocks.extend(anthropic_blocks_from_multimodal_parts(&parts));
                        } else {
                            content_blocks.push(serde_json::json!({"type": "text", "text": text}));
                        }
                    }
                    if msg.cache_control.is_some() {
                        mark_last_cacheable_block(&mut content_blocks);
                    }
                    anthropic_messages.push(serde_json::json!({
                        "role": "user",
                        "content": content_blocks,
                    }));
                }
                MessageRole::Assistant => {
                    let mut content_blocks = Vec::new();
                    if let Some(ordered_blocks) = msg
                        .anthropic_content_blocks
                        .as_deref()
                        .map(Self::replay_anthropic_content_blocks)
                        .filter(|blocks| !blocks.is_empty())
                    {
                        let mut ordered_blocks = ordered_blocks;
                        if msg.cache_control.is_some() {
                            mark_last_cacheable_block(&mut ordered_blocks);
                        }
                        anthropic_messages.push(serde_json::json!({
                            "role": "assistant",
                            "content": ordered_blocks,
                        }));
                        continue;
                    }
                    if is_kimi_endpoint
                        && msg
                            .tool_calls
                            .as_ref()
                            .is_some_and(|calls| !calls.is_empty())
                        && msg.reasoning_content.is_some()
                    {
                        let thinking = msg.reasoning_content.as_deref().unwrap_or("");
                        // Kimi /coding expects assistant tool-call replay messages
                        // to include reasoning_content semantics; preserve it as
                        // a thinking block before any text/tool_use blocks.
                        content_blocks
                            .push(serde_json::json!({"type": "thinking", "thinking": thinking}));
                    }
                    if let Some(ref text) = msg.content {
                        if !text.is_empty() {
                            content_blocks.push(serde_json::json!({"type": "text", "text": text}));
                        }
                    }
                    // Convert tool_calls to Anthropic tool_use blocks
                    if let Some(ref tool_calls) = msg.tool_calls {
                        for tc in tool_calls {
                            let input: Value = serde_json::from_str(&tc.function.arguments)
                                .unwrap_or(serde_json::json!({}));
                            content_blocks.push(serde_json::json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": tc.function.name,
                                "input": input,
                            }));
                        }
                    }
                    if !content_blocks.is_empty() {
                        if msg.cache_control.is_some() {
                            mark_last_cacheable_block(&mut content_blocks);
                        }
                        anthropic_messages.push(serde_json::json!({
                            "role": "assistant",
                            "content": content_blocks,
                        }));
                    }
                }
                MessageRole::Tool => {
                    // Anthropic: tool results go as user messages with tool_result content blocks
                    let mut block = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": msg.tool_call_id.as_deref().unwrap_or(""),
                        "content": msg.content.as_deref().unwrap_or(""),
                    });
                    if msg.cache_control.is_some() {
                        block["cache_control"] = anthropic_cache_control();
                    }
                    let content_blocks = vec![block];
                    anthropic_messages.push(serde_json::json!({
                        "role": "user",
                        "content": content_blocks,
                    }));
                }
            }
        }

        (system_text, anthropic_messages)
    }

    fn replay_anthropic_content_blocks(blocks: &[Value]) -> Vec<Value> {
        blocks
            .iter()
            .filter(|block| block.is_object())
            .cloned()
            .collect()
    }

    /// Convert tool schemas to Anthropic tool format.
    fn convert_tools(tools: &[ToolSchema]) -> Vec<Value> {
        tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect()
    }

    /// Parse an Anthropic Messages API response into LlmResponse.
    fn parse_response(json: &Value) -> Result<LlmResponse, AgentError> {
        let mut content_text = String::new();
        let mut reasoning_content = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut anthropic_content_blocks: Option<Vec<Value>> = None;

        if let Some(content_arr) = json.get("content").and_then(|c| c.as_array()) {
            anthropic_content_blocks = Self::interleaved_anthropic_content_blocks(content_arr);
            for block in content_arr {
                let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match block_type {
                    "text" => {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            if !content_text.is_empty() {
                                content_text.push('\n');
                            }
                            content_text.push_str(text);
                        }
                    }
                    "tool_use" => {
                        let id = block
                            .get("id")
                            .and_then(|i| i.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("")
                            .to_string();
                        let input = block.get("input").cloned().unwrap_or(serde_json::json!({}));
                        let arguments =
                            serde_json::to_string(&input).unwrap_or_else(|_| "{}".to_string());
                        tool_calls.push(ToolCall {
                            id,
                            function: FunctionCall { name, arguments },
                            extra_content: None,
                        });
                    }
                    "thinking" => {
                        if let Some(thinking) = block.get("thinking").and_then(|t| t.as_str()) {
                            if !reasoning_content.is_empty() {
                                reasoning_content.push('\n');
                            }
                            reasoning_content.push_str(thinking);
                        }
                    }
                    _ => {}
                }
            }
        }

        let usage = json.get("usage").map(anthropic_usage);

        let stop_reason = json
            .get("stop_reason")
            .and_then(|s| s.as_str())
            .map(|s| match s {
                "end_turn" => "stop".to_string(),
                "tool_use" => "tool_calls".to_string(),
                other => other.to_string(),
            });

        let model = json
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown")
            .to_string();

        let message = Message {
            role: MessageRole::Assistant,
            content: Some(content_text),
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
            tool_call_id: None,
            name: None,
            reasoning_content: if reasoning_content.is_empty() {
                None
            } else {
                Some(reasoning_content)
            },
            anthropic_content_blocks,
            cache_control: None,
        };

        Ok(LlmResponse {
            message,
            usage,
            model,
            finish_reason: stop_reason,
        })
    }

    fn interleaved_anthropic_content_blocks(content_arr: &[Value]) -> Option<Vec<Value>> {
        let has_signed_thinking = content_arr.iter().any(|block| {
            matches!(
                block.get("type").and_then(Value::as_str),
                Some("thinking" | "redacted_thinking")
            ) && (block.get("signature").is_some() || block.get("data").is_some())
        });
        let has_tool_use = content_arr
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"));
        (has_signed_thinking && has_tool_use).then(|| content_arr.to_vec())
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn active_credential(&self) -> Option<String> {
        self.replaced_api_key
            .active(self.credential_pool.as_deref(), &self.api_key)
    }

    fn credential_from_oauth_store(&self) -> bool {
        self.credential_from_oauth_store && self.credential_pool.is_none()
    }

    fn replace_credential(&self, credential: &str) -> bool {
        self.replaced_api_key
            .replace(self.credential_pool.as_deref(), credential)
    }

    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        self.check_rate_limit().await;

        let effective_model = model.unwrap_or(&self.model);
        let api_key = self.effective_api_key();
        let (system_text, anthropic_messages) =
            Self::convert_messages(messages, Some(self.base_url.as_str()));
        let resolved_max_tokens = Self::resolve_messages_max_tokens(max_tokens, effective_model);

        let mut body = serde_json::json!({
            "model": effective_model,
            "messages": anthropic_messages,
            "max_tokens": resolved_max_tokens,
        });

        let cache = effective_model.starts_with("claude-")
            && !AnthropicProvider::is_kimi_coding_endpoint(Some(self.base_url.as_str()));
        if let Some(ref sys) = system_text {
            body["system"] = anthropic_system_param(messages, sys, cache);
        }
        if let Some(temp) = temperature {
            body["temperature"] = serde_json::json!(temp);
        }
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(Self::convert_tools(tools));
        }
        GenericProvider::merge_extra_body_fields(&mut body, extra_body);
        if cache {
            add_anthropic_cache_breakpoints(&mut body, messages, extra_body);
            apply_anthropic_cache_ttl(&mut body, extra_body);
        }
        Self::strip_unsupported_anthropic_controls(&mut body, effective_model);

        let url = self.messages_url();
        let resp = self
            .send_with_dead_connection_recovery(&url, &api_key, &body)
            .await?;

        self.update_rate_limit(resp.headers());
        mark_if_rate_limited(self.credential_pool.as_deref(), &api_key, resp.status(), resp.headers());

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = resp
                .text()
                .await
                .unwrap_or_else(|_| "<no body>".to_string());
            return Err(AgentError::LlmApi(format!(
                "API error {status}: {body_text}"
            )));
        }

        let resp_json: Value = resp
            .json()
            .await
            .map_err(|e| AgentError::LlmApi(format!("Failed to parse response: {e}")))?;

        Self::parse_response(&resp_json)
    }

    fn chat_completion_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        let provider = self.clone();
        let messages = messages.to_vec();
        let tools = tools.to_vec();
        let model = model.map(|s| s.to_string());
        let extra_body = extra_body.cloned();

        async_stream::stream! {
            provider.check_rate_limit().await;

            let effective_model = model.as_deref().unwrap_or(&provider.model);
            let api_key = provider.effective_api_key();
            let (system_text, anthropic_messages) = AnthropicProvider::convert_messages(
                &messages,
                Some(provider.base_url.as_str()),
            );
            let resolved_max_tokens =
                AnthropicProvider::resolve_messages_max_tokens(max_tokens, effective_model);

            let mut body = serde_json::json!({
                "model": effective_model,
                "messages": anthropic_messages,
                "max_tokens": resolved_max_tokens,
                "stream": true,
            });

            let cache = effective_model.starts_with("claude-")
                && !AnthropicProvider::is_kimi_coding_endpoint(Some(provider.base_url.as_str()));
            if let Some(ref sys) = system_text {
                body["system"] = anthropic_system_param(&messages, sys, cache);
            }
            if let Some(temp) = temperature {
                body["temperature"] = serde_json::json!(temp);
            }
            if !tools.is_empty() {
                body["tools"] = serde_json::json!(AnthropicProvider::convert_tools(&tools));
            }
            GenericProvider::merge_extra_body_fields(&mut body, extra_body.as_ref());
            if cache {
                add_anthropic_cache_breakpoints(&mut body, &messages, extra_body.as_ref());
                apply_anthropic_cache_ttl(&mut body, extra_body.as_ref());
            }
            AnthropicProvider::strip_unsupported_anthropic_controls(&mut body, effective_model);

            let url = provider.messages_url();

            let resp = match provider.send_with_dead_connection_recovery(&url, &api_key, &body).await {
                Ok(r) => r,
                Err(e) => {
                    yield Err(e);
                    return;
                }
            };

            provider.update_rate_limit(resp.headers());
            mark_if_rate_limited(provider.credential_pool.as_deref(), &api_key, resp.status(), resp.headers());

            let mut events = match SseEvents::open(resp).await {
                Ok(events) => events,
                Err(e) => {
                    yield Err(e);
                    return;
                }
            };
            // Track current tool_use block index for delta accumulation
            let mut current_tool_index: u32 = 0;
            // The prompt's counts, which `message_start` carries.
            let mut start_usage = UsageStats::default();

            while let Some(event_block) = events.next().await {
                let event_block = match event_block {
                    Ok(block) => block,
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                };
                let mut event_type = String::new();
                let mut event_data = String::new();

                for line in event_block.lines() {
                    let line = line.trim();
                    if let Some(et) = line.strip_prefix("event: ") {
                        event_type = et.trim().to_string();
                    } else if let Some(d) = line.strip_prefix("data: ") {
                        event_data = d.trim().to_string();
                    }
                }

                if event_data.is_empty() {
                    continue;
                }

                let json: Value = match serde_json::from_str(&event_data) {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                match event_type.as_str() {
                    "content_block_start" => {
                        let block = json.get("content_block").unwrap_or(&json);
                        let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if block_type == "tool_use" {
                            let id = block.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                            let name = block.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                            let idx = json.get("index").and_then(|i| i.as_u64()).unwrap_or(current_tool_index as u64) as u32;
                            current_tool_index = idx;
                            yield Ok(StreamChunk {
                                delta: Some(StreamDelta {
                                    content: None,
                                    tool_calls: Some(vec![ToolCallDelta {
                                        index: idx,
                                        id: Some(id),
                                        function: Some(FunctionCallDelta {
                                            name: Some(name),
                                            arguments: None,
                                        }),
                                    }]),
                                    extra: None,
                                }),
                                finish_reason: None,
                                usage: None,
                            });
                        }
                    }
                    "content_block_delta" => {
                        let delta = json.get("delta").unwrap_or(&json);
                        let delta_type = delta.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        match delta_type {
                            "text_delta" => {
                                let text = delta.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
                                yield Ok(StreamChunk {
                                    delta: Some(StreamDelta {
                                        content: Some(text),
                                        tool_calls: None,
                                        extra: None,
                                    }),
                                    finish_reason: None,
                                    usage: None,
                                });
                            }
                            "input_json_delta" => {
                                let partial = delta.get("partial_json").and_then(|p| p.as_str()).unwrap_or("").to_string();
                                yield Ok(StreamChunk {
                                    delta: Some(StreamDelta {
                                        content: None,
                                        tool_calls: Some(vec![ToolCallDelta {
                                            index: current_tool_index,
                                            id: None,
                                            function: Some(FunctionCallDelta {
                                                name: None,
                                                arguments: Some(partial),
                                            }),
                                        }]),
                                        extra: None,
                                    }),
                                    finish_reason: None,
                                    usage: None,
                                });
                            }
                            "thinking_delta" => {
                                if let Some(thinking) =
                                    delta.get("thinking").and_then(|t| t.as_str())
                                {
                                    yield Ok(StreamChunk {
                                        delta: Some(StreamDelta {
                                            content: None,
                                            tool_calls: None,
                                            extra: Some(
                                                serde_json::json!({"thinking": thinking}),
                                            ),
                                        }),
                                        finish_reason: None,
                                        usage: None,
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                    "message_delta" => {
                        let stop_reason = json
                            .get("delta")
                            .and_then(|d| d.get("stop_reason"))
                            .and_then(|s| s.as_str())
                            .map(|s| match s {
                                "end_turn" => "stop".to_string(),
                                "tool_use" => "tool_calls".to_string(),
                                other => other.to_string(),
                            });
                        let usage = json
                            .get("usage")
                            .map(|u| anthropic_final_usage(&start_usage, u));
                        yield Ok(StreamChunk {
                            delta: None,
                            finish_reason: stop_reason,
                            usage,
                        });
                    }
                    "message_start" => {
                        // Extract usage from the initial message
                        let usage = json
                            .get("message")
                            .and_then(|m| m.get("usage"))
                            .map(anthropic_usage);
                        if let Some(u) = usage {
                            start_usage = u.clone();
                            yield Ok(StreamChunk {
                                delta: None,
                                finish_reason: None,
                                usage: Some(u),
                            });
                        }
                    }
                    "message_stop" => {
                        return;
                    }
                    _ => {}
                }
            }
        }
        .boxed()
    }
}
