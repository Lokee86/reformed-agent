//! Browser automation tools
//!
//! All browser tools delegate to an injectable `BrowserBackend` trait,
//! allowing different browser implementations (Playwright, Chromium, etc.)
//! to be plugged in by the caller.

use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::{json, Value};

use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};

use crate::tools::url_safety::{check_website_blocklist, is_always_blocked_url, is_safe_url};
use crate::tools::vision::VisionBackend;

pub(crate) const BROWSER_RETIRED_MESSAGE: &str =
    "This browser was retired because a refused page could not be cleared.";

// ---------------------------------------------------------------------------
// BrowserBackend trait
// ---------------------------------------------------------------------------

/// Injected backend for browser automation operations.
#[async_trait]
pub trait BrowserBackend: Send + Sync {
    /// Open `url`. A JSON object result names the page the browser landed
    /// on, after any redirects, in its `url` field.
    async fn navigate(&self, url: &str) -> Result<String, ToolError>;
    /// Replace the current page with `about:blank` and drop it from the
    /// history, so going back cannot reopen it.
    async fn blank_page(&self) -> Result<String, ToolError>;
    /// Whether the browser runs on this machine beside a local terminal, which
    /// already reaches the local network, so `browser_navigate` skips the
    /// private-address check (upstream `_is_local_backend`). A backend that
    /// does not say keeps the check.
    fn is_local_backend(&self) -> bool {
        false
    }
    async fn snapshot(&self) -> Result<String, ToolError>;
    async fn click(&self, selector: &str) -> Result<String, ToolError>;
    async fn r#type(&self, selector: &str, text: &str) -> Result<String, ToolError>;
    async fn scroll(&self, direction: &str, amount: Option<u32>) -> Result<String, ToolError>;
    async fn go_back(&self) -> Result<String, ToolError>;
    async fn press(&self, key: &str) -> Result<String, ToolError>;
    async fn get_images(&self, selector: Option<&str>) -> Result<String, ToolError>;
    /// Capture the current page as a PNG file and return JSON with its
    /// `screenshot_path`, never the image bytes.
    async fn screenshot(&self) -> Result<String, ToolError>;
    async fn console(&self, action: &str) -> Result<String, ToolError>;
    /// Whether the backend was retired because a refused page could not be
    /// cleared. A [`SharedBrowser`] that releases a retired backend refuses
    /// from then on, so the refusal lasts.
    fn is_retired(&self) -> bool {
        false
    }
}

/// Builds the backend a [`SharedBrowser`] uses.
pub type BrowserFactory = dyn Fn() -> std::sync::Arc<dyn BrowserBackend> + Send + Sync;

/// The browser the browser tools share. The agent runs several tool calls at
/// once, so a tool reaches the backend only through [`SharedBrowser::lock`]
/// and holds it for its whole action: otherwise a snapshot could read a page
/// that `browser_navigate` has opened and is about to refuse and blank.
/// Handlers made from clones of one `SharedBrowser` share its lock.
///
/// The backend is built on first use, and a cloud backend's session ends
/// when it is dropped, so [`SharedBrowser::close`] and
/// [`SharedBrowser::release_if_idle`] end it without ending the process.
#[derive(Clone)]
pub struct SharedBrowser {
    inner: std::sync::Arc<SharedBrowserInner>,
}

struct SharedBrowserInner {
    factory: Box<BrowserFactory>,
    /// Set by [`SharedBrowser::close`] before it waits for the lock.
    closed: std::sync::atomic::AtomicBool,
    state: tokio::sync::Mutex<BrowserState>,
}

#[derive(Default)]
struct BrowserState {
    backend: Option<std::sync::Arc<dyn BrowserBackend>>,
    /// When the last call finished.
    last_used: Option<std::time::Instant>,
    /// Whether idle release dropped a retired backend.
    retired: bool,
}

impl SharedBrowser {
    /// A browser that always uses `backend`. It keeps a reference to it, so
    /// closing or idle release cannot end the backend's session: use
    /// [`SharedBrowser::lazy`] for a backend that holds one.
    pub fn new(backend: std::sync::Arc<dyn BrowserBackend>) -> Self {
        Self::lazy(move || backend.clone())
    }

    /// A browser whose backend `factory` builds on first use, and again on
    /// the first use after [`SharedBrowser::release_if_idle`] released it.
    pub fn lazy(
        factory: impl Fn() -> std::sync::Arc<dyn BrowserBackend> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: std::sync::Arc::new(SharedBrowserInner {
                factory: Box::new(factory),
                closed: std::sync::atomic::AtomicBool::new(false),
                state: tokio::sync::Mutex::default(),
            }),
        }
    }

    /// Wait for the other browser tools to finish, then hold the browser.
    /// Fails once the browser is closed.
    pub async fn lock(&self) -> Result<BrowserGuard<'_>, ToolError> {
        // A retired browser can hold this lock whilst releasing its backend.
        self.check_open()?;
        let mut state = self.inner.state.lock().await;
        self.check_open()?;
        if state.retired {
            return Err(ToolError::ExecutionFailed(BROWSER_RETIRED_MESSAGE.into()));
        }
        let backend = state
            .backend
            .get_or_insert_with(|| (self.inner.factory)())
            .clone();
        Ok(BrowserGuard { backend, state })
    }

    fn check_open(&self) -> Result<(), ToolError> {
        if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ToolError::ExecutionFailed(
                "This browser was closed because its chat session or job ended".into(),
            ));
        }
        Ok(())
    }

    /// End the browser for good: later calls, through any clone, fail and
    /// build no backend. Waits for a running call, then drops the backend.
    pub async fn close(&self) {
        self.mark_closed();
        self.release_closed_backend().await;
    }

    pub(crate) fn mark_closed(&self) {
        self.inner
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn try_close_without_backend(&self) -> bool {
        let Ok(state) = self.inner.state.try_lock() else {
            return false;
        };
        if state.backend.is_some() {
            return false;
        }
        self.mark_closed();
        true
    }

    pub(crate) async fn release_closed_backend(&self) {
        let mut state = self.inner.state.lock().await;
        drop_backend(state.backend.take()).await;
    }

    #[cfg(test)]
    pub(crate) fn backend_lock_available(&self) -> bool {
        self.inner.state.try_lock().is_ok()
    }

    /// Drop the backend if no call has finished within `max_idle`, unless it
    /// is in use. The next call builds a new one, except after a retired
    /// backend: the browser then refuses every call, so the refusal lasts.
    pub async fn release_if_idle(&self, max_idle: std::time::Duration) {
        let Ok(mut state) = self.inner.state.try_lock() else {
            return;
        };
        let idle = state
            .last_used
            .is_some_and(|last_used| last_used.elapsed() >= max_idle);
        if idle {
            state.retired |= state.backend.as_ref().is_some_and(|b| b.is_retired());
            drop_backend(state.backend.take()).await;
        }
    }
}

/// Drop `backend` on the blocking pool: a cloud backend blocks its thread
/// whilst it releases its session. The caller keeps the lock throughout, so
/// no call builds a new backend until the old one is gone.
async fn drop_backend(backend: Option<std::sync::Arc<dyn BrowserBackend>>) {
    if let Some(backend) = backend {
        if let Err(e) = tokio::task::spawn_blocking(move || drop(backend)).await {
            tracing::warn!("dropping a browser backend failed: {e}");
        }
    }
}

/// The browser, held until this is dropped.
pub struct BrowserGuard<'a> {
    // Declared first so it drops while the lock is held: only the backend's
    // owner, under the lock, may drop its last reference.
    backend: std::sync::Arc<dyn BrowserBackend>,
    state: tokio::sync::MutexGuard<'a, BrowserState>,
}

impl Drop for BrowserGuard<'_> {
    fn drop(&mut self) {
        self.state.last_used = Some(std::time::Instant::now());
    }
}

impl std::ops::Deref for BrowserGuard<'_> {
    type Target = dyn BrowserBackend;

    fn deref(&self) -> &Self::Target {
        self.backend.as_ref()
    }
}

// ---------------------------------------------------------------------------
// BrowserNavigateHandler
// ---------------------------------------------------------------------------

pub struct BrowserNavigateHandler {
    backend: SharedBrowser,
}

impl BrowserNavigateHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserNavigateHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let url = params
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'url' parameter".into()))?;
        let browser = self.backend.lock().await?;
        let local = browser.is_local_backend();
        check_navigation(url, local, false).await?;
        let result = browser.navigate(url).await?;
        // Checked even when unchanged: the host may resolve or be listed
        // differently now than before navigating.
        let landed = serde_json::from_str::<Value>(&result)
            .ok()
            .and_then(|value| value.get("url")?.as_str().map(str::to_string))
            .unwrap_or_else(|| url.to_string());
        if let Err(err) = check_navigation(&landed, local, true).await {
            // Leave the refused page neither open nor in the history, so
            // neither a snapshot nor going back reaches it.
            let message = |e: ToolError| match e {
                ToolError::ExecutionFailed(message) => message,
                other => other.to_string(),
            };
            return Err(match browser.blank_page().await {
                Ok(_) => err,
                Err(blank) => {
                    ToolError::ExecutionFailed(format!("{}; {}", message(err), message(blank)))
                }
            });
        }
        Ok(result)
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "url".into(),
            json!({
                "type": "string",
                "description": "The URL to navigate to"
            }),
        );
        tool_schema(
            "browser_navigate",
            "Navigate the browser to a URL.",
            JsonSchema::object(props, vec!["url".into()]),
        )
    }
}

/// Refuses a page `browser_navigate` must not open, or stay on after a
/// redirect (`landed`), as upstream does: a cloud metadata endpoint on every
/// backend, a private or internal address unless the browser is local, and a
/// host on `security.website_blocklist`. Runs on the blocking pool, since the
/// checks resolve the host.
fn map_url_check_join(
    result: Result<Result<(), ToolError>, tokio::task::JoinError>,
) -> Result<(), ToolError> {
    result.unwrap_or_else(|e| {
        Err(ToolError::ExecutionFailed(format!(
            "Blocked: URL check did not complete: {e}"
        )))
    })
}

async fn check_navigation(url: &str, local: bool, landed: bool) -> Result<(), ToolError> {
    let url = url.to_string();
    map_url_check_join(
        tokio::task::spawn_blocking(move || {
            let (target, private) = if landed {
                ("redirect landed on", "private/internal address")
            } else {
                ("URL targets", "private or internal address")
            };
            if is_always_blocked_url(&url) {
                return Err(ToolError::ExecutionFailed(format!(
                    "Blocked: {target} a cloud metadata endpoint"
                )));
            }
            if !local && !is_safe_url(&url) {
                return Err(ToolError::ExecutionFailed(format!(
                    "Blocked: {target} a {private}"
                )));
            }
            check_website_blocklist(&url)
        })
        .await,
    )
}

// ---------------------------------------------------------------------------
// BrowserSnapshotHandler
// ---------------------------------------------------------------------------

pub struct BrowserSnapshotHandler {
    backend: SharedBrowser,
}

impl BrowserSnapshotHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserSnapshotHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        self.backend.lock().await?.snapshot().await
    }

    fn schema(&self) -> ToolSchema {
        tool_schema(
            "browser_snapshot",
            "Take a snapshot of the current page state (accessibility tree).",
            JsonSchema::new("object"),
        )
    }
}

// ---------------------------------------------------------------------------
// BrowserClickHandler
// ---------------------------------------------------------------------------

pub struct BrowserClickHandler {
    backend: SharedBrowser,
}

impl BrowserClickHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserClickHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let selector = params
            .get("selector")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'selector' parameter".into()))?;
        self.backend.lock().await?.click(selector).await
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "selector".into(),
            json!({
                "type": "string",
                "description": "CSS selector or accessibility label to click"
            }),
        );
        tool_schema(
            "browser_click",
            "Click an element on the page.",
            JsonSchema::object(props, vec!["selector".into()]),
        )
    }
}

// ---------------------------------------------------------------------------
// BrowserTypeHandler
// ---------------------------------------------------------------------------

pub struct BrowserTypeHandler {
    backend: SharedBrowser,
}

impl BrowserTypeHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserTypeHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let selector = params
            .get("selector")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'selector' parameter".into()))?;
        let text = params
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'text' parameter".into()))?;
        self.backend.lock().await?.r#type(selector, text).await
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "selector".into(),
            json!({
                "type": "string",
                "description": "CSS selector or accessibility label of the input field"
            }),
        );
        props.insert(
            "text".into(),
            json!({
                "type": "string",
                "description": "Text to type into the element"
            }),
        );
        tool_schema(
            "browser_type",
            "Type text into an element on the page.",
            JsonSchema::object(props, vec!["selector".into(), "text".into()]),
        )
    }
}

// ---------------------------------------------------------------------------
// BrowserScrollHandler
// ---------------------------------------------------------------------------

pub struct BrowserScrollHandler {
    backend: SharedBrowser,
}

impl BrowserScrollHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserScrollHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let direction = params
            .get("direction")
            .and_then(|v| v.as_str())
            .unwrap_or("down");
        let amount = params
            .get("amount")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        self.backend.lock().await?.scroll(direction, amount).await
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "direction".into(),
            json!({
                "type": "string",
                "description": "Scroll direction: up, down, left, right",
                "enum": ["up", "down", "left", "right"],
                "default": "down"
            }),
        );
        props.insert(
            "amount".into(),
            json!({
                "type": "integer",
                "description": "Number of pixels to scroll (default: 500)"
            }),
        );
        tool_schema(
            "browser_scroll",
            "Scroll the page in a direction.",
            JsonSchema::object(props, vec![]),
        )
    }
}

// ---------------------------------------------------------------------------
// BrowserBackHandler
// ---------------------------------------------------------------------------

pub struct BrowserBackHandler {
    backend: SharedBrowser,
}

impl BrowserBackHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserBackHandler {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        self.backend.lock().await?.go_back().await
    }

    fn schema(&self) -> ToolSchema {
        tool_schema(
            "browser_back",
            "Navigate back in browser history.",
            JsonSchema::new("object"),
        )
    }
}

// ---------------------------------------------------------------------------
// BrowserPressHandler
// ---------------------------------------------------------------------------

pub struct BrowserPressHandler {
    backend: SharedBrowser,
}

impl BrowserPressHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserPressHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let key = params
            .get("key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'key' parameter".into()))?;
        self.backend.lock().await?.press(key).await
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "key".into(),
            json!({
                "type": "string",
                "description": "Key to press (e.g. 'Enter', 'Tab', 'Escape', 'ArrowDown')"
            }),
        );
        tool_schema(
            "browser_press",
            "Press a keyboard key.",
            JsonSchema::object(props, vec!["key".into()]),
        )
    }
}

// ---------------------------------------------------------------------------
// BrowserGetImagesHandler
// ---------------------------------------------------------------------------

pub struct BrowserGetImagesHandler {
    backend: SharedBrowser,
}

impl BrowserGetImagesHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserGetImagesHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let selector = params.get("selector").and_then(|v| v.as_str());
        self.backend.lock().await?.get_images(selector).await
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "selector".into(),
            json!({
                "type": "string",
                "description": "Optional CSS selector to filter images"
            }),
        );
        tool_schema(
            "browser_get_images",
            "Get images from the current page.",
            JsonSchema::object(props, vec![]),
        )
    }
}

// ---------------------------------------------------------------------------
// BrowserVisionHandler
// ---------------------------------------------------------------------------

pub struct BrowserVisionHandler {
    backend: SharedBrowser,
    /// The vision model, or why none is configured.
    vision: Result<std::sync::Arc<dyn VisionBackend>, String>,
}

impl BrowserVisionHandler {
    pub fn new(
        backend: SharedBrowser,
        vision: Result<std::sync::Arc<dyn VisionBackend>, String>,
    ) -> Self {
        Self { backend, vision }
    }
}

#[async_trait]
impl ToolHandler for BrowserVisionHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let instruction = params
            .get("instruction")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'instruction' parameter".into()))?;
        let raw = self.backend.lock().await?.screenshot().await?;
        let mut result: Value = serde_json::from_str(&raw).map_err(|e| {
            ToolError::ExecutionFailed(format!("Invalid browser screenshot result: {e}"))
        })?;
        let path = result["screenshot_path"]
            .as_str()
            .ok_or_else(|| {
                ToolError::ExecutionFailed(
                    "Browser screenshot result has no screenshot_path".into(),
                )
            })?
            .to_string();
        // Upstream's prompt for `browser_vision`.
        let prompt = format!(
            "You are analyzing a screenshot of a web browser.\n\n\
             User's question: {instruction}\n\n\
             Provide a detailed and helpful answer based on what you see in the screenshot. \
             If there are interactive elements, describe them. If there are verification challenges \
             or CAPTCHAs, describe what type they are and what action might be needed. \
             Focus on answering the user's specific question."
        );
        let analysis = match &self.vision {
            Ok(vision) => vision
                .analyze(&path, &prompt)
                .await
                .map_err(|e| e.to_string()),
            Err(not_configured) => Err(not_configured.clone()),
        };
        match analysis {
            Ok(analysis) => {
                // The vision model may have read secrets off the page.
                let analysis = hermes_intelligence::redact_sensitive_text(analysis.trim());
                result["success"] = json!(true);
                result["analysis"] = json!(if analysis.is_empty() {
                    "Vision analysis returned no content.".to_string()
                } else {
                    analysis
                });
            }
            Err(error) => {
                // A provider error can quote the request's key.
                let error = hermes_intelligence::redact_sensitive_text(error);
                tracing::warn!("browser_vision analysis failed: {error}");
                result["success"] = json!(false);
                result["error"] = json!(format!("Error during vision analysis: {error}"));
                result["note"] = json!(
                    "Screenshot was captured but vision analysis failed. You can still share it via MEDIA:<path>."
                );
            }
        }
        Ok(result.to_string())
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "instruction".into(),
            json!({
                "type": "string",
                "description": "What to look for or analyze in the current page screenshot"
            }),
        );
        tool_schema(
            "browser_vision",
            "Use vision to analyze the current browser page.",
            JsonSchema::object(props, vec!["instruction".into()]),
        )
    }
}

// ---------------------------------------------------------------------------
// BrowserConsoleHandler
// ---------------------------------------------------------------------------

pub struct BrowserConsoleHandler {
    backend: SharedBrowser,
}

impl BrowserConsoleHandler {
    pub fn new(backend: SharedBrowser) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for BrowserConsoleHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let action = if params
            .get("clear")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            "clear"
        } else {
            params
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("read")
        };
        self.backend.lock().await?.console(action).await
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert("action".into(), json!({
            "type": "string",
            "description": "Console action: 'read' to get console output, 'clear' to clear console",
            "enum": ["read", "clear"],
            "default": "read"
        }));
        props.insert(
            "clear".into(),
            json!({
                "type": "boolean",
                "description": "Clear console output after reading; compatibility alias for action='clear'",
                "default": false
            }),
        );
        tool_schema(
            "browser_console",
            "Read or clear the browser console.",
            JsonSchema::object(props, vec![]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockBrowserBackend {
        retired: bool,
        screenshot_response: Option<String>,
    }
    #[async_trait]
    impl BrowserBackend for MockBrowserBackend {
        fn is_retired(&self) -> bool {
            self.retired
        }
        async fn navigate(&self, url: &str) -> Result<String, ToolError> {
            Ok(format!("Navigated to {}", url))
        }
        async fn blank_page(&self) -> Result<String, ToolError> {
            Ok("Blanked".into())
        }
        async fn snapshot(&self) -> Result<String, ToolError> {
            Ok("Page snapshot".into())
        }
        async fn click(&self, sel: &str) -> Result<String, ToolError> {
            Ok(format!("Clicked {}", sel))
        }
        async fn r#type(&self, sel: &str, text: &str) -> Result<String, ToolError> {
            Ok(format!("Typed '{}' into {}", text, sel))
        }
        async fn scroll(&self, dir: &str, _amt: Option<u32>) -> Result<String, ToolError> {
            Ok(format!("Scrolled {}", dir))
        }
        async fn go_back(&self) -> Result<String, ToolError> {
            Ok("Went back".into())
        }
        async fn press(&self, key: &str) -> Result<String, ToolError> {
            Ok(format!("Pressed {}", key))
        }
        async fn get_images(&self, sel: Option<&str>) -> Result<String, ToolError> {
            Ok(format!("Images: {:?}", sel))
        }
        async fn screenshot(&self) -> Result<String, ToolError> {
            Ok(self
                .screenshot_response
                .clone()
                .unwrap_or_else(|| json!({"screenshot_path": "/tmp/page.png"}).to_string()))
        }
        async fn console(&self, action: &str) -> Result<String, ToolError> {
            Ok(format!("Console: {}", action))
        }
    }

    fn backend() -> SharedBrowser {
        SharedBrowser::new(std::sync::Arc::new(MockBrowserBackend::default()))
    }

    /// A browser and the number of backends it built.
    fn counted() -> (
        SharedBrowser,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let built = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = built.clone();
        let browser = SharedBrowser::lazy(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::sync::Arc::new(MockBrowserBackend::default())
        });
        (browser, built)
    }

    fn built(counter: &std::sync::atomic::AtomicUsize) -> usize {
        counter.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test]
    async fn close_and_idle_release_leave_an_active_browser_in_use() {
        let (browser, count) = counted();
        let active = browser.lock().await.expect("initial browser call");

        assert!(!browser.try_close_without_backend());
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            browser.release_if_idle(std::time::Duration::ZERO),
        )
        .await
        .expect("idle release must return whilst a command owns the browser");
        drop(active);

        assert!(!browser.try_close_without_backend());
        let next = browser.lock().await.expect("browser remains open");
        assert_eq!(built(&count), 1);
        drop(next);
        browser.release_if_idle(std::time::Duration::ZERO).await;
        assert!(browser.try_close_without_backend());
        assert!(browser.lock().await.is_err());
        assert_eq!(built(&count), 1);
    }

    #[tokio::test]
    async fn a_closed_browser_refuses_its_handlers_and_builds_no_backend() {
        let (browser, count) = counted();
        let snapshot = BrowserSnapshotHandler::new(browser.clone());
        snapshot.execute(json!({})).await.expect("open browser");

        browser.close().await;

        let err = snapshot.execute(json!({})).await.unwrap_err().to_string();
        assert!(err.contains("browser was closed"), "{err}");
        assert_eq!(built(&count), 1, "a closed browser built another backend");
    }

    #[tokio::test]
    async fn closing_a_browser_refuses_a_call_that_is_already_queued() {
        let (browser, count) = counted();
        let active = browser.lock().await.expect("initial browser call");
        let snapshot = BrowserSnapshotHandler::new(browser.clone());
        let queued = snapshot.execute(json!({}));
        tokio::pin!(queued);
        assert!(futures::poll!(queued.as_mut()).is_pending());

        let closing = browser.close();
        tokio::pin!(closing);
        assert!(futures::poll!(closing.as_mut()).is_pending());
        drop(active);

        let err = queued.await.unwrap_err().to_string();
        assert!(err.contains("browser was closed"), "{err}");
        closing.await;
        assert_eq!(built(&count), 1);
    }

    #[tokio::test]
    async fn idle_release_drops_the_backend_after_the_idle_period_only() {
        let (browser, count) = counted();
        let snapshot = BrowserSnapshotHandler::new(browser.clone());
        assert_eq!(built(&count), 0, "the backend is built on first use");
        snapshot.execute(json!({})).await.unwrap();

        browser
            .release_if_idle(std::time::Duration::from_secs(3600))
            .await;
        snapshot.execute(json!({})).await.unwrap();
        assert_eq!(built(&count), 1, "released before the idle period");

        browser.release_if_idle(std::time::Duration::ZERO).await;
        snapshot.execute(json!({})).await.unwrap();
        assert_eq!(built(&count), 2, "idle backend was not released");
    }

    #[tokio::test]
    async fn idle_release_drops_a_retired_backend_and_the_browser_stays_refused() {
        let held = std::sync::Arc::new(std::sync::Mutex::new(std::sync::Weak::new()));
        let seen = held.clone();
        let browser = SharedBrowser::lazy(move || {
            let backend = std::sync::Arc::new(MockBrowserBackend {
                retired: true,
                ..MockBrowserBackend::default()
            });
            *seen.lock().unwrap() = std::sync::Arc::downgrade(&backend);
            backend
        });
        let snapshot = BrowserSnapshotHandler::new(browser.clone());
        snapshot.execute(json!({})).await.unwrap();

        browser.release_if_idle(std::time::Duration::ZERO).await;

        assert!(
            held.lock().unwrap().upgrade().is_none(),
            "the retired backend was kept, with whatever session it holds"
        );
        let err = snapshot.execute(json!({})).await.unwrap_err().to_string();
        assert!(
            err.contains("This browser was retired because a refused page could not be cleared."),
            "{err}"
        );
        assert!(
            held.lock().unwrap().upgrade().is_none(),
            "a retired backend was replaced"
        );
    }

    #[tokio::test]
    async fn test_browser_navigate() {
        let _env = CheckEnv::new("");
        let handler = BrowserNavigateHandler::new(backend());
        let result = handler
            .execute(json!({"url": "https://93.184.215.14/"}))
            .await
            .unwrap();
        assert!(result.contains("93.184.215.14"));
    }

    /// Holds the locks the URL checks read under, and points `HERMES_HOME` at
    /// a directory whose `config.yaml`, if any, is `config`, so no real
    /// config applies.
    struct CheckEnv {
        home: tempfile::TempDir,
        original: Option<String>,
        _private_urls: std::sync::MutexGuard<'static, ()>,
        _global: std::sync::MutexGuard<'static, ()>,
    }

    impl CheckEnv {
        fn new(config: &str) -> Self {
            let global = hermes_config::managed_gateway::test_lock::lock();
            let private_urls = crate::tools::url_safety::ENV_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let home = tempfile::tempdir().unwrap();
            if !config.is_empty() {
                std::fs::write(home.path().join("config.yaml"), config).unwrap();
            }
            let original = std::env::var("HERMES_HOME").ok();
            std::env::set_var("HERMES_HOME", home.path());
            Self {
                home,
                original,
                _private_urls: private_urls,
                _global: global,
            }
        }
    }

    impl CheckEnv {
        fn config_path(&self) -> std::path::PathBuf {
            self.home.path().join("config.yaml")
        }
    }

    /// A config that blocklists 93.184.215.14.
    const BLOCK_93: &str =
        "security:\n  website_blocklist:\n    enabled: true\n    domains:\n      - \"93.184.215.14\"\n";

    fn restore_hermes_home(original: Option<&str>) {
        match original {
            Some(v) => std::env::set_var("HERMES_HOME", v),
            None => std::env::remove_var("HERMES_HOME"),
        }
    }

    impl Drop for CheckEnv {
        fn drop(&mut self) {
            restore_hermes_home(self.original.as_deref());
        }
    }

    /// Lands on `landed` when set, else where it was sent, and records each
    /// URL it opens. Writes `BLOCK_93` to `block_on_open` when opening a page,
    /// and fails to blank the page with `blank_error`.
    #[derive(Default)]
    struct NavBackend {
        local: bool,
        landed: Option<&'static str>,
        opened: std::sync::Mutex<Vec<String>>,
        block_on_open: Option<std::path::PathBuf>,
        blank_error: Option<&'static str>,
    }

    impl NavBackend {
        fn new(local: bool, landed: Option<&'static str>) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                local,
                landed,
                ..Self::default()
            })
        }

        fn opened(&self) -> Vec<String> {
            self.opened.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl BrowserBackend for NavBackend {
        async fn navigate(&self, url: &str) -> Result<String, ToolError> {
            self.opened.lock().unwrap().push(url.to_string());
            if let Some(config) = &self.block_on_open {
                std::fs::write(config, BLOCK_93).unwrap();
            }
            Ok(json!({"status": "navigated", "url": self.landed.unwrap_or(url)}).to_string())
        }
        async fn blank_page(&self) -> Result<String, ToolError> {
            self.opened.lock().unwrap().push("blank_page".into());
            match self.blank_error {
                Some("invalid") => Err(ToolError::InvalidParams("blank invalid".into())),
                Some(error) => Err(ToolError::ExecutionFailed(error.into())),
                None => Ok(json!({"status": "blank"}).to_string()),
            }
        }
        fn is_local_backend(&self) -> bool {
            self.local
        }
        async fn snapshot(&self) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn click(&self, _: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn r#type(&self, _: &str, _: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn scroll(&self, _: &str, _: Option<u32>) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn go_back(&self) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn press(&self, _: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn get_images(&self, _: Option<&str>) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn screenshot(&self) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn console(&self, _: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
    }

    async fn open(backend: &std::sync::Arc<NavBackend>, url: &str) -> Result<String, ToolError> {
        BrowserNavigateHandler::new(SharedBrowser::new(backend.clone()))
            .execute(json!({"url": url}))
            .await
    }

    /// Cloud metadata endpoints, from upstream's `test_browser_ssrf_local.py`.
    const IMDS_URLS: [&str; 5] = [
        "http://169.254.169.254/latest/meta-data/",
        "http://169.254.169.253/metadata/instance",
        "http://169.254.170.2/v2/credentials",
        "http://100.100.100.200/latest/meta-data/",
        "http://metadata.google.internal/computeMetadata/v1/",
    ];

    fn assert_refused(outcome: Result<String, ToolError>, reason: &str) {
        let err = outcome.expect_err(reason).to_string();
        assert!(err.contains(reason), "{err}");
    }

    #[tokio::test]
    async fn cloud_browser_refuses_private_and_metadata_urls_before_opening_them() {
        let _env = CheckEnv::new("");
        let cloud = NavBackend::new(false, None);

        assert_refused(
            open(&cloud, "http://127.0.0.1:8080/dashboard").await,
            "URL targets a private or internal address",
        );
        for url in IMDS_URLS {
            assert_refused(
                open(&cloud, url).await,
                "URL targets a cloud metadata endpoint",
            );
        }
        assert!(cloud.opened().is_empty());

        open(&cloud, "https://93.184.215.14/")
            .await
            .expect("public URL");
    }

    #[tokio::test]
    async fn local_browser_opens_private_urls_but_never_metadata_endpoints() {
        let _env = CheckEnv::new("");
        let local = NavBackend::new(true, None);

        for url in [
            "http://127.0.0.1:8080/dashboard",
            "http://192.168.1.1/admin",
            "http://10.0.0.5/",
        ] {
            open(&local, url).await.expect(url);
        }
        for url in IMDS_URLS {
            assert_refused(
                open(&local, url).await,
                "URL targets a cloud metadata endpoint",
            );
        }
        assert_eq!(local.opened().len(), 3);
    }

    #[tokio::test]
    async fn redirect_to_a_refused_address_is_blanked_and_reported() {
        let _env = CheckEnv::new("");
        let start = "https://93.184.215.14/redirect";

        let cloud = NavBackend::new(false, Some("http://192.168.1.1/internal"));
        assert_refused(
            open(&cloud, start).await,
            "redirect landed on a private/internal address",
        );
        assert_eq!(cloud.opened(), [start, "blank_page"]);

        for local in [false, true] {
            let backend = NavBackend::new(local, Some("http://169.254.169.254/latest/meta-data/"));
            assert_refused(
                open(&backend, start).await,
                "redirect landed on a cloud metadata endpoint",
            );
            assert_eq!(backend.opened(), [start, "blank_page"]);
        }
    }

    /// Opens a refused redirect, then waits in `blank_page` until released,
    /// so a test can act whilst `browser_navigate` is blanking the page.
    #[derive(Default)]
    struct BlankingBackend {
        page: std::sync::Mutex<String>,
        blank_started: tokio::sync::Notify,
        release_blank: tokio::sync::Notify,
    }

    #[async_trait]
    impl BrowserBackend for BlankingBackend {
        async fn navigate(&self, _url: &str) -> Result<String, ToolError> {
            let landed = "http://169.254.169.254/latest/meta-data/";
            *self.page.lock().unwrap() = landed.into();
            Ok(json!({"status": "navigated", "url": landed}).to_string())
        }
        async fn blank_page(&self) -> Result<String, ToolError> {
            self.blank_started.notify_one();
            self.release_blank.notified().await;
            *self.page.lock().unwrap() = "about:blank".into();
            Ok(json!({"status": "blank"}).to_string())
        }
        fn is_local_backend(&self) -> bool {
            true
        }
        async fn snapshot(&self) -> Result<String, ToolError> {
            Ok(self.page.lock().unwrap().clone())
        }
        async fn click(&self, _: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn r#type(&self, _: &str, _: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn scroll(&self, _: &str, _: Option<u32>) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn go_back(&self) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn press(&self, _: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn get_images(&self, _: Option<&str>) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn screenshot(&self) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
        async fn console(&self, _: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed("unused".into()))
        }
    }

    /// A snapshot that runs alongside `browser_navigate` waits until the
    /// refused page is blanked, rather than reading it.
    #[tokio::test]
    async fn snapshot_waits_whilst_navigate_blanks_a_refused_redirect() {
        let _env = CheckEnv::new("");
        let backend = std::sync::Arc::new(BlankingBackend::default());
        let browser = SharedBrowser::new(backend.clone());
        let navigate = BrowserNavigateHandler::new(browser.clone());
        let snapshot = BrowserSnapshotHandler::new(browser);

        let navigated = tokio::spawn(async move {
            navigate
                .execute(json!({"url": "https://93.184.215.14/"}))
                .await
        });
        backend.blank_started.notified().await;
        let mut snapped = tokio::spawn(async move { snapshot.execute(json!({})).await });
        let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut snapped).await;
        assert!(
            early.is_err(),
            "snapshot ran whilst navigate held the browser: {early:?}"
        );

        backend.release_blank.notify_one();
        assert_refused(
            navigated.await.unwrap(),
            "redirect landed on a cloud metadata endpoint",
        );
        assert_eq!(snapped.await.unwrap().unwrap(), "about:blank");
    }

    #[tokio::test]
    async fn redirect_to_an_allowed_address_reports_where_it_landed() {
        let _env = CheckEnv::new("");
        let start = "https://93.184.215.14/redirect";
        for (local, landed) in [
            (true, "http://192.168.1.1/internal"),
            (false, "https://93.184.215.14/final"),
        ] {
            let backend = NavBackend::new(local, Some(landed));
            let result: Value =
                serde_json::from_str(&open(&backend, start).await.expect(landed)).unwrap();
            assert_eq!(result["url"], landed);
            assert_eq!(backend.opened(), [start]);
        }
    }

    #[tokio::test]
    async fn website_blocklist_applies_to_every_backend_before_and_after_opening() {
        let _env = CheckEnv::new(BLOCK_93);
        for local in [false, true] {
            let backend = NavBackend::new(local, None);
            assert_refused(
                open(&backend, "https://93.184.215.14/").await,
                "matches website blocklist rule",
            );
            assert!(backend.opened().is_empty());
        }

        let local = NavBackend::new(true, Some("https://93.184.215.14/"));
        assert_refused(
            open(&local, "http://10.0.0.5/").await,
            "matches website blocklist rule",
        );
        assert_eq!(local.opened(), ["http://10.0.0.5/", "blank_page"]);
    }

    #[tokio::test]
    async fn an_unchanged_landed_url_is_checked_again_after_opening() {
        let env = CheckEnv::new("");
        let url = "https://93.184.215.14/";
        let backend = std::sync::Arc::new(NavBackend {
            local: true,
            block_on_open: Some(env.config_path()),
            ..NavBackend::default()
        });

        assert_refused(open(&backend, url).await, "matches website blocklist rule");
        assert_eq!(backend.opened(), [url, "blank_page"]);
    }

    #[tokio::test]
    async fn a_refused_page_that_could_not_be_cleared_is_reported() {
        let _env = CheckEnv::new("");
        let backend = std::sync::Arc::new(NavBackend {
            landed: Some("http://192.168.1.1/internal"),
            blank_error: Some("the browser session was retired"),
            ..NavBackend::default()
        });

        let err = open(&backend, "https://93.184.215.14/redirect")
            .await
            .expect_err("refused redirect")
            .to_string();

        assert!(
            err.contains("redirect landed on a private/internal address")
                && err.contains("the browser session was retired"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn test_browser_click() {
        let handler = BrowserClickHandler::new(backend());
        let result = handler.execute(json!({"selector": "#btn"})).await.unwrap();
        assert!(result.contains("#btn"));
    }

    #[tokio::test]
    async fn test_browser_snapshot() {
        let handler = BrowserSnapshotHandler::new(backend());
        let result = handler.execute(json!({})).await.unwrap();
        assert!(result.contains("snapshot"));
    }

    #[tokio::test]
    async fn browser_interaction_handlers_forward_params_to_backend() {
        assert_eq!(
            BrowserTypeHandler::new(backend())
                .execute(json!({"selector": "#search", "text": "hello"}))
                .await
                .unwrap(),
            "Typed 'hello' into #search"
        );
        assert_eq!(
            BrowserScrollHandler::new(backend())
                .execute(json!({"direction": "up", "amount": 250}))
                .await
                .unwrap(),
            "Scrolled up"
        );
        assert_eq!(
            BrowserBackHandler::new(backend())
                .execute(json!({}))
                .await
                .unwrap(),
            "Went back"
        );
        assert_eq!(
            BrowserPressHandler::new(backend())
                .execute(json!({"key": "Enter"}))
                .await
                .unwrap(),
            "Pressed Enter"
        );
        assert_eq!(
            BrowserGetImagesHandler::new(backend())
                .execute(json!({"selector": "img.product"}))
                .await
                .unwrap(),
            "Images: Some(\"img.product\")"
        );
        let vision: Value = serde_json::from_str(
            &BrowserVisionHandler::new(backend(), Err("no vision model".into()))
                .execute(json!({"instruction": "summarize the page"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(vision["screenshot_path"], "/tmp/page.png");
        assert_eq!(
            vision["error"],
            "Error during vision analysis: no vision model"
        );
    }

    struct FixtureVision(Option<&'static str>);

    #[async_trait]
    impl VisionBackend for FixtureVision {
        async fn analyze(&self, image_url: &str, question: &str) -> Result<String, ToolError> {
            let answer = self
                .0
                .expect("invalid screenshots must stop before analysis");
            assert_eq!(image_url, "/tmp/page.png");
            assert!(question.contains("What is in the catalogue?"));
            Ok(answer.to_string())
        }
    }

    #[tokio::test]
    async fn browser_vision_preserves_the_screenshot_and_handles_an_empty_answer() {
        for (answer, expected) in [
            ("  A book list.  ", "A book list."),
            (" \n ", "Vision analysis returned no content."),
        ] {
            let handler = BrowserVisionHandler::new(
                backend(),
                Ok(std::sync::Arc::new(FixtureVision(Some(answer)))),
            );
            let output = handler
                .execute(json!({"instruction": "What is in the catalogue?"}))
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&output).unwrap(),
                json!({"screenshot_path": "/tmp/page.png", "success": true, "analysis": expected})
            );
        }
    }

    #[tokio::test]
    async fn browser_vision_rejects_invalid_screenshot_results_before_analysis() {
        for (response, reason) in [
            ("invalid JSON", "Invalid browser screenshot result:"),
            (
                r#"{"screenshot_path":false}"#,
                "Browser screenshot result has no screenshot_path",
            ),
        ] {
            let browser = SharedBrowser::new(std::sync::Arc::new(MockBrowserBackend {
                screenshot_response: Some(response.into()),
                ..MockBrowserBackend::default()
            }));
            let handler =
                BrowserVisionHandler::new(browser, Ok(std::sync::Arc::new(FixtureVision(None))));
            assert!(
                matches!(
                    handler.execute(json!({"instruction": "What is in the catalogue?"})).await,
                    Err(ToolError::ExecutionFailed(detail)) if detail.starts_with(reason)
                ),
                "{response}"
            );
        }
    }

    struct FailingVision;
    #[async_trait]
    impl VisionBackend for FailingVision {
        async fn analyze(&self, _image_url: &str, _question: &str) -> Result<String, ToolError> {
            Err(ToolError::ExecutionFailed(
                "401 Incorrect API key provided: sk-proj-abc123def456ghi789jkl012".into(),
            ))
        }
    }

    #[tokio::test]
    async fn browser_vision_redacts_the_provider_error() {
        let vision: Value = serde_json::from_str(
            &BrowserVisionHandler::new(backend(), Ok(std::sync::Arc::new(FailingVision)))
                .execute(json!({"instruction": "summarize the page"}))
                .await
                .unwrap(),
        )
        .unwrap();

        let error = vision["error"].as_str().expect("error");
        assert!(
            error.starts_with("Error during vision analysis: "),
            "{error}"
        );
        assert!(!error.contains("def456ghi789jkl012"), "{error}");
    }

    #[tokio::test]
    async fn browser_handlers_reject_missing_required_params() {
        for handler in [
            Box::new(BrowserClickHandler::new(backend())) as Box<dyn ToolHandler>,
            Box::new(BrowserTypeHandler::new(backend())),
        ] {
            assert!(matches!(
                handler.execute(json!({"text": "fixture"})).await,
                Err(ToolError::InvalidParams(detail)) if detail.contains("Missing 'selector'")
            ));
        }
        assert!(BrowserTypeHandler::new(backend())
            .execute(json!({"selector": "#search"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("Missing 'text'"));
        assert!(BrowserPressHandler::new(backend())
            .execute(json!({}))
            .await
            .unwrap_err()
            .to_string()
            .contains("Missing 'key'"));
        assert!(
            BrowserVisionHandler::new(backend(), Err("no vision model".into()))
                .execute(json!({}))
                .await
                .unwrap_err()
                .to_string()
                .contains("Missing 'instruction'")
        );
    }

    #[tokio::test]
    async fn browser_console_clear_bool_is_compat_alias_for_action_clear() {
        let handler = BrowserConsoleHandler::new(backend());
        for (params, expected) in [
            (json!({"clear": true}), "Console: clear"),
            (json!({"clear": true, "action": "read"}), "Console: clear"),
            (json!({"clear": false, "action": "clear"}), "Console: clear"),
            (json!({}), "Console: read"),
        ] {
            assert_eq!(handler.execute(params).await.unwrap(), expected);
        }

        let schema = handler.schema();
        let props = schema
            .parameters
            .properties
            .expect("browser_console properties");
        assert!(props.contains_key("clear"));
    }

    struct PanicDropBackend(MockBrowserBackend);

    impl Drop for PanicDropBackend {
        fn drop(&mut self) {
            panic!("simulated backend drop panic");
        }
    }

    #[async_trait]
    impl BrowserBackend for PanicDropBackend {
        async fn navigate(&self, u: &str) -> Result<String, ToolError> {
            self.0.navigate(u).await
        }
        async fn blank_page(&self) -> Result<String, ToolError> {
            Err(ToolError::InvalidParams("blank rejected".into()))
        }
        async fn snapshot(&self) -> Result<String, ToolError> {
            self.0.snapshot().await
        }
        async fn click(&self, s: &str) -> Result<String, ToolError> {
            self.0.click(s).await
        }
        async fn r#type(&self, s: &str, t: &str) -> Result<String, ToolError> {
            self.0.r#type(s, t).await
        }
        async fn scroll(&self, d: &str, a: Option<u32>) -> Result<String, ToolError> {
            self.0.scroll(d, a).await
        }
        async fn go_back(&self) -> Result<String, ToolError> {
            self.0.go_back().await
        }
        async fn press(&self, k: &str) -> Result<String, ToolError> {
            self.0.press(k).await
        }
        async fn get_images(&self, s: Option<&str>) -> Result<String, ToolError> {
            self.0.get_images(s).await
        }
        async fn screenshot(&self) -> Result<String, ToolError> {
            self.0.screenshot().await
        }
        async fn console(&self, a: &str) -> Result<String, ToolError> {
            self.0.console(a).await
        }
    }

    async fn exercise_unused_browser_methods(b: &dyn BrowserBackend) {
        assert!(b.click("a").await.is_err());
        assert!(b.r#type("a", "b").await.is_err());
        assert!(b.scroll("down", None).await.is_err());
        assert!(b.go_back().await.is_err());
        assert!(b.press("Enter").await.is_err());
        assert!(b.get_images(None).await.is_err());
        assert!(b.screenshot().await.is_err());
        assert!(b.console("read").await.is_err());
    }

    #[tokio::test]
    async fn browser_helper_defaults_drop_panic_and_fixture_stubs() {
        let nav = NavBackend::default();
        assert!(!nav.is_retired());
        assert!(nav.snapshot().await.is_err());
        exercise_unused_browser_methods(&nav).await;
        exercise_unused_browser_methods(&BlankingBackend::default()).await;
        assert_eq!(
            MockBrowserBackend::default().blank_page().await.unwrap(),
            "Blanked"
        );

        let join_err = tokio::task::spawn_blocking(|| panic!("boom")).await;
        assert!(map_url_check_join(join_err)
            .unwrap_err()
            .to_string()
            .contains("URL check did not complete"));

        {
            let _env = CheckEnv::new("");
            restore_hermes_home(Some(_env.home.path().to_str().unwrap()));
            let backend = std::sync::Arc::new(NavBackend {
                local: false,
                landed: Some("http://192.168.1.1/"),
                blank_error: Some("invalid"),
                ..NavBackend::default()
            });
            let err = open(&backend, "https://93.184.215.14/")
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("blank invalid"), "{err}");
        }
        // Trigger drop_backend panic handling with a fresh sole Arc after exercising its trait impl.
        let panic_backend = std::sync::Arc::new(PanicDropBackend(MockBrowserBackend::default()));
        let _ = panic_backend.navigate("https://example.com").await;
        assert!(panic_backend.blank_page().await.is_err());
        let _ = panic_backend.snapshot().await;
        let _ = panic_backend.click("a").await;
        let _ = panic_backend.r#type("a", "b").await;
        let _ = panic_backend.scroll("down", None).await;
        let _ = panic_backend.go_back().await;
        let _ = panic_backend.press("Enter").await;
        let _ = panic_backend.get_images(None).await;
        let _ = panic_backend.screenshot().await;
        let _ = panic_backend.console("read").await;
        drop_backend(Some(panic_backend)).await;
    }
}
