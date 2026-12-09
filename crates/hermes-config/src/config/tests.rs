#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_config_default() {
        let cfg = GatewayConfig::default();
        assert_eq!(cfg.max_turns, 250);
        assert!(!cfg.tools.is_empty());
        assert!(cfg.model.is_none());
        assert_eq!(cfg.tool_output, ToolOutputConfig::default());
        assert!(cfg.auxiliary.is_empty());
        assert!(cfg.delegation.max_spawn_depth.is_none());
        assert!(cfg.tts.is_null());
        assert!(cfg.proxy.is_none());
        // No entry is set; each platform falls back to its default.
        assert!(cfg.platform_toolsets.is_empty());
        let defaults = default_platform_toolsets();
        assert_eq!(defaults["cli"], ["hermes-cli"]);
        assert_eq!(defaults["telegram"], ["hermes-telegram"]);
        assert_eq!(defaults["cron"], ["hermes-cron"]);
    }

    #[test]
    fn gateway_config_serde_roundtrip() {
        let mut cfg = GatewayConfig::default();
        cfg.auxiliary.insert(
            "vision".to_string(),
            AuxiliaryTaskConfig {
                provider: "openrouter".to_string(),
                model: "google/gemini-2.5-flash".to_string(),
                ..Default::default()
            },
        );
        cfg.tts = serde_json::json!({
            "provider": "piper",
            "piper": {"voice": "en_US-lessac-medium"}
        });
        let json = serde_json::to_string(&cfg).unwrap();
        let back: GatewayConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.max_turns, cfg.max_turns);
        assert_eq!(back.tools, cfg.tools);
        assert_eq!(back.auxiliary["vision"].model, "google/gemini-2.5-flash");
        assert_eq!(back.tts["provider"], "piper");
    }

    #[test]
    fn delegation_config_accepts_uncapped_max_spawn_depth() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
delegation:
  max_spawn_depth: 99
"#,
        )
        .expect("delegation config should deserialize");

        assert_eq!(cfg.delegation.max_spawn_depth, Some(99));

        let json = serde_json::to_string(&cfg).unwrap();
        let back: GatewayConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.delegation.max_spawn_depth, Some(99));
    }

    #[test]
    fn delegation_config_accepts_provider_model_and_direct_endpoint() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
delegation:
  model: google/gemini-3-flash-preview
  provider: openrouter
  base_url: http://localhost:1234/v1
  api_key: local-key
"#,
        )
        .expect("delegation provider/model config should deserialize");

        assert_eq!(
            cfg.delegation.model.as_deref(),
            Some("google/gemini-3-flash-preview")
        );
        assert_eq!(cfg.delegation.provider.as_deref(), Some("openrouter"));
        assert_eq!(
            cfg.delegation.base_url.as_deref(),
            Some("http://localhost:1234/v1")
        );
        assert_eq!(cfg.delegation.api_key.as_deref(), Some("local-key"));

        let json = serde_json::to_string(&cfg).unwrap();
        let back: GatewayConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.delegation, cfg.delegation);
    }

    #[test]
    fn llm_provider_config_accepts_request_timeout_seconds() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
llm_providers:
  anthropic:
    api_key_env: ANTHROPIC_API_KEY
    request_timeout_seconds: 45.5
"#,
        )
        .expect("provider config should deserialize");

        assert_eq!(
            cfg.llm_providers
                .get("anthropic")
                .and_then(|provider| provider.request_timeout_seconds),
            Some(45.5)
        );

        let yaml = serde_yaml::to_string(&cfg).expect("serialize config");
        assert!(yaml.contains("request_timeout_seconds: 45.5"));
    }

    #[test]
    fn agent_config_loads_stream_max_lifetime_from_yaml() {
        let config: GatewayConfig = serde_yaml::from_str("agent:\n  stream_max_lifetime: 0.25\n")
            .expect("load stream lifetime");
        assert_eq!(config.agent.stream_max_lifetime, Some(0.25));
        assert_eq!(GatewayConfig::default().agent.stream_max_lifetime, None);
    }

    #[test]
    fn agent_config_loads_max_session_cost_usd_from_yaml() {
        let config: GatewayConfig =
            serde_yaml::from_str("agent:\n  max_session_cost_usd: 2.5\n").expect("load spend cap");
        assert_eq!(config.agent.max_session_cost_usd, Some(2.5));
        assert_eq!(GatewayConfig::default().agent.max_session_cost_usd, None);
    }

    #[test]
    fn repo_cli_config_example_parses_as_rust_gateway_config() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let example_path = manifest_dir.join("../..").join("cli-config.yaml.example");

        let cfg = crate::loader::load_from_yaml(&example_path).expect("example config parses");

        assert_eq!(cfg.model.as_deref(), Some("openai-codex:dynamic"));
        assert!(cfg.model_switch.persist_switch_by_default);
        assert_eq!(
            cfg.llm_providers
                .get("openai-codex")
                .and_then(|provider| provider.api_mode.as_deref()),
            Some("codex_responses")
        );
        assert_eq!(
            cfg.llm_providers
                .get("openai-codex")
                .and_then(|provider| provider.model_context_windows.get("dynamic")),
            Some(&272_000)
        );
        assert_eq!(cfg.terminal.backend, TerminalBackendType::Local);
        assert_eq!(cfg.terminal.workdir.as_deref(), Some("."));
        assert_eq!(cfg.web.search_backend, "auto");
        assert_eq!(cfg.web.extract_backend, "auto");
        assert!(cfg.sessions.auto_prune);
        assert!(cfg.smart_model_routing.enabled);
    }

    #[test]
    fn default_auxiliary_task_configs_match_upstream_shape() {
        let tasks = default_auxiliary_task_configs();
        for key in ["vision", "web_extract", "approval"] {
            let task = tasks.get(key).expect("built-in task default");
            assert_eq!(task.provider, "auto");
            assert_eq!(task.model, "");
            assert_eq!(task.base_url, "");
            assert_eq!(task.api_key, "");
        }
        assert_eq!(tasks["vision"].timeout, Some(120));
        assert_eq!(tasks["vision"].download_timeout, Some(30));
        assert_eq!(tasks["web_extract"].timeout, Some(360));
        assert_eq!(tasks["curator"].timeout, Some(600));
    }

    #[test]
    fn builtin_auxiliary_env_overrides_bridge_non_default_values() {
        let mut cfg = GatewayConfig::default();
        cfg.auxiliary.insert(
            "vision".to_string(),
            AuxiliaryTaskConfig {
                provider: "  openrouter  ".to_string(),
                model: "  google/gemini-2.5-flash  ".to_string(),
                ..Default::default()
            },
        );
        cfg.auxiliary.insert(
            "web_extract".to_string(),
            AuxiliaryTaskConfig {
                provider: "auto".to_string(),
                model: "custom-llm".to_string(),
                ..Default::default()
            },
        );
        cfg.auxiliary.insert(
            "approval".to_string(),
            AuxiliaryTaskConfig {
                base_url: "http://localhost:1234/v1".to_string(),
                api_key: "local-key".to_string(),
                ..Default::default()
            },
        );

        assert_eq!(
            cfg.builtin_auxiliary_env_overrides(),
            vec![
                (
                    "AUXILIARY_APPROVAL_BASE_URL".to_string(),
                    "http://localhost:1234/v1".to_string()
                ),
                (
                    "AUXILIARY_APPROVAL_API_KEY".to_string(),
                    "local-key".to_string()
                ),
                (
                    "AUXILIARY_VISION_PROVIDER".to_string(),
                    "openrouter".to_string()
                ),
                (
                    "AUXILIARY_VISION_MODEL".to_string(),
                    "google/gemini-2.5-flash".to_string()
                ),
                (
                    "AUXILIARY_WEB_EXTRACT_MODEL".to_string(),
                    "custom-llm".to_string()
                ),
            ]
        );
    }

    #[test]
    fn auxiliary_env_overrides_skip_compression_until_registered() {
        let mut cfg = GatewayConfig::default();
        cfg.auxiliary.insert(
            "compression".to_string(),
            AuxiliaryTaskConfig {
                provider: "openrouter".to_string(),
                model: "compressor".to_string(),
                ..Default::default()
            },
        );

        assert!(cfg.builtin_auxiliary_env_overrides().is_empty());
        assert_eq!(
            cfg.auxiliary_env_overrides_for(["compression"]),
            vec![
                (
                    "AUXILIARY_COMPRESSION_PROVIDER".to_string(),
                    "openrouter".to_string()
                ),
                (
                    "AUXILIARY_COMPRESSION_MODEL".to_string(),
                    "compressor".to_string()
                ),
            ]
        );
    }

    #[test]
    fn stale_auxiliary_assignments_report_provider_mismatches() {
        let mut cfg = GatewayConfig::default();
        cfg.auxiliary.insert(
            "compression".to_string(),
            AuxiliaryTaskConfig {
                provider: "nous".to_string(),
                model: "hermes-4".to_string(),
                ..Default::default()
            },
        );
        cfg.auxiliary.insert(
            "vision".to_string(),
            AuxiliaryTaskConfig {
                provider: "auto".to_string(),
                model: "ignored".to_string(),
                ..Default::default()
            },
        );
        cfg.auxiliary.insert(
            "curator".to_string(),
            AuxiliaryTaskConfig {
                provider: "openrouter".to_string(),
                model: "anthropic/claude-opus-4.7".to_string(),
                ..Default::default()
            },
        );

        let stale = cfg.stale_auxiliary_assignments_for_main_provider("openrouter");
        assert_eq!(
            stale,
            vec![StaleAuxiliaryAssignment {
                task: "compression".to_string(),
                provider: "nous".to_string(),
                model: "hermes-4".to_string(),
            }]
        );
        assert!(cfg
            .stale_auxiliary_assignments_for_main_provider("nous")
            .iter()
            .any(|entry| entry.task == "curator"));
        assert!(cfg
            .stale_auxiliary_assignments_for_main_provider("  ")
            .is_empty());
    }

    #[test]
    fn auxiliary_provider_and_model_reject_structured_values() {
        for (yaml, message) in [
            ("provider: [auto]", "expected provider string or null"),
            ("model: {name: fixture}", "expected string or null"),
        ] {
            let error = serde_yaml::from_str::<AuxiliaryTaskConfig>(yaml).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn config_null_string_guards_match_python_tool_defaults() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
web:
  backend: null
  search_backend: null
  extract_backend: null
  crawl_backend: null
auxiliary:
  compression:
    provider: null
    model: null
    base_url: null
    api_key: null
tts:
  provider: null
mcp_servers:
  - name: local
    command: hermes-mcp
    auth: null
    keepalive_interval: 10
"#,
        )
        .expect("null-valued config fields should deserialize");

        assert_eq!(cfg.web, WebConfig::default());
        let compression = cfg.auxiliary.get("compression").expect("compression task");
        assert_eq!(compression.provider, "auto");
        assert_eq!(compression.model, "");
        assert_eq!(compression.base_url, "");
        assert_eq!(compression.api_key, "");
        assert_eq!(cfg.tts["provider"], serde_json::Value::Null);
        assert_eq!(cfg.mcp_servers.len(), 1);
        assert_eq!(cfg.mcp_servers[0].name, "local");
        assert_eq!(cfg.mcp_servers[0].keepalive_interval, Some(10));
    }

    #[test]
    fn config_null_guards_preserve_valid_strings() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
web:
  backend: tavily
  search_backend: brave-free
  extract_backend: firecrawl
  crawl_backend: tavily
auxiliary:
  vision:
    provider: OPENROUTER
    model: google/gemini-2.5-flash
    base_url: https://router.example/v1
    api_key: local-key
"#,
        )
        .expect("valid string-valued config fields should deserialize");

        assert_eq!(cfg.web.backend, "tavily");
        assert_eq!(cfg.web.search_backend, "brave-free");
        assert_eq!(cfg.web.extract_backend, "firecrawl");
        assert_eq!(cfg.web.crawl_backend, "tavily");
        let vision = cfg.auxiliary.get("vision").expect("vision task");
        assert_eq!(vision.provider, "OPENROUTER");
        assert_eq!(vision.model, "google/gemini-2.5-flash");
        assert_eq!(vision.base_url, "https://router.example/v1");
        assert_eq!(vision.api_key, "local-key");
    }

    #[test]
    fn quick_commands_deserialize_exec_and_alias_configs() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
quick_commands:
  dn:
    type: exec
    command: echo daily-note
    timeout_secs: 5
  sc:
    type: alias
    target: /context
"#,
        )
        .expect("quick command config");

        let exec = cfg.quick_commands.get("dn").expect("exec command");
        assert_eq!(exec.kind, "exec");
        assert_eq!(exec.command.as_deref(), Some("echo daily-note"));
        assert_eq!(exec.timeout_secs(), 5);

        let alias = cfg.quick_commands.get("sc").expect("alias command");
        assert_eq!(alias.kind, "alias");
        assert_eq!(alias.target.as_deref(), Some("/context"));
    }

    #[test]
    fn display_config_accepts_boolish_verbose_gate_and_platform_modes() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
display:
  tool_progress_command: "true"
  tool_progress: all
  busy_input_mode: steer
  busy_ack_enabled: "false"
  memory_notifications: "false"
  friendly_tool_labels: "false"
  platforms:
    telegram:
      tool_progress: off
agent:
  service_tier: fast
  preflight_context_compress: "false"
"#,
        )
        .expect("display config");

        assert!(cfg.display.tool_progress_command_enabled());
        assert_eq!(cfg.display.platform_tool_progress("telegram"), Some("off"));
        assert_eq!(cfg.display.platform_tool_progress("slack"), Some("all"));
        assert_eq!(cfg.display.normalized_busy_input_mode(), "steer");
        assert!(!cfg.display.busy_ack_enabled());
        assert!(!cfg.display.memory_notifications_enabled());
        assert!(!cfg.display.friendly_tool_labels_enabled());
        assert_eq!(
            cfg.agent.normalized_service_tier().as_deref(),
            Some("priority")
        );
        assert!(!cfg.agent.preflight_context_compress);

        let disabled: GatewayConfig = serde_yaml::from_str(
            r#"
display:
  tool_progress_command: "false"
  busy_input_mode: legacy
"#,
        )
        .expect("quoted false");
        assert!(!disabled.display.tool_progress_command_enabled());
        assert_eq!(disabled.display.normalized_busy_input_mode(), "interrupt");
        assert!(disabled.display.friendly_tool_labels_enabled());
        assert!(DisplayConfig::default().friendly_tool_labels_enabled());
    }

    #[test]
    fn legacy_flags_accept_integers_and_optional_nulls() {
        let display: DisplayConfig = serde_yaml::from_str(
            "tool_progress_command: -1\nbusy_ack_enabled: null\nmemory_notifications: 0\n",
        )
        .unwrap();
        assert!(display.tool_progress_command_enabled());
        assert_eq!(display.busy_ack_enabled, None);
        assert_eq!(display.memory_notifications, Some(false));

        let display: DisplayConfig =
            serde_json::from_str(r#"{"busy_ack_enabled":true,"memory_notifications":null}"#)
                .unwrap();
        assert_eq!(display.busy_ack_enabled, Some(true));
        assert_eq!(display.memory_notifications, None);

        let invalid = serde_yaml::from_str::<DisplayConfig>("tool_progress_command: maybe")
            .unwrap_err();
        assert!(invalid.to_string().contains("invalid bool-like value"));
        for input in ["tool_progress_command: [true]", "busy_ack_enabled: [true]"] {
            let wrong_type = serde_yaml::from_str::<DisplayConfig>(input).unwrap_err();
            assert!(wrong_type.to_string().contains("a bool or a bool-like string"));
        }
        assert_eq!(normalize_service_tier(Some("  ")), None);
        assert_eq!(normalize_service_tier(Some("  BULK  ")).as_deref(), Some("bulk"));
    }

    #[test]
    fn named_provider_models_accept_legacy_lists_and_mapping_keys() {
        for source in [
            "models: ' fixture-a, ,fixture-b  '",
            "models: [' fixture-a ', '', fixture-b]",
            "models: {' fixture-a ': {}, ' ': ignored, fixture-b: {context: 30}}",
        ] {
            let config: LlmProviderConfig = serde_yaml::from_str(source).unwrap();
            assert_eq!(config.models, ["fixture-a", "fixture-b"], "{source}");
            let value = serde_yaml::from_str::<serde_yaml::Value>(source).unwrap();
            let owned: LlmProviderConfig = serde_yaml::from_value(value).unwrap();
            assert_eq!(owned.models, config.models, "{source}");
        }
        let invalid = serde_yaml::from_str::<LlmProviderConfig>("models: 42").unwrap_err();
        assert!(invalid.to_string().contains("or map of model ids"));
    }

    #[test]
    fn terminal_list_reports_the_supported_shapes_for_non_list_values() {
        let source = "docker_volumes: 42";
        let error = serde_yaml::from_str::<TerminalConfig>(source).unwrap_err();
        assert!(error.to_string().contains("docker_volumes"));
        assert!(error
            .to_string()
            .contains("a string, comma-separated string, or list of strings"));
    }

    #[test]
    fn tool_output_config_default_matches_upstream_limits() {
        let tool_output = ToolOutputConfig::default();
        assert_eq!(tool_output.max_bytes, DEFAULT_TOOL_OUTPUT_MAX_BYTES);
        assert_eq!(tool_output.max_lines, DEFAULT_TOOL_OUTPUT_MAX_LINES);
        assert_eq!(
            tool_output.max_line_length,
            DEFAULT_TOOL_OUTPUT_MAX_LINE_LENGTH
        );
    }

    #[test]
    fn tool_output_config_accepts_partial_positive_overrides() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
tool_output:
  max_bytes: "75000"
  max_lines: 50
"#,
        )
        .expect("tool_output config");

        assert_eq!(cfg.tool_output.max_bytes, 75_000);
        assert_eq!(cfg.tool_output.max_lines, 50);
        assert_eq!(
            cfg.tool_output.max_line_length,
            DEFAULT_TOOL_OUTPUT_MAX_LINE_LENGTH
        );
    }

    #[test]
    fn tool_output_config_rejects_invalid_values_to_field_defaults() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
tool_output:
  max_bytes: null
  max_lines: -1
  max_line_length: 0
"#,
        )
        .expect("tool_output fallback config");

        assert_eq!(cfg.tool_output, ToolOutputConfig::default());
    }

    #[test]
    fn tool_output_config_non_object_falls_back_to_defaults() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
tool_output: nonsense
"#,
        )
        .expect("non-object tool_output fallback");

        assert_eq!(cfg.tool_output, ToolOutputConfig::default());
    }

    #[test]
    fn terminal_backend_type_serde() {
        let t = TerminalBackendType::Docker;
        let json = serde_json::to_string(&t).unwrap();
        assert_eq!(json, "\"docker\"");
        let back: TerminalBackendType = serde_json::from_str(&json).unwrap();
        assert_eq!(back, TerminalBackendType::Docker);
    }

    #[test]
    fn terminal_config_accepts_env_passthrough_list() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
terminal:
  env_passthrough:
    - OPENAI_API_KEY
    - TENOR_API_KEY
"#,
        )
        .expect("terminal env passthrough config");

        assert_eq!(
            cfg.terminal.env_passthrough,
            vec!["OPENAI_API_KEY".to_string(), "TENOR_API_KEY".to_string()]
        );
    }

    #[test]
    fn terminal_config_accepts_home_mode() {
        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
terminal:
  home_mode: profile
"#,
        )
        .expect("terminal home mode config");

        assert_eq!(cfg.terminal.home_mode, TerminalHomeMode::Profile);
        assert_eq!(
            TerminalHomeMode::from_env_name("real"),
            Some(TerminalHomeMode::Real)
        );
        assert_eq!(TerminalHomeMode::Auto.as_env_name(), "auto");
        assert_eq!(TerminalHomeMode::Real.as_env_name(), "real");
    }

    #[test]
    fn approval_config_default() {
        let a = ApprovalConfig::default();
        assert!(!a.enabled);
        assert!(!a.require_approval);
        assert!(a.dangerous_commands.is_empty());
    }

    #[test]
    fn security_config_default() {
        let s = SecurityConfig::default();
        assert!(!s.allow_private_urls);
        assert!(!s.website_blocklist.enabled);
        assert!(s.website_blocklist.domains.is_empty());
        assert!(s.website_blocklist.shared_files.is_empty());
    }

    #[test]
    fn web_config_default_matches_upstream_empty_selectors() {
        let web = WebConfig::default();
        assert_eq!(web.backend, "");
        assert_eq!(web.search_backend, "");
        assert_eq!(web.extract_backend, "");
        assert_eq!(web.crawl_backend, "");
    }

    #[test]
    fn proxy_config_serde() {
        let p = ProxyConfig {
            http_proxy: Some("http://proxy:8080".into()),
            socks_proxy: None,
        };
        let json = serde_json::to_string(&p).unwrap();
        let back: ProxyConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.http_proxy, Some("http://proxy:8080".to_string()));
        assert_eq!(back.socks_proxy, None);
    }

    #[test]
    fn mcp_tool_mode_defaults_to_direct_and_reads_gateway() {
        assert_eq!(GatewayConfig::default().mcp_tool_mode, McpToolMode::Direct);
        let cfg: GatewayConfig =
            serde_yaml::from_str("mcp_tool_mode: gateway\n").expect("mode should deserialize");
        assert_eq!(cfg.mcp_tool_mode, McpToolMode::Gateway);
        assert!(serde_yaml::from_str::<GatewayConfig>("mcp_tool_mode: lazy\n").is_err());
        let saved = |cfg: &GatewayConfig| serde_yaml::to_string(cfg).expect("serialize");
        assert!(!saved(&GatewayConfig::default()).contains("mcp_tool_mode"));
        assert!(saved(&cfg).contains("mcp_tool_mode: gateway"));
    }

    #[test]
    fn prompt_caching_reads_the_documented_keys_and_defaults_to_spending_nothing() {
        let cfg = GatewayConfig::default();
        assert_eq!(cfg.prompt_caching.cache_ttl, PromptCacheTtl::FiveMinutes);
        assert_eq!(cfg.prompt_caching.keep_alive.pings(), 0);
        assert!(!cfg.prompt_caching.compact_when_cold);

        let cfg: GatewayConfig = serde_yaml::from_str(
            r#"
prompt_caching:
  cache_ttl: "1h"
  keep_alive:
    max_pings: 50
    max_idle_minutes: 1000
  compact_when_cold: true
"#,
        )
        .expect("prompt_caching section");
        assert_eq!(cfg.prompt_caching.cache_ttl, PromptCacheTtl::OneHour);
        assert_eq!(cfg.prompt_caching.cache_ttl.seconds(), 3_600);
        assert_eq!(cfg.prompt_caching.keep_alive.pings(), KEEP_ALIVE_MAX_PINGS_LIMIT);
        assert_eq!(cfg.prompt_caching.keep_alive.max_idle_seconds(), 240 * 60);
        assert!(cfg.prompt_caching.compact_when_cold);

        let cfg: GatewayConfig =
            serde_yaml::from_str("prompt_caching:\n  cache_ttl: \"5m\"\n").expect("5m");
        assert_eq!(cfg.prompt_caching.cache_ttl.seconds(), 300);
        assert_eq!(cfg.prompt_caching.keep_alive.max_idle_seconds(), 60 * 60);
        assert!(serde_yaml::from_str::<GatewayConfig>("prompt_caching:\n  cache_ttl: 2h\n").is_err());
        let saved = |cfg: &GatewayConfig| serde_yaml::to_string(cfg).expect("serialize");
        assert!(!saved(&GatewayConfig::default()).contains("prompt_caching"));
        let hour = GatewayConfig {
            prompt_caching: PromptCachingConfig {
                cache_ttl: PromptCacheTtl::OneHour,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(saved(&hour).contains("prompt_caching:") && saved(&hour).contains("1h"));
    }

    #[test]
    fn prompt_profile_and_hashline_edit_config_defaults_and_roundtrips() {
        let def = GatewayConfig::default();
        assert_eq!(def.prompt.profile, PromptProfile::Standard);
        assert!(def.prompt.is_default());
        assert!(!def.tools_config.hashline_edit);
        let saved_def = serde_yaml::to_string(&def).expect("serialize default");
        assert!(!saved_def.contains("prompt:"));

        let cfg: GatewayConfig = serde_yaml::from_str(
            "prompt:\n  profile: minimal\ntools_config:\n  hashline_edit: true\n",
        )
        .expect("deserialize prompt and tools_config");
        assert_eq!(cfg.prompt.profile, PromptProfile::Minimal);
        assert!(!cfg.prompt.is_default());
        assert!(cfg.tools_config.hashline_edit);
        let saved = serde_yaml::to_string(&cfg).expect("serialize");
        assert!(saved.contains("profile: minimal"));
        assert!(saved.contains("hashline_edit: true"));
        assert!(serde_yaml::from_str::<GatewayConfig>("prompt:\n  profile: verbose\n").is_err());
    }
}
