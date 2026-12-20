#[test]
fn an_empty_model_template_cannot_reassign_the_original_provider_key() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let input = "model:\n  api_key: synthetic\n  base_url: https://original.invalid\n  default: {model: '${REFORMED_TEST_EMPTY_ALIAS}', provider: target}\n  name: {model: first, provider: original}\n";
    std::fs::write(&path, input).unwrap();
    set_test_env("REFORMED_TEST_EMPTY_ALIAS", " ");
    let prior = load_from_yaml(&path);
    let result = persist_model_selection(&path, "target:second");
    remove_test_env("REFORMED_TEST_EMPTY_ALIAS");
    let prior = prior.unwrap();
    assert_eq!(prior.model.as_deref(), Some("original:first"));
    assert_eq!(prior.llm_providers["original"].api_key.as_deref(), Some("synthetic"));
    assert!(matches!(result, Err(ConfigError::ValidationError(_))));
    assert_eq!(std::fs::read_to_string(path).unwrap(), input);
}

#[test]
fn model_edit_compares_resolved_routes_but_preserves_their_templates() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let input = "# unchanged\nmodel: {provider: '${REFORMED_TEST_MODEL_ROUTE}', default: first, base_url: '${ENDPOINT}', api_key_env: LOCAL_ENV}\n";
    std::fs::write(&path, input).unwrap();
    set_test_env("REFORMED_TEST_MODEL_ROUTE", "openai");
    let same = persist_model_selection(&path, "openai:first");
    let saved = std::fs::read_to_string(&path).unwrap();
    let new_model = persist_model_selection(&path, "openai:second");
    remove_test_env("REFORMED_TEST_MODEL_ROUTE");
    let unknown_route = persist_model_selection(&path, "other:third");

    same.unwrap();
    assert_eq!(saved, input);
    new_model.unwrap();
    assert!(unknown_route.is_err());
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(yaml["model"]["default"], "second");
    assert_eq!(yaml["model"]["provider"], "${REFORMED_TEST_MODEL_ROUTE}");
    assert_eq!(yaml["model"]["base_url"], "${ENDPOINT}");
    assert_eq!(yaml["model"]["api_key_env"], "LOCAL_ENV");
}

#[test]
fn a_broken_profile_cannot_bypass_a_managed_model_via_the_process_fallback() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let user = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    let path = user.path().join("config.yaml");
    let policy = managed.path().join("config.yaml");
    let broken = "model: [broken";
    std::fs::write(&path, broken).unwrap();
    let plain = persist_model_selection(&path, "other:second");
    set_test_env("HERMES_MANAGED_DIR", managed.path());
    let mut blocked = Vec::new();
    for text in ["model: pinned:forced", "model: {provider: pinned}", broken] {
        std::fs::write(&policy, text).unwrap();
        blocked.push(persist_model_selection(&path, "other:second"));
    }
    clear_managed_scope_test_env();

    assert!(matches!(plain, Err(ConfigError::ParseError(_))));
    for result in blocked {
        assert!(matches!(result, Err(ConfigError::ValidationError(_))));
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), broken);
}

#[test]
fn model_edit_obeys_managed_provider_and_refuses_locked_or_broken_layers() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_managed_scope_test_env();
    let user = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    let path = user.path().join("config.yaml");
    let policy = managed.path().join("config.yaml");
    std::fs::write(&path, "model: old:first\n").unwrap();
    std::fs::write(&policy, "model: {provider: pinned}\n").unwrap();
    set_test_env("HERMES_MANAGED_DIR", managed.path());

    let wrong = persist_model_selection(&path, "other:second");
    let unchanged = std::fs::read_to_string(&path).unwrap();
    let allowed = persist_model_selection(&path, "second");
    let expected = std::fs::read_to_string(&path).unwrap();
    let mut blocked = Vec::new();
    for text in [
        "model: pinned:forced\n",
        "model: [broken",
        "model: {provider: pinned}\n",
    ] {
        std::fs::write(&policy, text).unwrap();
        if text.contains("provider: pinned") {
            set_test_env("HERMES_IGNORE_USER_CONFIG", "1");
        }
        blocked.push(persist_model_selection(&path, "pinned:third"));
    }
    clear_managed_scope_test_env();

    assert!(wrong.is_err());
    assert_eq!(unchanged, "model: old:first\n");
    allowed.unwrap();
    assert!(expected.contains("pinned:second"));
    assert!(blocked.iter().all(Result::is_err));
    assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
}

#[test]
fn set_user_config_value_preserves_list_siblings_for_indexed_paths() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        r#"
custom_providers:
- name: provider-a
  api_key: old-a
  base_url: https://a.example.com
- name: provider-b
  api_key: old-b
  base_url: https://b.example.com
"#,
    )
    .unwrap();

    set_user_config_value(dir.path(), "custom_providers.0.api_key", "new-a").unwrap();

    let reloaded: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let providers = reloaded
        .get("custom_providers")
        .and_then(|v| v.as_sequence())
        .unwrap();
    assert_eq!(providers.len(), 2);
    assert_eq!(
        providers[0].get("api_key").and_then(|v| v.as_str()),
        Some("new-a")
    );
    assert_eq!(
        providers[0].get("base_url").and_then(|v| v.as_str()),
        Some("https://a.example.com")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("custom_providers:\n  - "));
    assert_eq!(
        providers[1].get("api_key").and_then(|v| v.as_str()),
        Some("old-b")
    );
}

#[test]
fn config_set_cannot_move_a_saved_credential_to_another_destination() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let office =
        "llm_providers: {office: {base_url: 'https://old.invalid', api_key: synthetic-old}}\n";
    for (raw, key, value) in [
        (office, "llm.office.base_url", "https://new.invalid"),
        (
            "model: {default: first, provider: office, api_key: synthetic-old}\n",
            "model.provider",
            "other",
        ),
    ] {
        std::fs::write(&path, raw).unwrap();
        let err = set_user_config_value(home.path(), key, value).unwrap_err();
        assert!(matches!(err, ConfigError::ValidationError(_)), "{key}");
        assert!(!err.to_string().contains("synthetic-old"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    }
    // A new key at the same endpoint, or an endpoint without a key, is saved.
    std::fs::write(&path, office).unwrap();
    set_user_config_value(home.path(), "llm.office.api_key", "synthetic-new").unwrap();
    std::fs::write(&path, "llm_providers: {office: {base_url: 'https://old.invalid'}}\n").unwrap();
    set_user_config_value(home.path(), "llm.office.base_url", "https://new.invalid").unwrap();
    let saved = load_user_config_file(&path).unwrap();
    assert_eq!(
        saved.llm_providers["office"].base_url.as_deref(),
        Some("https://new.invalid")
    );
}

#[test]
fn config_set_replaces_incompatible_containers_and_keeps_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        "future:\n  rooms: old\n  labels: old\nmax_turns: 10\n",
    )
    .unwrap();

    set_user_config_value(dir.path(), "future.rooms.0", "croft-manor").unwrap();
    set_user_config_value(dir.path(), "future.labels.title", "").unwrap();
    set_user_config_value(dir.path(), "future.sections.0", "west").unwrap();

    let written: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let expected: serde_yaml::Value = serde_yaml::from_str(
        "future:\n  rooms: [croft-manor]\n  labels: {title: ''}\n  sections: [west]\nmax_turns: 10\n",
    )
    .unwrap();
    assert_eq!(written, expected);
}

#[test]
fn config_writers_refuse_to_replace_an_unreadable_or_non_mapping_document() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    std::fs::write(&path, "max_turns: 17\n").unwrap();
    let stale = load_user_config_file(&path).unwrap();
    for document in [
        "display",
        "false",
        "12",
        "[]",
        "- future: preserve\n",
        "display: [incomplete\n",
        "max_turns: 1\nmax_turns: 2\n",
        "? [a, b]\n: 3\n",
        "future: {0x10: first, '16': second}\n",
        "future: {16: first, '16': second}\n",
        "future: {false: first, 'false': second}\n",
        "future: {null: first, 'null': second}\n",
        "future: {1.5: first, '1.5': second}\n",
        "future: [{'4': earlier, 4: later}]\n",
        "future: {1: first, '1': first}\n",
    ] {
        std::fs::write(&path, document).unwrap();
        assert!(
            set_user_config_value(home.path(), "max_turns", "32").is_err(),
            "{document}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), document.as_bytes());
        assert!(save_config_yaml(&path, &stale).is_err(), "{document}");
        assert_eq!(std::fs::read(&path).unwrap(), document.as_bytes());
    }
}

#[test]
fn config_set_accepts_an_empty_document_and_keeps_raw_references() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    for document in ["# new profile\n", "null\n", "---\n"] {
        std::fs::write(&path, document).unwrap();
        set_user_config_value(home.path(), "max_turns", "32").unwrap();
        assert_eq!(load_user_config_file(&path).unwrap().max_turns, 32);
    }
    std::fs::write(&path, "future:\n  root: ${HOME}\n").unwrap();
    set_user_config_value(home.path(), "max_turns", "32").unwrap();
    let yaml = std::fs::read_to_string(path).unwrap();
    assert!(yaml.contains("root: ${HOME}"));
}

#[test]
fn config_set_keeps_keys_that_yaml_can_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    std::fs::write(&path, "future: {null: kept, 1.5: fraction}\n").unwrap();
    set_user_config_value(home.path(), "max_turns", "32").unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    let value: serde_json::Value = serde_yaml::from_str(&text).unwrap();
    assert_eq!(
        value["future"],
        serde_json::json!({"null": "kept", "1.5": "fraction"})
    );
    assert_eq!(value["max_turns"], 32);
}

#[test]
fn config_set_handles_blank_files_and_preserves_bytes_on_validation_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "  \n\n").unwrap();

    let saved = set_user_config_value(dir.path(), "max_turns", "32").unwrap();
    assert_eq!(saved.config_path.as_deref(), Some(path.as_path()));
    assert_eq!(load_user_config_file(&path).unwrap().max_turns, 32);
    let before = std::fs::read(&path).unwrap();

    let blank = set_user_config_value(dir.path(), "  ", "1").unwrap_err();
    assert!(
        matches!(blank, ConfigError::ValidationError(message) if message.contains("must not be empty"))
    );
    for dotted in [".", ".."] {
        let err = set_user_config_value(dir.path(), dotted, "1").unwrap_err();
        assert!(
            matches!(err, ConfigError::ValidationError(message) if message.contains("must not be empty"))
        );
    }
    let invalid = set_user_config_value(dir.path(), "max_turns", "-2").unwrap_err();
    assert!(matches!(invalid, ConfigError::ParseError(message) if message.contains("u32")));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn config_save_reports_a_parent_path_that_is_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("blocked");
    std::fs::write(&parent, "keep me").unwrap();

    let error = save_config_yaml(&parent.join("config.yaml"), &GatewayConfig::default())
        .expect_err("a file cannot become the configuration directory");

    assert!(matches!(error, ConfigError::ParseError(message) if !message.is_empty()));
    assert_eq!(std::fs::read_to_string(&parent).unwrap(), "keep me");
}

#[test]
fn apply_patch_save_load_roundtrip() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let mut c = GatewayConfig::default();
    apply_user_config_patch(&mut c, "model", "openai:gpt-4o-mini").unwrap();
    apply_user_config_patch(&mut c, "max_turns", "15").unwrap();
    save_config_yaml(&path, &c).unwrap();
    let loaded = load_user_config_file(&path).unwrap();
    assert_eq!(loaded.model.as_deref(), Some("openai:gpt-4o-mini"));
    assert_eq!(loaded.max_turns, 15);
}

#[cfg(unix)]
#[test]
fn save_config_yaml_writes_owner_only_file_when_chmod_enabled() {
    if !config_chmod_enabled() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    save_config_yaml(&path, &GatewayConfig::default()).unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[cfg(unix)]
#[test]
fn set_user_config_value_writes_owner_only_config_when_chmod_enabled() {
    if !config_chmod_enabled() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    set_user_config_value(dir.path(), "max_turns", "42").unwrap();

    let mode = std::fs::metadata(dir.path().join("config.yaml"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn load_user_config_file_parses_agent_api_max_retries_aliases() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let snake_path = dir.path().join("snake.yaml");
    std::fs::write(
        &snake_path,
        r#"
agent:
  api_max_retries: 6
"#,
    )
    .unwrap();
    let snake = load_user_config_file(&snake_path).unwrap();
    assert_eq!(snake.agent.api_max_retries, Some(6));

    let camel_path = dir.path().join("camel.yaml");
    std::fs::write(
        &camel_path,
        r#"
agent:
  apiMaxRetries: 8
"#,
    )
    .unwrap();
    let camel = load_user_config_file(&camel_path).unwrap();
    assert_eq!(camel.agent.api_max_retries, Some(8));
}

#[test]
fn prefill_messages_file_resolution_prefers_env_then_top_level_then_legacy_agent_key() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // SAFETY: test process serializes env mutation via ENV_LOCK.
    unsafe { std::env::remove_var("HERMES_PREFILL_MESSAGES_FILE") };
    let mut cfg = GatewayConfig::default();
    cfg.agent.prefill_messages_file = Some("legacy.json".to_string());
    assert_eq!(
        resolve_prefill_messages_file(&cfg).as_deref(),
        Some("legacy.json")
    );

    cfg.prefill_messages_file = Some("top.json".to_string());
    assert_eq!(
        resolve_prefill_messages_file(&cfg).as_deref(),
        Some("top.json")
    );

    // SAFETY: test process serializes env mutation via ENV_LOCK.
    unsafe { std::env::set_var("HERMES_PREFILL_MESSAGES_FILE", "env.json") };
    assert_eq!(
        resolve_prefill_messages_file(&cfg).as_deref(),
        Some("env.json")
    );

    // SAFETY: test process serializes env mutation via ENV_LOCK.
    unsafe { std::env::remove_var("HERMES_PREFILL_MESSAGES_FILE") };
}

#[test]
fn load_config_accepts_canonical_and_legacy_prefill_messages_file_keys() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: test process serializes env mutation via ENV_LOCK.
    unsafe { std::env::remove_var("HERMES_PREFILL_MESSAGES_FILE") };

    let dir = tempdir().unwrap();
    let top_path = dir.path().join("top.yaml");
    std::fs::write(&top_path, "prefill_messages_file: prefill-top.json\n").unwrap();
    let top = load_user_config_file(&top_path).unwrap();
    assert_eq!(
        top.prefill_messages_file.as_deref(),
        Some("prefill-top.json")
    );

    let legacy_path = dir.path().join("legacy.yaml");
    std::fs::write(
        &legacy_path,
        "agent:\n  prefill_messages_file: prefill-legacy.json\n",
    )
    .unwrap();
    let legacy = load_user_config_file(&legacy_path).unwrap();
    assert_eq!(
        legacy.agent.prefill_messages_file.as_deref(),
        Some("prefill-legacy.json")
    );
    assert_eq!(
        resolve_prefill_messages_file(&legacy).as_deref(),
        Some("prefill-legacy.json")
    );
}

#[test]
fn load_prefill_messages_accepts_relative_and_absolute_paths() {
    use tempfile::tempdir;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: test process serializes env mutation via ENV_LOCK.
    unsafe { std::env::remove_var("HERMES_PREFILL_MESSAGES_FILE") };

    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("prefill.json"),
        r#"[{"role":"system","content":"few-shot system"},{"role":"user","content":"example"}]"#,
    )
    .unwrap();
    let mut cfg = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().to_string()),
        prefill_messages_file: Some("prefill.json".to_string()),
        ..GatewayConfig::default()
    };

    let messages = load_prefill_messages(&cfg);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, hermes_core::MessageRole::System);
    assert_eq!(messages[0].content.as_deref(), Some("few-shot system"));
    assert_eq!(messages[1].role, hermes_core::MessageRole::User);
    assert_eq!(messages[1].content.as_deref(), Some("example"));

    cfg.prefill_messages_file = Some(dir.path().join("prefill.json").to_str().unwrap().into());
    assert_eq!(load_prefill_messages(&cfg), messages);
}

fn count_warnings<T>(run: impl FnOnce() -> T) -> (T, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct WarningCounter(Arc<AtomicUsize>);

    impl tracing::Subscriber for WarningCounter {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    let warnings = Arc::new(AtomicUsize::new(0));
    let result = tracing::subscriber::with_default(WarningCounter(Arc::clone(&warnings)), run);
    (result, warnings.load(Ordering::Relaxed))
}

#[test]
fn load_prefill_messages_warns_and_ignores_unreadable_or_invalid_files() {
    let dir = tempfile::tempdir().unwrap();
    let (_, warnings) = count_warnings(|| {
        assert!(load_prefill_messages_file(dir.path()).is_empty());
        assert!(load_prefill_messages_file(&dir.path().join("missing.json")).is_empty());

        for (name, contents) in [
            ("invalid-json", "["),
            ("object", r#"{"role":"user","content":"example"}"#),
            (
                "invalid-message",
                r#"[{"role":"unknown","content":"example"}]"#,
            ),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, contents).unwrap();
            assert!(load_prefill_messages_file(&path).is_empty(), "{name}");
        }
    });
    assert_eq!(warnings, 5);
}

#[test]
fn load_user_config_file_parses_auxiliary_task_overrides() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        r#"
auxiliary:
  vision:
    provider: openrouter
    model: google/gemini-2.5-flash
    base_url: http://localhost:1234/v1
    api_key: local-key
    timeout: 120
    download_timeout: 30
  web_extract:
    provider: auto
    model: custom-llm
"#,
    )
    .unwrap();

    let loaded = load_user_config_file(&path).unwrap();
    let vision = loaded.auxiliary.get("vision").expect("vision config");
    assert_eq!(vision.provider, "openrouter");
    assert_eq!(vision.model, "google/gemini-2.5-flash");
    assert_eq!(vision.base_url, "http://localhost:1234/v1");
    assert_eq!(vision.api_key, "local-key");
    assert_eq!(vision.timeout, Some(120));
    assert_eq!(vision.download_timeout, Some(30));
    let web_extract = loaded
        .auxiliary
        .get("web_extract")
        .expect("web extract config");
    assert_eq!(web_extract.provider, "auto");
    assert_eq!(web_extract.model, "custom-llm");
}

#[test]
fn load_user_config_file_parses_llm_provider_api_mode() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        r#"
llm_providers:
  codex:
    base_url: https://gateway.example.com/v1
    api_key_env: CODEX_KEY
    api_mode: codex_responses
"#,
    )
    .unwrap();

    let loaded = load_user_config_file(&path).unwrap();
    let provider = loaded.llm_providers.get("codex").expect("codex provider");
    assert_eq!(provider.api_mode.as_deref(), Some("codex_responses"));
}

#[test]
fn load_user_config_file_parses_llm_provider_max_output_tokens_alias() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        r#"
llm_providers:
  custom:
    base_url: https://gateway.example.com/v1
    max_output_tokens: 4096
"#,
    )
    .unwrap();

    let loaded = load_user_config_file(&path).unwrap();
    let provider = loaded.llm_providers.get("custom").expect("custom provider");
    assert_eq!(provider.max_tokens, Some(4096));
}

#[test]
fn load_user_config_file_parses_provider_models_and_discovery_flag() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        r#"
llm_providers:
  qianfan-coding:
    base_url: https://qianfan.baidubce.com/v2/coding
    discover_models: "false"
    models:
      kimi-k2.5:
        context_length: 128000
      glm-5:
        context_length: 128000
"#,
    )
    .unwrap();

    let loaded = load_user_config_file(&path).unwrap();
    let provider = loaded
        .llm_providers
        .get("qianfan-coding")
        .expect("provider");
    assert!(!provider.discover_models);
    assert_eq!(provider.models, vec!["kimi-k2.5", "glm-5"]);
}

#[test]
fn load_user_config_file_rejects_unknown_llm_provider_api_mode() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        r#"
llm_providers:
  custom:
    base_url: https://gateway.example.com/v1
    api_mode: random_wire_shape
"#,
    )
    .unwrap();

    let err = load_user_config_file(&path).unwrap_err().to_string();
    assert!(err.contains("llm_providers.custom.api_mode"));
}

#[test]
fn apply_patch_dotted_llm_proxy_budget() {
    let mut c = GatewayConfig::default();
    apply_user_config_patch(&mut c, "llm.openai.api_key", "sk-test").unwrap();
    apply_user_config_patch(&mut c, "llm.openai.base_url", "https://api.openai.com/v1").unwrap();
    apply_user_config_patch(&mut c, "llm.openai.api_mode", "codex-responses").unwrap();
    apply_user_config_patch(&mut c, "llm.openai.models", "gpt-4o,gpt-4o-mini").unwrap();
    apply_user_config_patch(&mut c, "llm.openai.discover_models", "false").unwrap();
    apply_user_config_patch(&mut c, "llm.openai.max_output_tokens", "8192").unwrap();
    apply_user_config_patch(&mut c, "llm.openai.command", "copilot-language-server").unwrap();
    apply_user_config_patch(&mut c, "llm.openai.args", "--stdio,--model,gpt-4o-mini").unwrap();
    apply_user_config_patch(&mut c, "llm.openai.request_timeout_seconds", "45.5").unwrap();
    apply_user_config_patch(&mut c, "proxy.http", "http://127.0.0.1:8080").unwrap();
    apply_user_config_patch(&mut c, "budget.max_result_size_chars", "500").unwrap();
    apply_user_config_patch(&mut c, "sessions.auto_prune", "true").unwrap();
    apply_user_config_patch(&mut c, "sessions.retention_days", "30").unwrap();
    apply_user_config_patch(&mut c, "sessions.vacuum_after_prune", "false").unwrap();
    apply_user_config_patch(&mut c, "sessions.min_interval_hours", "12").unwrap();
    assert_eq!(
        c.llm_providers.get("openai").unwrap().api_key.as_deref(),
        Some("sk-test")
    );
    assert_eq!(
        c.llm_providers.get("openai").unwrap().base_url.as_deref(),
        Some("https://api.openai.com/v1")
    );
    assert_eq!(
        c.llm_providers.get("openai").unwrap().api_mode.as_deref(),
        Some("codex_responses")
    );
    assert_eq!(
        c.llm_providers.get("openai").unwrap().max_tokens,
        Some(8192)
    );
    assert_eq!(
        c.llm_providers.get("openai").unwrap().models,
        vec!["gpt-4o", "gpt-4o-mini"]
    );
    assert!(!c.llm_providers.get("openai").unwrap().discover_models);
    assert_eq!(
        c.llm_providers.get("openai").unwrap().command.as_deref(),
        Some("copilot-language-server")
    );
    assert_eq!(
        c.llm_providers.get("openai").unwrap().args,
        vec![
            "--stdio".to_string(),
            "--model".to_string(),
            "gpt-4o-mini".to_string()
        ]
    );
    assert_eq!(
        c.llm_providers
            .get("openai")
            .unwrap()
            .request_timeout_seconds,
        Some(45.5)
    );
    assert_eq!(
        c.proxy.as_ref().unwrap().http_proxy.as_deref(),
        Some("http://127.0.0.1:8080")
    );
    assert_eq!(c.budget.max_result_size_chars, 500);
    assert!(c.sessions.auto_prune);
    assert_eq!(c.sessions.retention_days, 30);
    assert!(!c.sessions.vacuum_after_prune);
    assert_eq!(c.sessions.min_interval_hours, 12);
    assert!(user_config_field_display(&c, "llm.openai.api_key")
        .unwrap()
        .starts_with("***"));
    assert_eq!(
        user_config_field_display(&c, "llm.openai.command").unwrap(),
        "copilot-language-server"
    );
    assert_eq!(
        user_config_field_display(&c, "llm.openai.api_mode").unwrap(),
        "codex_responses"
    );
    assert_eq!(
        user_config_field_display(&c, "llm.openai.max_tokens").unwrap(),
        "8192"
    );
    assert_eq!(
        user_config_field_display(&c, "llm.openai.max_output_tokens").unwrap(),
        "8192"
    );
    assert_eq!(
        user_config_field_display(&c, "llm.openai.models").unwrap(),
        "gpt-4o,gpt-4o-mini"
    );
    assert_eq!(
        user_config_field_display(&c, "llm.openai.discover_models").unwrap(),
        "false"
    );
    assert_eq!(
        user_config_field_display(&c, "llm.openai.args").unwrap(),
        "--stdio,--model,gpt-4o-mini"
    );
    assert_eq!(
        user_config_field_display(&c, "llm.openai.request_timeout_seconds").unwrap(),
        "45.5"
    );
    assert_eq!(
        user_config_field_display(&c, "sessions.auto_prune").unwrap(),
        "true"
    );
    assert_eq!(
        user_config_field_display(&c, "sessions.retention_days").unwrap(),
        "30"
    );
    assert!(apply_user_config_patch(&mut c, "llm.openai.request_timeout_seconds", "0").is_err());
    assert!(apply_user_config_patch(&mut c, "llm.openai.request_timeout_seconds", "fast").is_err());
    assert!(apply_user_config_patch(&mut c, "llm.openai.max_tokens", "0").is_err());
    assert!(apply_user_config_patch(&mut c, "llm.openai.discover_models", "maybe").is_err());
}

#[test]
fn config_display_shows_at_most_a_quarter_of_an_api_key() {
    let mut c = GatewayConfig::default();
    for (key, shown) in [
        ("abcde", "***"),
        ("0123456789abcde", "***"),
        ("0123456789abcdef", "***cdef"),
    ] {
        apply_user_config_patch(&mut c, "llm.openai.api_key", key).unwrap();
        assert_eq!(
            user_config_field_display(&c, "llm.openai.api_key").unwrap(),
            shown,
            "{key}"
        );
    }
}

#[test]
fn apply_patch_dotted_kanban_dispatch_gate() {
    let mut c = GatewayConfig::default();
    assert!(c.kanban.dispatch_in_gateway);

    apply_user_config_patch(&mut c, "kanban.dispatch_in_gateway", "false").unwrap();

    assert!(!c.kanban.dispatch_in_gateway);
    assert_eq!(
        user_config_field_display(&c, "kanban.dispatch_in_gateway").unwrap(),
        "false"
    );
    assert!(apply_user_config_patch(&mut c, "kanban.dispatch_in_gateway", "maybe").is_err());
}

#[test]
fn apply_patch_dotted_agent_api_max_retries() {
    let mut c = GatewayConfig::default();
    assert_eq!(c.agent.api_max_retries, None);

    apply_user_config_patch(&mut c, "agent.api_max_retries", "7").unwrap();

    assert_eq!(c.agent.api_max_retries, Some(7));
    assert_eq!(
        user_config_field_display(&c, "agent.api_max_retries").unwrap(),
        "7"
    );
    assert!(apply_user_config_patch(&mut c, "agent.api_max_retries", "nope").is_err());
}

#[test]
fn apply_patch_dotted_agent_preflight_context_compress() {
    let mut c = GatewayConfig::default();
    assert!(c.agent.preflight_context_compress);

    apply_user_config_patch(&mut c, "agent.preflight_context_compress", "false").unwrap();

    assert!(!c.agent.preflight_context_compress);
    assert_eq!(
        user_config_field_display(&c, "agent.preflight_context_compress").unwrap(),
        "false"
    );
    apply_user_config_patch(&mut c, "agent.preflightContextCompress", "on").unwrap();
    assert!(c.agent.preflight_context_compress);
    assert!(apply_user_config_patch(&mut c, "agent.preflight_context_compress", "nope").is_err());
}

#[test]
fn apply_patch_dotted_delegation_provider_model_runtime_values() {
    let mut c = GatewayConfig::default();

    apply_user_config_patch(&mut c, "delegation.model", "google/gemini-3-flash-preview").unwrap();
    apply_user_config_patch(&mut c, "delegation.provider", "openrouter").unwrap();
    apply_user_config_patch(&mut c, "delegation.base_url", "http://localhost:1234/v1").unwrap();
    apply_user_config_patch(&mut c, "delegation.api_key", "local-key").unwrap();
    apply_user_config_patch(&mut c, "delegation.max_spawn_depth", "9").unwrap();

    assert_eq!(
        c.delegation.model.as_deref(),
        Some("google/gemini-3-flash-preview")
    );
    assert_eq!(c.delegation.provider.as_deref(), Some("openrouter"));
    assert_eq!(
        c.delegation.base_url.as_deref(),
        Some("http://localhost:1234/v1")
    );
    assert_eq!(c.delegation.api_key.as_deref(), Some("local-key"));
    assert_eq!(c.delegation.max_spawn_depth, Some(9));
    assert_eq!(
        user_config_field_display(&c, "delegation.model").unwrap(),
        "google/gemini-3-flash-preview"
    );
    assert_eq!(
        user_config_field_display(&c, "delegation.provider").unwrap(),
        "openrouter"
    );
    assert_eq!(
        user_config_field_display(&c, "delegation.base_url").unwrap(),
        "http://localhost:1234/v1"
    );
    assert!(user_config_field_display(&c, "delegation.api_key")
        .unwrap()
        .starts_with("***"));
    assert_eq!(
        user_config_field_display(&c, "delegation.max_spawn_depth").unwrap(),
        "9"
    );
    assert!(apply_user_config_patch(&mut c, "delegation.max_spawn_depth", "deep").is_err());
}

#[test]
fn apply_patch_dotted_auxiliary_values() {
    let mut c = GatewayConfig::default();
    apply_user_config_patch(&mut c, "auxiliary.vision.provider", "openrouter").unwrap();
    apply_user_config_patch(&mut c, "auxiliary.vision.model", "google/gemini-2.5-flash").unwrap();
    apply_user_config_patch(
        &mut c,
        "auxiliary.vision.base_url",
        "http://localhost:1234/v1",
    )
    .unwrap();
    apply_user_config_patch(&mut c, "auxiliary.vision.api_key", "local-key").unwrap();
    apply_user_config_patch(&mut c, "auxiliary.vision.timeout", "120").unwrap();
    apply_user_config_patch(&mut c, "auxiliary.vision.download_timeout", "30").unwrap();

    let vision = c.auxiliary.get("vision").expect("vision config");
    assert_eq!(vision.provider, "openrouter");
    assert_eq!(vision.model, "google/gemini-2.5-flash");
    assert_eq!(vision.base_url, "http://localhost:1234/v1");
    assert_eq!(vision.api_key, "local-key");
    assert_eq!(vision.timeout, Some(120));
    assert_eq!(vision.download_timeout, Some(30));
    assert_eq!(
        user_config_field_display(&c, "auxiliary.vision.provider").unwrap(),
        "openrouter"
    );
    assert_eq!(
        user_config_field_display(&c, "auxiliary.vision.model").unwrap(),
        "google/gemini-2.5-flash"
    );
    assert_eq!(
        user_config_field_display(&c, "auxiliary.vision.api_key").unwrap(),
        "***"
    );
    assert_eq!(
        user_config_field_display(&c, "auxiliary.vision.timeout").unwrap(),
        "120"
    );
}
