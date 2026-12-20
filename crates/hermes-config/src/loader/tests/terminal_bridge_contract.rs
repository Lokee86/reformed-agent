use super::*;

fn enter_bridge_fixture(test: &str) -> bool {
    const CHILD: &str = "HERMES_CONFIG_BRIDGE_FIXTURE_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return true;
    }
    let working_dir = tempfile::tempdir().unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .current_dir(working_dir.path())
        .env_clear()
        // Windows otherwise falls back to the system directory in the child.
        .env("TMP", working_dir.path())
        .env("TEMP", working_dir.path())
        .env(CHILD, test)
        .args(["--exact", test]);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains(&format!("test {test} ... ok")),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[test]
fn terminal_and_display_settings_round_trip() {
    if !enter_bridge_fixture(
        "loader::tests::terminal_bridge_contract::terminal_and_display_settings_round_trip",
    ) {
        return;
    }

    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut terminal = TerminalConfig {
        backend: TerminalBackendType::Modal,
        timeout: 41,
        max_output_size: 8_192,
        workdir: Some("fixture-workdir".into()),
        docker_container_id: Some("fixture-container".into()),
        docker_image: Some("fixture-image".into()),
        docker_mount_cwd_to_workspace: true,
        docker_run_as_host_user: true,
        container_cpu: Some(4),
        container_memory: Some(2_048),
        container_disk: Some(10_240),
        container_persistent: true,
        docker_forward_env: vec!["FIXTURE_A".into(), "FIXTURE_B".into()],
        docker_volumes: vec!["volume:/workspace".into(), "cache:/cache:ro".into()],
        vercel_runtime: Some("fixture-runtime".into()),
        modal_mode: Some("managed".into()),
        shell_init_files: vec!["fixture-a.sh".into(), "fixture-b.sh".into()],
        home_mode: TerminalHomeMode::Profile,
        ssh_host: Some("fixture.invalid".into()),
        ssh_port: Some(2_222),
        ssh_user: Some("fixture-user".into()),
        ssh_key_path: Some("fixture-key-path".into()),
        ..TerminalConfig::default()
    };
    let display = DisplayConfig {
        busy_input_mode: Some("steer".into()),
        busy_ack_enabled: Some(false),
        memory_notifications: Some(true),
        friendly_tool_labels: false,
        ..DisplayConfig::default()
    };

    set_test_env("TERMINAL_BACKEND", "daytona");
    set_test_env("TERMINAL_DOCKER_IMAGE", "  env-image  ");
    bridge_terminal_config_to_env(&terminal);
    bridge_display_config_to_env(&display);
    assert_eq!(env_var_nonempty("TERMINAL_ENV").as_deref(), Some("modal"));
    assert_eq!(
        env_var_nonempty("TERMINAL_DOCKER_IMAGE").as_deref(),
        Some("env-image")
    );
    let mut config = GatewayConfig::default();
    apply_env_overrides(&mut config);
    terminal.docker_image = Some("env-image".into());
    assert_eq!(config.terminal, terminal);
    assert_eq!(config.display, display);

    remove_test_env("TERMINAL_ENV");
    set_test_env("TERMINAL_HOME_MODE", "invalid-mode");
    set_test_env("TERMINAL_TIMEOUT", "not-a-number");
    set_test_env("TERMINAL_MAX_OUTPUT_SIZE", "-1");
    set_test_env("TERMINAL_CONTAINER_CPU", "4294967296");
    set_test_env("TERMINAL_CONTAINER_MEMORY", "not-a-number");
    set_test_env("TERMINAL_CONTAINER_DISK", "-1");
    set_test_env("TERMINAL_SSH_PORT", "65536");
    set_test_env("HERMES_GATEWAY_BUSY_ACK_ENABLED", "maybe");
    set_test_env("TERMINAL_DOCKER_FORWARD_ENV", r#"[" FIXTURE_JSON ", ""]"#);
    set_test_env("TERMINAL_SHELL_INIT_FILES", "a.sh::b.sh");
    assert!(check_terminal_backend_env().is_ok());
    apply_env_overrides(&mut config);
    terminal.backend = TerminalBackendType::Daytona;
    terminal.docker_forward_env = vec!["FIXTURE_JSON".into()];
    terminal.shell_init_files = vec!["a.sh".into(), "b.sh".into()];
    assert_eq!(config.terminal, terminal);
    assert_eq!(config.display, display);

    for (backend, name) in [
        (TerminalBackendType::Singularity, "singularity"),
        (TerminalBackendType::Daytona, "daytona"),
    ] {
        remove_test_env("TERMINAL_ENV");
        terminal.backend = backend;
        bridge_terminal_config_to_env(&terminal);
        assert_eq!(env_var_nonempty("TERMINAL_ENV").as_deref(), Some(name));
        assert!(check_terminal_backend_env().is_ok());
        apply_env_overrides(&mut config);
        assert_eq!(config.terminal, terminal);
    }

    set_test_env("TERMINAL_ENV", "invalid-backend");
    assert!(matches!(
        check_terminal_backend_env(),
        Err(ConfigError::ValidationError(detail)) if detail.contains("invalid-backend")
    ));
    apply_env_overrides(&mut config);
    assert_eq!(config.terminal, terminal);
}

#[test]
fn terminal_list_parser_accepts_blank_and_legacy_bracketed_values() {
    assert!(parse_list_env("  ", true).is_empty());
    assert_eq!(
        parse_list_env(" [fixture] : other ", true),
        ["[fixture]", "other"]
    );
}

#[test]
fn managed_settings_override_inherited_values_in_config_and_env() {
    if !enter_bridge_fixture(
        "loader::tests::terminal_bridge_contract::managed_settings_override_inherited_values_in_config_and_env",
    ) {
        return;
    }
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let home = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    std::fs::write(
        managed.path().join("config.yaml"),
        r#"
personality: managed persona
system_prompt: managed system prompt
kanban:
  dispatch_in_gateway: false
security:
  allow_private_urls: false
terminal:
  timeout: 37
  docker_forward_env: [FIXTURE_FIRST, FIXTURE_SECOND]
"#,
    )
    .unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());
    for (key, value) in [
        ("HERMES_PERSONALITY", "inherited persona"),
        ("HERMES_SYSTEM_PROMPT", "inherited prompt"),
        ("HERMES_KANBAN_DISPATCH_IN_GATEWAY", "true"),
        ("HERMES_ALLOW_PRIVATE_URLS", "true"),
        ("TERMINAL_TIMEOUT", "71"),
        ("TERMINAL_DOCKER_FORWARD_ENV", "FIXTURE_INHERITED"),
        ("TERMINAL_DOCKER_IMAGE", "fixture-image"),
    ] {
        set_test_env(key, value);
    }

    let config = load_config(Some(home.path().to_str().unwrap())).unwrap();
    assert_eq!(config.personality.as_deref(), Some("managed persona"));
    assert_eq!(
        config.system_prompt.as_deref(),
        Some("managed system prompt")
    );
    assert!(!config.kanban.dispatch_in_gateway);
    assert!(!config.security.allow_private_urls);
    assert_eq!(config.terminal.timeout, 37);
    assert_eq!(
        config.terminal.docker_forward_env,
        ["FIXTURE_FIRST", "FIXTURE_SECOND"]
    );
    assert_eq!(
        config.terminal.docker_image.as_deref(),
        Some("fixture-image")
    );
    for (key, value) in [
        ("HERMES_PERSONALITY", "managed persona"),
        ("HERMES_SYSTEM_PROMPT", "managed system prompt"),
        ("HERMES_KANBAN_DISPATCH_IN_GATEWAY", "false"),
        ("HERMES_ALLOW_PRIVATE_URLS", "false"),
        ("TERMINAL_TIMEOUT", "37"),
        (
            "TERMINAL_DOCKER_FORWARD_ENV",
            "FIXTURE_FIRST,FIXTURE_SECOND",
        ),
        ("TERMINAL_DOCKER_IMAGE", "fixture-image"),
    ] {
        assert_eq!(std::env::var(key).as_deref(), Ok(value), "{key}");
    }
}

#[test]
fn runtime_env_applies_limits_and_base_url_precedence() {
    if !enter_bridge_fixture(
        "loader::tests::terminal_bridge_contract::runtime_env_applies_limits_and_base_url_precedence",
    ) {
        return;
    }
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let http_proxy = "http://fixture.invalid:8080";
    let socks_proxy = "socks5://fixture.invalid:1080";
    for (key, value) in [
        ("HERMES_MAX_TURNS", "24"),
        ("HERMES_PROXY_SOCKS", socks_proxy),
        ("HERMES_BUDGET_MAX_RESULT_CHARS", "3072"),
        ("HERMES_BUDGET_MAX_AGGREGATE_CHARS", "12288"),
        ("HERMES_AGENT_API_MAX_RETRIES", "invalid"),
        ("VLLM_BASE_URL", "https://vllm.invalid/v1"),
        ("TGI_BASE_URL", " "),
        ("HERMES_BASE_URL", " "),
        ("HERMES_ALLOW_PRIVATE_URLS", "invalid"),
    ] {
        set_test_env(key, value);
    }
    let mut config = GatewayConfig::default();
    config.agent.api_max_retries = Some(2);
    config.security.allow_private_urls = false;
    apply_env_overrides(&mut config);
    assert_eq!(config.max_turns, 24);
    assert_eq!(config.budget.max_result_size_chars, 3072);
    assert_eq!(config.budget.max_aggregate_chars, 12288);
    assert_eq!(config.agent.api_max_retries, Some(2));
    assert!(!config.security.allow_private_urls);
    assert_eq!(
        config.llm_providers["vllm"].base_url.as_deref(),
        Some("https://vllm.invalid/v1")
    );
    assert!(config
        .llm_providers
        .get("tgi")
        .is_none_or(|provider| provider.base_url.is_none()));

    let proxy = config.proxy.as_ref().unwrap();
    assert_eq!(proxy.http_proxy, None);
    assert_eq!(proxy.socks_proxy.as_deref(), Some(socks_proxy));

    let global_url = "https://common.invalid/v1";
    set_test_env("HERMES_BASE_URL", global_url);
    set_test_env("HERMES_MAX_TURNS", "invalid");
    set_test_env("HERMES_LLM_API_KEY", "fixture-shared");
    set_test_env("HERMES_OPENAI_API_KEY", "fixture-openai");
    remove_test_env("HERMES_PROXY_SOCKS");
    set_test_env("HERMES_PROXY_HTTP", http_proxy);
    apply_env_overrides(&mut config);
    let proxy = config.proxy.as_ref().unwrap();
    assert_eq!(proxy.http_proxy.as_deref(), Some(http_proxy));
    assert_eq!(proxy.socks_proxy.as_deref(), Some(socks_proxy));
    assert_eq!(config.max_turns, 24);
    assert!(!config.llm_providers.is_empty());
    assert!(config
        .llm_providers
        .values()
        .all(|provider| provider.base_url.as_deref() == Some(global_url)));
    assert_eq!(
        config.llm_providers["vllm"].api_key.as_deref(),
        Some("fixture-shared")
    );
    assert_eq!(
        config.llm_providers["openai"].api_key.as_deref(),
        Some("fixture-openai")
    );

    set_test_env("HERMES_LLM_API_KEY", " ");
    remove_test_env("HERMES_OPENAI_API_KEY");
    apply_env_overrides(&mut config);
    assert_eq!(
        config.llm_providers["openai"].api_key.as_deref(),
        Some("fixture-openai")
    );
}

#[test]
fn prefill_paths_expand_home_and_fall_back_to_the_profile() {
    if !enter_bridge_fixture(
        "loader::tests::terminal_bridge_contract::prefill_paths_expand_home_and_fall_back_to_the_profile",
    ) {
        return;
    }
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join("profile");
    let prefill = home.path().join("croft-library.json");
    std::fs::write(
        &prefill,
        r#"[{"role":"user","content":"Check the library catalogue"}]"#,
    )
    .unwrap();
    set_test_env("HOME", home.path());
    let mut config = GatewayConfig {
        home_dir: Some(profile.to_str().unwrap().into()),
        prefill_messages_file: Some("~".into()),
        ..GatewayConfig::default()
    };
    assert_eq!(
        resolve_prefill_messages_path(&config),
        Some(home.path().to_owned())
    );

    set_test_env("HERMES_PREFILL_MESSAGES_FILE", "  ~/croft-library.json  ");
    apply_env_overrides(&mut config);
    assert_eq!(
        config.prefill_messages_file.as_deref(),
        Some("~/croft-library.json")
    );
    assert_eq!(resolve_prefill_messages_path(&config), Some(prefill));
    let messages = load_prefill_messages(&config);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, hermes_core::MessageRole::User);
    assert_eq!(
        messages[0].content.as_deref(),
        Some("Check the library catalogue")
    );

    remove_test_env("HOME");
    assert_eq!(expand_home_path("~"), PathBuf::from("~"));
    assert_eq!(
        resolve_prefill_messages_path(&config),
        Some(profile.join("~/croft-library.json"))
    );
}

#[test]
fn config_validation_identifies_the_invalid_provider_or_delegation_setting() {
    use crate::config::LlmProviderConfig;

    for (provider, expected) in [
        (
            LlmProviderConfig {
                request_timeout_seconds: Some(f64::INFINITY),
                ..LlmProviderConfig::default()
            },
            "request_timeout_seconds must be a positive finite number",
        ),
        (
            LlmProviderConfig {
                max_tokens: Some(0),
                ..LlmProviderConfig::default()
            },
            "max_tokens must be a positive integer",
        ),
        (
            LlmProviderConfig {
                models: vec!["fixture-model".into(), "  ".into()],
                ..LlmProviderConfig::default()
            },
            "models must not contain empty model ids",
        ),
    ] {
        let mut config = GatewayConfig::default();
        config.llm_providers.insert("fixture".into(), provider);
        assert!(matches!(
            validate_config(&config),
            Err(ConfigError::ValidationError(detail))
                if detail == format!("llm_providers.fixture.{expected}")
        ));
    }
    let mut config = GatewayConfig::default();
    config.delegation.api_key = Some(" ".into());
    assert!(matches!(
        validate_config(&config),
        Err(ConfigError::ValidationError(detail)) if detail == "delegation.api_key must not be empty"
    ));
}
