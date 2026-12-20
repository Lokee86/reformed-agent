//! Plugin system for extending Hermes with custom functionality.
//!
//! Plugins can provide:
//! - Custom memory providers
//! - Additional tools
//! - Custom hooks (pre/post LLM call, tool call, API request, session lifecycle)
//! - Additional LLM providers
//! - CLI commands

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use hermes_core::{AgentError, ToolHandler, ToolResult, ToolSchema};

use crate::plugin_provenance::{self, LoadedRecord, PluginState, Provenance};

// ---------------------------------------------------------------------------
// HookType
// ---------------------------------------------------------------------------

/// Valid lifecycle hooks that plugins can register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookType {
    PreToolCall,
    PostToolCall,
    PreLlmCall,
    PostLlmCall,
    PreApiRequest,
    PostApiRequest,
    OnSessionStart,
    OnSessionEnd,
    OnSessionFinalize,
    OnSessionReset,
}

impl HookType {
    pub fn all() -> &'static [HookType] {
        &[
            HookType::PreToolCall,
            HookType::PostToolCall,
            HookType::PreLlmCall,
            HookType::PostLlmCall,
            HookType::PreApiRequest,
            HookType::PostApiRequest,
            HookType::OnSessionStart,
            HookType::OnSessionEnd,
            HookType::OnSessionFinalize,
            HookType::OnSessionReset,
        ]
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            HookType::PreToolCall => "pre_tool_call",
            HookType::PostToolCall => "post_tool_call",
            HookType::PreLlmCall => "pre_llm_call",
            HookType::PostLlmCall => "post_llm_call",
            HookType::PreApiRequest => "pre_api_request",
            HookType::PostApiRequest => "post_api_request",
            HookType::OnSessionStart => "on_session_start",
            HookType::OnSessionEnd => "on_session_end",
            HookType::OnSessionFinalize => "on_session_finalize",
            HookType::OnSessionReset => "on_session_reset",
        }
    }
}

// ---------------------------------------------------------------------------
// HookResult
// ---------------------------------------------------------------------------

/// Hook callback result — allows hooks to inject context or signal errors.
#[derive(Debug, Clone)]
pub enum HookResult {
    /// Hook executed successfully with no side effects.
    Ok,
    /// Hook wants to inject additional context into the message stream.
    InjectContext(String),
    /// Hook wants to rewrite final assistant text before delivery.
    TransformLlmOutput(String),
    /// Hook encountered an error.
    Error(String),
}

#[derive(Debug, Clone)]
pub struct ToolRequestMiddlewareContext {
    pub tool_name: String,
    pub args: Value,
    pub original_args: Value,
    pub turn: u32,
}

#[derive(Debug, Clone)]
pub struct ToolRequestMiddlewareUpdate {
    pub args: Value,
    pub source: Option<String>,
    pub reason: Option<String>,
}

impl ToolRequestMiddlewareUpdate {
    pub fn new(args: Value) -> Self {
        Self {
            args,
            source: None,
            reason: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolRequestMiddlewareResult {
    pub args: Value,
    pub original_args: Value,
    pub changed: bool,
    pub trace: Vec<Value>,
}

#[derive(Debug, Clone)]
pub struct ToolExecutionMiddlewareContext {
    pub tool_name: String,
    pub tool_call_id: String,
    pub args: Value,
    pub original_args: Value,
    pub turn: u32,
}

pub type ToolRequestMiddleware =
    Arc<dyn Fn(&ToolRequestMiddlewareContext) -> Option<ToolRequestMiddlewareUpdate> + Send + Sync>;

pub type ToolExecutionMiddleware = Arc<
    dyn Fn(
            &ToolExecutionMiddlewareContext,
            &mut dyn FnMut(Option<Value>) -> ToolResult,
        ) -> ToolResult
        + Send
        + Sync,
>;

// ---------------------------------------------------------------------------
// PluginManifest
// ---------------------------------------------------------------------------

/// Plugin manifest loaded from `plugin.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
}

/// Plugin source used during discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginDiscoverySource {
    User,
    Project,
}

impl PluginDiscoverySource {
    pub fn as_str(&self) -> &'static str {
        match self {
            PluginDiscoverySource::User => "user",
            PluginDiscoverySource::Project => "project",
        }
    }
}

/// A discovered plugin bundle with source metadata.
#[derive(Debug, Clone)]
pub struct DiscoveredPlugin {
    pub manifest: PluginManifest,
    pub path: std::path::PathBuf,
    pub source: PluginDiscoverySource,
    /// Where the plugin came from and whether its files still match.
    pub provenance: Provenance,
}

// ---------------------------------------------------------------------------
// PluginCliCommand
// ---------------------------------------------------------------------------

/// A CLI command contributed by a plugin.
#[derive(Debug, Clone)]
pub struct PluginCliCommand {
    pub name: String,
    pub description: String,
    pub plugin_name: String,
}

// ---------------------------------------------------------------------------
// ContextEngine trait (for plugins that want to inject context)
// ---------------------------------------------------------------------------

/// Trait for context engines that plugins can provide.
pub trait ContextEngine: Send + Sync {
    fn inject(&self, query: &str) -> Option<String>;
}

// ---------------------------------------------------------------------------
// PluginContext
// ---------------------------------------------------------------------------

type HookCallback = Arc<dyn Fn(&Value) -> HookResult + Send + Sync>;

/// Plugin context provided to plugins during registration.
/// Plugins use this to register hooks, tools, and CLI commands.
pub struct PluginContext {
    hooks: HashMap<HookType, Vec<HookCallback>>,
    tool_request_middleware: Vec<ToolRequestMiddleware>,
    tool_execution_middleware: Vec<ToolExecutionMiddleware>,
    tools: Vec<(ToolSchema, Arc<dyn ToolHandler>)>,
    cli_commands: Vec<PluginCliCommand>,
    context_engine: Option<Arc<dyn ContextEngine>>,
    injected_messages: Vec<String>,
}

impl PluginContext {
    pub fn new() -> Self {
        Self {
            hooks: HashMap::new(),
            tool_request_middleware: Vec::new(),
            tool_execution_middleware: Vec::new(),
            tools: Vec::new(),
            cli_commands: Vec::new(),
            context_engine: None,
            injected_messages: Vec::new(),
        }
    }

    /// Register a hook callback for a specific lifecycle event.
    pub fn on(
        &mut self,
        hook: HookType,
        callback: Arc<dyn Fn(&Value) -> HookResult + Send + Sync>,
    ) {
        self.hooks.entry(hook).or_default().push(callback);
    }

    /// Register middleware that can rewrite tool arguments before execution.
    pub fn on_tool_request(&mut self, callback: ToolRequestMiddleware) {
        self.tool_request_middleware.push(callback);
    }

    /// Register middleware that can wrap or replace tool execution.
    pub fn on_tool_execution(&mut self, callback: ToolExecutionMiddleware) {
        self.tool_execution_middleware.push(callback);
    }

    /// Register a tool provided by the plugin.
    pub fn register_tool(&mut self, schema: ToolSchema, handler: Arc<dyn ToolHandler>) {
        self.tools.push((schema, handler));
    }

    /// Register a CLI command provided by the plugin.
    pub fn register_cli_command(&mut self, cmd: PluginCliCommand) {
        self.cli_commands.push(cmd);
    }

    /// Set a context engine for this plugin.
    pub fn set_context_engine(&mut self, engine: Arc<dyn ContextEngine>) {
        self.context_engine = Some(engine);
    }

    /// Inject a system message into the conversation.
    pub fn inject_message(&mut self, message: String) {
        self.injected_messages.push(message);
    }

    pub fn drain_injected_messages(&mut self) -> Vec<String> {
        std::mem::take(&mut self.injected_messages)
    }
}

impl Default for PluginContext {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// PluginMeta
// ---------------------------------------------------------------------------

/// Plugin metadata.
#[derive(Debug, Clone)]
pub struct PluginMeta {
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: Option<String>,
}

impl From<PluginManifest> for PluginMeta {
    fn from(m: PluginManifest) -> Self {
        Self {
            name: m.name,
            version: m.version,
            description: m.description,
            author: m.author,
        }
    }
}

// ---------------------------------------------------------------------------
// Plugin trait
// ---------------------------------------------------------------------------

/// Trait for Hermes plugins.
#[async_trait::async_trait]
pub trait Plugin: Send + Sync {
    fn meta(&self) -> PluginMeta;
    async fn initialize(&self) -> Result<(), AgentError>;
    async fn shutdown(&self) -> Result<(), AgentError>;
    fn tools(&self) -> Vec<(ToolSchema, Arc<dyn ToolHandler>)> {
        Vec::new()
    }

    /// Called during registration to let the plugin register hooks, tools, etc.
    fn register(&self, _ctx: &mut PluginContext) {}
}

// ---------------------------------------------------------------------------
// PluginManager
// ---------------------------------------------------------------------------

/// Plugin manager — central registry for all loaded plugins.
pub struct PluginManager {
    plugins: HashMap<String, Arc<dyn Plugin>>,
    context: PluginContext,
}

impl PluginManager {
    pub fn new() -> Self {
        Self {
            plugins: HashMap::new(),
            context: PluginContext::new(),
        }
    }

    pub fn register(&mut self, plugin: Arc<dyn Plugin>) {
        let meta = plugin.meta();
        tracing::info!("Registered plugin: {} v{}", meta.name, meta.version);
        plugin.register(&mut self.context);
        self.plugins.insert(meta.name.clone(), plugin);
    }

    pub async fn initialize_all(&self) -> Result<(), AgentError> {
        for (name, plugin) in &self.plugins {
            tracing::info!("Initializing plugin: {}", name);
            plugin.initialize().await?;
        }
        Ok(())
    }

    pub async fn shutdown_all(&self) -> Result<(), AgentError> {
        for (name, plugin) in &self.plugins {
            tracing::info!("Shutting down plugin: {}", name);
            if let Err(e) = plugin.shutdown().await {
                tracing::warn!("Plugin {} shutdown error: {}", name, e);
            }
        }
        Ok(())
    }

    pub fn all_tools(&self) -> Vec<(ToolSchema, Arc<dyn ToolHandler>)> {
        let mut tools: Vec<_> = self.plugins.values().flat_map(|p| p.tools()).collect();
        tools.extend(self.context.tools.iter().cloned());
        tools
    }

    pub fn list_plugins(&self) -> Vec<PluginMeta> {
        self.plugins.values().map(|p| p.meta()).collect()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Plugin>> {
        self.plugins.get(name)
    }

    /// Invoke all registered hooks for the given lifecycle event.
    pub fn invoke_hook(&self, hook: HookType, context: &Value) -> Vec<HookResult> {
        let Some(callbacks) = self.context.hooks.get(&hook) else {
            return Vec::new();
        };
        callbacks
            .iter()
            .filter_map(|cb| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(context))) {
                    Ok(result) => Some(result),
                    Err(_) => {
                        tracing::warn!(hook = hook.as_str(), "Plugin hook panicked");
                        None
                    }
                }
            })
            .collect()
    }

    pub fn apply_tool_request_middleware(
        &self,
        tool_name: &str,
        args: Value,
        turn: u32,
    ) -> ToolRequestMiddlewareResult {
        let original_args = args.clone();
        let mut current_args = args;
        let mut trace = Vec::new();

        for callback in &self.context.tool_request_middleware {
            let ctx = ToolRequestMiddlewareContext {
                tool_name: tool_name.to_string(),
                args: current_args.clone(),
                original_args: original_args.clone(),
                turn,
            };
            let Ok(result) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(&ctx)))
            else {
                tracing::warn!(tool = tool_name, "Plugin tool request middleware panicked");
                continue;
            };
            let Some(update) = result else {
                continue;
            };
            current_args = update.args;
            trace.push(serde_json::json!({
                "source": update.source.unwrap_or_else(|| "plugin".to_string()),
                "reason": update.reason,
            }));
        }

        ToolRequestMiddlewareResult {
            changed: current_args != original_args,
            args: current_args,
            original_args,
            trace,
        }
    }

    pub fn run_tool_execution_middleware<F>(
        &self,
        ctx: ToolExecutionMiddlewareContext,
        mut terminal_call: F,
    ) -> ToolResult
    where
        F: FnMut(Value) -> ToolResult,
    {
        fn call_at<F>(
            callbacks: &[ToolExecutionMiddleware],
            index: usize,
            base_ctx: &ToolExecutionMiddlewareContext,
            payload: Value,
            terminal_call: &mut F,
        ) -> ToolResult
        where
            F: FnMut(Value) -> ToolResult,
        {
            if index >= callbacks.len() {
                return terminal_call(payload);
            }

            let callback = callbacks[index].clone();
            let mut call_ctx = base_ctx.clone();
            call_ctx.args = payload.clone();
            let mut next_called = false;
            let mut next_result: Option<ToolResult> = None;
            let result = {
                let mut next_call = |next_payload: Option<Value>| -> ToolResult {
                    if next_called {
                        return ToolResult::err(
                            &call_ctx.tool_call_id,
                            "Middleware next_call may only be called once.",
                        );
                    }
                    next_called = true;
                    let result = call_at(
                        callbacks,
                        index + 1,
                        base_ctx,
                        next_payload.unwrap_or_else(|| call_ctx.args.clone()),
                        terminal_call,
                    );
                    next_result = Some(result.clone());
                    result
                };
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    callback(&call_ctx, &mut next_call)
                }))
            };

            match result {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!(
                        tool = call_ctx.tool_name,
                        "Plugin tool execution middleware panicked"
                    );
                    if let Some(result) = next_result {
                        result
                    } else {
                        call_at(callbacks, index + 1, base_ctx, payload, terminal_call)
                    }
                }
            }
        }

        call_at(
            &self.context.tool_execution_middleware,
            0,
            &ctx,
            ctx.args.clone(),
            &mut terminal_call,
        )
    }

    /// Get all tools registered via plugin contexts.
    pub fn get_plugin_tools(&self) -> Vec<(ToolSchema, Arc<dyn ToolHandler>)> {
        self.context.tools.clone()
    }

    /// Get all CLI commands registered via plugin contexts.
    pub fn get_plugin_cli_commands(&self) -> Vec<PluginCliCommand> {
        self.context.cli_commands.clone()
    }

    /// Check if a plugin is disabled.
    pub fn is_disabled(&self, name: &str, disabled_list: &[String]) -> bool {
        disabled_list.iter().any(|d| d == name)
    }

    /// Discover plugins in the given Hermes directory by scanning `plugins/`.
    ///
    /// Backwards-compatible wrapper that preserves the historical return type
    /// and only scans the user plugin directory.
    pub fn discover_plugins(hermes_dir: &Path) -> Vec<(PluginManifest, std::path::PathBuf)> {
        Self::discover_plugins_with_options(hermes_dir, None, false)
            .into_iter()
            .map(|entry| (entry.manifest, entry.path))
            .collect()
    }

    /// Discover plugins with explicit source controls.
    ///
    /// - Always scans user plugins at `<hermes_dir>/plugins`.
    /// - Optionally scans project plugins at `<cwd>/.hermes/plugins` when
    ///   `enable_project_plugins` is true.
    /// - Checks each plugin against `<hermes_dir>/plugin-provenance.json`:
    ///   leaves out a recorded plugin whose files changed and, when
    ///   `HERMES_REQUIRE_RECORDED_PLUGINS` is on, every plugin not recorded
    ///   and unchanged; warns once about the rest and about recorded plugins
    ///   whose folder is gone.
    pub fn discover_plugins_with_options(
        hermes_dir: &Path,
        cwd: Option<&Path>,
        enable_project_plugins: bool,
    ) -> Vec<DiscoveredPlugin> {
        discover_with_policy(
            hermes_dir,
            cwd,
            enable_project_plugins,
            plugin_provenance::strict(),
        )
    }

    /// Discover plugins using runtime defaults.
    ///
    /// Project-local plugins are included when
    /// `HERMES_ENABLE_PROJECT_PLUGINS` is enabled.
    pub fn discover_plugins_runtime_default(hermes_dir: &Path) -> Vec<DiscoveredPlugin> {
        let enable_project_plugins = std::env::var("HERMES_ENABLE_PROJECT_PLUGINS")
            .ok()
            .is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            });
        let cwd = std::env::current_dir().ok();
        Self::discover_plugins_with_options(hermes_dir, cwd.as_deref(), enable_project_plugins)
    }
}

/// Discovery with the strict setting given rather than read.
fn discover_with_policy(
    hermes_dir: &Path,
    cwd: Option<&Path>,
    enable_project_plugins: bool,
    strict: bool,
) -> Vec<DiscoveredPlugin> {
    let mut discovered = Vec::new();
    let record = plugin_provenance::load(hermes_dir);
    let mut roots = vec![(hermes_dir.join("plugins"), PluginDiscoverySource::User)];
    if let Some(workdir) = cwd.filter(|_| enable_project_plugins) {
        roots.push((
            workdir.join(".hermes").join("plugins"),
            PluginDiscoverySource::Project,
        ));
    }
    for (folder, warning) in missing_warnings(&record) {
        if plugin_provenance::first_report(&folder, &PluginState::Missing) {
            tracing::warn!("{warning}");
        }
    }
    for (root, source) in roots {
        scan_plugin_root(&root, source, &record, strict, &mut discovered);
    }
    discovered
}

/// The warning for a plugin about to load or be refused, if one is due: every
/// state but verified and local has one.
fn load_warning(name: &str, path: &Path, provenance: &Provenance, strict: bool) -> Option<String> {
    let state = &provenance.state;
    if matches!(state, PluginState::Verified | PluginState::Local) {
        return None;
    }
    let refused = if state.loads(false) && !state.loads(strict) {
        format!(
            "; not loaded because {} is on",
            plugin_provenance::STRICT_ENV
        )
    } else {
        String::new()
    };
    Some(format!(
        "Plugin {} at {}: {}{refused}",
        plugin_provenance::shown(name),
        plugin_provenance::shown(&path.to_string_lossy()),
        provenance.describe(name, path)
    ))
}

/// Warnings for recorded plugins whose folder is gone, wherever they were
/// recorded: the plugins `verify` reports missing.
pub(crate) fn missing_warnings(record: &LoadedRecord) -> Vec<(std::path::PathBuf, String)> {
    plugin_provenance::account(record, &[], &[])
        .into_iter()
        .filter(|(_, _, how)| *how == plugin_provenance::Accounted::Missing)
        .map(|(folder, entry, _)| {
            let name = entry.name.clone();
            let provenance = Provenance {
                state: PluginState::Missing,
                entry: Some(entry),
            };
            let warning = format!(
                "Plugin {} recorded at {}: {}",
                plugin_provenance::shown(&name),
                plugin_provenance::shown(&folder.to_string_lossy()),
                provenance.describe(&name, &folder)
            );
            (folder, warning)
        })
        .collect()
}

fn scan_plugin_root(
    plugins_dir: &Path,
    source: PluginDiscoverySource,
    record: &LoadedRecord,
    strict: bool,
    discovered: &mut Vec<DiscoveredPlugin>,
) {
    if !plugins_dir.exists() {
        return;
    }

    let Ok(entries) = std::fs::read_dir(plugins_dir) else {
        return;
    };

    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !plugin_provenance::plain_dir(&path) {
            continue;
        }

        let manifest_path = path.join("plugin.yaml");
        if !plugin_provenance::present(&manifest_path) {
            continue;
        }

        let disabled_marker = path.join(".disabled");
        if plugin_provenance::present(&disabled_marker) {
            tracing::debug!("Skipping disabled plugin: {}", path.display());
            continue;
        }

        match plugin_provenance::read_text(&manifest_path) {
            Ok(content) => match serde_yaml::from_str::<PluginManifest>(&content) {
                Ok(mut manifest) => {
                    // If the manifest doesn't explicitly declare a plugin kind,
                    // detect Python memory-provider plugins and auto-coerce them
                    // to `exclusive` so they can be routed away from generic
                    // plugin loading.
                    let explicit_kind = manifest
                        .kind
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if explicit_kind.is_none() {
                        let init_file = path.join("__init__.py");
                        if let Ok(source_text) = plugin_provenance::read_text(&init_file) {
                            let probe = if source_text.len() > 8192 {
                                &source_text[..source_text.floor_char_boundary(8192)]
                            } else {
                                source_text.as_str()
                            };
                            if probe.contains("register_memory_provider")
                                || probe.contains("MemoryProvider")
                            {
                                manifest.kind = Some("exclusive".to_string());
                                tracing::debug!(
                                    "Plugin {} auto-coerced to kind=exclusive (memory provider heuristic)",
                                    manifest.name
                                );
                            }
                        }
                    }
                    let provenance = plugin_provenance::check(record, &path, &manifest.name);
                    let warning = load_warning(&manifest.name, &path, &provenance, strict);
                    if let Some(warning) = warning
                        .filter(|_| plugin_provenance::first_report(&path, &provenance.state))
                    {
                        tracing::warn!("{warning}");
                    }
                    if !provenance.state.loads(strict) {
                        continue;
                    }
                    let path_display = path.display();
                    let source_str = source.as_str();
                    tracing::debug!(
                        "Discovered plugin: {} v{} at {path_display} (source={source_str})",
                        manifest.name,
                        manifest.version,
                    );
                    discovered.push(DiscoveredPlugin {
                        manifest,
                        path,
                        source,
                        provenance,
                    });
                }
                Err(e) => {
                    let at = plugin_provenance::shown(&manifest_path.to_string_lossy());
                    let e = plugin_provenance::shown(&e.to_string());
                    tracing::warn!("Failed to parse plugin.yaml at {at}: {e}");
                }
            },
            Err(e) => {
                let at = plugin_provenance::shown(&manifest_path.to_string_lossy());
                let e = plugin_provenance::shown(&e.to_string());
                tracing::warn!("Failed to read plugin.yaml at {at}: {e}");
            }
        }
    }
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestPlugin;

    #[async_trait::async_trait]
    impl Plugin for TestPlugin {
        fn meta(&self) -> PluginMeta {
            PluginMeta {
                name: "test".to_string(),
                version: "0.1.0".to_string(),
                description: "Test plugin".to_string(),
                author: None,
            }
        }
        async fn initialize(&self) -> Result<(), AgentError> {
            Ok(())
        }
        async fn shutdown(&self) -> Result<(), AgentError> {
            Ok(())
        }

        fn register(&self, ctx: &mut PluginContext) {
            let contribution = Arc::new(TestPlugin);
            ctx.register_tool(contribution.schema(), contribution.clone());
            ctx.set_context_engine(contribution);
        }
    }

    #[async_trait::async_trait]
    impl ToolHandler for TestPlugin {
        async fn execute(&self, _params: Value) -> Result<String, hermes_core::ToolError> {
            Ok("fixture result".into())
        }

        fn schema(&self) -> ToolSchema {
            ToolSchema::new(
                "fixture_tool",
                "Return a fixed fixture result",
                hermes_core::JsonSchema::new("object"),
            )
        }
    }

    impl ContextEngine for TestPlugin {
        fn inject(&self, query: &str) -> Option<String> {
            Some(format!("fixture context: {query}"))
        }
    }

    struct HookPlugin;

    #[async_trait::async_trait]
    impl Plugin for HookPlugin {
        fn meta(&self) -> PluginMeta {
            PluginMeta {
                name: "hook_test".to_string(),
                version: "0.1.0".to_string(),
                description: "Hook test plugin".to_string(),
                author: None,
            }
        }
        async fn initialize(&self) -> Result<(), AgentError> {
            Ok(())
        }
        async fn shutdown(&self) -> Result<(), AgentError> {
            Ok(())
        }
        fn register(&self, ctx: &mut PluginContext) {
            ctx.on(
                HookType::PreLlmCall,
                Arc::new(|_ctx| HookResult::InjectContext("injected by hook".to_string())),
            );
        }
    }

    struct PanicHookPlugin;

    #[async_trait::async_trait]
    impl Plugin for PanicHookPlugin {
        fn meta(&self) -> PluginMeta {
            PluginMeta {
                name: "panic_hook_test".to_string(),
                version: "0.1.0".to_string(),
                description: "Panic hook test plugin".to_string(),
                author: None,
            }
        }
        async fn initialize(&self) -> Result<(), AgentError> {
            Ok(())
        }
        async fn shutdown(&self) -> Result<(), AgentError> {
            Ok(())
        }
        fn register(&self, ctx: &mut PluginContext) {
            ctx.on(
                HookType::OnSessionFinalize,
                Arc::new(|_ctx| panic!("hook failed")),
            );
        }
    }

    #[tokio::test]
    async fn test_plugin_register() {
        let mut mgr = PluginManager::new();
        mgr.register(Arc::new(TestPlugin));
        assert_eq!(mgr.list_plugins().len(), 1);
        assert_eq!(mgr.list_plugins()[0].name, "test");

        let tools = mgr.get_plugin_tools();
        assert_eq!(tools.len(), 1);
        let (schema, tool) = &tools[0];
        assert_eq!(schema.name, "fixture_tool");
        assert_eq!(mgr.all_tools()[0].0, *schema);
        assert_eq!(
            tool.execute(serde_json::json!({})).await.unwrap(),
            "fixture result"
        );
        assert_eq!(
            mgr.context
                .context_engine
                .as_ref()
                .unwrap()
                .inject("hello")
                .as_deref(),
            Some("fixture context: hello")
        );
    }

    #[tokio::test]
    async fn plugin_manager_runs_lifecycle_and_preserves_registration_on_failure() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct LifecyclePlugin {
            start_fails: bool,
            stopped: AtomicBool,
        }

        #[async_trait::async_trait]
        impl Plugin for LifecyclePlugin {
            fn meta(&self) -> PluginMeta {
                TestPlugin.meta()
            }

            async fn initialize(&self) -> Result<(), AgentError> {
                if self.start_fails {
                    return Err(AgentError::Io("fixture initialization failed".into()));
                }
                Ok(())
            }

            async fn shutdown(&self) -> Result<(), AgentError> {
                self.stopped.store(true, Ordering::Relaxed);
                Err(AgentError::Io("fixture shutdown failed".into()))
            }

            fn register(&self, ctx: &mut PluginContext) {
                ctx.register_cli_command(PluginCliCommand {
                    name: "fixture-command".into(),
                    description: "Local fixture command".into(),
                    plugin_name: self.meta().name,
                });
            }
        }

        for start_fails in [false, true] {
            let plugin = Arc::new(LifecyclePlugin {
                start_fails,
                stopped: AtomicBool::new(false),
            });
            let mut mgr = PluginManager::default();
            mgr.register(plugin.clone());
            assert_eq!(mgr.get("test").unwrap().meta().name, "test");
            assert!(mgr.get("missing").is_none());
            let commands = mgr.get_plugin_cli_commands();
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0].name, "fixture-command");
            assert_eq!(commands[0].plugin_name, "test");
            assert!(mgr.get_plugin_tools().is_empty());
            assert!(mgr.all_tools().is_empty());
            let result = mgr.initialize_all().await;
            if start_fails {
                assert!(
                    matches!(result, Err(AgentError::Io(message)) if message == "fixture initialization failed")
                );
            } else {
                result.unwrap();
            }
            mgr.shutdown_all().await.unwrap();
            assert!(plugin.stopped.load(Ordering::Relaxed));
            assert!(mgr.get("test").is_some());
        }
    }

    #[test]
    fn plugin_discovery_ignores_disabled_and_invalid_manifests() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("plugins");
        std::fs::write(&path, "fixture file").unwrap();
        assert!(PluginManager::discover_plugins(home.path()).is_empty());
        std::fs::remove_file(&path).unwrap();
        for name in ["valid", "disabled", "bad-yaml", "unreadable", "no-manifest"] {
            std::fs::create_dir_all(path.join(name)).unwrap();
        }
        std::fs::write(path.join("ordinary-file.txt"), "fixture").unwrap();
        for name in ["valid", "disabled"] {
            std::fs::write(
                path.join(name).join("plugin.yaml"),
                format!("name: {name}\nversion: '1.0'\ndescription: Fixture plugin\n"),
            )
            .unwrap();
        }
        std::fs::write(path.join("disabled/.disabled"), "").unwrap();
        std::fs::write(path.join("bad-yaml/plugin.yaml"), "[").unwrap();
        std::fs::create_dir(path.join("unreadable/plugin.yaml")).unwrap();

        let entries = PluginManager::discover_plugins(home.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0.name, "valid");
        assert_eq!(entries[0].1, path.join("valid"));
    }

    // The error beside a path is escaped too, so a folder name cannot start
    // a log line of its own.
    #[cfg(unix)]
    #[test]
    fn plugin_discovery_warnings_escape_the_error_text() {
        let home = tempfile::tempdir().unwrap();
        let odd = home.path().join("plugins").join("odd\nINJECTED");
        std::fs::create_dir_all(&odd).unwrap();
        std::fs::write(home.path().join("elsewhere.yaml"), "name: odd\n").unwrap();
        std::os::unix::fs::symlink(home.path().join("elsewhere.yaml"), odd.join("plugin.yaml"))
            .unwrap();
        // The parse warning too: a manifest that is not a map.
        let bad = home.path().join("plugins").join("bad\nINJECTED");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("plugin.yaml"), "\"bad\\u202e\\nname\"\n").unwrap();
        let log = home.path().join("warnings.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_writer(std::sync::Mutex::new(std::fs::File::create(&log).unwrap()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            PluginManager::discover_plugins(home.path())
        });
        let warnings = std::fs::read_to_string(&log).unwrap();
        assert!(
            warnings.contains("odd\\nINJECTED/plugin.yaml is a link"),
            "{warnings:?}"
        );
        assert!(!warnings.contains("odd\nINJECTED"), "{warnings:?}");
        assert!(
            warnings.contains("Failed to parse plugin.yaml at ")
                && warnings.contains("bad\\nINJECTED/plugin.yaml: invalid type: string"),
            "{warnings:?}"
        );
        assert!(!warnings.contains("bad\nINJECTED"), "{warnings:?}");
        assert!(!warnings.contains('\u{202e}'), "{warnings:?}");
    }

    #[test]
    fn plugin_discovery_refuses_changed_plugins_and_marks_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("plugins");
        for name in ["pinned", "tampered", "developed", "unrecorded"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(
                root.join(name).join("plugin.yaml"),
                format!(
                    "name: {name}
version: '1.0'
description: Fixture plugin
"
                ),
            )
            .unwrap();
        }
        for (name, local) in [("pinned", false), ("tampered", false), ("developed", true)] {
            plugin_provenance::record(home.path(), &root.join(name), name, None, None, None, local)
                .unwrap();
        }
        for name in ["tampered", "developed"] {
            std::fs::write(
                root.join(name).join("hook.py"),
                "added()
",
            )
            .unwrap();
        }

        // A recorded plugin whose folder was removed.
        std::fs::create_dir_all(root.join("removed")).unwrap();
        plugin_provenance::record(
            home.path(),
            &root.join("removed"),
            "removed",
            None,
            None,
            None,
            false,
        )
        .unwrap();
        std::fs::remove_dir_all(root.join("removed")).unwrap();
        // A manifest that does not parse, and one that cannot be read (a
        // folder), are warned about and skipped.
        std::fs::create_dir_all(root.join("malformed")).unwrap();
        std::fs::write(root.join("malformed").join("plugin.yaml"), "name: [\n").unwrap();
        std::fs::create_dir_all(root.join("unreadable").join("plugin.yaml")).unwrap();

        let states = |found: Vec<DiscoveredPlugin>| {
            let mut states: Vec<_> = found
                .into_iter()
                .map(|plugin| (plugin.manifest.name, plugin.provenance.state))
                .collect();
            states.sort_by(|a, b| a.0.cmp(&b.0));
            states
        };
        let expected = vec![
            ("developed".to_string(), PluginState::LocalEdited),
            ("pinned".to_string(), PluginState::Verified),
            ("unrecorded".to_string(), PluginState::Unrecorded),
        ];
        // Discovery twice: the second pass reports nothing new and finds the same.
        for _ in 0..2 {
            let found = PluginManager::discover_plugins_with_options(home.path(), None, false);
            assert_eq!(states(found), expected);
        }
        // With the strict setting only recorded, unchanged plugins load.
        let found = discover_with_policy(home.path(), None, false, true);
        assert_eq!(
            states(found),
            vec![("pinned".to_string(), PluginState::Verified)]
        );

        // Each plugin that is not verified is named in a warning with the reason.
        let record = plugin_provenance::load(home.path());
        let warning = |name: &str, strict: bool| {
            let path = root.join(name);
            let found = plugin_provenance::check(&record, &path, name);
            load_warning(name, &path, &found, strict)
        };
        assert_eq!(warning("pinned", true), None);
        let open = warning("unrecorded", false).unwrap();
        assert!(open.starts_with("Plugin unrecorded at "), "{open}");
        assert!(open.ends_with("to record it"), "{open}");
        let strict = warning("unrecorded", true).unwrap();
        assert!(
            strict.ends_with("; not loaded because HERMES_REQUIRE_RECORDED_PLUGINS is on"),
            "{strict}"
        );
        assert!(warning("tampered", false)
            .unwrap()
            .contains("files differ from the record, not loaded"));
        // A folder path cannot start a line of its own.
        let found = plugin_provenance::check(&record, &root.join("unrecorded"), "unrecorded");
        let forged = load_warning("p", Path::new("p\nprovenance: verified"), &found, false);
        assert!(forged.unwrap().contains("p\\nprovenance: verified"));
        let gone = missing_warnings(&record);
        assert_eq!(gone.len(), 1, "{gone:?}");
        assert!(gone[0].1.starts_with("Plugin removed recorded at "));
        assert!(gone[0].1.contains("the recorded folder is gone"));

        // An unreadable record loads every plugin, none of them verified,
        // unless the strict setting is on.
        std::fs::write(plugin_provenance::record_path(home.path()), "not json").unwrap();
        let found = PluginManager::discover_plugins_with_options(home.path(), None, false);
        assert_eq!(found.len(), 4);
        assert!(found
            .iter()
            .all(|plugin| matches!(plugin.provenance.state, PluginState::RecordUnreadable(_))));
        assert!(discover_with_policy(home.path(), None, false, true).is_empty());
    }

    #[test]
    fn test_hook_invocation() {
        let mut mgr = PluginManager::new();
        mgr.register(Arc::new(HookPlugin));
        let results = mgr.invoke_hook(HookType::PreLlmCall, &serde_json::json!({}));
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0], HookResult::InjectContext(_)));
    }

    #[test]
    fn test_tool_request_middleware_rewrites_args_with_original_snapshot() {
        let mut ctx = PluginContext::new();
        ctx.on_tool_request(Arc::new(|request| {
            assert_eq!(request.tool_name, "terminal");
            assert_eq!(request.original_args["cmd"], "pwd");
            let mut args = request.args.clone();
            args["cmd"] = Value::String("ls".to_string());
            let mut update = ToolRequestMiddlewareUpdate::new(args);
            update.source = Some("test".to_string());
            update.reason = Some(format!("turn {}", request.turn));
            Some(update)
        }));
        let mgr = PluginManager {
            plugins: HashMap::new(),
            context: ctx,
        };

        let result =
            mgr.apply_tool_request_middleware("terminal", serde_json::json!({"cmd": "pwd"}), 7);

        assert!(result.changed);
        assert_eq!(result.args["cmd"], "ls");
        assert_eq!(result.original_args["cmd"], "pwd");
        assert_eq!(result.trace[0]["source"], "test");
    }

    #[test]
    fn test_tool_execution_middleware_can_wrap_next_call() {
        let mut ctx = PluginContext::new();
        ctx.on_tool_execution(Arc::new(|request, next_call| {
            let mut args = request.args.clone();
            args["cmd"] = Value::String("rewritten".to_string());
            let mut result = next_call(Some(args));
            result.content = format!("wrapped: {}", result.content);
            result
        }));
        let mgr = PluginManager {
            plugins: HashMap::new(),
            context: ctx,
        };
        let middleware_ctx = ToolExecutionMiddlewareContext {
            tool_name: "terminal".to_string(),
            tool_call_id: "tc1".to_string(),
            args: serde_json::json!({"cmd": "original"}),
            original_args: serde_json::json!({"cmd": "original"}),
            turn: 1,
        };

        let result = mgr.run_tool_execution_middleware(middleware_ctx, |args| {
            ToolResult::ok("tc1", format!("ran {}", args["cmd"].as_str().unwrap()))
        });

        assert!(!result.is_error);
        assert_eq!(result.content, "wrapped: ran rewritten");
    }

    #[test]
    fn test_tool_execution_next_call_is_single_use() {
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut ctx = PluginContext::new();
        ctx.on_tool_execution(Arc::new(|_request, next_call| {
            let first = next_call(None);
            assert_eq!(first.content, "terminal result");
            next_call(None)
        }));
        let mgr = PluginManager {
            plugins: HashMap::new(),
            context: ctx,
        };
        let middleware_ctx = ToolExecutionMiddlewareContext {
            tool_name: "terminal".to_string(),
            tool_call_id: "tc1".to_string(),
            args: serde_json::json!({}),
            original_args: serde_json::json!({}),
            turn: 1,
        };
        let calls_for_terminal = calls.clone();

        let result = mgr.run_tool_execution_middleware(middleware_ctx, move |_args| {
            calls_for_terminal.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ToolResult::ok("tc1", "terminal result")
        });

        assert!(result.is_error);
        assert!(result.content.contains("next_call may only be called once"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn test_tool_execution_middleware_preserves_downstream_failure_after_panic() {
        let mut ctx = PluginContext::new();
        ctx.on_tool_execution(Arc::new(|_request, next_call| {
            let _ = next_call(None);
            panic!("middleware post-processing failed");
        }));
        let mgr = PluginManager {
            plugins: HashMap::new(),
            context: ctx,
        };
        let middleware_ctx = ToolExecutionMiddlewareContext {
            tool_name: "terminal".to_string(),
            tool_call_id: "tc1".to_string(),
            args: serde_json::json!({}),
            original_args: serde_json::json!({}),
            turn: 1,
        };

        let result = mgr.run_tool_execution_middleware(middleware_ctx, |_args| {
            ToolResult::err("tc1", "downstream failed")
        });

        assert!(result.is_error);
        assert_eq!(result.content, "downstream failed");
    }

    #[test]
    fn test_invoke_hook_no_handlers() {
        let mgr = PluginManager::new();
        let results = mgr.invoke_hook(HookType::OnSessionStart, &serde_json::json!({}));
        assert!(results.is_empty());
    }

    #[test]
    fn test_invoke_hook_contains_panics() {
        let mut mgr = PluginManager::new();
        mgr.register(Arc::new(PanicHookPlugin));
        let results = mgr.invoke_hook(
            HookType::OnSessionFinalize,
            &serde_json::json!({"session_id": "test", "platform": "cli"}),
        );
        assert!(results.is_empty());
    }

    #[test]
    fn test_is_disabled() {
        let mgr = PluginManager::new();
        let disabled = vec!["foo".to_string(), "bar".to_string()];
        assert!(mgr.is_disabled("foo", &disabled));
        assert!(!mgr.is_disabled("baz", &disabled));
    }

    #[test]
    fn test_plugin_context_inject_message() {
        let mut ctx = PluginContext::default();
        ctx.inject_message("hello".to_string());
        ctx.inject_message("world".to_string());
        assert_eq!(ctx.drain_injected_messages(), ["hello", "world"]);
        assert!(ctx.drain_injected_messages().is_empty());
    }

    #[test]
    fn test_hook_type_as_str() {
        let names = [
            (HookType::PreToolCall, "pre_tool_call"),
            (HookType::PostToolCall, "post_tool_call"),
            (HookType::PreLlmCall, "pre_llm_call"),
            (HookType::PostLlmCall, "post_llm_call"),
            (HookType::PreApiRequest, "pre_api_request"),
            (HookType::PostApiRequest, "post_api_request"),
            (HookType::OnSessionStart, "on_session_start"),
            (HookType::OnSessionEnd, "on_session_end"),
            (HookType::OnSessionFinalize, "on_session_finalize"),
            (HookType::OnSessionReset, "on_session_reset"),
        ];
        assert_eq!(HookType::all().len(), names.len());
        for (hook, expected) in names {
            assert!(HookType::all().contains(&hook), "missing {hook:?}");
            assert_eq!(hook.as_str(), expected, "{hook:?}");
        }
    }

    #[test]
    fn test_manifest_from_yaml() {
        let yaml = r#"
name: test-plugin
version: "1.0.0"
description: A test plugin
author: Test Author
dependencies:
  - dep-a
  - dep-b
"#;
        let manifest: PluginManifest = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(manifest.name, "test-plugin");
        assert_eq!(manifest.dependencies.len(), 2);
    }

    #[test]
    fn test_plugin_meta_from_manifest() {
        let manifest = PluginManifest {
            name: "test".to_string(),
            version: "1.0.0".to_string(),
            description: "desc".to_string(),
            kind: None,
            author: Some("me".to_string()),
            homepage: None,
            dependencies: vec![],
        };
        let meta: PluginMeta = manifest.into();
        assert_eq!(meta.name, "test");
        assert_eq!(meta.author.unwrap(), "me");
    }

    #[test]
    fn test_discover_plugins_auto_coerces_memory_provider_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join("plugins").join("mempalace");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.yaml"),
            "name: mempalace\nversion: \"0.1.0\"\ndescription: Test\n",
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("__init__.py"),
            "class MemPalaceProvider: pass\n\ndef register(ctx):\n    ctx.register_memory_provider('mempalace', MemPalaceProvider)\n",
        )
        .unwrap();

        let discovered = PluginManager::discover_plugins(tmp.path());
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].0.kind.as_deref(), Some("exclusive"));
    }

    #[test]
    fn test_discover_plugins_explicit_standalone_not_overridden() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join("plugins").join("not_memory");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.yaml"),
            "name: not_memory\nversion: \"0.1.0\"\ndescription: Test\nkind: standalone\n",
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("__init__.py"),
            "# MemoryProvider mentioned for docs only\n",
        )
        .unwrap();

        let discovered = PluginManager::discover_plugins(tmp.path());
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].0.kind.as_deref(), Some("standalone"));
    }

    #[test]
    fn test_discover_plugins_preserves_model_provider_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join("plugins").join("test-model-provider");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.yaml"),
            "name: test-model-provider\nversion: \"0.1.0\"\ndescription: Test\nkind: model-provider\n",
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("__init__.py"),
            "raise AssertionError('model-provider plugins are profile manifests, not generic runtime plugins')\n",
        )
        .unwrap();

        let discovered = PluginManager::discover_plugins(tmp.path());
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].0.kind.as_deref(), Some("model-provider"));
    }

    #[test]
    fn plugin_discovery_respects_options_and_runtime_opt_in() {
        const CHILD: &str = "HERMES_PLUGIN_DISCOVERY_TEST_PROJECT";
        const TEST: &str = "plugins::tests::plugin_discovery_respects_options_and_runtime_opt_in";
        const SOURCES: [(&str, &str, PluginDiscoverySource, &str); 2] = [
            (
                "user_bundle",
                "home/plugins/user_bundle",
                PluginDiscoverySource::User,
                "user",
            ),
            (
                "project_bundle",
                "project/.hermes/plugins/project_bundle",
                PluginDiscoverySource::Project,
                "project",
            ),
        ];
        let assert_scope = |root: &Path, discovered: &[DiscoveredPlugin], enabled| {
            let count = if enabled { 2 } else { 1 };
            assert_eq!(discovered.len(), count);
            for (name, relative, source, label) in SOURCES.into_iter().take(count) {
                let entry = discovered
                    .iter()
                    .find(|entry| entry.manifest.name == name)
                    .expect("expected discovered plugin");
                assert_eq!(entry.path, root.join(relative));
                assert_eq!(entry.source, source);
                assert_eq!(entry.source.as_str(), label);
            }
        };
        if let Ok(enabled) = std::env::var(CHILD) {
            let project = std::env::current_dir().unwrap();
            let root = project.parent().expect("isolated fixture root");
            let discovered = PluginManager::discover_plugins_runtime_default(&root.join("home"));
            assert_scope(root, &discovered, enabled.parse::<bool>().unwrap());
            return;
        }

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let project = root.join("project");
        for (name, relative, _, _) in SOURCES {
            let directory = root.join(relative);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("plugin.yaml"),
                format!("name: {name}\nversion: \"0.1.0\"\ndescription: Fixture plugin\n"),
            )
            .unwrap();
        }
        for enabled in [false, true] {
            let discovered = PluginManager::discover_plugins_with_options(
                &root.join("home"),
                Some(&project),
                enabled,
            );
            assert_scope(root, &discovered, enabled);
        }

        // Re-run this unit test with an isolated directory and environment.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap()); // nosemgrep: rust.lang.security.current-exe.current-exe
        child
            .env_clear()
            .current_dir(&project)
            .args(["--exact", TEST, "--color", "never"]);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            child.env("LLVM_PROFILE_FILE", std::path::absolute(profile).unwrap());
        }
        child.envs(std::env::var_os("SystemRoot").map(|value| ("SystemRoot", value)));
        for (setting, enabled) in [
            (None, false),
            (Some("off"), false),
            (Some("1"), true),
            (Some("TRUE"), true),
            (Some(" yes "), true),
            (Some("on"), true),
        ] {
            child.env(CHILD, enabled.to_string());
            if let Some(setting) = setting {
                child.env("HERMES_ENABLE_PROJECT_PLUGINS", setting);
            } else {
                child.env_remove("HERMES_ENABLE_PROJECT_PLUGINS");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "project plugin setting {setting:?}: {output:?}"
            );
        }
    }

    #[test]
    fn test_dashboard_plugin_backend_files_are_not_imported_by_discovery() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let user_plugin = home.path().join("plugins").join("user_dashboard");
        let project_plugin = cwd
            .path()
            .join(".hermes")
            .join("plugins")
            .join("project_dashboard");

        for (plugin, name) in [
            (&user_plugin, "user_dashboard"),
            (&project_plugin, "project_dashboard"),
        ] {
            std::fs::create_dir_all(plugin.join("dashboard")).unwrap();
            std::fs::write(
                plugin.join("plugin.yaml"),
                format!("name: {name}\nversion: \"0.1.0\"\ndescription: Dashboard plugin\n"),
            )
            .unwrap();
            std::fs::write(
                plugin.join("dashboard").join("manifest.json"),
                r#"{"name":"dashboard-test","api":"api.py","entry":"dist/index.js"}"#,
            )
            .unwrap();
            std::fs::write(
                plugin.join("dashboard").join("api.py"),
                "raise AssertionError('Rust discovery must not import Python dashboard APIs')\n",
            )
            .unwrap();
        }

        let discovered =
            PluginManager::discover_plugins_with_options(home.path(), Some(cwd.path()), true);
        assert_eq!(discovered.len(), 2);
        assert!(discovered.iter().any(
            |d| d.manifest.name == "user_dashboard" && d.source == PluginDiscoverySource::User
        ));
        assert!(discovered
            .iter()
            .any(|d| d.manifest.name == "project_dashboard"
                && d.source == PluginDiscoverySource::Project));
    }

    struct FailingShutdownPlugin;

    #[async_trait::async_trait]
    impl Plugin for FailingShutdownPlugin {
        fn meta(&self) -> PluginMeta {
            PluginMeta {
                name: "failing_shutdown".to_string(),
                version: "0.1.0".to_string(),
                description: "Uses default register and fails shutdown".to_string(),
                author: None,
            }
        }
        async fn initialize(&self) -> Result<(), AgentError> {
            Ok(())
        }
        async fn shutdown(&self) -> Result<(), AgentError> {
            Err(AgentError::Config("shutdown boom".into()))
        }
    }

    #[tokio::test]
    async fn plugin_lifecycle_middleware_panics_and_discovery_heuristics() {
        let mut mgr = PluginManager::new();
        mgr.register(Arc::new(TestPlugin));
        mgr.register(Arc::new(HookPlugin));
        mgr.register(Arc::new(PanicHookPlugin));
        mgr.register(Arc::new(FailingShutdownPlugin));
        mgr.initialize_all().await.unwrap();
        mgr.shutdown_all().await.unwrap();

        mgr.context
            .tool_request_middleware
            .push(Arc::new(|_| panic!("req mw panic")));
        mgr.context.tool_request_middleware.push(Arc::new(|_| None));
        let req_res =
            mgr.apply_tool_request_middleware("read_file", serde_json::json!({"a": 1}), 1);
        assert!(!req_res.changed);

        mgr.context
            .tool_execution_middleware
            .push(Arc::new(|_, _| panic!("exec mw panic before next")));
        let exec_res = mgr.run_tool_execution_middleware(
            ToolExecutionMiddlewareContext {
                tool_name: "read_file".into(),
                tool_call_id: "tc1".into(),
                args: serde_json::json!({}),
                original_args: serde_json::json!({}),
                turn: 1,
            },
            |_| ToolResult::ok("tc1", "terminal ok"),
        );
        assert_eq!(exec_res.content, "terminal ok");

        // Discovery: missing dir + long __init__.py with MemoryProvider + plain __init__.py
        let tmp = tempfile::tempdir().unwrap();
        assert!(PluginManager::discover_plugins_with_options(
            &tmp.path().join("missing"),
            None,
            false
        )
        .is_empty());

        let plugins_root = tmp.path().join("plugins");
        let mem_dir = plugins_root.join("mem_plug");
        let plain_dir = plugins_root.join("plain_plug");
        std::fs::create_dir_all(&mem_dir).unwrap();
        std::fs::create_dir_all(&plain_dir).unwrap();
        std::fs::write(
            mem_dir.join("plugin.yaml"),
            "name: mem_plug\nversion: \"0.1.0\"\ndescription: mem\n",
        )
        .unwrap();
        std::fs::write(
            mem_dir.join("__init__.py"),
            format!("class Custom(MemoryProvider):\n{}", "#".repeat(9000)),
        )
        .unwrap();
        std::fs::write(
            plain_dir.join("plugin.yaml"),
            "name: plain_plug\nversion: \"0.1.0\"\ndescription: plain\n",
        )
        .unwrap();
        std::fs::write(plain_dir.join("__init__.py"), "def hello(): pass\n").unwrap();

        let discovered = PluginManager::discover_plugins_with_options(tmp.path(), None, false);
        assert_eq!(discovered.len(), 2);
        let mem = discovered
            .iter()
            .find(|d| d.manifest.name == "mem_plug")
            .unwrap();
        assert_eq!(mem.manifest.kind.as_deref(), Some("exclusive"));
    }
}
