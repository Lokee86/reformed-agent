//! Runtime tool-planning helpers for resolving per-platform toolset configuration.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo,
        clippy::unreachable
    )
)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use hermes_agent::coding_context::coding_toolset_selection;
use hermes_config::GatewayConfig;
use hermes_core::ToolSchema;
use hermes_tools::mcp_gateway::{is_mcp_gateway_registered, is_mcp_server_tool, MCP_GATEWAY_TOOL};
use hermes_tools::{ToolRegistry, ToolsetManager};

/// Normalize platform aliases used by runtime adapters to config keys.
pub fn normalize_platform_key(platform: &str) -> String {
    match platform.trim().to_ascii_lowercase().as_str() {
        "local" => "cli".to_string(),
        "tg" => "telegram".to_string(),
        "dc" => "discord".to_string(),
        other => other.to_string(),
    }
}

/// Runtime defaults when no explicit `platform_toolsets` entry exists.
pub fn default_platform_toolsets() -> HashMap<String, Vec<String>> {
    let mut map = hermes_config::config::default_platform_toolsets();
    map.entry("api_server".to_string())
        .or_insert_with(|| vec!["hermes-api-server".to_string()]);
    map
}

/// Configured toolset tokens for a platform: its entry, even an empty one,
/// else the platform default.
pub fn configured_platform_toolsets(config: &GatewayConfig, platform: &str) -> Vec<String> {
    let key = normalize_platform_key(platform);
    if let Some(custom) = config.platform_toolsets.get(&key) {
        return custom.clone();
    }
    default_platform_toolsets()
        .remove(&key)
        .unwrap_or_else(|| vec!["hermes-telegram".to_string()])
}

fn canonical_toolset_token(token: &str) -> String {
    let mut token = token.trim().to_ascii_lowercase();
    if let Some(stripped) = token
        .strip_suffix("_tools")
        .or_else(|| token.strip_suffix("-tools"))
    {
        token = stripped.to_string();
    }
    match token.as_str() {
        "image-gen" | "imagegen" => "image_gen".to_string(),
        "video-gen" | "videogen" => "video_gen".to_string(),
        "code-execution" | "code" => "code_execution".to_string(),
        "session-search" => "session_search".to_string(),
        "home-assistant" | "home_assistant" | "ha" => "homeassistant".to_string(),
        "mixture-of-agents" | "mixture-of-agent" | "mixture" | "moa" => {
            "mixture_of_agents".to_string()
        }
        "browser-use" | "browser_use" => "browser".to_string(),
        "voice-mode" | "voice_mode" => "voice".to_string(),
        "hermes_cli" => "hermes-cli".to_string(),
        "hermes_acp" => "hermes-acp".to_string(),
        "hermes_api_server" => "hermes-api-server".to_string(),
        "hermes_cron" => "hermes-cron".to_string(),
        "hermes_telegram" => "hermes-telegram".to_string(),
        "hermes_discord" => "hermes-discord".to_string(),
        "hermes_whatsapp" => "hermes-whatsapp".to_string(),
        "hermes_slack" => "hermes-slack".to_string(),
        _ => token,
    }
}

fn platform_has_custom_toolsets(config: &GatewayConfig, key: &str) -> bool {
    config.platform_toolsets.contains_key(key)
}

fn append_live_mcp_toolsets(requested: &mut Vec<String>, manager: &ToolsetManager) {
    let mut live_mcp: Vec<String> = manager
        .list_toolsets()
        .into_iter()
        .filter(|name| name.starts_with("mcp-"))
        .collect();
    live_mcp.sort();
    for name in live_mcp {
        if !requested.contains(&name) {
            requested.push(name);
        }
    }
}

fn candidate_toolset_tokens<'a>(canonical: &'a str, original: &'a str) -> Vec<&'a str> {
    if canonical == original {
        vec![canonical]
    } else {
        vec![canonical, original]
    }
}

fn platform_bundle_non_core_tools(manager: &ToolsetManager, name: &str) -> Option<Vec<String>> {
    let resolved = manager.resolve_toolset(name).ok()?;
    if !name.starts_with("hermes-") {
        return Some(resolved);
    }

    let core: HashSet<String> = manager
        .resolve_toolset("hermes-cli")
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut delta: Vec<String> = resolved
        .into_iter()
        .filter(|tool| !core.contains(tool))
        .collect();
    delta.sort();
    Some(delta)
}

fn apply_disabled_toolsets(
    names: &mut HashSet<String>,
    disabled_toolsets: &[String],
    manager: &ToolsetManager,
) {
    for token in disabled_toolsets {
        let original = token.trim();
        if original.is_empty() {
            continue;
        }
        let canonical = canonical_toolset_token(original);
        let mut matched = false;
        for candidate in candidate_toolset_tokens(&canonical, original) {
            if let Some(to_remove) = platform_bundle_non_core_tools(manager, candidate) {
                for name in to_remove {
                    names.remove(&name);
                }
                matched = true;
                break;
            }
        }
        if !matched {
            tracing::warn!("Unknown disabled toolset/token '{}'", original);
        }
    }
}

fn coding_focus_toolsets(
    config: &GatewayConfig,
    platform: &str,
    manager: &ToolsetManager,
) -> Option<Vec<String>> {
    let key = normalize_platform_key(platform);
    if platform_has_custom_toolsets(config, &key) {
        return None;
    }
    coding_toolset_selection(Some(&key), None, Some(&config.agent.coding_context))?;

    let mut requested = vec!["coding".to_string()];
    append_live_mcp_toolsets(&mut requested, manager);
    Some(requested)
}

/// Tool names a `platform_toolsets` token stands for, or `None` when it names
/// no toolset or tool in the registry.
fn resolve_toolset_token(
    token: &str,
    manager: &ToolsetManager,
    registry: &ToolRegistry,
) -> Option<Vec<String>> {
    let canonical = canonical_toolset_token(token);
    candidate_toolset_tokens(&canonical, token)
        .into_iter()
        .find_map(|candidate| {
            manager.resolve_toolset(candidate).ok().or_else(|| {
                registry
                    .get_tool(candidate)
                    .is_some()
                    .then(|| vec![candidate.to_string()])
            })
        })
}

/// `platform_toolsets` entries that name no toolset or tool in `registry`, as
/// sorted `(platform, token)` pairs. The runtime skips these with only a log
/// line, so `hermes config check` reports them.
pub fn unknown_platform_toolset_tokens(
    config: &GatewayConfig,
    registry: &Arc<ToolRegistry>,
) -> Vec<(String, String)> {
    let manager = ToolsetManager::new(Arc::clone(registry));
    let mut unknown: Vec<(String, String)> = config
        .platform_toolsets
        .iter()
        .flat_map(|(platform, tokens)| tokens.iter().map(move |token| (platform, token.trim())))
        .filter(|(_, token)| {
            !token.is_empty() && resolve_toolset_token(token, &manager, registry).is_none()
        })
        .map(|(platform, token)| (platform.clone(), token.to_string()))
        .collect();
    unknown.sort();
    unknown
}

/// Resolve tool names allowed for this platform based on configured toolsets.
///
/// With the MCP gateway registered (`mcp_tool_mode: gateway`), the `mcp` tool
/// stands in for every MCP server tool; see [`platform_mcp_tool_names`].
pub fn resolve_platform_tool_names(
    config: &GatewayConfig,
    platform: &str,
    registry: &Arc<ToolRegistry>,
) -> Vec<String> {
    let gateway = is_mcp_gateway_registered(registry);
    let mut out: Vec<String> = resolve_tool_names(config, platform, registry, gateway)
        .into_iter()
        .collect();
    out.sort();
    out
}

/// The MCP server tools this platform may use: those direct mode would list.
/// The MCP gateway can search and call exactly these, and none when the
/// platform does not list the gateway itself (it was disabled).
pub fn platform_mcp_tool_names(
    config: &GatewayConfig,
    platform: &str,
    registry: &Arc<ToolRegistry>,
) -> HashSet<String> {
    if is_mcp_gateway_registered(registry)
        && !resolve_tool_names(config, platform, registry, true).contains(MCP_GATEWAY_TOOL)
    {
        return HashSet::new();
    }
    resolve_tool_names(config, platform, registry, false)
        .into_iter()
        .filter(|name| is_mcp_server_tool(registry, name))
        .collect()
}

fn resolve_tool_names(
    config: &GatewayConfig,
    platform: &str,
    registry: &Arc<ToolRegistry>,
    gateway: bool,
) -> HashSet<String> {
    let manager = ToolsetManager::new(Arc::clone(registry));
    let (mut names, _) = requested_tool_names(config, platform, registry, &manager, gateway);
    remove_disabled_tools(config, &mut names, &manager);
    names
}

/// The available tools a platform's toolsets and `tools_config.enabled` ask
/// for, before the disabled lists apply, and whether they name any registered
/// tool, available or not.
fn requested_tool_names(
    config: &GatewayConfig,
    platform: &str,
    registry: &Arc<ToolRegistry>,
    manager: &ToolsetManager,
    gateway: bool,
) -> (HashSet<String>, bool) {
    let key = normalize_platform_key(platform);
    let has_custom_toolsets = platform_has_custom_toolsets(config, &key);
    let mut requested = coding_focus_toolsets(config, platform, manager)
        .unwrap_or_else(|| configured_platform_toolsets(config, platform));
    if !has_custom_toolsets {
        append_live_mcp_toolsets(&mut requested, manager);
    }

    let names_a_server = requested
        .iter()
        .any(|token| names_configured_mcp_server(config, token));
    let mut names: HashSet<String> = HashSet::new();
    let mut names_registered = false;
    for token in requested {
        let original = token.trim();
        if original.is_empty() {
            continue;
        }
        names_registered |= token_names_registered_tool(original, manager, registry);
        match resolve_toolset_token(original, manager, registry) {
            Some(resolved) => names.extend(resolved),
            None => tracing::warn!(
                "Unknown platform toolset/token '{}' for platform '{}'",
                original,
                platform
            ),
        }
    }

    // Merge explicit tool toggles from config:
    // - `enabled` acts as additive allow-list entries, except on a platform
    //   whose saved list is empty, which offers no tool.
    // - `disabled` always removes entries.
    let enabled: &[String] = match config.platform_toolsets.get(&key) {
        Some(saved) if saved.is_empty() => &[],
        _ => &config.tools_config.enabled,
    };
    for tool_name in enabled {
        let trimmed = tool_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if registry.get_tool(trimmed).is_some() {
            names.insert(trimmed.to_string());
            names_registered = true;
        }
    }
    if gateway {
        // Default toolsets always get the gateway, so the tool list does not
        // change as servers connect; custom ones when they name MCP tools or
        // a configured server, connected or not.
        let before = names.len();
        names.retain(|name| !is_mcp_server_tool(registry, name));
        if names.len() < before || !has_custom_toolsets || names_a_server {
            names.insert(MCP_GATEWAY_TOOL.to_string());
        }
    }
    (names, names_registered)
}

/// Whether a `platform_toolsets` token names a registered tool, available or
/// not: a toolset whose tools are all unavailable still names them.
fn token_names_registered_tool(
    token: &str,
    manager: &ToolsetManager,
    registry: &ToolRegistry,
) -> bool {
    let canonical = canonical_toolset_token(token);
    candidate_toolset_tokens(&canonical, token)
        .into_iter()
        .any(|candidate| {
            registry.get_tool(candidate).is_some()
                || manager
                    .resolve_toolset_unfiltered(candidate)
                    .is_ok_and(|tools| tools.iter().any(|tool| registry.get_tool(tool).is_some()))
        })
}

/// Removes `agent.disabled_toolsets` and `tools_config.disabled` from `names`.
fn remove_disabled_tools(
    config: &GatewayConfig,
    names: &mut HashSet<String>,
    manager: &ToolsetManager,
) {
    apply_disabled_toolsets(names, &config.agent.disabled_toolsets, manager);
    for tool_name in &config.tools_config.disabled {
        let trimmed = tool_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        names.remove(trimmed);
    }
}

/// Whether a `platform_toolsets` token names a configured MCP server, as
/// `<server>` or `mcp-<server>`, in its raw or tool-name-safe spelling.
fn names_configured_mcp_server(config: &GatewayConfig, token: &str) -> bool {
    let token = token.trim();
    let bare = token.strip_prefix("mcp-").unwrap_or(token);
    config.mcp_servers.iter().any(|server| {
        let safe: String = server
            .name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        bare == server.name || bare == safe
    })
}

/// Resolve and filter tool schemas to those allowed for the given platform.
///
/// When the platform uses the default toolsets and they name no registered
/// tool, every available tool is offered instead. Configured toolsets never
/// widen: when their tools are unknown, not connected, unavailable or
/// disabled, the platform is offered none of them and no others. The
/// disabled lists apply either way.
pub fn resolve_platform_tool_schemas(
    config: &GatewayConfig,
    platform: &str,
    registry: &Arc<ToolRegistry>,
) -> Vec<ToolSchema> {
    let gateway = is_mcp_gateway_registered(registry);
    let mut all_defs = registry.get_definitions();
    if gateway {
        all_defs.retain(|schema| !is_mcp_server_tool(registry, &schema.name));
    }
    // The registry is a hash map, whose order can change as tools come and
    // go; a sorted list keeps the provider's cached prefix.
    all_defs.sort_by(|a, b| a.name.cmp(&b.name));
    let manager = ToolsetManager::new(Arc::clone(registry));
    let (mut allowed, names_registered) =
        requested_tool_names(config, platform, registry, &manager, gateway);
    // Only the default toolsets fall back; configured ones never widen.
    if !names_registered && !platform_has_custom_toolsets(config, &normalize_platform_key(platform))
    {
        allowed = all_defs.iter().map(|schema| schema.name.clone()).collect();
    }
    remove_disabled_tools(config, &mut allowed, &manager);
    all_defs.retain(|schema| allowed.contains(&schema.name));
    all_defs
}

/// Compact tool-definition summary for hooks/transcript metadata.
pub fn tool_definition_summary(defs: &[ToolSchema]) -> Vec<serde_json::Value> {
    defs.iter()
        .map(|d| {
            serde_json::json!({
                "name": d.name,
                "description": d.description
            })
        })
        .collect()
}

#[cfg(test)]
mod mcp_gateway_tests;

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

    use async_trait::async_trait;
    use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler};

    struct NoopTool {
        schema: ToolSchema,
    }

    fn env_test_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .expect("env test lock poisoned")
    }

    struct EnvGuard {
        key: &'static str,
        old: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(old) = &self.old {
                std::env::set_var(self.key, old);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    #[async_trait]
    impl ToolHandler for NoopTool {
        async fn execute(&self, _params: serde_json::Value) -> Result<String, ToolError> {
            Ok("ok".to_string())
        }

        fn schema(&self) -> ToolSchema {
            self.schema.clone()
        }
    }

    fn registry_with_minimal_tools() -> Arc<ToolRegistry> {
        let reg = Arc::new(ToolRegistry::new());
        let register = |reg: &Arc<ToolRegistry>, name: &str, toolset: &str| {
            let schema = tool_schema(name, format!("{name} tool"), JsonSchema::new("object"));
            let handler = Arc::new(NoopTool {
                schema: schema.clone(),
            });
            reg.register(
                name,
                toolset,
                schema,
                handler,
                Arc::new(|| true),
                Vec::new(),
                true,
                format!("{name} tool"),
                "x",
                None,
            );
        };
        register(&reg, "web_search", "web");
        register(&reg, "web_extract", "web");
        register(&reg, "web_crawl", "web");
        register(&reg, "terminal", "terminal");
        register(&reg, "process", "terminal");
        register(&reg, "read_file", "file");
        register(&reg, "write_file", "file");
        register(&reg, "patch", "file");
        register(&reg, "search_files", "file");
        register(&reg, "vision_analyze", "vision");
        register(&reg, "image_generate", "image_gen");
        register(&reg, "execute_code", "code_execution");
        register(&reg, "delegate_task", "delegation");
        register(&reg, "session_search", "session_search");
        register(&reg, "cronjob", "cronjob");
        register(&reg, "ha_list_entities", "homeassistant");
        register(&reg, "ha_get_state", "homeassistant");
        register(&reg, "ha_list_services", "homeassistant");
        register(&reg, "ha_call_service", "homeassistant");
        register(&reg, "text_to_speech", "tts");
        register(&reg, "send_message", "messaging");
        register(&reg, "skills_list", "skills");
        register(&reg, "skill_view", "skills");
        register(&reg, "skill_manage", "skills");
        register(&reg, "memory", "memory");
        register(&reg, "todo", "todo");
        register(&reg, "clarify", "clarify");
        register(&reg, "auth_snapshot", "system");
        register(&reg, "integrations_snapshot", "system");
        register(&reg, "objective_snapshot", "system");
        register(&reg, "mission_snapshot", "system");
        register(&reg, "ops_snapshot", "system");
        register(&reg, "browser_navigate", "browser");
        register(&reg, "browser_snapshot", "browser");
        register(&reg, "browser_click", "browser");
        register(&reg, "browser_type", "browser");
        register(&reg, "browser_scroll", "browser");
        register(&reg, "browser_back", "browser");
        register(&reg, "browser_press", "browser");
        register(&reg, "browser_get_images", "browser");
        register(&reg, "browser_vision", "browser");
        register(&reg, "browser_console", "browser");
        register(&reg, "browser_cdp", "browser");
        register(&reg, "browser_dialog", "browser");
        register(&reg, "video_analyze", "vision");
        register(&reg, "video_generate", "video_gen");
        register(&reg, "mixture_of_agents", "mixture_of_agents");
        register(&reg, "transcription", "voice");
        register(&reg, "voice_mode", "voice");
        register(&reg, "process_registry", "terminal");
        reg
    }

    #[test]
    fn normalize_platform_aliases() {
        assert_eq!(normalize_platform_key("local"), "cli");
        assert_eq!(normalize_platform_key("TG"), "telegram");
        assert_eq!(normalize_platform_key("discord"), "discord");
    }

    #[test]
    fn config_override_is_used_when_present() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["web".to_string()]);
        let reg = registry_with_minimal_tools();
        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert!(names.contains(&"web_search".to_string()));
        assert!(names.contains(&"web_crawl".to_string()));
        assert!(!names.contains(&"terminal".to_string()));
    }

    #[test]
    fn platform_defaults_resolve_preset() {
        let cfg = GatewayConfig::default();
        let reg = registry_with_minimal_tools();
        let names = resolve_platform_tool_names(&cfg, "discord", &reg);
        assert!(!names.contains(&"send_message".to_string()));
        assert!(names.contains(&"terminal".to_string()));
        assert!(names.contains(&"integrations_snapshot".to_string()));
        assert!(names.contains(&"objective_snapshot".to_string()));
        assert!(names.contains(&"mission_snapshot".to_string()));
    }

    #[test]
    fn runtime_defaults_inherit_config_defaults_and_extend_api_server() {
        let defaults = default_platform_toolsets();
        assert_eq!(
            defaults.get("cron").cloned().unwrap_or_default(),
            vec!["hermes-cron".to_string()]
        );
        assert_eq!(
            defaults.get("api_server").cloned().unwrap_or_default(),
            vec!["hermes-api-server".to_string()]
        );

        let cfg = GatewayConfig::default();
        assert_eq!(
            configured_platform_toolsets(&cfg, "cron"),
            vec!["hermes-cron".to_string()]
        );
    }

    #[test]
    fn unknown_platform_toolset_tokens_lists_what_the_runtime_skips() {
        let reg = registry_with_minimal_tools();
        let mut cfg = GatewayConfig::default();
        assert_eq!(unknown_platform_toolset_tokens(&cfg, &reg), Vec::new());

        cfg.platform_toolsets.insert(
            "telegram".to_string(),
            vec!["hermes-telegram".to_string(), "retired-toolset".to_string()],
        );
        cfg.platform_toolsets.insert(
            "cli".to_string(),
            vec![
                "hermes-cli".to_string(),
                // A toolset alias, a registry toolset, a tool name and a blank entry.
                "browser-use".to_string(),
                "web".to_string(),
                "todo".to_string(),
                "  ".to_string(),
                " no-such-toolset ".to_string(),
            ],
        );
        assert_eq!(
            unknown_platform_toolset_tokens(&cfg, &reg),
            vec![
                ("cli".to_string(), "no-such-toolset".to_string()),
                ("telegram".to_string(), "retired-toolset".to_string()),
            ]
        );
    }

    #[test]
    fn acp_default_resolves_editor_toolset() {
        let cfg = GatewayConfig::default();
        let reg = registry_with_minimal_tools();
        let names = resolve_platform_tool_names(&cfg, "acp", &reg);
        for expected in [
            "terminal",
            "read_file",
            "write_file",
            "patch",
            "search_files",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "acp should include {expected}"
            );
        }
        assert!(!names.contains(&"send_message".to_string()));
    }

    #[test]
    fn api_server_defaults_to_restricted_toolset() {
        let cfg = GatewayConfig::default();
        let reg = registry_with_minimal_tools();
        let names = resolve_platform_tool_names(&cfg, "api_server", &reg);
        for expected in [
            "web_search",
            "web_extract",
            "web_crawl",
            "terminal",
            "process",
            "read_file",
            "write_file",
            "patch",
            "search_files",
            "browser_navigate",
            "browser_snapshot",
            "browser_click",
            "browser_type",
            "browser_scroll",
            "browser_back",
            "browser_press",
            "vision_analyze",
            "image_generate",
            "execute_code",
            "delegate_task",
            "todo",
            "memory",
            "session_search",
            "cronjob",
            "ha_list_entities",
            "ha_get_state",
            "ha_list_services",
            "ha_call_service",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "api_server should include {expected}"
            );
        }
        for excluded in ["clarify", "send_message", "text_to_speech"] {
            assert!(
                !names.contains(&excluded.to_string()),
                "api_server should exclude {excluded}"
            );
        }
    }

    #[test]
    fn tools_config_enabled_adds_tools_outside_platform_toolset() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["web".to_string()]);
        cfg.tools_config.enabled = vec!["terminal".to_string()];
        let reg = registry_with_minimal_tools();
        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert!(names.contains(&"web_search".to_string()));
        assert!(names.contains(&"terminal".to_string()));
    }

    #[test]
    fn tools_config_disabled_removes_even_if_platform_enables() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["hermes-cli".to_string()]);
        cfg.tools_config.disabled = vec!["terminal".to_string()];
        let reg = registry_with_minimal_tools();
        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert!(!names.contains(&"terminal".to_string()));
    }

    #[test]
    fn agent_disabled_toolsets_remove_regular_toolset_after_platform_resolution() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["hermes-cli".to_string()]);
        cfg.agent.disabled_toolsets = vec!["browser".to_string()];
        let reg = registry_with_minimal_tools();

        let names = resolve_platform_tool_names(&cfg, "cli", &reg);

        assert!(names.contains(&"terminal".to_string()));
        assert!(names.contains(&"read_file".to_string()));
        assert!(!names.contains(&"browser_navigate".to_string()));
        assert!(!names.contains(&"browser_snapshot".to_string()));
    }

    #[test]
    fn agent_disabled_platform_bundle_preserves_core_tools() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("discord".to_string(), vec!["hermes-discord".to_string()]);
        cfg.agent.disabled_toolsets = vec!["hermes-discord".to_string()];
        let reg = registry_with_minimal_tools();

        let names = resolve_platform_tool_names(&cfg, "discord", &reg);

        assert!(names.contains(&"terminal".to_string()));
        assert!(names.contains(&"read_file".to_string()));
        assert!(names.contains(&"web_search".to_string()));
        assert!(
            !names.is_empty(),
            "disabling a platform bundle must not wipe shared core tools"
        );
    }

    #[test]
    fn default_cli_toolset_keeps_live_mcp_tools() {
        let cfg = GatewayConfig::default();
        let reg = registry_with_minimal_tools();
        let schema = tool_schema(
            "mcp_lattice_search",
            "ContextLattice search",
            JsonSchema::new("object"),
        );
        reg.register(
            "mcp_lattice_search",
            "mcp-lattice",
            schema.clone(),
            Arc::new(NoopTool { schema }),
            Arc::new(|| true),
            Vec::new(),
            true,
            "ContextLattice search",
            "x",
            None,
        );

        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert!(names.contains(&"terminal".to_string()));
        assert!(names.contains(&"mcp_lattice_search".to_string()));
    }

    #[test]
    fn custom_cli_toolset_does_not_auto_add_live_mcp_tools() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["web".to_string()]);
        let reg = registry_with_minimal_tools();
        let schema = tool_schema(
            "mcp_lattice_search",
            "ContextLattice search",
            JsonSchema::new("object"),
        );
        reg.register(
            "mcp_lattice_search",
            "mcp-lattice",
            schema.clone(),
            Arc::new(NoopTool { schema }),
            Arc::new(|| true),
            Vec::new(),
            true,
            "ContextLattice search",
            "x",
            None,
        );

        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert!(names.contains(&"web_search".to_string()));
        assert!(!names.contains(&"mcp_lattice_search".to_string()));
    }

    #[test]
    fn coding_focus_collapses_default_cli_toolset_and_keeps_live_mcp() {
        let _lock = env_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let previous_cwd = tmp.path().join("original-work-dir");
        let _previous = EnvGuard::set("TERMINAL_CWD", previous_cwd.to_str().unwrap());
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname='x'\nversion='0.1.0'\n",
        )
        .unwrap();
        let cwd = EnvGuard::set("TERMINAL_CWD", tmp.path().to_str().unwrap());
        let mut cfg = GatewayConfig::default();
        cfg.agent.coding_context = "focus".to_string();
        let reg = registry_with_minimal_tools();
        let schema = tool_schema(
            "mcp_lattice_search",
            "ContextLattice search",
            JsonSchema::new("object"),
        );
        reg.register(
            "mcp_lattice_search",
            "mcp-lattice",
            schema.clone(),
            Arc::new(NoopTool { schema }),
            Arc::new(|| true),
            Vec::new(),
            true,
            "ContextLattice search",
            "x",
            None,
        );

        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert!(names.contains(&"terminal".to_string()));
        assert!(names.contains(&"read_file".to_string()));
        assert!(names.contains(&"mcp_lattice_search".to_string()));
        assert!(!names.contains(&"send_message".to_string()));
        assert!(!names.contains(&"image_generate".to_string()));
        drop(cwd);
        assert_eq!(
            std::env::var_os("TERMINAL_CWD").as_deref(),
            Some(previous_cwd.as_os_str())
        );
    }

    #[test]
    fn coding_auto_is_prompt_only_and_custom_toolset_wins_over_focus() {
        let _lock = env_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname='x'\nversion='0.1.0'\n",
        )
        .unwrap();
        let _cwd = EnvGuard::set("TERMINAL_CWD", tmp.path().to_str().unwrap());
        let reg = registry_with_minimal_tools();

        let mut auto_cfg = GatewayConfig::default();
        auto_cfg.agent.coding_context = "auto".to_string();
        let auto_names = resolve_platform_tool_names(&auto_cfg, "cli", &reg);
        assert!(auto_names.contains(&"terminal".to_string()));
        assert!(!auto_names.contains(&"send_message".to_string()));
        assert!(auto_names.contains(&"image_generate".to_string()));

        let mut custom_focus = GatewayConfig::default();
        custom_focus.agent.coding_context = "focus".to_string();
        custom_focus
            .platform_toolsets
            .insert("cli".to_string(), vec!["web".to_string()]);
        let custom_names = resolve_platform_tool_names(&custom_focus, "cli", &reg);
        assert!(custom_names.contains(&"web_search".to_string()));
        assert!(!custom_names.contains(&"terminal".to_string()));
    }

    #[test]
    fn platform_toolsets_all_and_star_aliases_expand_to_available_tools() {
        let mut cfg = GatewayConfig::default();
        let reg = registry_with_minimal_tools();

        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["all".to_string()]);
        let all_names = resolve_platform_tool_names(&cfg, "cli", &reg);
        for expected in [
            "browser_console",
            "image_generate",
            "mixture_of_agents",
            "video_generate",
            "voice_mode",
        ] {
            assert!(
                all_names.contains(&expected.to_string()),
                "all alias should include {expected}"
            );
        }

        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["*".to_string()]);
        let star_names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert_eq!(all_names, star_names);
    }

    #[test]
    fn platform_toolset_tokens_accept_common_alias_spellings() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets.insert(
            "cli".to_string(),
            vec![
                "Image-Gen".to_string(),
                "MOA".to_string(),
                "voice_mode".to_string(),
                "home-assistant".to_string(),
                "Terminal".to_string(),
            ],
        );
        let reg = registry_with_minimal_tools();
        let names = resolve_platform_tool_names(&cfg, "cli", &reg);

        for expected in [
            "image_generate",
            "mixture_of_agents",
            "transcription",
            "voice_mode",
            "ha_call_service",
            "terminal",
            "process",
            "process_registry",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "alias resolution should include {expected}"
            );
        }
    }

    #[test]
    fn platform_toolset_tokens_strip_legacy_tools_suffix() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets.insert(
            "cli".to_string(),
            vec![
                "homeassistant_tools".to_string(),
                "web_tools".to_string(),
                "terminal_tools".to_string(),
            ],
        );
        let reg = registry_with_minimal_tools();
        let names = resolve_platform_tool_names(&cfg, "cli", &reg);

        for expected in ["ha_call_service", "web_search", "terminal"] {
            assert!(
                names.contains(&expected.to_string()),
                "legacy _tools suffix should resolve {expected}"
            );
        }
    }

    #[test]
    fn platform_toolset_aliases_preserve_exact_custom_tool_fallback() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["CustomTool".to_string()]);
        let reg = registry_with_minimal_tools();
        let schema = tool_schema("CustomTool", "custom tool", JsonSchema::new("object"));
        reg.register(
            "CustomTool",
            "custom",
            schema.clone(),
            Arc::new(NoopTool { schema }),
            Arc::new(|| true),
            Vec::new(),
            true,
            "custom tool",
            "x",
            None,
        );

        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert!(names.contains(&"CustomTool".to_string()));
    }

    #[tokio::test]
    async fn platform_toolsets_resolve_live_mcp_server_aliases() {
        const TOOL: &str = "mcp_dynserver_ping";
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["dynserver".to_string()]);
        let reg = registry_with_minimal_tools();
        let handler = Arc::new(NoopTool {
            schema: tool_schema(TOOL, "MCP server ping", JsonSchema::new("object")),
        });
        reg.register(
            TOOL,
            "mcp-dynserver",
            handler.schema(),
            handler,
            Arc::new(|| true),
            Vec::new(),
            true,
            "MCP server ping",
            "x",
            None,
        );
        reg.register_toolset_alias("dynserver", "mcp-dynserver");

        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert_eq!(names, [TOOL]);
        let schemas = resolve_platform_tool_schemas(&cfg, "cli", &reg);
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas[0].name, TOOL);
        assert_eq!(
            reg.dispatch_async(&schemas[0].name, serde_json::json!({}))
                .await,
            ToolRegistry::tool_result("ok")
        );
    }

    fn schema_names(cfg: &GatewayConfig, reg: &Arc<ToolRegistry>) -> Vec<String> {
        resolve_platform_tool_schemas(cfg, "cli", reg)
            .into_iter()
            .map(|schema| schema.name)
            .collect()
    }

    #[test]
    fn disabling_every_planned_tool_offers_no_tool() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["web".to_string()]);
        cfg.tools_config.disabled = ["web_search", "web_extract", "web_crawl"]
            .map(String::from)
            .to_vec();
        let reg = registry_with_minimal_tools();

        assert_eq!(schema_names(&cfg, &reg), Vec::<String>::new());
    }

    #[test]
    fn a_platform_naming_only_unavailable_tools_is_offered_none() {
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets
            .insert("telegram".to_string(), vec!["host_files".to_string()]);
        let reg = registry_with_minimal_tools();
        let schema = tool_schema("host_read", "host_read tool", JsonSchema::new("object"));
        reg.register(
            "host_read",
            "host_files",
            schema.clone(),
            Arc::new(NoopTool { schema }),
            Arc::new(|| false),
            Vec::new(),
            true,
            "host_read tool",
            "x",
            None,
        );

        let names: Vec<String> = resolve_platform_tool_schemas(&cfg, "telegram", &reg)
            .into_iter()
            .map(|schema| schema.name)
            .collect();

        assert_eq!(names, Vec::<String>::new());
    }

    #[test]
    fn the_default_fallback_keeps_disabled_tools_out() {
        // The default toolsets name no tool this registry holds.
        let reg = Arc::new(ToolRegistry::new());
        for name in ["probe_kept", "probe_disabled"] {
            let schema = tool_schema(name, "probe", JsonSchema::new("object"));
            reg.register(
                name,
                "probe",
                schema.clone(),
                Arc::new(NoopTool { schema }),
                Arc::new(|| true),
                Vec::new(),
                true,
                "probe",
                "x",
                None,
            );
        }
        let mut cfg = GatewayConfig::default();
        cfg.tools_config.disabled = vec!["probe_disabled".to_string()];

        assert_eq!(schema_names(&cfg, &reg), ["probe_kept"]);
    }

    #[test]
    fn custom_toolsets_that_resolve_to_no_tool_offer_none() {
        let reg = registry_with_minimal_tools();
        let mut cfg = GatewayConfig {
            mcp_servers: vec![hermes_config::McpServerEntry {
                name: "github".to_string(),
                url: Some("https://example.invalid/mcp".to_string()),
                ..Default::default()
            }],
            ..GatewayConfig::default()
        };
        // An unknown token, and a configured MCP server that never connected.
        for token in ["no-such-toolset", "github"] {
            cfg.platform_toolsets
                .insert("cli".to_string(), vec![token.to_string()]);
            assert_eq!(schema_names(&cfg, &reg), Vec::<String>::new(), "{token}");
        }
    }

    fn register_live_mcp_tool(reg: &Arc<ToolRegistry>) {
        let schema = tool_schema("mcp_lattice_search", "search", JsonSchema::new("object"));
        reg.register(
            "mcp_lattice_search",
            "mcp-lattice",
            schema.clone(),
            Arc::new(NoopTool { schema }),
            Arc::new(|| true),
            Vec::new(),
            true,
            "search",
            "x",
            None,
        );
    }

    #[test]
    fn platform_toolsets_ignore_blanks_and_unregistered_entries() {
        let mut config = GatewayConfig::default();
        config.platform_toolsets.insert(
            "custom-case".into(),
            vec![" ".into(), "web".into(), "missing-toolset".into()],
        );
        config.tools_config.enabled = vec![" ".into(), "nonexistent".into(), "terminal".into()];
        config.tools_config.disabled = vec![" ".into(), "web_crawl".into()];
        config.agent.disabled_toolsets = vec![" ".into(), "nonexistent".into()];
        let registry = registry_with_minimal_tools();

        assert_eq!(
            resolve_platform_tool_names(&config, "custom-case", &registry),
            ["terminal", "web_extract", "web_search"]
        );
        assert_eq!(
            configured_platform_toolsets(&config, "custom-case"),
            [" ", "web", "missing-toolset"]
        );
        // A saved empty list is the user's choice of no toolset.
        config
            .platform_toolsets
            .insert("telegram".into(), Vec::new());
        assert_eq!(
            resolve_platform_tool_names(&config, "telegram", &registry),
            Vec::<String>::new()
        );
        assert_eq!(
            configured_platform_toolsets(&config, "telegram"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_explicit_empty_list_offers_no_tool() {
        let reg = registry_with_minimal_tools();
        register_live_mcp_tool(&reg);
        let mut cfg = GatewayConfig::default();
        cfg.platform_toolsets.insert("cli".to_string(), Vec::new());
        // The platform's own empty list outranks the global allow-list.
        cfg.tools_config.enabled = vec!["terminal".to_string()];

        assert_eq!(
            configured_platform_toolsets(&cfg, "cli"),
            Vec::<String>::new()
        );
        assert_eq!(
            resolve_platform_tool_names(&cfg, "cli", &reg),
            Vec::<String>::new()
        );
        assert_eq!(schema_names(&cfg, &reg), Vec::<String>::new());
    }

    #[test]
    fn an_explicit_list_equal_to_the_default_is_the_users_choice() {
        let reg = registry_with_minimal_tools();
        register_live_mcp_tool(&reg);
        let mut cfg = GatewayConfig::default();
        assert_eq!(configured_platform_toolsets(&cfg, "cli"), ["hermes-cli"]);
        // With no entry, live MCP tools join the default toolset.
        assert!(resolve_platform_tool_names(&cfg, "cli", &reg)
            .contains(&"mcp_lattice_search".to_string()));

        cfg.platform_toolsets
            .insert("cli".to_string(), vec!["hermes-cli".to_string()]);
        let names = resolve_platform_tool_names(&cfg, "cli", &reg);
        assert!(names.contains(&"terminal".to_string()));
        // A saved list names its MCP tools, as any other saved list does.
        assert!(!names.contains(&"mcp_lattice_search".to_string()));
    }

    #[test]
    fn tool_definition_summary_preserves_order_and_leaves_out_schema_fields() {
        let defs = [
            tool_schema("read_file", "Read a file", JsonSchema::new("object")),
            tool_schema("web_search", "Find documents", JsonSchema::new("object")),
        ];
        assert_eq!(
            tool_definition_summary(&defs),
            [
                serde_json::json!({"name":"read_file","description":"Read a file"}),
                serde_json::json!({"name":"web_search","description":"Find documents"}),
            ]
        );
        assert!(tool_definition_summary(&[]).is_empty());
    }
}
