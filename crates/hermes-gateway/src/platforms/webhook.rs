//! Generic webhook platform adapter.
//!
//! Receives incoming HTTP webhooks with HMAC-SHA256 signature verification
//! and routes JSON payloads to the gateway. Outbound messages are queued
//! for the next poll from the external service.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, RwLock};
use tracing::{debug, error, info, warn};

use hermes_core::errors::GatewayError;
use hermes_core::traits::{ParseMode, PlatformAdapter};

use crate::adapter::BasePlatformAdapter;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    #[serde(default = "default_webhook_host")]
    pub host: String,
    #[serde(default = "default_webhook_port")]
    pub port: u16,
    #[serde(default = "default_webhook_path")]
    pub path: String,
    pub secret: String,
    #[serde(default = "default_webhook_rate_limit")]
    pub rate_limit: u32,
    #[serde(default = "default_webhook_max_body_bytes")]
    pub max_body_bytes: usize,
    #[serde(default)]
    pub routes: BTreeMap<String, WebhookRouteConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebhookRouteConfig {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub event_types: Vec<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub deliver: Option<String>,
    #[serde(default)]
    pub deliver_only: bool,
    #[serde(default)]
    pub deliver_extra: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub idempotency_header: Option<String>,
    #[serde(default)]
    pub rate_limit: Option<u32>,
}

const INSECURE_NO_AUTH: &str = "INSECURE_NO_AUTH";
const DELIVERY_TTL: Duration = Duration::from_secs(60 * 60);
const RATE_WINDOW: Duration = Duration::from_secs(60);

fn default_webhook_host() -> String {
    "0.0.0.0".to_string()
}
fn default_webhook_port() -> u16 {
    9000
}
fn default_webhook_path() -> String {
    "/webhook".to_string()
}
fn default_webhook_rate_limit() -> u32 {
    30
}
fn default_webhook_max_body_bytes() -> usize {
    1_048_576
}

// ---------------------------------------------------------------------------
// Incoming payload
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookPayload {
    pub chat_id: String,
    pub user_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Outbound message queue
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct OutboundMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub chat_id: String,
    pub text: String,
}

#[derive(Debug, Clone)]
struct RateWindow {
    started_at: Instant,
    count: u32,
}

// ---------------------------------------------------------------------------
// WebhookAdapter
// ---------------------------------------------------------------------------

pub struct WebhookAdapter {
    base: BasePlatformAdapter,
    config: WebhookConfig,
    stop_signal: Arc<Notify>,
    shutdown_tx: RwLock<Option<tokio::sync::oneshot::Sender<()>>>,
    outbound_queue: Arc<RwLock<VecDeque<OutboundMessage>>>,
    inbound_tx: Arc<RwLock<Option<tokio::sync::mpsc::Sender<WebhookPayload>>>>,
    seen_deliveries: Arc<RwLock<HashMap<String, Instant>>>,
    rate_windows: Arc<RwLock<HashMap<String, RateWindow>>>,
}

impl WebhookAdapter {
    pub fn new(config: WebhookConfig) -> Self {
        let base = BasePlatformAdapter::new(&config.secret);
        Self {
            base,
            config,
            stop_signal: Arc::new(Notify::new()),
            shutdown_tx: RwLock::new(None),
            outbound_queue: Arc::new(RwLock::new(VecDeque::new())),
            inbound_tx: Arc::new(RwLock::new(None)),
            seen_deliveries: Arc::new(RwLock::new(HashMap::new())),
            rate_windows: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn config(&self) -> &WebhookConfig {
        &self.config
    }

    /// Checks the global secret and each route's effective secret before the server starts.
    /// `addrs` are the addresses the bind host resolves to. INSECURE_NO_AUTH needs every one
    /// of them on loopback: the decision is made on addresses, not the host name, because a
    /// name such as `localhost` can resolve off loopback.
    fn validate_auth_safety(
        config: &WebhookConfig,
        addrs: &[SocketAddr],
    ) -> Result<(), GatewayError> {
        let loopback =
            !addrs.is_empty() && addrs.iter().all(|a| a.ip().to_canonical().is_loopback());
        let routes = config.routes.iter().map(|(name, route)| {
            let secret = route.secret.as_deref().unwrap_or(&config.secret);
            (format!("route '{name}'"), secret)
        });
        let secrets = std::iter::once(("global".to_string(), config.secret.as_str())).chain(routes);
        for (owner, secret) in secrets {
            if is_blank_secret(secret) {
                return Err(GatewayError::Auth(format!(
                    "webhook {owner} secret is blank or encodes a blank key; set a secret, or INSECURE_NO_AUTH for a loopback test bind"
                )));
            }
            if secret.trim() == INSECURE_NO_AUTH && !loopback {
                return Err(GatewayError::Auth(format!(
                    "webhook {owner} secret INSECURE_NO_AUTH is refused on non-loopback binds (host '{}' must resolve only to loopback addresses); unauthenticated webhook routes are only safe on loopback test binds",
                    config.host
                )));
            }
        }
        Ok(())
    }

    /// Set a channel to forward inbound webhook payloads to.
    pub async fn set_inbound_sender(&self, tx: tokio::sync::mpsc::Sender<WebhookPayload>) {
        *self.inbound_tx.write().await = Some(tx);
    }

    /// Drain all queued outbound messages.
    pub async fn drain_outbound(&self) -> Vec<OutboundMessage> {
        let mut queue = self.outbound_queue.write().await;
        queue.drain(..).collect()
    }

    /// Verify HMAC-SHA256 signature.
    fn verify_hmac_signature(secret: &str, body: &[u8], signature: &str) -> bool {
        if secret == INSECURE_NO_AUTH {
            return true;
        }

        type HmacSha256 = Hmac<Sha256>;

        let sig_clean = signature
            .trim()
            .strip_prefix("sha256=")
            .unwrap_or(signature.trim());
        let expected_sig = match decode_hex(sig_clean) {
            Some(bytes) => bytes,
            None => return false,
        };

        let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
            Ok(mac) => mac,
            Err(_) => return false,
        };
        mac.update(body);
        mac.verify_slice(&expected_sig).is_ok()
    }

    fn validate_signature(headers: &HashMap<String, String>, body: &[u8], secret: &str) -> bool {
        if secret == INSECURE_NO_AUTH {
            return true;
        }

        if let Some(token) = headers.get("x-gitlab-token") {
            return constant_time_eq(token.as_bytes(), secret.as_bytes());
        }

        for key in ["x-hub-signature-256", "x-webhook-signature", "x-signature"] {
            if let Some(sig) = headers.get(key) {
                return Self::verify_hmac_signature(secret, body, sig);
            }
        }

        if let (Some(msg_id), Some(timestamp), Some(signature)) = (
            headers.get("svix-id"),
            headers.get("svix-timestamp"),
            headers.get("svix-signature"),
        ) {
            return verify_svix_signature(secret, body, msg_id, timestamp, signature);
        }

        false
    }
}

/// True for a secret that gives a key anyone can guess: blank, or a Svix `whsec_` secret
/// whose base64 key (decoded as `verify_svix_signature` does) is blank. HMAC pads a short
/// key with zero bytes, so NUL counts as blank.
fn is_blank_secret(secret: &str) -> bool {
    let blank = |key: &[u8]| key.iter().all(|&b| b == 0 || b.is_ascii_whitespace());
    let svix_key = secret.strip_prefix("whsec_").and_then(|encoded| {
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
    });
    secret.trim().is_empty() || blank(secret.as_bytes()) || svix_key.is_some_and(|key| blank(&key))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

fn verify_svix_signature(
    secret: &str,
    body: &[u8],
    msg_id: &str,
    timestamp: &str,
    signature: &str,
) -> bool {
    type HmacSha256 = Hmac<Sha256>;
    let key = if let Some(encoded) = secret.strip_prefix("whsec_") {
        match base64::engine::general_purpose::STANDARD.decode(encoded) {
            Ok(bytes) => bytes,
            Err(_) => return false,
        }
    } else {
        secret.as_bytes().to_vec()
    };

    let signed = [msg_id.as_bytes(), b".", timestamp.as_bytes(), b".", body].concat();
    let mut mac = match HmacSha256::new_from_slice(&key) {
        Ok(mac) => mac,
        Err(_) => return false,
    };
    mac.update(&signed);
    let digest = mac.finalize().into_bytes();

    signature.split_whitespace().any(|part| {
        part.strip_prefix("v1,")
            .or_else(|| part.strip_prefix("v1="))
            .map(|encoded| {
                base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim())
                    .map(|candidate| constant_time_eq(&candidate, &digest))
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    })
}

fn lookup_payload_template_value(payload: &serde_json::Value, key: &str) -> Option<String> {
    if let Some(value) = lookup_string(payload, key) {
        return Some(value);
    }
    key.strip_prefix("payload.")
        .and_then(|stripped| lookup_string(payload, stripped))
}

fn decode_hex(input: &str) -> Option<Vec<u8>> {
    if input.is_empty() || !input.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() / 2);
    let mut chars = input.chars();
    while let (Some(hi), Some(lo)) = (chars.next(), chars.next()) {
        let hi = hi.to_digit(16)?;
        let lo = lo.to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

impl WebhookAdapter {
    async fn spawn_listener<BindFuture>(
        &self,
        bind: impl FnOnce(SocketAddr) -> BindFuture + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<()>, GatewayError>
    where
        BindFuture:
            std::future::Future<Output = std::io::Result<tokio::net::TcpListener>> + Send + 'static,
    {
        // Resolves names and bare IPv6 literals, which `"{host}:{port}"` parsing rejects.
        let host = self.config.host.as_str();
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, self.config.port))
            .await
            .map_err(|e| GatewayError::ConnectionFailed(format!("Invalid address {host}: {e}")))?
            .collect();
        Self::validate_auth_safety(&self.config, &addrs)?;
        let addr = *addrs.first().ok_or_else(|| {
            GatewayError::ConnectionFailed(format!("Invalid address {host}: no address"))
        })?;

        info!(
            "Webhook adapter starting on port {} at path {}",
            self.config.port, self.config.path
        );

        let config = self.config.clone();
        let outbound_queue = self.outbound_queue.clone();
        let inbound_tx = self.inbound_tx.clone();
        let seen_deliveries = self.seen_deliveries.clone();
        let rate_windows = self.rate_windows.clone();

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        *self.shutdown_tx.write().await = Some(shutdown_tx);

        let task = tokio::spawn(async move {
            let listener = match bind(addr).await {
                Ok(l) => l,
                Err(e) => {
                    error!("Webhook server failed to bind: {e}");
                    return;
                }
            };

            info!("Webhook server listening on {addr}");
            let mut shutdown_rx = shutdown_rx;

            loop {
                tokio::select! {
                    accept = listener.accept() => {
                        match accept {
                            Ok((stream, peer)) => {
                                let config = config.clone();
                                let outbound_queue = outbound_queue.clone();
                                let inbound_tx = inbound_tx.clone();
                                let seen_deliveries = seen_deliveries.clone();
                                let rate_windows = rate_windows.clone();
                                tokio::spawn(async move {
                                    if let Err(e) = handle_webhook_request(
                                        stream, peer, config,
                                        outbound_queue, inbound_tx, seen_deliveries, rate_windows,
                                    ).await {
                                        debug!("Webhook connection error from {peer}: {e}");
                                    }
                                });
                            }
                            Err(e) => warn!("Webhook accept error: {e}"),
                        }
                    }
                    _ = &mut shutdown_rx => {
                        info!("Webhook server shutting down");
                        break;
                    }
                }
            }
        });

        self.base.mark_running();
        Ok(task)
    }
}

#[async_trait]
impl PlatformAdapter for WebhookAdapter {
    async fn start(&self) -> Result<(), GatewayError> {
        drop(self.spawn_listener(tokio::net::TcpListener::bind).await?);
        Ok(())
    }

    async fn stop(&self) -> Result<(), GatewayError> {
        info!("Webhook adapter stopping");
        if let Some(tx) = self.shutdown_tx.write().await.take() {
            let _ = tx.send(());
        }
        self.base.mark_stopped();
        self.stop_signal.notify_one();
        Ok(())
    }

    async fn send_message(
        &self,
        chat_id: &str,
        text: &str,
        _parse_mode: Option<ParseMode>,
    ) -> Result<(), GatewayError> {
        let mut queue = self.outbound_queue.write().await;
        queue.push_back(OutboundMessage {
            platform: None,
            chat_id: chat_id.to_string(),
            text: text.to_string(),
        });
        Ok(())
    }

    async fn edit_message(
        &self,
        chat_id: &str,
        _message_id: &str,
        text: &str,
    ) -> Result<(), GatewayError> {
        self.send_message(chat_id, text, None).await
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_path: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        let text = if let Some(cap) = caption {
            format!("[file:{}] {}", file_path, cap)
        } else {
            format!("[file:{}]", file_path)
        };
        self.send_message(chat_id, &text, None).await
    }

    async fn send_image_url(
        &self,
        chat_id: &str,
        image_url: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        let marker = image_marker_message(image_url, caption);
        self.send_message(chat_id, &marker, Some(ParseMode::Plain))
            .await
    }

    fn is_running(&self) -> bool {
        self.base.is_running()
    }
    fn platform_name(&self) -> &str {
        "webhook"
    }
}

fn image_marker_message(image_url: &str, caption: Option<&str>) -> String {
    let mut marker = format!("[image] {image_url}");
    if let Some(cap) = caption.map(str::trim).filter(|s| !s.is_empty()) {
        marker.push_str(&format!(" | caption={cap}"));
    }
    marker
}

// ---------------------------------------------------------------------------
// HTTP request handler
// ---------------------------------------------------------------------------

async fn handle_webhook_request(
    stream: tokio::net::TcpStream,
    _peer: SocketAddr,
    config: WebhookConfig,
    outbound_queue: Arc<RwLock<VecDeque<OutboundMessage>>>,
    inbound_tx: Arc<RwLock<Option<tokio::sync::mpsc::Sender<WebhookPayload>>>>,
    seen_deliveries: Arc<RwLock<HashMap<String, Instant>>>,
    rate_windows: Arc<RwLock<HashMap<String, RateWindow>>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::AsyncReadExt;

    let mut buf = vec![0u8; 8192];
    let (mut reader, mut writer) = stream.into_split();
    let n = reader.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    buf.truncate(n);

    let header_end = find_header_end(&buf).unwrap_or(buf.len());
    let headers = parse_headers(&buf[..header_end]);
    let content_len = content_length(&headers, buf.len(), header_end);
    if content_len > config.max_body_bytes {
        write_json_response(&mut writer, 413, r#"{"error":"body too large"}"#).await?;
        return Ok(());
    }
    let body_start = (header_end + 4).min(buf.len());
    while buf.len().saturating_sub(body_start) < content_len {
        let remaining = content_len - buf.len().saturating_sub(body_start);
        let mut chunk = vec![0u8; remaining.min(8192)];
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }

    let (method, path, body_bytes) = request_parts(&buf, header_end, body_start, content_len);
    let (method, path) = (method.as_str(), path.as_str());

    if method == "POST" && path == config.path {
        if !WebhookAdapter::validate_signature(&headers, body_bytes, &config.secret) {
            write_json_response(&mut writer, 403, r#"{"error":"bad signature"}"#).await?;
            return Ok(());
        }
        handle_simple_payload(&mut writer, body_bytes, inbound_tx).await?;
    } else if method == "POST" {
        match route_name_for_path(path, &config.path) {
            Some(route_name) => {
                let route_ctx = RoutePayloadContext {
                    config: &config,
                    outbound_queue: outbound_queue.clone(),
                    inbound_tx: inbound_tx.clone(),
                    seen_deliveries: seen_deliveries.clone(),
                    rate_windows: rate_windows.clone(),
                };
                handle_route_payload(&mut writer, route_name, &headers, body_bytes, route_ctx)
                    .await?;
            }
            None => write_empty_response(&mut writer, 404).await?,
        }
    } else if method == "GET" && path == format!("{}/outbound", config.path).as_str() {
        // A poll drains the queue, so it needs the global secret as a POST does.
        if !WebhookAdapter::validate_signature(&headers, body_bytes, &config.secret) {
            write_json_response(&mut writer, 403, r#"{"error":"bad signature"}"#).await?;
            return Ok(());
        }
        let messages = outbound_queue.write().await.drain(..).collect::<Vec<_>>();
        let body = serde_json::to_string(&messages)?;
        write_json_response(&mut writer, 200, &body).await?;
    } else {
        write_empty_response(&mut writer, 404).await?;
    }

    Ok(())
}

async fn handle_simple_payload(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    body_bytes: &[u8],
    inbound_tx: Arc<RwLock<Option<tokio::sync::mpsc::Sender<WebhookPayload>>>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match serde_json::from_slice::<WebhookPayload>(body_bytes) {
        Ok(payload) => {
            if let Some(tx) = inbound_tx.read().await.as_ref() {
                let _ = tx.send(payload).await;
            }
            write_json_response(writer, 200, r#"{"status":"ok"}"#).await?;
        }
        Err(e) => {
            let body = format!("{{\"error\":\"invalid payload: {e}\"}}");
            write_json_response(writer, 400, &body).await?;
        }
    }
    Ok(())
}

struct RoutePayloadContext<'a> {
    config: &'a WebhookConfig,
    outbound_queue: Arc<RwLock<VecDeque<OutboundMessage>>>,
    inbound_tx: Arc<RwLock<Option<tokio::sync::mpsc::Sender<WebhookPayload>>>>,
    seen_deliveries: Arc<RwLock<HashMap<String, Instant>>>,
    rate_windows: Arc<RwLock<HashMap<String, RateWindow>>>,
}

async fn handle_route_payload(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    route_name: &str,
    headers: &HashMap<String, String>,
    body_bytes: &[u8],
    ctx: RoutePayloadContext<'_>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = ctx.config;
    let Some(route) = config.routes.get(route_name) else {
        write_empty_response(writer, 404).await?;
        return Ok(());
    };
    let secret = route.secret.as_deref().unwrap_or(&config.secret);
    if secret.trim() != INSECURE_NO_AUTH
        && !WebhookAdapter::validate_signature(headers, body_bytes, secret)
    {
        // The unknown-route reply, so a probe cannot tell which route names exist.
        write_empty_response(writer, 404).await?;
        return Ok(());
    }

    let payload: serde_json::Value = match serde_json::from_slice(body_bytes) {
        Ok(value) => value,
        Err(e) => {
            let body = format!("{{\"error\":\"invalid payload: {e}\"}}");
            write_json_response(writer, 400, &body).await?;
            return Ok(());
        }
    };

    let event_type = event_type(headers, &payload);
    if !route.event_types.is_empty()
        && !route
            .event_types
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&event_type))
    {
        write_json_response(writer, 202, r#"{"status":"ignored"}"#).await?;
        return Ok(());
    }

    if let Some(delivery_id) = delivery_id(headers, route) {
        let key = format!("{route_name}:{delivery_id}");
        let mut seen = ctx.seen_deliveries.write().await;
        prune_seen(&mut seen);
        if seen.contains_key(&key) {
            write_json_response(writer, 202, r#"{"status":"duplicate"}"#).await?;
            return Ok(());
        }
        seen.insert(key, Instant::now());
    }

    if !check_rate_limit(
        route_name,
        route.rate_limit.unwrap_or(config.rate_limit),
        ctx.rate_windows.clone(),
    )
    .await
    {
        write_json_response(writer, 429, r#"{"error":"rate limit"}"#).await?;
        return Ok(());
    }

    let rendered = render_prompt(route.prompt.as_deref(), &payload, &event_type, route_name);

    if route.deliver_only {
        let chat_id = route
            .deliver_extra
            .get("chat_id")
            .and_then(|v| render_value(v, &payload, &event_type, route_name))
            .or_else(|| {
                route
                    .chat_id
                    .as_deref()
                    .map(|s| render_template(s, &payload, &event_type, route_name))
            })
            .filter(|s| !s.trim().is_empty());
        let Some(chat_id) = chat_id else {
            write_json_response(writer, 502, r#"{"error":"missing delivery chat_id"}"#).await?;
            return Ok(());
        };
        ctx.outbound_queue.write().await.push_back(OutboundMessage {
            platform: route.deliver.clone(),
            chat_id,
            text: rendered,
        });
        write_json_response(writer, 200, r#"{"status":"delivered"}"#).await?;
        return Ok(());
    }

    let chat_id = route
        .chat_id
        .as_deref()
        .map(|s| render_template(s, &payload, &event_type, route_name))
        .or_else(|| lookup_string(&payload, "chat_id"))
        .unwrap_or_else(|| route_name.to_string());
    let user_id = route
        .user_id
        .as_deref()
        .map(|s| render_template(s, &payload, &event_type, route_name))
        .or_else(|| lookup_string(&payload, "user_id"))
        .unwrap_or_else(|| "webhook-client".to_string());
    let payload = WebhookPayload {
        chat_id,
        user_id: Some(user_id),
        text: rendered,
        metadata: payload,
    };
    if let Some(tx) = ctx.inbound_tx.read().await.as_ref() {
        let _ = tx.send(payload).await;
    }
    write_json_response(writer, 202, r#"{"status":"accepted"}"#).await?;
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_headers(header_bytes: &[u8]) -> HashMap<String, String> {
    let header_text = String::from_utf8_lossy(header_bytes);
    header_text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect()
}

/// The body length a request declares, or else what follows its headers in `buf`.
fn content_length(headers: &HashMap<String, String>, buf_len: usize, header_end: usize) -> usize {
    headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| buf_len.saturating_sub(header_end.saturating_add(4)))
}

/// The method, path and body of a request whose bytes have all been read into `buf`.
/// `body_start` is where the body began in the first read, before `buf` grew.
fn request_parts(
    buf: &[u8],
    header_end: usize,
    body_start: usize,
    content_len: usize,
) -> (String, String, &[u8]) {
    let request = String::from_utf8_lossy(&buf[..header_end]);
    let mut parts = request.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let body_start = body_start.min(buf.len());
    let body_end = buf.len().min(body_start.saturating_add(content_len));
    (method, path, &buf[body_start..body_end])
}

fn route_name_for_path<'a>(path: &'a str, base_path: &str) -> Option<&'a str> {
    if let Some(rest) = path.strip_prefix("/webhooks/") {
        return rest.split('/').next().filter(|s| !s.is_empty());
    }
    let prefix = format!("{}/", base_path.trim_end_matches('/'));
    path.strip_prefix(&prefix)
        .and_then(|rest| rest.split('/').next())
        .filter(|s| !s.is_empty())
}

fn event_type(headers: &HashMap<String, String>, payload: &serde_json::Value) -> String {
    for key in ["x-github-event", "x-gitlab-event", "x-webhook-event"] {
        if let Some(value) = headers.get(key).filter(|v| !v.trim().is_empty()) {
            return value.trim().to_string();
        }
    }
    for key in ["event_type", "event", "action", "type"] {
        if let Some(value) = lookup_string(payload, key).filter(|v| !v.trim().is_empty()) {
            return value;
        }
    }
    "webhook".to_string()
}

fn delivery_id(headers: &HashMap<String, String>, route: &WebhookRouteConfig) -> Option<String> {
    if let Some(header) = route.idempotency_header.as_deref() {
        if let Some(value) = headers
            .get(&header.to_ascii_lowercase())
            .filter(|v| !v.trim().is_empty())
        {
            return Some(value.trim().to_string());
        }
    }
    for key in [
        "x-github-delivery",
        "x-gitlab-event-uuid",
        "x-webhook-delivery",
        "svix-id",
        "idempotency-key",
    ] {
        if let Some(value) = headers.get(key).filter(|v| !v.trim().is_empty()) {
            return Some(value.trim().to_string());
        }
    }
    None
}

fn prune_seen(seen: &mut HashMap<String, Instant>) {
    let now = Instant::now();
    seen.retain(|_, at| now.duration_since(*at) <= DELIVERY_TTL);
}

async fn check_rate_limit(
    route_name: &str,
    limit: u32,
    rate_windows: Arc<RwLock<HashMap<String, RateWindow>>>,
) -> bool {
    if limit == 0 {
        return true;
    }
    let now = Instant::now();
    let mut windows = rate_windows.write().await;
    let window = windows.entry(route_name.to_string()).or_insert(RateWindow {
        started_at: now,
        count: 0,
    });
    if now.duration_since(window.started_at) >= RATE_WINDOW {
        window.started_at = now;
        window.count = 0;
    }
    if window.count >= limit {
        return false;
    }
    window.count += 1;
    true
}

fn render_prompt(
    template: Option<&str>,
    payload: &serde_json::Value,
    event_type: &str,
    route_name: &str,
) -> String {
    match template.map(str::trim).filter(|s| !s.is_empty()) {
        Some(template) => render_template(template, payload, event_type, route_name),
        None => format!(
            "Webhook event {event_type} on {route_name}:\n{}",
            serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string())
        ),
    }
}

fn render_template(
    template: &str,
    payload: &serde_json::Value,
    event_type: &str,
    route_name: &str,
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let (before, after_start) = rest.split_at(start);
        out.push_str(before);
        if let Some(end) = after_start.find('}') {
            let key = after_start[1..end].trim();
            if let Some(value) = lookup_template_value(payload, key, event_type, route_name) {
                out.push_str(&value);
            } else {
                out.push_str(&after_start[..=end]);
            }
            rest = &after_start[end + 1..];
        } else {
            out.push_str(after_start);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn lookup_template_value(
    payload: &serde_json::Value,
    key: &str,
    event_type: &str,
    route_name: &str,
) -> Option<String> {
    match key {
        "event" | "event_type" => return Some(event_type.to_string()),
        "route" | "route_name" => return Some(route_name.to_string()),
        _ => {}
    }
    lookup_payload_template_value(payload, key)
}

fn lookup_string(payload: &serde_json::Value, path: &str) -> Option<String> {
    let mut current = payload;
    for part in path.split('.') {
        current = current.get(part)?;
    }
    match current {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Null => None,
        other => Some(other.to_string()),
    }
}

fn render_value(
    value: &serde_json::Value,
    payload: &serde_json::Value,
    event_type: &str,
    route_name: &str,
) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(render_template(s, payload, event_type, route_name)),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

async fn write_empty_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: u16,
) -> Result<(), std::io::Error> {
    let reason = reason_phrase(status);
    let resp = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\n\r\n");
    writer.write_all(resp.as_bytes()).await
}

async fn write_json_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: u16,
    body: &str,
) -> Result<(), std::io::Error> {
    let reason = reason_phrase(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(), body
    );
    writer.write_all(resp.as_bytes()).await
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        _ => "OK",
    }
}

/// Runs untrusted request bytes through the steps a webhook request takes once read
/// (header parsing, body bounds, routing, signature checks, payload parsing and prompt
/// rendering), without a socket. For the fuzz target in `fuzz/`.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_request(request: &[u8], template: &str) {
    const SECRET: &str = "fuzz-secret";
    let header_end = find_header_end(request).unwrap_or(request.len());
    let headers = parse_headers(&request[..header_end]);
    let content_len = content_length(&headers, request.len(), header_end);
    if content_len > default_webhook_max_body_bytes() {
        return;
    }
    let body_start = header_end.saturating_add(4).min(request.len());
    let (_method, path, body) = request_parts(request, header_end, body_start, content_len);
    if let Some(route) = route_name_for_path(&path, &default_webhook_path()) {
        assert!(!route.is_empty() && !route.contains('/'), "{route:?}");
    }

    // Whatever the body, a signature made with the secret passes, in both forms.
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).expect("HMAC takes any key");
    mac.update(body);
    let hex: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let hub = HashMap::from([("x-hub-signature-256".to_string(), format!("sha256={hex}"))]);
    assert!(WebhookAdapter::validate_signature(&hub, body, SECRET));
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).expect("HMAC takes any key");
    mac.update(&[b"msg_1.1700000000.", body].concat());
    let svix_signature =
        base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    let svix = HashMap::from([
        ("svix-id".to_string(), "msg_1".to_string()),
        ("svix-timestamp".to_string(), "1700000000".to_string()),
        ("svix-signature".to_string(), format!("v1,{svix_signature}")),
    ]);
    assert!(WebhookAdapter::validate_signature(&svix, body, SECRET));
    let _ = WebhookAdapter::validate_signature(&headers, body, SECRET);
    // The template line doubles as a secret here, to reach the `whsec_` base64 decode.
    let _ = is_blank_secret(template);

    let _ = serde_json::from_slice::<WebhookPayload>(body);
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(body) else {
        return;
    };
    let event = event_type(&headers, &payload);
    let _ = delivery_id(&headers, &WebhookRouteConfig::default());
    let rendered = render_prompt(Some(template), &payload, &event, "route");
    let template = template.trim();
    if !template.is_empty() && !template.contains('{') {
        assert_eq!(rendered, template);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, body: &[u8]) -> String {
        type HmacSha256 = Hmac<Sha256>;
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let bytes = mac.finalize().into_bytes();
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    }

    #[test]
    fn request_parts_reads_the_request_line_and_bounds_the_body() {
        let buf = b"POST /webhook HTTP/1.1\r\nContent-Length: 99\r\n\r\n{\"a\":1}";
        let header_end = find_header_end(buf).unwrap();
        let headers = parse_headers(&buf[..header_end]);
        assert_eq!(content_length(&headers, buf.len(), header_end), 99);
        let (method, path, body) = request_parts(buf, header_end, header_end + 4, usize::MAX);
        assert_eq!((method.as_str(), path.as_str()), ("POST", "/webhook"));
        assert_eq!(body, b"{\"a\":1}");
        let (method, path, body) = request_parts(b"", 0, 4, 5);
        assert_eq!(
            (method.as_str(), path.as_str(), body),
            ("GET", "/", &b""[..])
        );
    }

    #[test]
    fn request_parts_keeps_the_body_start_of_the_first_read() {
        // The first read ended before the blank line, so the body starts where it ended.
        let first = b"POST /webhook HTTP/1.1\r\nContent-Length: 3";
        let header_end = find_header_end(first).unwrap_or(first.len());
        let body_start = (header_end + 4).min(first.len());
        let buf = [&first[..], b"abc"].concat();
        let (_, _, body) = request_parts(&buf, header_end, body_start, 3);
        assert_eq!(body, b"abc");
    }

    #[test]
    fn content_length_defaults_to_the_bytes_after_the_headers() {
        let buf = b"POST /webhook HTTP/1.1\r\nX: y\r\n\r\nabc";
        let header_end = find_header_end(buf).unwrap();
        assert_eq!(
            content_length(&parse_headers(&buf[..header_end]), buf.len(), header_end),
            3
        );
    }

    #[test]
    fn verify_signature_accepts_prefixed_sha256_digest() {
        let secret = "s3cr3t";
        let body = br#"{"chat_id":"c1","text":"hello"}"#;
        let sig = format!("sha256={}", sign(secret, body));
        assert!(WebhookAdapter::verify_hmac_signature(secret, body, &sig));
    }

    #[test]
    fn verify_signature_accepts_raw_hex_digest() {
        let secret = "s3cr3t";
        let body = br#"{"chat_id":"c1","text":"hello"}"#;
        let sig = sign(secret, body);
        assert!(WebhookAdapter::verify_hmac_signature(secret, body, &sig));
    }

    #[test]
    fn verify_signature_rejects_malformed_signature() {
        let secret = "s3cr3t";
        let body = br#"{"chat_id":"c1","text":"hello"}"#;
        assert!(!WebhookAdapter::verify_hmac_signature(
            secret,
            body,
            "sha256=xyz"
        ));
        assert!(!WebhookAdapter::verify_hmac_signature(secret, body, ""));
    }

    #[test]
    fn verify_signature_rejects_tampered_payload() {
        let secret = "s3cr3t";
        let body = br#"{"chat_id":"c1","text":"hello"}"#;
        let sig = format!("sha256={}", sign(secret, body));
        let tampered = br#"{"chat_id":"c1","text":"bye"}"#;
        assert!(!WebhookAdapter::verify_hmac_signature(
            secret, tampered, &sig
        ));
    }

    #[test]
    fn insecure_no_auth_is_refused_for_public_bind_adapter() {
        let config = WebhookConfig {
            port: 9000,
            host: "0.0.0.0".to_string(),
            path: "/webhook".to_string(),
            secret: INSECURE_NO_AUTH.to_string(),
            rate_limit: default_webhook_rate_limit(),
            max_body_bytes: default_webhook_max_body_bytes(),
            routes: BTreeMap::new(),
        };
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("INSECURE_NO_AUTH"));
        assert!(err.to_string().contains("non-loopback"));
    }

    #[test]
    fn insecure_no_auth_allowed_for_loopback_bind() {
        let config = WebhookConfig {
            port: 9000,
            host: "127.0.0.1".to_string(),
            path: "/webhook".to_string(),
            secret: INSECURE_NO_AUTH.to_string(),
            rate_limit: default_webhook_rate_limit(),
            max_body_bytes: default_webhook_max_body_bytes(),
            routes: BTreeMap::new(),
        };
        validate(&config).unwrap();
    }

    /// The documented loopback hosts start, not only `127.0.0.1`.
    #[tokio::test]
    async fn loopback_host_names_start() {
        for host in ["127.0.0.1", "localhost", "::1"] {
            let adapter = WebhookAdapter::new(WebhookConfig {
                host: host.into(),
                port: 0,
                path: "/webhook".into(),
                secret: INSECURE_NO_AUTH.into(),
                rate_limit: default_webhook_rate_limit(),
                max_body_bytes: default_webhook_max_body_bytes(),
                routes: BTreeMap::new(),
            });
            adapter
                .start()
                .await
                .unwrap_or_else(|e| panic!("{host}: {e}"));
            adapter.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn malformed_bind_host_leaves_adapter_stopped() {
        let config = config_with_route_secret("127.0.0.1\0", "fixture-route-secret");
        let adapter = WebhookAdapter::new(config);
        let error = adapter.start().await.unwrap_err();
        assert!(matches!(
            error,
            GatewayError::ConnectionFailed(message) if message.starts_with("Invalid address")
        ));
        assert!(!adapter.is_running());
        assert!(adapter.shutdown_tx.read().await.is_none());
    }

    #[tokio::test]
    async fn started_loopback_listener_delivers_one_request_and_stops() {
        use tokio::io::AsyncReadExt;
        use tokio::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = config_with_route_secret("127.0.0.1", "fixture-route-secret");
        config.port = addr.port();
        config.path = "/fixture-webhook".into();
        let request = signed_post(
            &config.path,
            &config.secret,
            r#"{"chat_id":"fixture-chat","text":"A fixture note","user_id":"fixture-sender"}"#,
            "",
        );
        let adapter = WebhookAdapter::new(config);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        adapter.set_inbound_sender(tx).await;
        let task = adapter
            .spawn_listener(move |configured| {
                assert_eq!(configured, addr);
                std::future::ready(Ok(listener))
            })
            .await
            .unwrap();
        let started = adapter.is_running();

        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let mut client = TcpStream::connect(addr).await?;
            client.write_all(request.as_bytes()).await?;
            client.shutdown().await?;
            let mut response = String::new();
            client.read_to_string(&mut response).await?;
            Ok::<_, std::io::Error>(response)
        })
        .await;
        adapter.stop().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the stopped adapter closes its listener")
            .expect("listener task");
        assert!(started);
        assert!(!adapter.is_running());

        let response = result.expect("complete signed loopback request").unwrap();
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        let payload = rx.try_recv().expect("one dispatch before the HTTP reply");
        assert_eq!(payload.chat_id, "fixture-chat");
        assert_eq!(payload.text, "A fixture note");
        assert_eq!(payload.user_id.as_deref(), Some("fixture-sender"));
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }

    /// An INSECURE_NO_AUTH bind starts exactly when every address its host resolves to here
    /// is loopback: the host name alone decides nothing, since `localhost` can resolve
    /// anywhere (a hosts file, a resolver that forwards the name).
    #[tokio::test]
    async fn insecure_no_auth_start_follows_the_resolved_addresses() {
        for host in ["localhost", "127.0.0.1", "::1"] {
            let all_loopback = match tokio::net::lookup_host((host, 0)).await {
                Ok(addrs) => {
                    let addrs: Vec<SocketAddr> = addrs.collect();
                    !addrs.is_empty() && addrs.iter().all(|a| a.ip().to_canonical().is_loopback())
                }
                Err(_) => false,
            };
            let adapter = WebhookAdapter::new(WebhookConfig {
                host: host.into(),
                port: 0,
                path: "/webhook".into(),
                secret: INSECURE_NO_AUTH.into(),
                rate_limit: default_webhook_rate_limit(),
                max_body_bytes: default_webhook_max_body_bytes(),
                routes: BTreeMap::new(),
            });
            let started = adapter.start().await;
            if started.is_ok() {
                adapter.stop().await.unwrap();
            }
            assert_eq!(started.is_ok(), all_loopback, "{host}: {started:?}");
        }
    }

    /// `validate_auth_safety` on the addresses `config.host` resolves to, as `start` does.
    fn validate(config: &WebhookConfig) -> Result<(), GatewayError> {
        use std::net::ToSocketAddrs;
        let addrs: Vec<SocketAddr> = (config.host.as_str(), config.port)
            .to_socket_addrs()
            .expect("test hosts resolve")
            .collect();
        WebhookAdapter::validate_auth_safety(config, &addrs)
    }

    /// INSECURE_NO_AUTH, global or on a route, is judged on the resolved addresses: a
    /// `localhost` that resolves off loopback is refused, as is one routable address among
    /// loopback ones; loopback in any form starts. Real secrets start on any address.
    #[test]
    fn insecure_no_auth_needs_every_resolved_address_on_loopback() {
        let addrs = |list: &[&str]| -> Vec<SocketAddr> {
            list.iter()
                .map(|a| a.parse().expect("socket address"))
                .collect()
        };
        let mut global = config_with_route_secret("localhost", "route-secret");
        global.secret = INSECURE_NO_AUTH.into();
        let route = config_with_route_secret("localhost", INSECURE_NO_AUTH);
        for config in [&global, &route] {
            for refused in [
                &["192.168.4.52:9000"][..],
                &["127.0.0.1:9000", "10.0.0.1:9000"],
                &["[::1]:9000", "[2001:db8::1]:9000"],
                &["0.0.0.0:9000"],
                &[],
            ] {
                let err = WebhookAdapter::validate_auth_safety(config, &addrs(refused))
                    .expect_err("refused");
                assert!(
                    err.to_string().contains("non-loopback"),
                    "{refused:?}: {err}"
                );
            }
            for allowed in [
                &["127.0.0.1:9000"][..],
                &["127.0.0.2:9000"],
                &["[::1]:9000", "127.0.0.1:9000"],
                &["[::ffff:127.0.0.1]:9000"],
            ] {
                WebhookAdapter::validate_auth_safety(config, &addrs(allowed))
                    .unwrap_or_else(|e| panic!("{allowed:?}: {e}"));
            }
        }
        let secured = config_with_route_secret("localhost", "route-secret");
        WebhookAdapter::validate_auth_safety(&secured, &addrs(&["192.168.4.52:9000"])).unwrap();
    }

    fn config_with_route_secret(host: &str, route_secret: &str) -> WebhookConfig {
        let mut routes = BTreeMap::new();
        routes.insert(
            "open".into(),
            WebhookRouteConfig {
                secret: Some(route_secret.into()),
                ..WebhookRouteConfig::default()
            },
        );
        WebhookConfig {
            host: host.into(),
            port: 9000,
            path: "/webhook".into(),
            secret: "global-secret".into(),
            rate_limit: default_webhook_rate_limit(),
            max_body_bytes: default_webhook_max_body_bytes(),
            routes,
        }
    }

    /// A route's own INSECURE_NO_AUTH secret is refused on a public bind, as the global one is.
    #[test]
    fn route_insecure_no_auth_is_refused_for_public_bind() {
        for secret in [INSECURE_NO_AUTH, " INSECURE_NO_AUTH "] {
            let config = config_with_route_secret("0.0.0.0", secret);
            let err = validate(&config).unwrap_err();
            assert!(err.to_string().contains("'open'"), "{err}");
            assert!(err.to_string().contains("non-loopback"), "{err}");
        }
        let loopback = config_with_route_secret("127.0.0.1", INSECURE_NO_AUTH);
        validate(&loopback).unwrap();
    }

    /// A blank secret, or a Svix `whsec_` secret encoding a blank key, is an HMAC key anyone
    /// knows, so it is refused on every bind. HMAC pads a short key with zero bytes, so an
    /// all-NUL key signs as the empty key does.
    #[test]
    fn blank_secret_is_refused() {
        assert_eq!(sign("\0", b"{}"), sign("", b"{}"));
        for host in ["0.0.0.0", "127.0.0.1"] {
            for secret in ["", "  ", "\0", "whsec_", "whsec_ICAg", "whsec_AA=="] {
                let route = config_with_route_secret(host, secret);
                let err = validate(&route).unwrap_err();
                assert!(err.to_string().contains("'open'"), "{err}");

                let mut global = config_with_route_secret(host, "route-secret");
                global.secret = secret.into();
                assert!(validate(&global).is_err());
            }
        }
        let svix = config_with_route_secret("0.0.0.0", "whsec_YWdlbnRtYWlsLXNlY3JldA==");
        validate(&svix).unwrap();
    }

    /// Secrets that only look like a blank Svix key start, and sign with their own bytes.
    #[test]
    fn whsec_lookalike_secrets_start() {
        let lookalikes = [" whsec_", "whsec_!!"];
        for host in ["0.0.0.0", "127.0.0.1"] {
            for secret in lookalikes {
                let route = config_with_route_secret(host, secret);
                validate(&route).unwrap();
                let mut global = config_with_route_secret(host, "route-secret");
                global.secret = secret.into();
                validate(&global).unwrap();
            }
        }
        for lookalike in lookalikes {
            let signature = sign(lookalike, b"{}");
            let headers = HashMap::from([("x-webhook-signature".to_string(), signature)]);
            assert!(
                WebhookAdapter::validate_signature(&headers, b"{}", lookalike),
                "{lookalike}"
            );
        }
    }

    #[test]
    fn insecure_no_auth_signature_bypass_is_explicit_sentinel_only() {
        assert!(WebhookAdapter::verify_hmac_signature(
            INSECURE_NO_AUTH,
            br#"{"ok":true}"#,
            ""
        ));
        assert!(!WebhookAdapter::verify_hmac_signature(
            "INSECURE_NO_AUTH ",
            br#"{"ok":true}"#,
            "bad"
        ));
    }

    #[test]
    fn validate_signature_accepts_github_gitlab_generic_and_svix_shapes() {
        let body = br#"{"event_type":"message.received"}"#;
        let secret = "webhook-secret";
        let mut headers = HashMap::new();
        headers.insert(
            "x-hub-signature-256".into(),
            format!("sha256={}", sign(secret, body)),
        );
        assert!(WebhookAdapter::validate_signature(&headers, body, secret));

        headers.clear();
        headers.insert("x-gitlab-token".into(), secret.into());
        assert!(WebhookAdapter::validate_signature(&headers, body, secret));

        headers.clear();
        headers.insert("x-webhook-signature".into(), sign(secret, body));
        assert!(WebhookAdapter::validate_signature(&headers, body, secret));

        let svix_secret = format!(
            "whsec_{}",
            base64::engine::general_purpose::STANDARD.encode(b"agentmail-secret")
        );
        let msg_id = "msg_123";
        let timestamp = "1710000000";
        type HmacSha256 = Hmac<Sha256>;
        let mut mac =
            HmacSha256::new_from_slice(b"agentmail-secret").expect("hmac key should be valid");
        mac.update(format!("{msg_id}.{timestamp}.").as_bytes());
        mac.update(body);
        let sig = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        headers.clear();
        headers.insert("svix-id".into(), msg_id.into());
        headers.insert("svix-timestamp".into(), timestamp.into());
        headers.insert("svix-signature".into(), format!("v1,{sig}"));
        assert!(WebhookAdapter::validate_signature(
            &headers,
            body,
            &svix_secret
        ));
    }

    #[test]
    fn render_prompt_supports_dot_notation_and_fallback() {
        let payload = serde_json::json!({
            "pull_request": {"number": 42, "title": "Fix bug"},
            "sender": {"login": "octocat"}
        });
        let rendered = render_prompt(
            Some("PR #{pull_request.number}: {payload.pull_request.title} by {sender.login}"),
            &payload,
            "pull_request",
            "github",
        );
        assert_eq!(rendered, "PR #42: Fix bug by octocat");

        let fallback = render_prompt(None, &payload, "push", "github");
        assert!(fallback.contains("Webhook event push on github"));
        assert!(fallback.contains("octocat"));

        let payload = serde_json::json!({"confirmed": true, "label": null, "rooms": ["workshop"]});
        let rendered = render_prompt(
            Some("{confirmed} {label} {rooms} {missing} {unfinished"),
            &payload,
            "registration",
            "workshop",
        );
        assert_eq!(
            rendered,
            r#"true {label} ["workshop"] {missing} {unfinished"#
        );
    }

    #[tokio::test]
    async fn route_payload_filters_duplicates_and_rate_limits() {
        let mut routes = BTreeMap::new();
        routes.insert(
            "github".into(),
            WebhookRouteConfig {
                prompt: Some("opened {pull_request.title}".into()),
                event_types: vec!["pull_request".into()],
                secret: Some("route-secret".into()),
                rate_limit: Some(1),
                ..WebhookRouteConfig::default()
            },
        );
        let config = WebhookConfig {
            host: "127.0.0.1".into(),
            port: 0,
            path: "/webhook".into(),
            secret: "global-secret".into(),
            rate_limit: 30,
            max_body_bytes: default_webhook_max_body_bytes(),
            routes,
        };
        let body = br#"{"pull_request":{"title":"Rust parity"},"chat_id":"chat-1"}"#;
        let mut headers = HashMap::new();
        headers.insert("x-github-event".into(), "pull_request".into());
        headers.insert("x-github-delivery".into(), "delivery-1".into());
        headers.insert(
            "x-hub-signature-256".into(),
            format!("sha256={}", sign("route-secret", body)),
        );

        let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(
            event_type(&headers, &payload),
            "pull_request",
            "provider event header wins"
        );
        let seen = Arc::new(RwLock::new(HashMap::new()));
        let rate = Arc::new(RwLock::new(HashMap::new()));
        assert!(check_rate_limit("github", 1, rate.clone()).await);
        assert!(!check_rate_limit("github", 1, rate).await);

        let key = format!(
            "github:{}",
            delivery_id(&headers, config.routes.get("github").unwrap()).unwrap()
        );
        seen.write().await.insert(key.clone(), Instant::now());
        assert!(seen.read().await.contains_key(&key));
    }

    #[tokio::test]
    async fn expired_route_rate_window_allows_one_new_event() {
        let windows = Arc::new(RwLock::new(HashMap::from([(
            "updates".into(),
            RateWindow {
                started_at: Instant::now() - RATE_WINDOW,
                count: 1,
            },
        )])));

        assert!(check_rate_limit("updates", 1, windows.clone()).await);
        assert!(!check_rate_limit("updates", 1, windows).await);
    }

    /// What `handle_route_payload` writes for `route_name` and a `{}` body with `signature`.
    async fn route_reply(config: &WebhookConfig, route_name: &str, signature: &str) -> String {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (_read, mut writer) = server.into_split();
        let ctx = RoutePayloadContext {
            config,
            outbound_queue: Arc::new(RwLock::new(VecDeque::new())),
            inbound_tx: Arc::new(RwLock::new(None)),
            seen_deliveries: Arc::new(RwLock::new(HashMap::new())),
            rate_windows: Arc::new(RwLock::new(HashMap::new())),
        };
        let mut headers = HashMap::new();
        headers.insert("x-hub-signature-256".into(), signature.into());
        handle_route_payload(&mut writer, route_name, &headers, b"{}", ctx)
            .await
            .unwrap();
        drop(writer);
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        reply
    }

    /// A bad signature on a configured route gets the reply an unknown route gets, so route
    /// names cannot be found by probing (upstream's webhook signature fix). Routes configured
    /// with INSECURE_NO_AUTH take any request by design and are outside this property.
    #[tokio::test]
    async fn a_bad_signature_reads_as_an_unknown_route() {
        let mut routes = BTreeMap::new();
        routes.insert(
            "deploys".into(),
            WebhookRouteConfig {
                secret: Some("route-secret".into()),
                ..WebhookRouteConfig::default()
            },
        );
        // Signed with the global secret it falls back to.
        routes.insert("alerts".into(), WebhookRouteConfig::default());
        let config = WebhookConfig {
            host: "127.0.0.1".into(),
            port: 0,
            path: "/webhook".into(),
            secret: "global-secret".into(),
            rate_limit: 30,
            max_body_bytes: default_webhook_max_body_bytes(),
            routes,
        };
        let bad = "sha256=00";
        let unknown = route_reply(&config, "no-such-route", bad).await;
        assert!(unknown.starts_with("HTTP/1.1 404"), "{unknown}");
        for route in ["deploys", "alerts"] {
            assert_eq!(route_reply(&config, route, bad).await, unknown, "{route}");
        }

        // A valid signature still gets past the check.
        for (route, secret) in [("deploys", "route-secret"), ("alerts", "global-secret")] {
            let signature = format!("sha256={}", sign(secret, b"{}"));
            let reply = route_reply(&config, route, &signature).await;
            assert!(reply.starts_with("HTTP/1.1 2"), "{route}: {reply}");
        }
    }

    /// What `handle_webhook_request` replies to a raw `request`.
    async fn request_reply(adapter: &WebhookAdapter, request: &str) -> String {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, peer) = listener.accept().await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();
        handle_webhook_request(
            server,
            peer,
            adapter.config.clone(),
            adapter.outbound_queue.clone(),
            adapter.inbound_tx.clone(),
            adapter.seen_deliveries.clone(),
            adapter.rate_windows.clone(),
        )
        .await
        .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        reply
    }

    fn signed_post(path: &str, secret: &str, body: &str, headers: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nX-Webhook-Signature: {}\r\n{headers}\r\n{body}",
            body.len(),
            sign(secret, body.as_bytes()),
        )
    }

    #[tokio::test]
    async fn empty_connection_and_unknown_path_do_not_queue_messages() {
        let config = config_with_route_secret("127.0.0.1", "route-fixture");
        let adapter = WebhookAdapter::new(config);
        let (sender, mut received) = tokio::sync::mpsc::channel(1);
        adapter.set_inbound_sender(sender).await;

        assert!(request_reply(&adapter, "").await.is_empty());
        let reply = request_reply(
            &adapter,
            "GET /elsewhere HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(reply.starts_with("HTTP/1.1 404 "), "{reply}");
        assert!(matches!(
            received.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert!(adapter.drain_outbound().await.is_empty());
    }

    #[tokio::test]
    async fn signed_simple_requests_forward_only_valid_payloads_within_the_body_limit() {
        let mut config = config_with_route_secret("127.0.0.1", "route-secret");
        config.max_body_bytes = 128;
        let adapter = WebhookAdapter::new(config);
        let (sender, mut received) = tokio::sync::mpsc::channel(8);
        adapter.set_inbound_sender(sender).await;
        let body = r#"{"chat_id":"fixture-chat","user_id":"fixture-user","text":"hello","metadata":{"count":2}}"#;
        let oversized_body = serde_json::json!({
            "chat_id": "fixture-chat",
            "text": "x".repeat(128)
        })
        .to_string();
        for (path, request_body, signing_secret, status, expected_body) in [
            (
                "/webhook",
                body,
                "route-secret",
                403,
                r#"{"error":"bad signature"}"#,
            ),
            ("/webhook", "{}", "global-secret", 400, "invalid payload"),
            (
                "/webhook",
                oversized_body.as_str(),
                "global-secret",
                413,
                r#"{"error":"body too large"}"#,
            ),
            ("/other", body, "global-secret", 404, ""),
            ("/webhook", body, "global-secret", 200, r#"{"status":"ok"}"#),
        ] {
            let request = signed_post(path, signing_secret, request_body, "");
            let reply = request_reply(&adapter, &request).await;
            assert!(reply.starts_with(&format!("HTTP/1.1 {status} ")), "{reply}");
            let (_, response_body) = reply.split_once("\r\n\r\n").expect("HTTP response body");
            if status == 400 {
                assert!(response_body.contains(expected_body), "{reply}");
            } else {
                assert_eq!(response_body, expected_body);
            }
            if status != 200 {
                assert!(matches!(
                    received.try_recv(),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                ));
            }
        }
        let payload = received.try_recv().expect("accepted payload");
        assert_eq!(payload.chat_id, "fixture-chat");
        assert_eq!(payload.user_id.as_deref(), Some("fixture-user"));
        assert_eq!(payload.text, "hello");
        assert_eq!(payload.metadata, serde_json::json!({"count": 2}));
        assert!(matches!(
            received.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn webhook_defaults_accept_a_signed_body_larger_than_one_read() {
        let signing_key = "webhook-fixture";
        let config: WebhookConfig =
            serde_json::from_value(serde_json::json!({"secret": signing_key})).unwrap();
        assert_eq!(config.host, "0.0.0.0");
        assert_eq!(config.port, 9000);
        assert_eq!(config.path, "/webhook");
        assert_eq!(config.rate_limit, 30);
        assert_eq!(config.max_body_bytes, 1_048_576);
        assert!(config.routes.is_empty());

        let adapter = WebhookAdapter::new(config);
        let (sender, mut received) = tokio::sync::mpsc::channel(1);
        adapter.set_inbound_sender(sender).await;
        let text = "Survey complete.\n".repeat(1024);
        let body = serde_json::json!({"chat_id": "croft-manor", "text": text}).to_string();
        let request = signed_post("/webhook", signing_key, &body, "");
        let reply = request_reply(&adapter, &request).await;
        assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
        assert!(reply.ends_with(r#"{"status":"ok"}"#), "{reply}");
        let payload = received.try_recv().expect("accepted payload");
        assert_eq!(payload.chat_id, "croft-manor");
        assert_eq!(payload.text, text);
    }

    #[tokio::test]
    async fn signed_route_requests_filter_events_deduplicate_and_share_the_rate_limit() {
        let mut config = config_with_route_secret("127.0.0.1", "route-secret");
        let route = config.routes.get_mut("open").expect("fixture route");
        route.prompt = Some("received {event} for {ticket.label}".into());
        route.event_types = vec!["created".into()];
        route.chat_id = Some("{ticket.id}".into());
        route.user_id = Some("{actor}".into());
        route.idempotency_header = Some("X-Fixture-Id".into());
        route.rate_limit = Some(1);
        let adapter = WebhookAdapter::new(config);
        let (sender, mut received) = tokio::sync::mpsc::channel(8);
        adapter.set_inbound_sender(sender).await;

        let request = signed_post("/webhook/open", "route-secret", "{\"event\":", "");
        let reply = request_reply(&adapter, &request).await;
        let (status, body) = reply.split_once("\r\n\r\n").expect("HTTP response body");
        assert!(status.starts_with("HTTP/1.1 400 "), "{reply}");
        assert!(body.contains("invalid payload"), "{reply}");
        assert!(matches!(
            received.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        let body =
            r#"{"event":"created","ticket":{"id":41,"label":"fixtures"},"actor":"reviewer"}"#;
        for (event, delivery_id, status, response_body) in [
            ("updated", "event-1", 202, r#"{"status":"ignored"}"#),
            ("CREATED", "event-1", 202, r#"{"status":"accepted"}"#),
            ("CREATED", "event-1", 202, r#"{"status":"duplicate"}"#),
            ("CREATED", "event-2", 429, r#"{"error":"rate limit"}"#),
        ] {
            let headers = format!("X-Webhook-Event: {event}\r\nX-Fixture-Id: {delivery_id}\r\n");
            let request = signed_post("/webhook/open", "route-secret", body, &headers);
            let reply = request_reply(&adapter, &request).await;
            assert!(reply.starts_with(&format!("HTTP/1.1 {status} ")), "{reply}");
            assert_eq!(
                reply.split_once("\r\n\r\n").expect("HTTP response body").1,
                response_body
            );
        }
        let payload = received.try_recv().expect("accepted event");
        assert_eq!(payload.chat_id, "41");
        assert_eq!(payload.user_id.as_deref(), Some("reviewer"));
        assert_eq!(payload.text, "received CREATED for fixtures");
        assert_eq!(
            payload.metadata,
            serde_json::from_str::<serde_json::Value>(body).expect("fixture metadata")
        );
        assert!(matches!(
            received.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    fn poll(headers: &str) -> String {
        format!("GET /webhook/outbound HTTP/1.1\r\n{headers}\r\n")
    }

    #[tokio::test]
    async fn route_with_no_limit_uses_the_event_from_the_body() {
        let signing_key = "route-fixture";
        let mut config = config_with_route_secret("127.0.0.1", signing_key);
        let route = config.routes.get_mut("open").unwrap();
        route.event_types = vec!["checked_in".into()];
        route.prompt = Some("{event_type} on {route_name}".into());
        route.rate_limit = Some(0);
        let adapter = WebhookAdapter::new(config);
        let (sender, mut received) = tokio::sync::mpsc::channel(1);
        adapter.set_inbound_sender(sender).await;

        let body = r#"{"type":"checked_in","chat_id":null,"user_id":true}"#;
        let request = signed_post("/webhooks/open", signing_key, body, "");
        let reply = request_reply(&adapter, &request).await;
        assert!(reply.starts_with("HTTP/1.1 202 "), "{reply}");
        assert!(reply.ends_with(r#"{"status":"accepted"}"#), "{reply}");
        let payload = received.try_recv().expect("accepted event");
        assert_eq!(payload.chat_id, "open");
        assert_eq!(payload.user_id.as_deref(), Some("true"));
        assert_eq!(payload.text, "checked_in on open");
        assert!(adapter.rate_windows.read().await.is_empty());
    }

    /// Polling the outbound queue drains it, so it needs the global secret on every bind.
    #[tokio::test]
    async fn outbound_poll_needs_the_global_secret() {
        for host in ["0.0.0.0", "127.0.0.1"] {
            let config = config_with_route_secret(host, "route-secret");
            let adapter = WebhookAdapter::new(config);
            adapter.send_message("chat-1", "reply", None).await.unwrap();
            for headers in [
                String::new(),
                "X-Webhook-Signature: 00\r\n".to_string(),
                format!("X-Webhook-Signature: {}\r\n", sign("route-secret", b"")),
            ] {
                let reply = request_reply(&adapter, &poll(&headers)).await;
                assert!(
                    reply.starts_with("HTTP/1.1 403"),
                    "{host} {headers}: {reply}"
                );
                assert_eq!(adapter.outbound_queue.read().await.len(), 1);
            }

            let signed = format!("X-Webhook-Signature: {}\r\n", sign("global-secret", b""));
            let reply = request_reply(&adapter, &poll(&signed)).await;
            assert!(reply.starts_with("HTTP/1.1 200"), "{host}: {reply}");
            assert!(reply.contains(r#""text":"reply""#), "{host}: {reply}");
            assert!(adapter.drain_outbound().await.is_empty(), "{host}");
        }
    }

    /// A loopback test bind on the INSECURE_NO_AUTH global secret polls without a signature.
    #[tokio::test]
    async fn outbound_poll_on_a_loopback_sentinel_bind_needs_no_signature() {
        let mut config = config_with_route_secret("127.0.0.1", "route-secret");
        config.secret = INSECURE_NO_AUTH.into();
        validate(&config).unwrap();
        let adapter = WebhookAdapter::new(config);
        adapter.send_message("chat-1", "reply", None).await.unwrap();
        let reply = request_reply(&adapter, &poll("")).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(reply.contains(r#""text":"reply""#), "{reply}");
        assert!(adapter.drain_outbound().await.is_empty());
    }

    #[tokio::test]
    async fn signed_delivery_routes_queue_only_events_with_a_resolved_chat() {
        let cases = [
            (
                "configured",
                serde_json::json!("chat-{payload.user}"),
                Some("unused-fallback"),
                Some("chat-a"),
            ),
            ("numeric", serde_json::json!(12), None, Some("12")),
            ("boolean", serde_json::json!(true), None, Some("true")),
            (
                "fallback",
                serde_json::Value::Null,
                Some("fallback-{payload.user}"),
                Some("fallback-a"),
            ),
            ("missing", serde_json::json!("  "), None, None),
        ];
        let mut config = config_with_route_secret("127.0.0.1", "route-secret");
        let mut route = config.routes.remove("open").unwrap();
        route.prompt = Some("{payload.user} matched {payload.other}".into());
        route.deliver = Some("fixture-platform".into());
        route.deliver_only = true;
        for (name, extra, fallback, _) in &cases {
            route.chat_id = fallback.map(str::to_string);
            route.deliver_extra.insert("chat_id".into(), extra.clone());
            config.routes.insert((*name).into(), route.clone());
        }
        let adapter = WebhookAdapter::new(config);
        let (sender, mut received) = tokio::sync::mpsc::channel(4);
        adapter.set_inbound_sender(sender).await;

        let body = r#"{"payload":{"user":"a","other":"b"}}"#;
        for (name, _, _, expected_chat) in cases {
            let request = signed_post(&format!("/webhook/{name}"), "route-secret", body, "");
            let reply = request_reply(&adapter, &request).await;
            let (status, answer) = reply.split_once("\r\n\r\n").unwrap();
            let outbound = adapter.drain_outbound().await;
            if let Some(chat) = expected_chat {
                assert!(status.starts_with("HTTP/1.1 200 "), "{reply}");
                assert_eq!(answer, r#"{"status":"delivered"}"#);
                assert_eq!(outbound.len(), 1);
                assert_eq!(outbound[0].platform.as_deref(), Some("fixture-platform"));
                assert_eq!(outbound[0].chat_id, chat);
                assert_eq!(outbound[0].text, "a matched b");
            } else {
                assert!(status.starts_with("HTTP/1.1 502 "), "{reply}");
                assert_eq!(answer, r#"{"error":"missing delivery chat_id"}"#);
                assert!(outbound.is_empty());
            }
        }
        assert!(matches!(
            received.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn image_marker_message_with_caption() {
        let marker = image_marker_message("https://cdn.example.com/a.png", Some("Diagram"));
        assert_eq!(
            marker,
            "[image] https://cdn.example.com/a.png | caption=Diagram"
        );
    }

    #[tokio::test]
    async fn adapter_queues_edited_text_files_and_images_in_order() {
        let config = config_with_route_secret("127.0.0.1", "route-fixture");
        let adapter = WebhookAdapter::new(config);
        adapter
            .edit_message("workshop", "first-message", "Schedule updated")
            .await
            .unwrap();
        adapter
            .send_file("workshop", "schedule.txt", Some("Final"))
            .await
            .unwrap();
        adapter
            .send_file("workshop", "rooms.txt", None)
            .await
            .unwrap();
        adapter
            .send_image_url("workshop", "https://example.com/rooms.png", Some("Map"))
            .await
            .unwrap();

        let messages = adapter.drain_outbound().await;
        let queued: Vec<_> = messages
            .iter()
            .map(|message| {
                (
                    message.platform.as_deref(),
                    message.chat_id.as_str(),
                    message.text.as_str(),
                )
            })
            .collect();
        assert_eq!(
            queued,
            [
                (None, "workshop", "Schedule updated"),
                (None, "workshop", "[file:schedule.txt] Final"),
                (None, "workshop", "[file:rooms.txt]"),
                (
                    None,
                    "workshop",
                    "[image] https://example.com/rooms.png | caption=Map"
                ),
            ]
        );
    }

    #[test]
    fn image_marker_message_without_caption() {
        let marker = image_marker_message("https://cdn.example.com/a.png", Some("   "));
        assert_eq!(marker, "[image] https://cdn.example.com/a.png");
    }
}
