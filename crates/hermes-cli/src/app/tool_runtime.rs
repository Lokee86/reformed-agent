// ---------------------------------------------------------------------------
// Helper: bridge hermes_tools::ToolRegistry → agent_loop::ToolRegistry
// ---------------------------------------------------------------------------

fn sorted_tool_schema_names(schemas: &[ToolSchema]) -> Vec<String> {
    let mut names = schemas
        .iter()
        .map(|schema| schema.name.clone())
        .collect::<Vec<_>>();
    names.sort();
    names
}

pub fn bridge_tool_registry(tools: &ToolRegistry) -> AgentToolRegistry {
    bridge_tool_registry_with(tools, hermes_tools::ToolOverrides::new())
}

/// The agent's tools for a session: those in `offered`, the list planned for
/// the model. A run given no list of its own (a sub-agent with its own
/// toolset, the background review) then reaches no tool the session hides.
pub fn bridge_offered_tools(tools: &ToolRegistry, offered: &[ToolSchema]) -> AgentToolRegistry {
    bridge_offered_tools_with(tools, offered, hermes_tools::ToolOverrides::new())
}

/// The MCP tools a cron run's gateway may reach under `config`.
fn cron_mcp_gateway_scope(config: &GatewayConfig) -> hermes_tools::mcp_gateway::McpGatewayScope {
    let config = config.clone();
    Arc::new(move |registry: &ToolRegistry| {
        hermes_tool_planning::platform_mcp_tool_names(&config, "cron", &Arc::new(registry.clone()))
    })
}

/// Bridge for cron runners: keeps only the `"cron"` platform plan minus
/// hard-disabled cron tools (`cronjob`, `send_message`, `clarify`), scopes `"mcp"`
/// in gateway mode to `"cron"`, and holds `tools` weakly so the scheduler's
/// `cronjob` backend creates no strong cycle keeping MCP clients alive.
pub fn bridge_tool_registry_for_cron(
    config: &GatewayConfig,
    tools: &ToolRegistry,
    mut overrides: hermes_tools::ToolOverrides,
) -> AgentToolRegistry {
    if !overrides.contains_key(hermes_tools::mcp_gateway::MCP_GATEWAY_TOOL) {
        if let Some(handler) = hermes_tools::mcp_gateway::scoped_mcp_gateway_handler(
            tools,
            cron_mcp_gateway_scope(config),
        ) {
            overrides.insert(
                hermes_tools::mcp_gateway::MCP_GATEWAY_TOOL.to_string(),
                handler,
            );
        }
    }
    let offered = hermes_tool_planning::resolve_platform_tool_schemas(
        config,
        "cron",
        &Arc::new(tools.clone()),
    );
    let weak = tools.downgrade();
    let overrides = Arc::new(overrides);
    // A cron job fired inside a dispatched kanban worker must not act as it.
    let excluded: Vec<&str> = hermes_cron::CRON_HARD_DISABLED_TOOLS
        .iter()
        .copied()
        .chain(crate::kanban::kanban_tool_names())
        .collect();
    let mut bridged = bridge_tool_schemas(tools, &excluded, move |name, params| {
        Ok(weak
            .upgrade_for_call()?
            .dispatch_with(name, params, &overrides))
    });
    bridged.retain_offered(&offered);
    bridged
}

/// Build a cron runner weakly bound to `tools` and scoped to the `"cron"`
/// platform plan, giving each job run an isolated browser.
pub fn build_cron_runner_for_registry(
    config: &GatewayConfig,
    provider: Arc<dyn LlmProvider>,
    tools: &ToolRegistry,
) -> CronRunner {
    build_cron_runner_with_optional_owner(config, provider, tools, None)
}

/// Like [`build_cron_runner_for_registry`], keeping `tools` alive for the
/// runner's own lifetime when the caller holds no external handle and wires no
/// `cronjob` cycle back into `tools`.
pub fn build_standalone_cron_runner(
    config: &GatewayConfig,
    provider: Arc<dyn LlmProvider>,
    tools: Arc<ToolRegistry>,
) -> CronRunner {
    build_cron_runner_with_optional_owner(config, provider, &tools, Some(tools.clone()))
}

fn build_cron_runner_with_optional_owner(
    config: &GatewayConfig,
    provider: Arc<dyn LlmProvider>,
    tools: &ToolRegistry,
    owner: Option<Arc<ToolRegistry>>,
) -> CronRunner {
    let weak = tools.downgrade();
    let schemas = Arc::new(bridge_tool_registry_for_cron(
        config,
        tools,
        hermes_tools::ToolOverrides::new(),
    ));
    let schemas_for_run = schemas.clone();
    let config_for_run = config.clone();
    CronRunner::new(provider, schemas).with_planned_run_tools(move || {
        let _keep_owner_alive = &owner;
        let browser =
            hermes_tools::SharedBrowser::lazy(hermes_tools::isolated_browser_backend_from_env);
        let run_tools = weak.upgrade().map_or_else(
            || schemas_for_run.clone(),
            |tools| {
                Arc::new(bridge_tool_registry_for_cron(
                    &config_for_run,
                    &tools,
                    hermes_tools::browser_overrides(&browser),
                ))
            },
        );
        let mut offered = run_tools.schemas();
        offered.sort_by(|a, b| a.name.cmp(&b.name));
        (run_tools, offered, browser)
    })
}

/// Build a scheduler for long-running CLI runtimes from the active provider and
/// registered tools. This keeps scheduled jobs equivalent to explicit
/// `hermes cron run` instead of completing through the minimal CRUD scheduler.
pub fn build_runtime_cron_scheduler(
    config: &GatewayConfig,
    model: &str,
    data_dir: PathBuf,
    tools: &ToolRegistry,
) -> CronScheduler {
    let inbox_config = hermes_cron::InboxDeliveryConfig::for_cron_dir(&data_dir);
    let persistence = Arc::new(FileJobPersistence::with_dir(data_dir));
    let model = select_startup_model_with_fallback_and_auth_resolver(
        config,
        model,
        Some(&provider_oauth_token_from_auth_state),
    )
    .selected_model;
    let provider = build_provider(config, &model);
    let runner = Arc::new(
        build_cron_runner_for_registry(config, provider, tools).with_inbox_config(inbox_config),
    );
    CronScheduler::new(persistence, runner)
}

fn resolve_startup_model(config: &GatewayConfig, configured_model: &str) -> String {
    let raw = configured_model.trim();
    if raw.is_empty() {
        return "gpt-5.5".to_string();
    }
    if raw.contains(':') {
        return raw.to_string();
    }

    // If config.model is a provider slug (e.g. "nous"), prefer that provider's
    // configured runtime model instead of sending the bare slug as a model id.
    if let Some((provider, provider_cfg)) = config
        .llm_providers
        .iter()
        .find(|(provider, _)| provider.eq_ignore_ascii_case(raw))
    {
        if let Some(runtime_model) = provider_cfg
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .filter(|m| !m.eq_ignore_ascii_case(provider))
        {
            if runtime_model.contains(':') {
                return runtime_model.to_string();
            }
            return format!("{provider}:{runtime_model}");
        }
    }

    raw.to_string()
}

fn sync_runtime_model_env(config: &GatewayConfig, provider_model: &str) {
    let model = provider_model.trim();
    if model.is_empty() {
        return;
    }
    let (provider, _) = resolve_provider_and_model(config, model);
    std::env::set_var("HERMES_MODEL", model);
    std::env::set_var("HERMES_INFERENCE_MODEL", model);
    std::env::set_var("HERMES_INFERENCE_PROVIDER", provider.as_str());
    std::env::set_var("HERMES_TUI_PROVIDER", provider.as_str());
}

fn default_mouse_enabled() -> bool {
    match std::env::var("HERMES_TUI_MOUSE") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => false,
    }
}

fn pet_settings_path() -> PathBuf {
    hermes_home_dir().join("pet.json")
}

fn parse_bool_env(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn default_pet_settings() -> PetSettings {
    let mut settings = PetSettings::default();
    if let Ok(raw) = std::env::var("HERMES_PET") {
        if let Some(enabled) = parse_bool_env(&raw) {
            settings.enabled = enabled;
        }
    }
    if let Ok(raw) = std::env::var("HERMES_PET_SPECIES") {
        settings.species = raw;
    }
    if let Ok(raw) = std::env::var("HERMES_PET_MOOD") {
        settings.mood = raw;
    }
    if let Ok(raw) = std::env::var("HERMES_PET_DOCK") {
        settings.dock = if raw.trim().eq_ignore_ascii_case("left") {
            PetDock::Left
        } else {
            PetDock::Right
        };
    }
    if let Ok(raw) = std::env::var("HERMES_PET_TICK_MS") {
        if let Ok(value) = raw.trim().parse::<u64>() {
            settings.tick_ms = value;
        }
    }
    settings.normalized()
}

fn load_pet_settings() -> PetSettings {
    let path = pet_settings_path();
    let from_file = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PetSettings>(&raw).ok())
        .map(PetSettings::normalized);
    from_file.unwrap_or_else(default_pet_settings)
}

fn persist_pet_settings(settings: &PetSettings) -> Result<(), AgentError> {
    let parent = hermes_home_dir();
    let path = pet_settings_path();
    std::fs::create_dir_all(&parent).map_err(|e| {
        AgentError::Io(format!(
            "Failed to create pet settings directory '{}': {}",
            parent.display(),
            e
        ))
    })?;
    let body = serde_json::to_string_pretty(settings)
        .map_err(|e| AgentError::Config(format!("pet settings serialization failed: {e}")))?;
    std::fs::write(&path, format!("{body}\n")).map_err(|e| {
        AgentError::Io(format!(
            "Failed to persist pet settings '{}': {}",
            path.display(),
            e
        ))
    })
}

fn default_rtk_raw_mode() -> bool {
    match std::env::var("HERMES_RTK_RAW") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        Err(_) => false,
    }
}

pub fn provider_oauth_token_from_auth_state(provider: &str) -> Option<String> {
    let provider_key = match normalize_runtime_provider_name(provider).as_str() {
        "openai" => "openai",
        "openai-codex" | "codex" => "openai-codex",
        _ => return None,
    };
    let state = crate::auth::read_provider_auth_state(provider_key)
        .ok()
        .flatten()?;
    state
        .get("tokens")
        .and_then(|tokens| tokens.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

pub fn build_provider(config: &GatewayConfig, model: &str) -> Arc<dyn LlmProvider> {
    hermes_provider_runtime::build_provider_with_auth_resolver(
        config,
        model,
        Some(&provider_oauth_token_from_auth_state),
    )
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "tool_runtime_coverage_gen.rs"]
mod coverage_gen_app_tool_runtime;
