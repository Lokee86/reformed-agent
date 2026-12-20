//! Delivery queue and router for deferred platform sends.
//!
//! Provides a `DeliveryQueue` for queuing messages, a `DeliveryTarget`
//! for specifying where messages should be routed, and a `DeliveryRouter`
//! that holds registered adapters and dispatches messages accordingly.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

use crate::media::validate_media_delivery_path;
use hermes_core::errors::{GatewayError, SendErrorKind};
use hermes_core::traits::{PlatformAdapter, SendMessageOptions};

/// Cap before gateway-level truncation for adapters that cannot split long text.
pub(crate) const MAX_PLATFORM_OUTPUT: usize = 4000;
static AUDIT_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const DEAD_TARGETS_FILE: &str = "dead_targets.json";

pub(crate) fn prepare_platform_message_for_adapter<'a>(
    adapter: &dyn PlatformAdapter,
    message: &'a str,
    audit_label: Option<&str>,
) -> Result<Cow<'a, str>, GatewayError> {
    prepare_platform_message_for_adapter_at(
        adapter,
        message,
        audit_label,
        &hermes_config::hermes_home(),
    )
}

fn prepare_platform_message_for_adapter_at<'a>(
    adapter: &dyn PlatformAdapter,
    message: &'a str,
    audit_label: Option<&str>,
    hermes_home: &Path,
) -> Result<Cow<'a, str>, GatewayError> {
    let original_chars = message.chars().count();
    if original_chars <= MAX_PLATFORM_OUTPUT {
        return Ok(Cow::Borrowed(message));
    }

    let platform = adapter.platform_name();
    let label = sanitized_audit_label(audit_label, platform);
    if adapter.splits_long_messages() {
        match save_full_platform_output_at(message, &label, hermes_home) {
            Ok(saved_path) => {
                let path = saved_path.display().to_string();
                info!(
                    platform,
                    path,
                    chars = original_chars,
                    "Preserved long platform output for chunking adapter"
                );
            }
            Err(err) => {
                warn!(
                    platform,
                    error = %err,
                    chars = original_chars,
                    "Failed to save long platform output audit copy; delivering full content"
                );
            }
        }
        return Ok(Cow::Borrowed(message));
    }

    let saved_path = save_full_platform_output_at(message, &label, hermes_home).map_err(|err| {
        GatewayError::SendFailed(format!(
            "Failed to save full platform output before truncation: {err}"
        ))
    })?;
    let path = saved_path.display().to_string();
    let footer = format!("\n\n... [truncated, full output saved to {path}]");
    let visible = MAX_PLATFORM_OUTPUT.saturating_sub(footer.chars().count());
    let mut truncated = message.chars().take(visible).collect::<String>();
    truncated.push_str(&footer);
    let delivered_chars = truncated.chars().count();
    info!(
        platform,
        path,
        original_chars,
        delivered_chars,
        "Truncated long platform output for non-chunking adapter"
    );
    Ok(Cow::Owned(truncated))
}

fn save_full_platform_output_at(
    content: &str,
    label: &str,
    hermes_home: &Path,
) -> std::io::Result<PathBuf> {
    let output_dir = hermes_home.join("cron").join("output");
    std::fs::create_dir_all(&output_dir)?;
    let now_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let sequence = AUDIT_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let path = output_dir.join(format!(
        "{}_{}_{}_{}.txt",
        label,
        now_millis,
        std::process::id(),
        sequence
    ));
    std::fs::write(&path, content)?;
    Ok(path)
}

fn sanitized_audit_label(label: Option<&str>, fallback: &str) -> String {
    let raw = label
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback);
    let mut sanitized = String::with_capacity(raw.len().min(64));
    for ch in raw.chars().take(64) {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            sanitized.push(ch);
        } else if !sanitized.ends_with('_') {
            sanitized.push('_');
        }
    }
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "platform-output".to_string()
    } else {
        trimmed.to_string()
    }
}

// ---------------------------------------------------------------------------
// DeadTargetRegistry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DeadTargetEntry {
    platform: String,
    chat_id: String,
    reason: String,
    marked_at_unix: u64,
}

/// Persistent, best-effort registry of delivery targets that a platform has
/// confirmed unreachable, such as deleted groups or blocked bots.
#[derive(Clone)]
pub struct DeadTargetRegistry {
    path: PathBuf,
    entries: Arc<std::sync::Mutex<HashMap<String, DeadTargetEntry>>>,
}

impl DeadTargetRegistry {
    pub fn new() -> Self {
        Self::with_path(
            hermes_config::hermes_home()
                .join("gateway")
                .join(DEAD_TARGETS_FILE),
        )
    }

    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = load_dead_targets(&path);
        Self {
            path,
            entries: Arc::new(std::sync::Mutex::new(entries)),
        }
    }

    pub fn is_dead_error_kind(kind: SendErrorKind) -> bool {
        matches!(kind, SendErrorKind::Forbidden | SendErrorKind::NotFound)
    }

    pub fn is_dead(&self, platform: &str, chat_id: &str) -> bool {
        let key = dead_target_key(platform, chat_id);
        self.entries
            .lock()
            .map(|entries| entries.contains_key(&key))
            .unwrap_or(false)
    }

    pub fn mark_dead(&self, platform: &str, chat_id: &str, reason: impl Into<String>) -> bool {
        let key = dead_target_key(platform, chat_id);
        let entry = DeadTargetEntry {
            platform: normalize_platform(platform),
            chat_id: chat_id.trim().to_string(),
            reason: reason.into().chars().take(240).collect(),
            marked_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        };
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        let inserted = entries.insert(key.clone(), entry).is_none();
        flush_dead_targets(&self.path, &entries);
        if inserted {
            warn!(
                target = %key,
                "Marked delivery target as confirmed dead; future deliveries will be skipped"
            );
        }
        inserted
    }

    pub fn clear(&self, platform: &str, chat_id: &str) -> bool {
        let key = dead_target_key(platform, chat_id);
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        let removed = entries.remove(&key).is_some();
        if removed {
            flush_dead_targets(&self.path, &entries);
            info!(
                target = %key,
                "Cleared confirmed-dead delivery target after successful send"
            );
        }
        removed
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for DeadTargetRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn dead_target_key(platform: &str, chat_id: &str) -> String {
    format!("{}:{}", normalize_platform(platform), chat_id.trim())
}

fn load_dead_targets(path: &Path) -> HashMap<String, DeadTargetEntry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str::<HashMap<String, DeadTargetEntry>>(&text).unwrap_or_default()
}

fn flush_dead_targets(path: &Path, entries: &HashMap<String, DeadTargetEntry>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if let Err(err) = std::fs::create_dir_all(parent) {
        debug!(path = %parent.display(), error = %err, "Failed to create dead-target registry directory");
        return;
    }
    let bytes =
        serde_json::to_vec_pretty(entries).expect("DeadTargetEntry serialization is infallible");
    if let Err(err) = hermes_config::atomic_write_bytes(path, &bytes) {
        debug!(path = %path.display(), error = %err, "Failed to write dead-target registry");
    }
}

fn is_thread_or_message_not_found(error_text: &str) -> bool {
    let lower = error_text.to_ascii_lowercase();
    lower.contains("thread not found")
        || lower.contains("topic_deleted")
        || lower.contains("message to reply not found")
        || lower.contains("message to edit not found")
        || lower.contains("message_id_invalid")
}

fn dead_target_reason_from_error(error: &GatewayError) -> Option<String> {
    let rendered = error.to_string();
    if is_thread_or_message_not_found(&rendered) {
        return None;
    }
    let kind = error.send_error_kind();
    DeadTargetRegistry::is_dead_error_kind(kind).then(|| format!("{kind}: {rendered}"))
}

// ---------------------------------------------------------------------------
// DeliveryItem
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DeliveryItem {
    pub platform: String,
    pub chat_id: String,
    pub text: String,
}

// ---------------------------------------------------------------------------
// DeliveryQueue
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct DeliveryQueue {
    queue: Arc<std::sync::Mutex<VecDeque<DeliveryItem>>>,
}

impl DeliveryQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue(&self, item: DeliveryItem) {
        if let Ok(mut q) = self.queue.lock() {
            q.push_back(item);
        }
    }

    pub fn dequeue(&self) -> Option<DeliveryItem> {
        self.queue.lock().ok().and_then(|mut q| q.pop_front())
    }

    pub fn len(&self) -> usize {
        self.queue.lock().map(|q| q.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ---------------------------------------------------------------------------
// DeliveryTarget
// ---------------------------------------------------------------------------

/// Source information used when resolving an `origin` delivery target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryOrigin {
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
}

impl DeliveryOrigin {
    pub fn new(platform: impl Into<String>, chat_id: impl Into<String>) -> Self {
        Self {
            platform: platform.into(),
            chat_id: chat_id.into(),
            thread_id: None,
        }
    }

    pub fn with_thread(
        platform: impl Into<String>,
        chat_id: impl Into<String>,
        thread_id: impl Into<String>,
    ) -> Self {
        Self {
            platform: platform.into(),
            chat_id: chat_id.into(),
            thread_id: Some(thread_id.into()),
        }
    }
}

/// Specifies where a message should be delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryTarget {
    /// Normalized platform name (`local`, `telegram`, `discord`, ...).
    pub platform: String,
    /// Platform channel/chat identifier. `None` means the platform home target.
    pub chat_id: Option<String>,
    /// Optional thread/topic identifier for platforms that support threaded sends.
    pub thread_id: Option<String>,
    /// True when this target was parsed from `origin`.
    pub is_origin: bool,
    /// True when a chat/channel id was explicitly supplied in the target string.
    pub is_explicit: bool,
}

impl DeliveryTarget {
    pub fn local() -> Self {
        Self {
            platform: "local".to_string(),
            chat_id: None,
            thread_id: None,
            is_origin: false,
            is_explicit: false,
        }
    }

    pub fn origin_fallback() -> Self {
        Self {
            is_origin: true,
            ..Self::local()
        }
    }

    pub fn platform_home(name: impl AsRef<str>) -> Self {
        Self {
            platform: normalize_platform(name.as_ref()),
            chat_id: None,
            thread_id: None,
            is_origin: false,
            is_explicit: false,
        }
    }

    pub fn platform_chat(name: impl AsRef<str>, chat_id: impl Into<String>) -> Self {
        Self {
            platform: normalize_platform(name.as_ref()),
            chat_id: Some(chat_id.into()),
            thread_id: None,
            is_origin: false,
            is_explicit: true,
        }
    }

    pub fn platform_thread(
        name: impl AsRef<str>,
        chat_id: impl Into<String>,
        thread_id: impl Into<String>,
    ) -> Self {
        Self {
            platform: normalize_platform(name.as_ref()),
            chat_id: Some(chat_id.into()),
            thread_id: Some(thread_id.into()),
            is_origin: false,
            is_explicit: true,
        }
    }

    pub fn parse(target_str: &str) -> Self {
        Self::parse_with_origin(target_str, None)
    }

    pub fn parse_with_origin(target_str: &str, origin: Option<&DeliveryOrigin>) -> Self {
        let trimmed = target_str.trim();
        if trimmed.eq_ignore_ascii_case("origin") {
            return origin.map_or_else(Self::origin_fallback, |origin| Self {
                platform: normalize_platform(&origin.platform),
                chat_id: Some(origin.chat_id.clone()),
                thread_id: origin.thread_id.clone(),
                is_origin: true,
                is_explicit: false,
            });
        }

        if trimmed.eq_ignore_ascii_case("local") || trimmed.is_empty() {
            return Self::local();
        }

        if let Some((platform_raw, rest)) = trimmed.split_once(':') {
            let platform = normalize_platform(platform_raw);
            if !is_known_platform(&platform) {
                return Self::local();
            }

            let mut parts = rest.splitn(2, ':');
            let chat_id = parts.next().map(str::trim).filter(|s| !s.is_empty());
            let thread_id = parts.next().map(str::trim).filter(|s| !s.is_empty());

            return match (chat_id, thread_id) {
                (Some(chat_id), Some(thread_id)) => {
                    Self::platform_thread(platform, chat_id.to_string(), thread_id.to_string())
                }
                (Some(chat_id), None) => Self::platform_chat(platform, chat_id.to_string()),
                (None, _) => Self::platform_home(platform),
            };
        }

        let platform = normalize_platform(trimmed);
        if is_known_platform(&platform) {
            Self::platform_home(platform)
        } else {
            Self::local()
        }
    }

    pub fn is_local(&self) -> bool {
        self.platform == "local"
    }

    pub fn target_label(&self) -> String {
        if self.is_origin {
            return "origin".to_string();
        }
        if self.is_local() {
            return "local".to_string();
        }
        match (&self.chat_id, &self.thread_id) {
            (Some(chat_id), Some(thread_id)) => {
                format!("{}:{}:{}", self.platform, chat_id, thread_id)
            }
            (Some(chat_id), None) => format!("{}:{}", self.platform, chat_id),
            (None, _) => self.platform.clone(),
        }
    }
}

impl fmt::Display for DeliveryTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.target_label())
    }
}

fn normalize_platform(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('-', "_")
}

fn is_known_platform(name: &str) -> bool {
    matches!(
        name,
        "local"
            | "telegram"
            | "discord"
            | "slack"
            | "whatsapp"
            | "signal"
            | "matrix"
            | "mattermost"
            | "dingtalk"
            | "feishu"
            | "wecom"
            | "wecom_callback"
            | "weixin"
            | "qqbot"
            | "qq"
            | "bluebubbles"
            | "email"
            | "sms"
            | "homeassistant"
            | "ntfy"
            | "api_server"
            | "webhook"
    )
}

/// Parse a target string into a `DeliveryTarget`.
///
/// Supported formats:
/// - `"origin"` -> local fallback unless origin metadata is supplied
/// - `"local"` -> local queue
/// - `"telegram:12345"` -> explicit Telegram chat
/// - `"discord"` -> Discord home target
/// - `"slack:C123ABC:thread123"` -> explicit Slack channel/thread
pub fn parse_target(target_str: &str) -> DeliveryTarget {
    DeliveryTarget::parse(target_str)
}

/// Parse a target string and resolve `origin` using explicit source metadata.
pub fn parse_target_with_origin(
    target_str: &str,
    origin: Option<&DeliveryOrigin>,
) -> DeliveryTarget {
    DeliveryTarget::parse_with_origin(target_str, origin)
}

// ---------------------------------------------------------------------------
// DeliveryRouter
// ---------------------------------------------------------------------------

/// Routes messages to registered platform adapters based on delivery targets.
pub struct DeliveryRouter {
    adapters: RwLock<HashMap<String, Arc<dyn PlatformAdapter>>>,
    fallback_queue: DeliveryQueue,
    dead_targets: DeadTargetRegistry,
}

impl DeliveryRouter {
    pub fn new() -> Self {
        Self::with_dead_target_registry(DeadTargetRegistry::new())
    }

    pub fn with_dead_target_registry(dead_targets: DeadTargetRegistry) -> Self {
        Self {
            adapters: RwLock::new(HashMap::new()),
            fallback_queue: DeliveryQueue::new(),
            dead_targets,
        }
    }

    /// Register a platform adapter with the router.
    pub async fn register_adapter(&self, name: &str, adapter: Arc<dyn PlatformAdapter>) {
        let mut adapters = self.adapters.write().await;
        adapters.insert(name.to_string(), adapter);
        debug!(platform = name, "Registered adapter in delivery router");
    }

    /// Unregister a platform adapter.
    pub async fn unregister_adapter(&self, name: &str) -> bool {
        let mut adapters = self.adapters.write().await;
        adapters.remove(name).is_some()
    }

    /// List all registered adapter names.
    pub async fn registered_adapters(&self) -> Vec<String> {
        let adapters = self.adapters.read().await;
        adapters.keys().cloned().collect()
    }

    /// Route a delivery to the appropriate target.
    ///
    /// - `origin` targets use explicit origin args when supplied, otherwise their parsed source.
    /// - `local` targets enqueue to the fallback queue for internal processing.
    /// - Platform targets with explicit chat IDs send directly to the named adapter.
    pub async fn route_delivery(
        &self,
        target: &DeliveryTarget,
        message: &str,
        origin_platform: Option<&str>,
        origin_chat_id: Option<&str>,
    ) -> Result<(), GatewayError> {
        let platform_name = origin_platform
            .filter(|_| target.is_origin)
            .unwrap_or(target.platform.as_str());
        let chat_id = origin_chat_id
            .filter(|_| target.is_origin)
            .or(target.chat_id.as_deref());

        if platform_name == "local" {
            self.enqueue_local(message);
            return Ok(());
        }

        if let Some(chat_id) = chat_id {
            self.send_to_platform(
                platform_name,
                chat_id,
                message,
                SendMessageOptions {
                    thread_id: target.thread_id.clone(),
                    explicit_chat_id: target.is_explicit,
                    notify: false,
                    non_conversational: false,
                    delivery_audit_label: None,
                },
            )
            .await
        } else {
            Err(GatewayError::SendFailed(format!(
                "Delivery target '{}' has no chat_id/home channel configured",
                target
            )))
        }
    }

    fn enqueue_local(&self, message: &str) {
        self.fallback_queue.enqueue(DeliveryItem {
            platform: "local".to_string(),
            chat_id: "local".to_string(),
            text: message.to_string(),
        });
        debug!("Message enqueued to local delivery queue");
    }

    /// Send a message to a specific platform adapter.
    async fn send_to_platform(
        &self,
        platform_name: &str,
        chat_id: &str,
        message: &str,
        options: SendMessageOptions,
    ) -> Result<(), GatewayError> {
        if self.dead_targets.is_dead(platform_name, chat_id) {
            info!(
                platform = platform_name,
                chat_id = chat_id,
                "Skipping delivery to confirmed-dead target"
            );
            return Ok(());
        }

        let adapters = self.adapters.read().await;
        match adapters.get(platform_name) {
            Some(adapter) => {
                if !adapter.is_running() {
                    warn!(
                        platform = platform_name,
                        "Adapter is not running, attempting delivery anyway"
                    );
                }
                let message = prepare_platform_message_for_adapter(
                    adapter.as_ref(),
                    message,
                    options.delivery_audit_label.as_deref(),
                )?;
                let result = adapter
                    .send_message_with_options(chat_id, message.as_ref(), None, options)
                    .await;
                match result {
                    Ok(()) => {
                        self.dead_targets.clear(platform_name, chat_id);
                        Ok(())
                    }
                    Err(err) => {
                        if let Some(reason) = dead_target_reason_from_error(&err) {
                            self.dead_targets.mark_dead(platform_name, chat_id, reason);
                        }
                        Err(err)
                    }
                }
            }
            None => {
                error!(
                    platform = platform_name,
                    "No adapter registered for platform"
                );
                self.fallback_queue.enqueue(DeliveryItem {
                    platform: platform_name.to_string(),
                    chat_id: chat_id.to_string(),
                    text: message.to_string(),
                });
                Err(GatewayError::SendFailed(format!(
                    "No adapter registered for platform '{}'",
                    platform_name
                )))
            }
        }
    }

    /// Route a file delivery to the appropriate target.
    pub async fn route_file_delivery(
        &self,
        target: &DeliveryTarget,
        file_path: &str,
        caption: Option<&str>,
        origin_platform: Option<&str>,
        origin_chat_id: Option<&str>,
    ) -> Result<(), GatewayError> {
        let platform_name = origin_platform
            .filter(|_| target.is_origin)
            .unwrap_or(target.platform.as_str());
        let chat_id = origin_chat_id
            .filter(|_| target.is_origin)
            .or(target.chat_id.as_deref());

        if platform_name == "local" {
            debug!("File delivery to local is not supported, queueing as text");
            let msg = format!(
                "[file:{}]{}",
                file_path,
                caption.map(|c| format!(" {c}")).unwrap_or_default()
            );
            self.enqueue_local(&msg);
            return Ok(());
        }

        let chat_id = chat_id.ok_or_else(|| {
            GatewayError::SendFailed(format!(
                "File delivery target '{}' has no chat_id/home channel configured",
                target
            ))
        })?;

        let validated_path = validate_media_delivery_path(file_path).ok_or_else(|| {
            GatewayError::SendFailed("Refusing to deliver unsafe local file path".to_string())
        })?;
        let validated_path = validated_path.to_str().ok_or_else(|| {
            GatewayError::SendFailed("Refusing to deliver non-UTF-8 local file path".to_string())
        })?;

        let adapters = self.adapters.read().await;
        match adapters.get(platform_name) {
            Some(adapter) => {
                if self.dead_targets.is_dead(platform_name, chat_id) {
                    info!(
                        platform = platform_name,
                        chat_id = chat_id,
                        "Skipping file delivery to confirmed-dead target"
                    );
                    return Ok(());
                }
                let result = adapter
                    .send_file_with_options(
                        chat_id,
                        validated_path,
                        caption,
                        SendMessageOptions {
                            thread_id: target.thread_id.clone(),
                            explicit_chat_id: target.is_explicit,
                            notify: false,
                            non_conversational: false,
                            delivery_audit_label: None,
                        },
                    )
                    .await;
                match result {
                    Ok(()) => {
                        self.dead_targets.clear(platform_name, chat_id);
                        Ok(())
                    }
                    Err(err) => {
                        if let Some(reason) = dead_target_reason_from_error(&err) {
                            self.dead_targets.mark_dead(platform_name, chat_id, reason);
                        }
                        Err(err)
                    }
                }
            }
            None => Err(GatewayError::SendFailed(format!(
                "No adapter registered for platform '{}'",
                platform_name
            ))),
        }
    }

    /// Access the fallback queue for local/unroutable messages.
    pub fn fallback_queue(&self) -> &DeliveryQueue {
        &self.fallback_queue
    }
}

impl Default for DeliveryRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hermes_core::traits::ParseMode;
    use std::sync::Mutex;

    struct FileRecordingAdapter {
        files: Arc<Mutex<Vec<String>>>,
    }

    type RecordedMessage = (String, String, Option<String>, bool);

    #[derive(Default)]
    struct MessageRecordingAdapter {
        messages: Arc<Mutex<Vec<RecordedMessage>>>,
        splits_long_messages: bool,
        stopped: bool,
        failure: Option<DeliveryFailure>,
    }

    struct DeliveryFailure {
        calls: Arc<Mutex<Vec<String>>>,
        error_text: &'static str,
    }

    impl MessageRecordingAdapter {
        fn failing(calls: Arc<Mutex<Vec<String>>>, error_text: &'static str) -> Self {
            Self {
                failure: Some(DeliveryFailure { calls, error_text }),
                ..Self::default()
            }
        }

        fn check_delivery(&self, chat_id: &str) -> Result<(), GatewayError> {
            if let Some(failure) = &self.failure {
                failure.calls.lock().unwrap().push(chat_id.to_string());
                return Err(GatewayError::SendFailed(failure.error_text.to_string()));
            }
            Ok(())
        }
    }

    #[async_trait]
    impl PlatformAdapter for FileRecordingAdapter {
        async fn start(&self) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn send_message(
            &self,
            _chat_id: &str,
            _text: &str,
            _parse_mode: Option<ParseMode>,
        ) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn edit_message(
            &self,
            _chat_id: &str,
            _message_id: &str,
            _text: &str,
        ) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn send_file(
            &self,
            _chat_id: &str,
            file_path: &str,
            _caption: Option<&str>,
        ) -> Result<(), GatewayError> {
            self.files.lock().unwrap().push(file_path.to_string());
            Ok(())
        }

        fn is_running(&self) -> bool {
            true
        }

        fn platform_name(&self) -> &str {
            "test"
        }
    }

    #[async_trait]
    impl PlatformAdapter for MessageRecordingAdapter {
        async fn start(&self) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn send_message(
            &self,
            chat_id: &str,
            text: &str,
            parse_mode: Option<ParseMode>,
        ) -> Result<(), GatewayError> {
            self.send_message_with_options(chat_id, text, parse_mode, SendMessageOptions::default())
                .await
        }

        async fn send_message_with_options(
            &self,
            chat_id: &str,
            text: &str,
            _parse_mode: Option<ParseMode>,
            options: SendMessageOptions,
        ) -> Result<(), GatewayError> {
            self.check_delivery(chat_id)?;
            self.messages.lock().unwrap().push((
                chat_id.to_string(),
                text.to_string(),
                options.thread_id,
                options.explicit_chat_id,
            ));
            Ok(())
        }

        async fn edit_message(
            &self,
            _chat_id: &str,
            _message_id: &str,
            _text: &str,
        ) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn send_file(
            &self,
            chat_id: &str,
            _file_path: &str,
            _caption: Option<&str>,
        ) -> Result<(), GatewayError> {
            self.check_delivery(chat_id)
        }

        fn is_running(&self) -> bool {
            !self.stopped
        }

        fn splits_long_messages(&self) -> bool {
            self.splits_long_messages
        }

        fn platform_name(&self) -> &str {
            if self.failure.is_some() {
                "telegram"
            } else {
                "ntfy"
            }
        }
    }

    #[test]
    fn prepare_platform_message_truncates_and_saves_for_non_chunking_adapter() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = MessageRecordingAdapter::default();
        let content = "🙂".repeat(MAX_PLATFORM_OUTPUT + 1200);

        let prepared = prepare_platform_message_for_adapter_at(
            &adapter,
            &content,
            Some("job/unsafe label"),
            tmp.path(),
        )
        .expect("prepare");

        let (visible, footer) = prepared.split_once("\n\n").expect("truncation footer");
        assert_eq!(prepared.chars().count(), MAX_PLATFORM_OUTPUT);
        assert!(content.starts_with(visible));
        let saved: Vec<_> = std::fs::read_dir(tmp.path().join("cron").join("output"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert!(saved[0]
            .file_name()
            .to_string_lossy()
            .starts_with("job_unsafe_label_"));
        assert_eq!(
            footer,
            format!(
                "... [truncated, full output saved to {}]",
                saved[0].path().display()
            )
        );
        assert_eq!(std::fs::read_to_string(saved[0].path()).unwrap(), content);
    }

    #[test]
    fn prepare_platform_message_preserves_and_saves_for_chunking_adapter() {
        let tmp = tempfile::tempdir().unwrap();
        let adapter = MessageRecordingAdapter {
            splits_long_messages: true,
            ..MessageRecordingAdapter::failing(Arc::default(), "fixture send unavailable")
        };
        let content = "x".repeat(MAX_PLATFORM_OUTPUT + 1200);

        let prepared =
            prepare_platform_message_for_adapter_at(&adapter, &content, None, tmp.path())
                .expect("prepare");

        assert_eq!(prepared.as_ref(), content);
        let saved: Vec<_> = std::fs::read_dir(tmp.path().join("cron").join("output"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert!(saved[0]
            .file_name()
            .to_string_lossy()
            .starts_with("telegram_"));
        assert_eq!(std::fs::read_to_string(saved[0].path()).unwrap(), content);
    }

    #[test]
    fn long_output_is_only_deliverable_without_an_audit_copy_if_it_can_be_chunked() {
        let home = tempfile::tempdir().unwrap();
        let blocked = home.path().join("cron");
        std::fs::write(&blocked, "occupied").unwrap();
        let mut adapter = MessageRecordingAdapter {
            splits_long_messages: true,
            ..MessageRecordingAdapter::default()
        };
        let content = "draft page\n".repeat(MAX_PLATFORM_OUTPUT);

        let prepared =
            prepare_platform_message_for_adapter_at(&adapter, &content, None, home.path()).unwrap();
        assert_eq!(prepared.as_ref(), content);

        adapter.splits_long_messages = false;
        let error = prepare_platform_message_for_adapter_at(&adapter, &content, None, home.path())
            .unwrap_err();
        assert!(matches!(
            error,
            GatewayError::SendFailed(message)
                if message.starts_with("Failed to save full platform output before truncation:")
        ));
        assert_eq!(std::fs::read_to_string(blocked).unwrap(), "occupied");
    }

    #[test]
    fn save_full_platform_output_uses_unique_paths_for_same_label() {
        let tmp = tempfile::tempdir().unwrap();

        let first = save_full_platform_output_at("first", "same-job", tmp.path()).unwrap();
        let second = save_full_platform_output_at("second", "same-job", tmp.path()).unwrap();

        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "second");
    }

    #[test]
    fn dead_target_registry_persists_and_clears() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("dead_targets.json");
        let registry = DeadTargetRegistry::with_path(&path);

        assert!(registry.is_empty());
        assert!(registry.mark_dead("Telegram", "123", "forbidden"));
        assert!(registry.is_dead("telegram", "123"));
        assert!(!registry.mark_dead("telegram", "123", "forbidden again"));

        let reloaded = DeadTargetRegistry::with_path(&path);
        assert!(reloaded.is_dead("telegram", "123"));
        assert!(reloaded.clear("telegram", "123"));
        assert!(!reloaded.is_dead("telegram", "123"));
    }

    #[cfg(unix)]
    #[test]
    fn dead_target_registry_writes_through_a_symlink_and_keeps_it() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("dotfiles").join("dead_targets.json");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        let link = tmp.path().join("dead_targets.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(DeadTargetRegistry::with_path(&link).mark_dead("telegram", "123", "forbidden"));

        assert!(link.is_symlink(), "the registry link was replaced");
        assert!(DeadTargetRegistry::with_path(&real).is_dead("telegram", "123"));
    }

    #[test]
    fn dead_target_registry_corrupt_store_degrades_to_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("dead_targets.json");
        std::fs::write(&path, "{not json").unwrap();

        let registry = DeadTargetRegistry::with_path(&path);

        assert!(registry.is_empty());
    }

    #[test]
    fn dead_target_registry_keeps_in_memory_state_when_a_write_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let blocked_parent = tmp.path().join("file");
        std::fs::write(&blocked_parent, b"keep the file").unwrap();
        let blocked_target = tmp.path().join("directory");
        std::fs::create_dir(&blocked_target).unwrap();
        let sentinel = blocked_target.join("sentinel");
        std::fs::write(&sentinel, b"keep the directory").unwrap();

        for path in [blocked_parent.join("dead_targets.json"), blocked_target] {
            let registry = DeadTargetRegistry::with_path(path);
            assert!(registry.mark_dead("telegram", "123", "forbidden"));
            assert!(registry.is_dead("telegram", "123"));
            assert!(registry.clear("telegram", "123"));
            assert!(registry.is_empty());
        }
        assert_eq!(std::fs::read(&blocked_parent).unwrap(), b"keep the file");
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep the directory");
    }

    #[test]
    fn dead_target_reason_excludes_thread_not_found() {
        let err = GatewayError::SendFailed("Bad Request: thread not found".to_string());
        assert!(dead_target_reason_from_error(&err).is_none());

        let err = GatewayError::SendFailed("Forbidden: bot was blocked by the user".to_string());
        assert!(dead_target_reason_from_error(&err)
            .expect("dead target")
            .contains("forbidden"));
    }

    #[test]
    fn test_parse_target_origin() {
        let target = parse_target("origin");
        assert_eq!(target.platform, "local");
        assert!(target.is_origin);
        assert_eq!(target.to_string(), "origin");

        let origin = DeliveryOrigin::with_thread("TELEGRAM", "789", "42");
        let resolved = parse_target_with_origin("ORIGIN", Some(&origin));
        assert_eq!(resolved.platform, "telegram");
        assert_eq!(resolved.chat_id.as_deref(), Some("789"));
        assert_eq!(resolved.thread_id.as_deref(), Some("42"));
        assert!(resolved.is_origin);
    }

    #[test]
    fn test_parse_target_local() {
        let target = parse_target("local");
        assert_eq!(target.platform, "local");
        assert_eq!(target.chat_id, None);
        assert!(!target.is_origin);
    }

    #[test]
    fn test_parse_target_platform() {
        let telegram = parse_target("telegram:12345");
        assert_eq!(telegram.platform, "telegram");
        assert_eq!(telegram.chat_id.as_deref(), Some("12345"));
        assert!(telegram.is_explicit);

        let discord = parse_target("discord");
        assert_eq!(discord.platform, "discord");
        assert_eq!(discord.chat_id, None);
        assert!(!discord.is_explicit);
    }

    #[test]
    fn test_parse_target_ntfy_topic_is_explicit() {
        let target = parse_target("ntfy:alerts-channel");

        assert_eq!(target.platform, "ntfy");
        assert_eq!(target.chat_id.as_deref(), Some("alerts-channel"));
        assert_eq!(target.thread_id, None);
        assert!(target.is_explicit);
    }

    #[test]
    fn test_parse_target_platform_preserves_chat_id_case() {
        let target = parse_target("SLACK:ChanID-AbC123");
        assert_eq!(target.platform, "slack");
        assert_eq!(target.chat_id.as_deref(), Some("ChanID-AbC123"));
        assert_eq!(target.to_string(), "slack:ChanID-AbC123");
    }

    #[test]
    fn test_parse_target_thread_preserves_case_and_limits_split() {
        let target = parse_target("slack:C123ABC:thread123");
        assert_eq!(target.platform, "slack");
        assert_eq!(target.chat_id.as_deref(), Some("C123ABC"));
        assert_eq!(target.thread_id.as_deref(), Some("thread123"));
        assert_eq!(target.to_string(), "slack:C123ABC:thread123");

        let matrix = parse_target("matrix:!RoomABC:example.org");
        assert_eq!(matrix.platform, "matrix");
        assert_eq!(matrix.chat_id.as_deref(), Some("!RoomABC"));
        assert_eq!(matrix.thread_id.as_deref(), Some("example.org"));
    }

    #[test]
    fn test_parse_target_fallback() {
        assert_eq!(parse_target("unknown").platform, "local");
        assert_eq!(parse_target("unknown:123").platform, "local");
    }

    #[test]
    fn test_delivery_queue() {
        let q = DeliveryQueue::default();
        assert!(q.is_empty());
        let messages = [("telegram", "1", "hello"), ("ntfy", "alerts", "follow-up")];
        for (platform, chat_id, text) in messages {
            q.enqueue(DeliveryItem {
                platform: platform.into(),
                chat_id: chat_id.into(),
                text: text.into(),
            });
        }
        assert_eq!(q.len(), messages.len());
        for (platform, chat_id, text) in messages {
            let item = q.dequeue().unwrap();
            assert_eq!(item.platform, platform);
            assert_eq!(item.chat_id, chat_id);
            assert_eq!(item.text, text);
        }
        assert!(q.is_empty());
        assert!(q.dequeue().is_none());
    }

    #[tokio::test]
    async fn delivery_queues_local_items_and_text_for_unregistered_adapters() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = DeadTargetRegistry::with_path(tmp.path().join("dead_targets.json"));
        let router = DeliveryRouter::with_dead_target_registry(registry);
        router
            .register_adapter(
                "test",
                Arc::new(FileRecordingAdapter {
                    files: Arc::new(Mutex::new(Vec::new())),
                }),
            )
            .await;
        assert_eq!(router.registered_adapters().await, ["test"]);
        assert!(router.unregister_adapter("test").await);
        assert!(!router.unregister_adapter("test").await);
        assert!(router.registered_adapters().await.is_empty());

        let local = DeliveryTarget::local();
        router
            .route_delivery(&local, "local text", None, None)
            .await
            .unwrap();
        router
            .route_file_delivery(&local, "report.pdf", Some("Summary"), None, None)
            .await
            .unwrap();
        let target = DeliveryTarget::platform_chat("test", "room-7");
        let error = router
            .route_delivery(&target, "queued text", None, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            GatewayError::SendFailed(message) if message == "No adapter registered for platform 'test'"
        ));

        for (platform, chat, text) in [
            ("local", "local", "local text"),
            ("local", "local", "[file:report.pdf] Summary"),
            ("test", "room-7", "queued text"),
        ] {
            let item = router.fallback_queue().dequeue().unwrap();
            assert_eq!(item.platform, platform);
            assert_eq!(item.chat_id, chat);
            assert_eq!(item.text, text);
        }
        assert!(router.fallback_queue().is_empty());
    }

    #[tokio::test]
    async fn delivery_reports_missing_home_channels() {
        let home = tempfile::tempdir().unwrap();
        let registry = DeadTargetRegistry::with_path(home.path().join("dead_targets.json"));
        let router = DeliveryRouter::with_dead_target_registry(registry);
        let home_target = DeliveryTarget::platform_home("telegram");

        let text_error = router
            .route_delivery(&home_target, "report", None, None)
            .await
            .unwrap_err();
        let file_error = router
            .route_file_delivery(&home_target, "report.txt", None, None, None)
            .await
            .unwrap_err();
        for error in [text_error, file_error] {
            assert!(matches!(
                error,
                GatewayError::SendFailed(message)
                    if message.contains("'telegram' has no chat_id/home channel configured")
            ));
        }

        assert!(router.fallback_queue().is_empty());
    }

    #[tokio::test]
    async fn route_delivery_applies_overrides_only_to_origin_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = DeadTargetRegistry::with_path(tmp.path().join("dead_targets.json"));
        let router = DeliveryRouter::with_dead_target_registry(registry);
        let messages = Arc::new(Mutex::new(Vec::new()));
        router
            .register_adapter(
                "ntfy",
                Arc::new(MessageRecordingAdapter {
                    messages: messages.clone(),
                    ..MessageRecordingAdapter::default()
                }),
            )
            .await;

        router
            .route_delivery(
                &parse_target("ntfy:alerts-channel"),
                "done",
                Some("telegram"),
                Some("original-chat"),
            )
            .await
            .expect("explicit ntfy target should route");

        let source = DeliveryOrigin::new("telegram", "original-chat");
        let origin = parse_target_with_origin("origin", Some(&source));
        router
            .route_delivery(&origin, "done", Some("ntfy"), Some("reply-channel"))
            .await
            .expect("origin overrides should route");

        assert_eq!(
            messages.lock().unwrap().as_slice(),
            &[
                ("alerts-channel".to_string(), "done".to_string(), None, true),
                ("reply-channel".to_string(), "done".to_string(), None, false),
            ]
        );
    }

    #[tokio::test]
    async fn route_delivery_marks_dead_target_and_skips_next_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = DeadTargetRegistry::with_path(tmp.path().join("dead_targets.json"));
        let router = DeliveryRouter::with_dead_target_registry(registry.clone());
        let calls = Arc::new(Mutex::new(Vec::new()));
        router
            .register_adapter(
                "telegram",
                Arc::new(MessageRecordingAdapter::failing(
                    calls.clone(),
                    "Forbidden: bot was blocked by the user",
                )),
            )
            .await;
        let target = parse_target("telegram:42");

        let first = router.route_delivery(&target, "hello", None, None).await;
        assert!(first.is_err());
        assert!(registry.is_dead("telegram", "42"));
        assert_eq!(calls.lock().unwrap().as_slice(), &["42".to_string()]);

        router
            .route_delivery(&target, "hello again", None, None)
            .await
            .expect("dead target short-circuits successfully");
        assert_eq!(calls.lock().unwrap().as_slice(), &["42".to_string()]);
    }

    #[tokio::test]
    async fn route_delivery_transient_and_thread_errors_are_not_marked_dead() {
        for error_text in [
            "http 503 temporarily unavailable",
            "Bad Request: thread not found",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let registry = DeadTargetRegistry::with_path(tmp.path().join("dead_targets.json"));
            let router = DeliveryRouter::with_dead_target_registry(registry.clone());
            router
                .register_adapter(
                    "telegram",
                    Arc::new(MessageRecordingAdapter::failing(
                        Arc::new(Mutex::new(Vec::new())),
                        error_text,
                    )),
                )
                .await;

            let result = router
                .route_delivery(&parse_target("telegram:13"), "hello", None, None)
                .await;

            assert!(result.is_err());
            assert!(
                !registry.is_dead("telegram", "13"),
                "{error_text} should not mark target dead"
            );
        }
    }

    #[tokio::test]
    async fn file_delivery_uses_the_dead_target_registry_for_later_attempts() {
        const CHILD: &str = "HERMES_GATEWAY_FILE_DELIVERY_TEST";
        const TEST: &str =
            "delivery::tests::file_delivery_uses_the_dead_target_registry_for_later_attempts";
        if std::env::var_os(CHILD).is_none() {
            let tmp = tempfile::tempdir().unwrap();
            let executable = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
            let mut command = tokio::process::Command::new(executable);
            command
                .env_clear()
                .env(CHILD, "1")
                .env("HOME", tmp.path())
                .env("USERPROFILE", tmp.path())
                .env("HERMES_HOME", tmp.path())
                .env("HERMES_MEDIA_DELIVERY_STRICT", "1")
                .env("HERMES_MEDIA_TRUST_RECENT_FILES", "0")
                .current_dir(tmp.path())
                .args(["--exact", TEST, "--color", "never"])
                .kill_on_drop(true);
            for key in ["LLVM_PROFILE_FILE", "SystemRoot"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            let output = tokio::time::timeout(std::time::Duration::from_secs(15), command.output())
                .await
                .expect("isolated file delivery test timed out")
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains(&format!("test {TEST} ... ok")),
                "{output:?}"
            );
            return;
        }

        let root = std::env::current_dir().unwrap();
        let store = root.join("dead_targets.json");
        let registry = DeadTargetRegistry::with_path(store.clone());
        let router = DeliveryRouter::with_dead_target_registry(registry.clone());
        let calls = Arc::new(Mutex::new(Vec::new()));
        router
            .register_adapter(
                "telegram",
                Arc::new(MessageRecordingAdapter::failing(
                    calls.clone(),
                    "Forbidden: bot was blocked by the user",
                )),
            )
            .await;
        let cache = root.join("document_cache");
        std::fs::create_dir(&cache).unwrap();
        let file = cache.join("summary.txt");
        std::fs::write(&file, "fixture summary").unwrap();
        let target = DeliveryTarget::platform_chat("telegram", "42");
        let path = file.to_str().unwrap();

        let first = router
            .route_file_delivery(&target, path, None, None, None)
            .await;
        assert!(matches!(
            first,
            Err(GatewayError::SendFailed(message)) if message == "Forbidden: bot was blocked by the user"
        ));
        assert!(DeadTargetRegistry::with_path(store).is_dead("telegram", "42"));
        router
            .route_file_delivery(&target, path, None, None, None)
            .await
            .unwrap();
        assert_eq!(calls.lock().unwrap().as_slice(), ["42"]);

        registry.clear("telegram", "42");
        assert!(router
            .route_file_delivery(&target, path, None, None, None)
            .await
            .is_err());
        assert_eq!(calls.lock().unwrap().as_slice(), ["42", "42"]);

        assert!(router.unregister_adapter("telegram").await);
        let error = router
            .route_file_delivery(&target, path, None, None, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            GatewayError::SendFailed(message)
                if message == "No adapter registered for platform 'telegram'"
        ));
        assert!(router.fallback_queue().is_empty());
    }

    #[tokio::test]
    async fn route_file_delivery_validates_and_canonicalizes_path_before_adapter_send() {
        let router = DeliveryRouter::new();
        let files = Arc::new(Mutex::new(Vec::new()));
        router
            .register_adapter(
                "test",
                Arc::new(FileRecordingAdapter {
                    files: files.clone(),
                }),
            )
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let report = tmp.path().join("report.pdf");
        std::fs::write(&report, b"%PDF-1.4").unwrap();
        let wrapped = format!("`{}.`", report.display());

        router
            .route_file_delivery(
                &DeliveryTarget::platform_chat("test", "chat1"),
                &wrapped,
                Some("caption"),
                None,
                None,
            )
            .await
            .expect("safe file should deliver");

        assert_eq!(
            files.lock().unwrap().as_slice(),
            &[std::fs::canonicalize(&report)
                .unwrap()
                .to_string_lossy()
                .to_string()]
        );

        #[cfg(target_os = "linux")]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;

            let target = tmp.path().join(OsStr::from_bytes(b"notes-\xff.pdf"));
            std::fs::write(&target, b"%PDF-1.4").unwrap();
            let alias = tmp.path().join("notes.pdf");
            std::os::unix::fs::symlink(&target, &alias).unwrap();
            let error = router
                .route_file_delivery(
                    &DeliveryTarget::platform_chat("test", "chat1"),
                    alias.to_str().unwrap(),
                    None,
                    None,
                    None,
                )
                .await
                .expect_err("a non-UTF-8 target cannot be sent to the adapter");
            assert!(error.to_string().contains("non-UTF-8 local file path"));
            assert_eq!(files.lock().unwrap().len(), 1);
        }

        let err = router
            .route_file_delivery(
                &DeliveryTarget::platform_chat("test", "chat1"),
                "/etc/passwd",
                None,
                None,
                None,
            )
            .await
            .expect_err("system file should be rejected");
        assert!(err.to_string().contains("unsafe local file path"));
        assert_eq!(files.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delivery_misc_helpers_defaults_poisoned_registry_and_adapter_stubs() {
        assert_eq!(
            sanitized_audit_label(Some("!!!"), "fallback"),
            "platform-output"
        );
        assert_eq!(
            DeliveryTarget::parse("telegram::"),
            DeliveryTarget::platform_home("telegram")
        );
        assert_eq!(DeliveryTarget::local().target_label(), "local");
        let _default_registry = DeadTargetRegistry::default();
        let _default_router = DeliveryRouter::default();
        flush_dead_targets(Path::new(""), &HashMap::new());

        let tmp = tempfile::tempdir().unwrap();
        let reg = DeadTargetRegistry::with_path(tmp.path().join("dead.json"));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = reg.entries.lock().unwrap();
            panic!("poison dead targets");
        }));
        assert!(!reg.mark_dead("telegram", "1", "err"));
        assert!(!reg.clear("telegram", "1"));

        let file_adapter = FileRecordingAdapter {
            files: Arc::default(),
        };
        file_adapter.start().await.unwrap();
        file_adapter.stop().await.unwrap();
        file_adapter.send_message("c", "t", None).await.unwrap();
        file_adapter.edit_message("c", "m", "t").await.unwrap();
        assert!(file_adapter.is_running());
        assert_eq!(file_adapter.platform_name(), "test");

        let msg_adapter = MessageRecordingAdapter::default();
        msg_adapter.start().await.unwrap();
        msg_adapter.stop().await.unwrap();
        msg_adapter.send_message("c", "t", None).await.unwrap();
        msg_adapter.edit_message("c", "m", "t").await.unwrap();

        let router = DeliveryRouter::with_dead_target_registry(DeadTargetRegistry::with_path(
            tmp.path().join("dead2.json"),
        ));
        router
            .register_adapter(
                "stopped",
                Arc::new(MessageRecordingAdapter {
                    stopped: true,
                    ..MessageRecordingAdapter::default()
                }),
            )
            .await;
        router
            .route_delivery(
                &DeliveryTarget::platform_chat("stopped", "c1"),
                "hi",
                None,
                None,
            )
            .await
            .unwrap();
    }
}
