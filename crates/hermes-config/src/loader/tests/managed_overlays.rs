#[test]
fn managed_scope_dir_ignores_missing_override() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let dir = tempdir().unwrap();
    set_test_env("HERMES_MANAGED_DIR", dir.path().join("missing"));

    assert!(managed_scope_dir().is_none());

    clear_managed_scope_test_env();
}

#[test]
fn managed_env_serializes_scalar_lists_and_skips_unsupported_values() {
    let values = serde_json::json!(["first", null, {"label": "ignored"}, 2, false]);
    assert_eq!(
        json_value_to_env_string(&values).as_deref(),
        Some("first,2,false")
    );
    assert_eq!(json_value_to_env_string(&serde_json::json!([" ", null])), None);
}

#[test]
fn managed_section_bridge_warns_when_section_cannot_be_serialized() {
    let config = std::collections::BTreeMap::from([(("listen", "port"), 8080)]);
    let overlay = serde_json::json!({"port": 9000});
    let (_, warnings) = count_warnings(|| {
        bridge_managed_section_to_env(
            &config,
            Some(&overlay),
            &[("port", "HERMES_TEST_MANAGED_SECTION_PORT")],
        );
    });
    assert_eq!(warnings, 1);
}

#[test]
fn managed_prefill_bridge_keeps_the_existing_path_for_a_blank_override() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let name = "HERMES_PREFILL_MESSAGES_FILE";
    let original = std::env::var_os(name);
    set_test_env(name, "shell-prefill.json");

    let values = ["managed-prefill.json", " \t"].map(|path| {
        let config = GatewayConfig {
            prefill_messages_file: Some(path.to_owned()),
            ..GatewayConfig::default()
        };
        let overlay = serde_json::json!({"prefill_messages_file": path});
        bridge_managed_overlay_to_env(&config, &overlay);
        std::env::var(name)
    });

    match original {
        Some(value) => set_test_env(name, value),
        None => remove_test_env(name),
    }
    assert_eq!(values.map(Result::unwrap), ["managed-prefill.json"; 2]);
}

#[test]
fn load_config_applies_managed_overlay_after_env_and_preserves_siblings() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    clear_web_env_bridge_vars();
    clear_display_env_bridge_vars();
    let home = tempdir().unwrap();
    let managed = tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        r#"
max_turns: 12
display:
  busy_input_mode: queue
  busy_ack_enabled: false
web:
  backend: user-web
  search_backend: user-search
"#,
    )
    .unwrap();
    std::fs::write(
        managed.path().join("config.yaml"),
        r#"
display:
  busy_input_mode: steer
web:
  backend: managed-web
"#,
    )
    .unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());
    set_test_env("HERMES_WEB_BACKEND", "shell-web");
    set_test_env("HERMES_GATEWAY_BUSY_INPUT_MODE", "interrupt");

    let cfg = load_config(Some(home.path().to_string_lossy().as_ref())).unwrap();

    assert_eq!(cfg.max_turns, 12);
    assert_eq!(cfg.display.normalized_busy_input_mode(), "steer");
    assert!(!cfg.display.busy_ack_enabled());
    assert_eq!(cfg.web.backend, "managed-web");
    assert_eq!(cfg.web.search_backend, "user-search");
    assert_eq!(std::env::var("HERMES_WEB_BACKEND").unwrap(), "managed-web");
    assert_eq!(
        std::env::var("HERMES_GATEWAY_BUSY_INPUT_MODE").unwrap(),
        "steer"
    );

    clear_managed_scope_test_env();
    clear_web_env_bridge_vars();
    clear_display_env_bridge_vars();
}

#[test]
fn managed_vertex_config_overrides_only_declared_keys() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    std::fs::write(
        managed.path().join("config.yaml"),
        "vertex:\n  project_id: managed-project\n",
    )
    .unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());
    set_test_env("VERTEX_PROJECT_ID", "shell-project");
    set_test_env("VERTEX_REGION", "us-east4");

    let result = load_config(Some(home.path().to_string_lossy().as_ref()));
    let project = std::env::var("VERTEX_PROJECT_ID");
    let region = std::env::var("VERTEX_REGION");
    remove_test_env("VERTEX_PROJECT_ID");
    remove_test_env("VERTEX_REGION");
    clear_managed_scope_test_env();

    result.unwrap();
    assert_eq!(project.unwrap(), "managed-project");
    assert_eq!(region.unwrap(), "us-east4");
}

#[test]
fn load_dotenv_managed_env_overrides_user_dotenv_and_shell() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempdir().unwrap();
    let managed = tempdir().unwrap();
    std::fs::write(home.path().join(".env"), "HERMES_MODEL=user/env\n").unwrap();
    std::fs::write(managed.path().join(".env"), "HERMES_MODEL=managed/env\n").unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());
    set_test_env("HERMES_MODEL", "shell/env");

    let cfg = load_config(Some(home.path().to_string_lossy().as_ref())).unwrap();

    assert_eq!(cfg.model.as_deref(), Some("managed/env"));
    assert_eq!(std::env::var("HERMES_MODEL").unwrap(), "managed/env");

    clear_managed_scope_test_env();
}

#[test]
fn load_config_managed_overlay_normalizes_root_model_string() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempdir().unwrap();
    let managed = tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "model: user/model\nfallback_models:\n  - user/fallback\n",
    )
    .unwrap();
    std::fs::write(managed.path().join("config.yaml"), "model: managed/model\n").unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    let cfg = load_config(Some(home.path().to_string_lossy().as_ref())).unwrap();

    assert_eq!(cfg.model.as_deref(), Some("managed/model"));
    assert_eq!(cfg.fallback_models, vec!["user/fallback".to_string()]);

    clear_managed_scope_test_env();
}

/// A managed `model.provider` keeps the user's model under the managed provider; a managed
/// model replaces the user's, and with no user model the managed provider stands alone.
#[test]
fn load_config_managed_model_provider_keeps_the_users_model() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cases = [
        ("model: my-model\n", "model:\n  provider: openrouter\n", "openrouter:my-model"),
        (
            "model:\n  provider: anthropic\n  default: claude-x\n",
            "model:\n  provider: openrouter\n",
            "openrouter:claude-x",
        ),
        (
            "model: my-model\n",
            "model:\n  provider: openrouter\n  default: managed-model\n",
            "openrouter:managed-model",
        ),
        (
            "model:\n  provider: anthropic\n  default: claude-x\n",
            "model:\n  provider: openrouter\n  default: managed-model\n",
            "openrouter:managed-model",
        ),
        ("max_turns: 7\n", "model:\n  provider: openrouter\n", "openrouter:"),
    ];
    let mut models = Vec::new();
    for (user, managed_yaml, _) in cases {
        clear_managed_scope_test_env();
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.yaml"), user).unwrap();
        std::fs::write(managed.path().join("config.yaml"), managed_yaml).unwrap();
        set_test_env("HERMES_HOME", home.path());
        set_test_env("HERMES_MANAGED_DIR", managed.path());
        let cfg = load_config(Some(home.path().to_string_lossy().as_ref())).unwrap();
        models.push(cfg.model.unwrap_or_default());
    }
    clear_managed_scope_test_env();

    let expected: Vec<String> = cases.iter().map(|(_, _, model)| model.to_string()).collect();
    assert_eq!(models, expected);
}

/// The raw effective config keeps the user's model, bare or as a block, under a managed
/// provider named alone.
#[test]
fn effective_config_managed_model_provider_keeps_the_users_model() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    let user_config = home.path().join("config.yaml");
    std::fs::write(
        managed.path().join("config.yaml"),
        "model:\n  provider: openrouter\n",
    )
    .unwrap();
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    std::fs::write(&user_config, "model: my-model\n").unwrap();
    let bare = load_effective_config_yaml_value(&user_config);
    std::fs::write(
        &user_config,
        "model:\n  provider: anthropic\n  default: claude-x\n",
    )
    .unwrap();
    let block = load_effective_config_yaml_value(&user_config);
    clear_managed_scope_test_env();

    assert_eq!(bare, Some(serde_json::json!({"model": "openrouter:my-model"})));
    assert_eq!(
        block,
        Some(serde_json::json!({"model": {"provider": "openrouter", "default": "claude-x"}}))
    );
}

#[test]
fn load_config_managed_overlay_is_fail_open_on_malformed_yaml() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempdir().unwrap();
    let managed = tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), "max_turns: 17\n").unwrap();
    std::fs::write(managed.path().join("config.yaml"), ":\n").unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    let cfg = load_config(Some(home.path().to_string_lossy().as_ref())).unwrap();

    assert_eq!(cfg.max_turns, 17);

    clear_managed_scope_test_env();
}

#[test]
fn load_config_managed_overlay_is_fail_open_on_invalid_values() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempdir().unwrap();
    let managed = tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), "max_turns: 17\n").unwrap();
    std::fs::write(managed.path().join("config.yaml"), "max_turns: 0\n").unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    let cfg = load_config(Some(home.path().to_string_lossy().as_ref())).unwrap();

    assert_eq!(cfg.max_turns, 17);

    clear_managed_scope_test_env();
}

/// A managed overlay that pins a terminal backend other than local but cannot
/// be applied stops loading, rather than leaving the user's backend in place.
#[test]
fn load_config_managed_overlay_naming_a_backend_it_cannot_apply_stops_loading() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (text, name) in [
        ("terminal:\n  backend: vercel_sandbox\n", "vercel_sandbox"),
        ("terminal:\n  backend: docker\nmax_turns: 0\n", "docker"),
    ] {
        clear_managed_scope_test_env();
        clear_terminal_env_bridge_vars();
        let home = tempdir().unwrap();
        let managed = tempdir().unwrap();
        std::fs::write(managed.path().join("config.yaml"), text).unwrap();
        set_test_env("HERMES_HOME", home.path());
        set_test_env("HERMES_MANAGED_DIR", managed.path());

        let result = load_config(Some(home.path().to_string_lossy().as_ref()));
        clear_managed_scope_test_env();
        clear_terminal_env_bridge_vars();

        let Err(err) = result else {
            panic!("a managed overlay naming `{name}` loaded with the backend left local");
        };
        let err = err.to_string();
        assert!(err.contains(&format!("`{name}`")), "{err}");
    }
}

#[test]
fn load_config_ignore_user_config_still_honors_managed_scope() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempdir().unwrap();
    let managed = tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), "max_turns: 777\n").unwrap();
    std::fs::write(managed.path().join("config.yaml"), "max_turns: 42\n").unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());
    set_test_env("HERMES_IGNORE_USER_CONFIG", "1");

    let cfg = load_config(Some(home.path().to_string_lossy().as_ref())).unwrap();

    assert_eq!(cfg.max_turns, 42);

    clear_managed_scope_test_env();
}

#[test]
fn effective_config_keeps_the_managed_overlay_when_user_yaml_is_unusable() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    let user_config = home.path().join("config.yaml");
    std::fs::write(managed.path().join("config.yaml"), "max_turns: 24\n").unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    let mut results = vec![load_effective_config_yaml_value(&user_config)];
    for content in [
        " \n",
        "- old-item\n",
        "max_turns: [unclosed\n",
        "skin: mono\nskin: dark\n",
    ] {
        std::fs::write(&user_config, content).unwrap();
        results.push(load_effective_config_yaml_value(&user_config));
    }
    clear_managed_scope_test_env();

    assert_eq!(results, vec![Some(serde_json::json!({"max_turns": 24})); 5]);
}

#[test]
fn strict_config_rejects_unusable_user_settings_but_accepts_an_empty_document() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    let user_config = home.path().join("config.yaml");
    std::fs::write(managed.path().join("config.yaml"), "max_turns: 24\n").unwrap();
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    std::fs::write(&user_config, "max_turns: [unclosed\n").unwrap();
    let broken = try_load_effective_config_yaml_value(&user_config);
    std::fs::remove_file(&user_config).unwrap();
    std::fs::create_dir(&user_config).unwrap();
    let unreadable = try_load_effective_config_yaml_value(&user_config);
    std::fs::remove_dir(&user_config).unwrap();
    let mut read = vec![try_load_effective_config_yaml_value(&user_config)];
    for content in ["", "# nothing set yet\n", "null\n", "skin: mono\n"] {
        std::fs::write(&user_config, content).unwrap();
        read.push(try_load_effective_config_yaml_value(&user_config));
    }
    for text in ["- old-item\n", "model", "max_turns: 14\nmax_turns: 15\n"] {
        std::fs::write(&user_config, text).unwrap();
        assert!(try_load_effective_config_yaml_value(&user_config).is_err());
    }
    std::fs::write(&user_config, "max_turns: [unclosed\n").unwrap();
    set_test_env("HERMES_IGNORE_USER_CONFIG", "1");
    read.push(try_load_effective_config_yaml_value(&user_config));
    clear_managed_scope_test_env();

    assert!(broken.unwrap_err().starts_with("Failed to parse "));
    assert!(unreadable.unwrap_err().starts_with("Failed to read "));
    let managed_only = Ok(Some(serde_json::json!({"max_turns": 24})));
    let with_skin = Ok(Some(serde_json::json!({"max_turns": 24, "skin": "mono"})));
    let mut expected = vec![managed_only.clone(); 4];
    expected.extend([with_skin, managed_only]);
    assert_eq!(read, expected);
}

#[test]
fn full_read_keeps_numeric_key_spellings_distinct() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    std::fs::write(&path, "future: {0x10: first, '16': second}\n").unwrap();
    let expected = serde_json::json!({"future": {"0x10": "first", "16": "second"}});
    assert_eq!(
        load_effective_config_yaml_value(&path),
        Some(expected.clone())
    );
    assert_eq!(
        try_load_effective_config_yaml_value(&path),
        Ok(Some(expected.clone()))
    );
    set_test_env("HERMES_MANAGED_DIR", home.path());
    let managed = try_load_effective_config_yaml_value(&home.path().join("missing.yaml"));
    clear_managed_scope_test_env();
    assert_eq!(managed, Ok(Some(expected)));
}

#[test]
fn strict_reads_refuse_keys_that_collapse_in_the_runtime_view() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "future: [{16: first, '16': second}]\n").unwrap();
    assert!(try_load_effective_config_yaml_value(&path).is_err());
    set_test_env("HERMES_MANAGED_DIR", dir.path());
    let managed = try_load_effective_config_yaml_value(&dir.path().join("missing.yaml"));
    clear_managed_scope_test_env();
    assert!(managed.is_err());
}

#[test]
fn strict_config_rejects_broken_managed_settings_and_sees_the_repair() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let overlay = managed.path().join("config.yaml");
    std::fs::write(&path, "max_turns: 13\n").unwrap();
    set_test_env("HERMES_MANAGED_DIR", managed.path());
    let read = || try_load_effective_config_yaml_value(&path);
    let no_overlay = read();
    let failures = ["max_turns: [\n", "- invalid\n", "? [a, b]\n: 3\n"].map(|doc| {
        std::fs::write(&overlay, doc).unwrap();
        read()
    });
    std::fs::write(&overlay, "max_turns: 24\n").unwrap();
    let repaired = read();
    clear_managed_scope_test_env();

    assert_eq!(no_overlay, Ok(Some(serde_json::json!({"max_turns": 13}))));
    for result in failures {
        assert!(result.is_err(), "{result:?}");
    }
    assert_eq!(repaired, Ok(Some(serde_json::json!({"max_turns": 24}))));
}

#[test]
fn effective_config_keeps_user_settings_when_the_managed_overlay_is_unusable() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    let user_config = home.path().join("config.yaml");
    let managed_config = managed.path().join("config.yaml");
    std::fs::write(&user_config, "max_turns: 13\n").unwrap();
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    let results = [
        None,
        Some(" \n"),
        Some("- weekday\n"),
        Some("? [weekday, weekend]\n: 3\n"),
        Some("max_turns: [unclosed\n"),
    ]
    .map(|content| {
        if let Some(content) = content {
            std::fs::write(&managed_config, content).unwrap();
        }
        count_warnings(|| load_effective_config_yaml_value(&user_config))
    });
    clear_managed_scope_test_env();

    let expected = Some(serde_json::json!({"max_turns": 13}));
    assert_eq!(
        results,
        [0, 0, 1, 1, 1].map(|warnings| (expected.clone(), warnings))
    );
}

#[test]
fn load_effective_config_yaml_value_applies_managed_raw_overlay() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempdir().unwrap();
    let managed = tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        r#"
cron:
  provider: user
  chronos:
    portal_url: https://user.example
    callback_url: https://agent.example
"#,
    )
    .unwrap();
    std::fs::write(
        managed.path().join("config.yaml"),
        r#"
cron:
  provider: chronos
  chronos:
    portal_url: https://managed.example
"#,
    )
    .unwrap();
    set_test_env("HERMES_HOME", home.path());
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    let root = load_effective_config_yaml_value(&home.path().join("config.yaml")).unwrap();

    assert_eq!(root["cron"]["provider"], "chronos");
    assert_eq!(
        root["cron"]["chronos"]["portal_url"],
        "https://managed.example"
    );
    assert_eq!(
        root["cron"]["chronos"]["callback_url"],
        "https://agent.example"
    );

    clear_managed_scope_test_env();
}

#[test]
fn load_config_bridges_discord_allow_from_alias_to_allowed_users() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        std::env::remove_var("DISCORD_ALLOWED_USERS");
        std::env::remove_var("DISCORD_BOT_TOKEN");
    }
    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        r#"
platforms:
  discord:
    enabled: true
    allow_from:
      - "100"
      - 200
"#,
    )
    .unwrap();

    let cfg = load_config(Some(dir.path().to_string_lossy().as_ref())).unwrap();
    let discord = cfg.platforms.get("discord").expect("discord config");
    assert_eq!(discord.allowed_users, vec!["100", "200"]);
    assert!(discord.extra.contains_key("allow_from"));
}

#[test]
fn load_config_bridges_discord_extra_allow_from_and_preserves_env_precedence() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        std::env::set_var("DISCORD_ALLOWED_USERS", "env-user");
        std::env::remove_var("DISCORD_BOT_TOKEN");
    }
    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        r#"
platforms:
  discord:
    enabled: true
    extra:
      allow_from: cfg-user-1,cfg-user-2
"#,
    )
    .unwrap();

    let cfg = load_config(Some(dir.path().to_string_lossy().as_ref())).unwrap();
    let discord = cfg.platforms.get("discord").expect("discord config");
    assert_eq!(discord.allowed_users, vec!["env-user"]);

    unsafe {
        std::env::remove_var("DISCORD_ALLOWED_USERS");
    }
}

#[test]
fn load_json_normalizes_discord_allow_from_alias() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let cases: [(serde_json::Value, &[&str]); 4] = [
        (json!({"allow_from": 100}), &["100"]),
        (
            json!({"allow_from": [" 200, 201 ", {"unused": true}, 202]}),
            &["200", "201", "202"],
        ),
        (
            json!({
                "allow_from": {"unused": true},
                "extra": {"allow_from": " 310, , 311 "}
            }),
            &["310", "311"],
        ),
        (
            json!({"allowed_users": ["400"], "allow_from": "401"}),
            &["400"],
        ),
    ];

    for (discord, expected) in cases {
        let config = json!({"platforms": {"discord": discord}});
        std::fs::write(&path, config.to_string()).unwrap();
        let loaded = load_from_json(&path).expect("load Discord config");
        assert_eq!(
            loaded.platforms["discord"].allowed_users,
            expected,
            "{discord}"
        );
    }
}
