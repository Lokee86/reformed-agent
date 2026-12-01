use std::sync::Arc;

use super::options::configured_key;
use super::*;
use crate::chat::Conn;

#[test]
fn a_switch_value_names_a_model_and_maybe_its_provider() {
    assert_eq!(parse_switch("gpt-5"), Some(("gpt-5".into(), None)));
    assert_eq!(
        parse_switch("example/a --provider nous --session"),
        Some(("example/a".into(), Some("nous".into())))
    );
    for refused in [
        "gpt-5 --global",
        "gpt-5 --once",
        "--provider",
        "gpt-5 --provider",
        "",
    ] {
        assert_eq!(parse_switch(refused), None, "{refused}");
    }
}

#[test]
fn a_key_changed_after_start_up_stays_out_of_the_process_environment() {
    let keys = Keys::default();
    let var = "DESKTOP_MODEL_KEYS_UNIT_TEST_KEY";
    assert_eq!(keys.value(var), None);
    assert!(!keys.changed(var));
    assert!(keys.set(var, Some("k".into())));
    assert_eq!(keys.value(var).as_deref(), Some("k"));
    assert!(std::env::var_os(var).is_none());
    assert!(!keys.set(var, Some("k".into())), "the same value again");
    assert!(keys.set(var, None));
    assert_eq!(keys.value(var), None);
    assert!(keys.changed(var));
}

/// A gateway in `home` whose one provider, `envkey`, has `api_key` (and `key_env` when given)
/// after start-up, and `written` as its `api_key` in `config.yaml`.
fn chat_with_key(
    home: &std::path::Path,
    written: &str,
    api_key: &str,
    key_env: Option<&str>,
) -> Chat {
    std::fs::write(
        home.join("config.yaml"),
        format!("llm_providers:\n  envkey:\n    api_key: '{written}'\n"),
    )
    .unwrap();
    let provider: LlmProviderConfig =
        serde_json::from_value(json!({"api_key": api_key, "api_key_env": key_env})).unwrap();
    let mut config = GatewayConfig {
        home_dir: Some(home.to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    config.llm_providers.insert("envkey".into(), provider);
    Chat::new(config)
}

fn turn_key(chat: &Chat) -> Result<Option<String>, String> {
    let config = chat.turn_config("envkey:m")?;
    Ok(config.llm_providers["envkey"].api_key.clone())
}

#[test]
fn a_config_key_from_the_environment_follows_later_key_changes() {
    // Start-up expanded `${PATH}`: the key is the variable's start-up value.
    let dir = tempfile::tempdir().unwrap();
    let start_up = std::env::var("PATH").unwrap();
    let chat = chat_with_key(dir.path(), "${PATH}", &start_up, Some("PATH"));
    assert_eq!(turn_key(&chat).unwrap().as_deref(), Some(start_up.as_str()));
    let (_, authenticated) =
        configured_key("envkey", &chat.config.llm_providers["envkey"], &chat.keys);
    assert!(authenticated);
    chat.keys.set("PATH", Some("saved-key".into()));
    assert_eq!(turn_key(&chat).unwrap().as_deref(), Some("saved-key"));
    chat.keys.set("PATH", None);
    assert!(turn_key(&chat).unwrap_err().contains("disconnected"));
    let (_, authenticated) =
        configured_key("envkey", &chat.config.llm_providers["envkey"], &chat.keys);
    assert!(!authenticated, "a removed key is not configured");

    // A reference start-up could not expand stays `${VAR}`; a key saved since is used.
    let var = "DESKTOP_MODEL_UNIT_TEST_REFERENCE_KEY";
    let reference = format!("${{{var}}}");
    let chat = chat_with_key(dir.path(), &reference, &reference, None);
    chat.keys.set(var, Some("saved-key".into()));
    assert_eq!(turn_key(&chat).unwrap().as_deref(), Some("saved-key"));

    // A key written out in `config.yaml` comes first.
    let chat = chat_with_key(dir.path(), "written-key", "written-key", Some("PATH"));
    chat.keys.set("PATH", Some("saved-key".into()));
    assert_eq!(turn_key(&chat).unwrap().as_deref(), Some("written-key"));
}

#[test]
fn a_reference_start_up_could_not_expand_falls_through_to_the_other_key_variables() {
    // The provider build reads an unset `${VAR}` as no key, then the configured `key_env`, then
    // the provider's own variables. `PATH` stands for a key the shell set.
    let dir = tempfile::tempdir().unwrap();
    let var = "DESKTOP_MODEL_UNIT_TEST_UNSET_REFERENCE_KEY";
    let reference = format!("${{{var}}}");
    let chat = chat_with_key(dir.path(), &reference, &reference, Some("PATH"));
    chat.keys.set("PATH", Some("saved-key".into()));
    assert_eq!(turn_key(&chat).unwrap().as_deref(), Some("saved-key"));
    // A disconnect marks each of the provider's variables removed.
    chat.keys.set(var, None);
    chat.keys.set("PATH", None);
    assert!(turn_key(&chat).unwrap_err().contains("disconnected"));
}

#[test]
fn the_picker_counts_the_key_a_turn_reads_after_an_unset_reference() {
    // With `${VAR}` unset, a turn reads the provider's own variables next.
    let keys = Keys::default();
    let provider: LlmProviderConfig = serde_json::from_value(
        json!({"api_key": "${DESKTOP_MODEL_UNIT_TEST_PICKER_REFERENCE_KEY}"}),
    )
    .unwrap();
    keys.set("DEEPSEEK_API_KEY", None);
    assert!(!configured_key("deepseek", &provider, &keys).1);
    keys.set("DEEPSEEK_API_KEY", Some("saved-key".into()));
    assert!(
        configured_key("deepseek", &provider, &keys).1,
        "a key in DEEPSEEK_API_KEY counts"
    );
}

#[test]
fn a_key_an_environment_variable_set_at_start_up_follows_later_key_changes() {
    // Start-up puts a provider's own variable (`XIAOMI_API_KEY` for `xiaomi`) into its
    // `api_key`, whether `config.yaml` gives none or writes out another.
    let dir = tempfile::tempdir().unwrap();
    let start_up = std::env::var("PATH").unwrap();
    for written in ["", "written-key"] {
        let chat = chat_with_key(dir.path(), written, &start_up, Some("PATH"));
        chat.keys.set("PATH", Some("saved-key".into()));
        assert_eq!(
            turn_key(&chat).unwrap().as_deref(),
            Some("saved-key"),
            "config.yaml api_key '{written}'"
        );
        let (_, authenticated) =
            configured_key("envkey", &chat.config.llm_providers["envkey"], &chat.keys);
        assert!(authenticated, "config.yaml api_key '{written}'");
    }
}

#[test]
fn a_saved_key_goes_to_the_key_env_the_provider_is_configured_with() {
    let dir = tempfile::tempdir().unwrap();
    let var = "DESKTOP_MODEL_UNIT_TEST_CONFIGURED_KEY";
    let provider: LlmProviderConfig =
        serde_json::from_value(json!({ "api_key_env": var })).unwrap();
    let mut config = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    config.llm_providers.insert("xiaomi".into(), provider);
    let chat = Chat::new(config);
    let env = || std::fs::read_to_string(dir.path().join(".env")).unwrap();

    chat.save_key("xiaomi", "saved-key").unwrap();
    assert_eq!(env(), format!("{var}=saved-key\n"));
    let config = chat.turn_config("xiaomi:m").unwrap();
    assert_eq!(
        config.llm_providers["xiaomi"].api_key.as_deref(),
        Some("saved-key")
    );
    drop(config);
    chat.disconnect_provider("xiaomi").unwrap();
    assert!(!env().contains(var), "{}", env());
    assert_eq!(chat.keys.value(var), None);
}

#[test]
fn a_saved_key_goes_to_the_variable_an_unexpanded_config_key_names() {
    let dir = tempfile::tempdir().unwrap();
    let var = "DESKTOP_MODEL_UNIT_TEST_UNEXPANDED_KEY";
    let provider: LlmProviderConfig =
        serde_json::from_value(json!({ "api_key": format!("${{{var}}}") })).unwrap();
    let mut config = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    config.llm_providers.insert("xiaomi".into(), provider);
    let chat = Chat::new(config);
    let path = dir.path().join(".env");
    std::fs::write(&path, "OTHER_KEY=keep-me\n").unwrap();
    let env = || std::fs::read_to_string(&path).unwrap();
    chat.save_key("xiaomi", "saved-key").unwrap();
    assert_eq!(env(), format!("OTHER_KEY=keep-me\n{var}=saved-key\n"));
    let config = chat.turn_config("xiaomi:m").unwrap();
    assert_eq!(
        config.llm_providers["xiaomi"].api_key.as_deref(),
        Some("saved-key")
    );
    drop(config);
    chat.disconnect_provider("xiaomi").unwrap();
    assert_eq!(env(), "OTHER_KEY=keep-me\n");
    assert_eq!(chat.keys.value(var), None);
    assert!(
        !chat.keys.changed("OTHER_KEY"),
        "only the saved key was held"
    );
}

/// A gateway whose `xiaomi` provider has `fields` in `config.yaml`, with a `.env` holding
/// one other key.
pub(super) fn xiaomi_chat(dir: &std::path::Path, fields: Value) -> Chat {
    let provider: LlmProviderConfig = serde_json::from_value(fields).unwrap();
    let mut config = GatewayConfig {
        home_dir: Some(dir.to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    config.llm_providers.insert("xiaomi".into(), provider);
    std::fs::write(dir.join(".env"), "OTHER_KEY=keep-me\n").unwrap();
    Chat::new(config)
}

#[test]
fn a_config_key_variable_that_is_not_a_name_is_refused_and_nothing_written() {
    for fields in [
        json!({"api_key": "${X\nOPENAI_API_KEY}"}),
        json!({"api_key": "${ DESKTOP_MODEL_UNIT_TEST_SPACED }"}),
        json!({"api_key": "${A}${B}"}),
        json!({"api_key_env": "X\nOPENAI_API_KEY"}),
        json!({"api_key": "${}"}),
        json!({"api_key_env": "PATH"}),
        json!({"api_key_env": "LD_PRELOAD"}),
        json!({"api_key": "${HERMES_HOME}"}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chat = xiaomi_chat(dir.path(), fields.clone());
        let (code, _) = chat.save_key("xiaomi", "k").unwrap_err();
        assert_eq!(code, NO_KEY_VARIABLE, "{fields}");
        let env = std::fs::read_to_string(dir.path().join(".env")).unwrap();
        assert_eq!(env, "OTHER_KEY=keep-me\n", "{fields}");
        for var in [
            "OPENAI_API_KEY",
            "XIAOMI_API_KEY",
            "PATH",
            "LD_PRELOAD",
            "HERMES_HOME",
        ] {
            assert!(!chat.keys.changed(var), "{fields} {var}");
        }
    }
}

#[test]
fn a_key_written_out_in_config_yaml_is_not_shadowed_by_a_saved_one() {
    let dir = tempfile::tempdir().unwrap();
    let chat = xiaomi_chat(dir.path(), json!({"api_key": "written-key"}));
    let (code, message) = chat.save_key("xiaomi", "saved-key").unwrap_err();
    assert_eq!(code, CONFIGURED_IN_FILE);
    assert!(
        message.contains("is set outside this profile's .env (config.yaml"),
        "{message}"
    );
    let env = std::fs::read_to_string(dir.path().join(".env")).unwrap();
    assert_eq!(env, "OTHER_KEY=keep-me\n");
    let config = chat.turn_config("xiaomi:m").unwrap();
    assert_eq!(
        config.llm_providers["xiaomi"].api_key.as_deref(),
        Some("written-key")
    );
}

#[test]
fn a_key_config_yaml_takes_from_another_variable_is_not_shadowed() {
    let dir = tempfile::tempdir().unwrap();
    let chat = xiaomi_chat(dir.path(), json!({}));
    let mut config = chat.config.clone();
    // `mimo` saves to its own `key_env`, but its key is `PATH`'s start-up value, which a
    // turn's build sends.
    let start_up = std::env::var("PATH").unwrap();
    let fields = json!({"api_key_env": "DESKTOP_MODEL_UNIT_TEST_WRITE_KEY", "api_key": start_up});
    config
        .llm_providers
        .insert("mimo".into(), serde_json::from_value(fields).unwrap());
    let chat = Chat::new(config);
    let (code, _) = chat.save_key("mimo", "saved-key").unwrap_err();
    assert_eq!(code, CONFIGURED_IN_FILE);
    let env = std::fs::read_to_string(dir.path().join(".env")).unwrap();
    assert_eq!(env, "OTHER_KEY=keep-me\n");
    assert!(!chat.keys.changed("DESKTOP_MODEL_UNIT_TEST_WRITE_KEY"));
}

#[tokio::test]
async fn the_key_methods_serve_only_clients_on_this_machine() {
    let dir = tempfile::tempdir().unwrap();
    let config = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    let chat = Arc::new(Chat::new(config));
    let call = |origin: Origin, method: &str, params: Value| {
        let handler = METHODS.iter().find(|(m, _)| *m == method).unwrap().1;
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let mut conn = Conn::new(1, outbox, false);
        conn.origin = origin;
        let params = params.as_object().unwrap().clone();
        handler(Request {
            chat: Arc::clone(&chat),
            conn,
            params,
        })
    };
    let requests = [
        ("model.options", json!({})),
        (
            "model.save_key",
            json!({"slug": "xiaomi", "api_key": "remote-key"}),
        ),
        ("model.disconnect", json!({"slug": "xiaomi"})),
        ("reload.env", json!({})),
    ];
    for origin in [Origin::Remote, Origin::Webapp] {
        for (method, params) in &requests {
            let reply = call(origin, method, params.clone()).await;
            assert_eq!(reply.unwrap_err().0, LOCAL_ONLY, "{method} from {origin:?}");
        }
    }
    assert!(!dir.path().join(".env").exists());
    assert!(!chat.keys.changed("XIAOMI_API_KEY"));
    // The same request from this machine is served.
    assert!(call(Origin::Local, "model.options", json!({}))
        .await
        .is_ok());
}

#[test]
fn a_env_file_that_cannot_be_written_fails_the_save_and_the_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".env")).unwrap();
    let config = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    let chat = Chat::new(config);
    let failed = (
        SAVE_FAILED,
        "could not write this profile's .env".to_string(),
    );
    assert_eq!(chat.save_key("xiaomi", "saved-key").unwrap_err(), failed);
    assert!(
        !chat.keys.changed("XIAOMI_API_KEY"),
        "a failed save is not used"
    );
    let failed = (DISCONNECT_FAILED, failed.1);
    assert_eq!(chat.disconnect_provider("xiaomi").unwrap_err(), failed);
}

#[test]
fn a_key_saved_for_a_provider_config_yaml_does_not_list_passes_the_set_up_check() {
    assert!(
        std::env::var_os("XIAOMI_API_KEY").is_none(),
        "this test needs XIAOMI_API_KEY unset"
    );
    let dir = tempfile::tempdir().unwrap();
    let config = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        model: Some("xiaomi:mimo-test".into()),
        ..GatewayConfig::default()
    };
    let chat = Chat::new(config);
    let before = chat.runtime_check();
    assert_eq!(before["ok"], false, "{before}");

    let saved = chat.save_key("xiaomi", "saved-key").unwrap();
    assert_eq!(saved["provider"]["slug"], "xiaomi", "{saved}");
    assert_eq!(saved["provider"]["authenticated"], true, "{saved}");
    let check = chat.runtime_check();
    assert_eq!(check["ok"], true, "{check}");

    // Disconnected, the provider is as it was before the save: start-up never had its key.
    chat.disconnect_provider("xiaomi").unwrap();
    assert_eq!(chat.runtime_check(), before);
}

#[test]
fn a_saved_key_answers_the_picker_row_of_the_slug_sent() {
    let dir = tempfile::tempdir().unwrap();
    let var = "DESKTOP_MODEL_UNIT_TEST_ALIAS_KEY";
    let provider: LlmProviderConfig =
        serde_json::from_value(json!({ "api_key_env": var })).unwrap();
    let mut config = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    config.llm_providers.insert("mimo".into(), provider);
    let chat = Chat::new(config);
    // The picker lists the alias entry as `mimo`: the reply is that row.
    let saved = chat.save_key("MiMo", "saved-key").unwrap();
    assert_eq!(saved["provider"]["slug"], "mimo", "{saved}");
    assert_eq!(saved["provider"]["source"], "configured", "{saved}");
    assert_eq!(saved["provider"]["key_env"], var, "{saved}");
    assert_eq!(saved["provider"]["authenticated"], true, "{saved}");
    assert_eq!(chat.keys.value(var).as_deref(), Some("saved-key"));

    // With no entry, the picker lists the key as `xiaomi`; the reply still names `mimo`.
    let dir = tempfile::tempdir().unwrap();
    let config = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    let saved = Chat::new(config).save_key("mimo", "saved-key").unwrap();
    assert_eq!(
        saved["provider"],
        json!({"slug": "mimo", "name": "mimo", "total_models": 0, "models": [],
               "is_current": false, "source": "env", "authenticated": true})
    );
}

#[test]
fn the_set_up_check_reports_a_disconnected_start_up_key() {
    // Start-up read `PATH` from the environment; the gateway has since removed it.
    let provider: LlmProviderConfig =
        serde_json::from_value(json!({ "api_key_env": "PATH" })).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut config = GatewayConfig {
        home_dir: Some(dir.path().to_string_lossy().into_owned()),
        model: Some("envkey:m".into()),
        ..GatewayConfig::default()
    };
    config.llm_providers.insert("envkey".into(), provider);
    let chat = Chat::new(config);
    chat.keys.set("PATH", None);
    let check = chat.runtime_check();
    assert_eq!(check["ok"], false, "{check}");
    let error = check["error"].as_str().unwrap();
    assert!(error.contains("it was disconnected"), "{check}");
}

#[test]
fn a_providers_own_model_lists_first_among_its_models() {
    let dir = tempfile::tempdir().unwrap();
    let chat = xiaomi_chat(
        dir.path(),
        json!({ "model": "mimo-own", "models": ["mimo-a", "mimo-b"] }),
    );
    let options = chat.model_options(false);
    let row = options["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "xiaomi")
        .unwrap()
        .clone();
    assert_eq!(
        row["models"],
        json!(["mimo-own", "mimo-a", "mimo-b"]),
        "{row}"
    );
    let listed = xiaomi_chat(
        dir.path(),
        json!({ "model": "mimo-b", "models": ["mimo-a", "mimo-b"] }),
    )
    .model_options(false);
    assert_eq!(
        listed["providers"][0]["models"],
        json!(["mimo-a", "mimo-b"])
    );
}

/// A gateway whose turns run on `mock` and whose other routes, a fallback and the cheap model,
/// go to `deepseek`; `deepseek` reads `PATH` when `deepseek_env` is set. `None`, and the test
/// skipped, when the shell exports `DEEPSEEK_API_KEY`.
fn chat_with_routes(deepseek_env: bool) -> Option<Chat> {
    if std::env::var_os("DEEPSEEK_API_KEY").is_some() {
        eprintln!("skipped: this test needs DEEPSEEK_API_KEY unset");
        return None;
    }
    let mut config = GatewayConfig {
        fallback_models: vec!["deepseek:fast".into(), "other-model".into()],
        fallback_model: Some("deepseek:fast".into()),
        ..GatewayConfig::default()
    };
    config.smart_model_routing.cheap_model =
        Some(serde_json::from_value(json!({"provider": "deepseek", "model": "fast"})).unwrap());
    let provider = |fields| serde_json::from_value::<LlmProviderConfig>(fields).unwrap();
    config
        .llm_providers
        .insert("mock".into(), provider(json!({})));
    if deepseek_env {
        let entry = provider(json!({"api_key_env": "PATH"}));
        config.llm_providers.insert("deepseek".into(), entry);
    }
    Some(Chat::new(config))
}

#[test]
fn a_disconnected_providers_other_routes_are_dropped() {
    // Start-up read `deepseek`'s key from `PATH`; the gateway has since removed it, so the agent
    // loop, which reads the process environment, must not route there.
    let Some(chat) = chat_with_routes(true) else {
        return;
    };
    chat.keys.set("PATH", None);
    let config = chat.turn_config("mock:m").unwrap();
    assert_eq!(config.fallback_models, ["other-model"]);
    assert_eq!(config.fallback_model, None);
    assert!(config.smart_model_routing.cheap_model.is_none());
}

#[test]
fn a_key_saved_for_another_routes_provider_reaches_that_route() {
    let Some(chat) = chat_with_routes(false) else {
        return;
    };
    chat.keys.set("DEEPSEEK_API_KEY", Some("saved-key".into()));
    let config = chat.turn_config("mock:m").unwrap();
    let key = config
        .llm_providers
        .get("deepseek")
        .and_then(|c| c.api_key.as_deref());
    assert_eq!(key, Some("saved-key"));
    assert_eq!(config.fallback_models, ["deepseek:fast", "other-model"]);
    assert!(config.smart_model_routing.cheap_model.is_some());
}

#[test]
fn a_key_saved_for_another_route_never_changes_the_turns_provider() {
    // The only entry takes a model with no provider part; a second would send it to `openai`.
    // With no entry, each route to `deepseek` would send the process environment's key.
    let mut config = GatewayConfig {
        fallback_models: vec![
            "deepseek:fast".into(),
            "xiaomi:unchanged".into(),
            "deepseek:other".into(),
        ],
        ..GatewayConfig::default()
    };
    let entry = serde_json::from_value(json!({"base_url": "http://127.0.0.1:9/v1"})).unwrap();
    config.llm_providers.insert("mock".into(), entry);
    let chat = Chat::new(config);
    chat.keys.set("DEEPSEEK_API_KEY", Some("saved-key".into()));
    let config = chat.turn_config("bare-model").unwrap();
    let (provider, _) = hermes_provider_runtime::resolve_provider_and_model(&config, "bare-model");
    assert_eq!(provider, "mock");
    assert!(!config.llm_providers.contains_key("deepseek"));
    assert_eq!(config.fallback_models, ["xiaomi:unchanged"]);
}

#[test]
fn a_cheap_route_to_a_provider_whose_first_route_was_dropped_is_dropped() {
    // Adding `deepseek`'s entry would send a model with no provider part to `openai`; without
    // it, the fallback and the cheap model would send the process environment's key.
    let Some(chat) = chat_with_routes(false) else {
        return;
    };
    chat.keys.set("DEEPSEEK_API_KEY", Some("saved-key".into()));
    let config = chat.turn_config("bare-model").unwrap();
    assert_eq!(config.fallback_models, ["other-model"]);
    assert_eq!(config.fallback_model, None);
    assert!(
        config.smart_model_routing.cheap_model.is_none(),
        "deepseek cheap route kept"
    );
}

#[test]
fn a_key_saved_for_the_cheap_models_own_variable_reaches_the_cheap_route() {
    // The agent loop reads a cheap model's `api_key_env` from the process environment before
    // the entry; once that variable changed, the turn's copy has the entry, holding its key, read.
    let Some(mut chat) = chat_with_routes(false) else {
        return;
    };
    let cheap = chat
        .config
        .smart_model_routing
        .cheap_model
        .as_mut()
        .unwrap();
    cheap.api_key_env = Some("DEEPSEEK_API_KEY".into());
    chat.keys.set("DEEPSEEK_API_KEY", Some("saved-key".into()));
    let config = chat.turn_config("mock:m").unwrap();
    let cheap = config.smart_model_routing.cheap_model.as_ref().unwrap();
    assert_eq!(cheap.api_key_env, None);
    assert_eq!(
        config.llm_providers["deepseek"].api_key.as_deref(),
        Some("saved-key")
    );
}

#[test]
fn a_key_change_reaches_a_name_in_another_case_where_the_platform_ignores_case() {
    let keys = Keys::default();
    keys.set("PATH", Some("saved-key".into()));
    assert_eq!(keys.changed("path"), cfg!(windows));
    let path = keys.value("path");
    assert_eq!(path.as_deref() == Some("saved-key"), cfg!(windows));
    keys.set("path", None);
    assert_eq!(keys.value("PATH").is_none(), cfg!(windows));
}

#[test]
fn a_cheap_models_variable_in_another_case_never_sends_a_replaced_key() {
    // `deepseek` reads `PATH`, set at start-up; the cheap model names it in lower case, which
    // Windows reads as the same variable from the process environment: the start-up key.
    let Some(mut chat) = chat_with_routes(true) else {
        return;
    };
    let cheap = chat
        .config
        .smart_model_routing
        .cheap_model
        .as_mut()
        .unwrap();
    cheap.api_key_env = Some("path".into());
    chat.keys.set("PATH", Some("saved-key".into()));
    let config = chat.turn_config("mock:m").unwrap();
    if cfg!(windows) {
        let cheap = config.smart_model_routing.cheap_model.as_ref();
        assert!(
            cheap.is_none_or(|c| c.api_key_env.is_none()),
            "cheap route sends the start-up key"
        );
    }
}

#[test]
fn a_route_on_the_turn_providers_entry_never_changes_the_turns_key() {
    // `minimax-cn` reads the `minimax` entry, with its variables in the other order: its key is
    // for another region's endpoint. The entry holds the turn's key, so the route, which would
    // send it, is dropped; with no key of its own, the route's key is the turn's and it stays.
    if !unset(&["MINIMAX_CN_API_KEY"]) {
        return;
    }
    for (cn, kept) in [(Some("cn-key"), false), (None, true)] {
        let mut config = GatewayConfig {
            fallback_models: vec!["minimax-cn:m".into()],
            ..GatewayConfig::default()
        };
        let entry = serde_json::from_value(json!({})).unwrap();
        config.llm_providers.insert("minimax".into(), entry);
        let chat = Chat::new(config);
        if let Some(cn) = cn {
            chat.keys.set("MINIMAX_CN_API_KEY", Some(cn.into()));
        }
        chat.keys.set("MINIMAX_API_KEY", Some("saved-key".into()));
        let config = chat.turn_config("minimax:m").unwrap();
        assert_eq!(
            config.llm_providers["minimax"].api_key.as_deref(),
            Some("saved-key"),
            "{cn:?}"
        );
        assert_eq!(
            config.fallback_models.contains(&"minimax-cn:m".to_string()),
            kept,
            "{cn:?}"
        );
    }
}

/// Whether none of `vars` is set in the process environment; else the test is skipped.
fn unset(vars: &[&str]) -> bool {
    let set: Vec<_> = vars
        .iter()
        .filter(|v| std::env::var_os(v).is_some())
        .collect();
    if !set.is_empty() {
        eprintln!("skipped: this test needs {set:?} unset");
    }
    set.is_empty()
}

#[test]
fn a_route_never_adds_the_entry_the_turns_provider_reads_under_its_runtime_name() {
    // The turn's entry is found by name in another case; an exact entry under `kimi`, its
    // runtime name, would be found first.
    let kimi = [
        "KIMI_API_KEY",
        "KIMI_CODING_API_KEY",
        "KIMI_CN_API_KEY",
        "MOONSHOT_API_KEY",
    ];
    if !unset(&kimi) {
        return;
    }
    let mut config = GatewayConfig {
        fallback_models: vec!["kimi:x".into()],
        ..GatewayConfig::default()
    };
    let entry = serde_json::from_value(json!({})).unwrap();
    config.llm_providers.insert("Kimi-Coding-CN".into(), entry);
    let chat = Chat::new(config);
    chat.keys.set("KIMI_CN_API_KEY", Some("cn-key".into()));
    chat.keys.set("KIMI_API_KEY", Some("route-key".into()));
    let config = chat.turn_config("kimi-coding-cn:m").unwrap();
    let read =
        hermes_provider_runtime::active_llm_provider_entry(&config, "kimi-coding-cn", "kimi");
    let (name, entry) = read.unwrap();
    assert_eq!(
        (name.as_str(), entry.api_key.as_deref()),
        ("Kimi-Coding-CN", Some("cn-key"))
    );
    // Its entry not added, the agent loop finds `Kimi-Coding-CN` for the `kimi` route by its
    // canonical id and sends `cn-key`, the key this turn set, which a restart may change: with
    // no key written on that entry the route then reads its own provider's variables in its own
    // order (`KIMI_API_KEY` before `KIMI_CN_API_KEY` for `kimi`). It is kept.
    assert_eq!(config.fallback_models, ["kimi:x"], "kimi route dropped");
}

#[test]
fn identical_routes_the_turns_entry_serves_are_treated_alike() {
    // As above with a second `kimi` route: it reads what the first reads, so it is kept too.
    let kimi = [
        "KIMI_API_KEY",
        "KIMI_CODING_API_KEY",
        "KIMI_CN_API_KEY",
        "MOONSHOT_API_KEY",
    ];
    if !unset(&kimi) {
        return;
    }
    let mut config = GatewayConfig {
        fallback_models: vec!["kimi:x".into(), "kimi:y".into()],
        ..GatewayConfig::default()
    };
    let entry = serde_json::from_value(json!({})).unwrap();
    config.llm_providers.insert("Kimi-Coding-CN".into(), entry);
    let chat = Chat::new(config);
    chat.keys.set("KIMI_CN_API_KEY", Some("cn-key".into()));
    chat.keys.set("KIMI_API_KEY", Some("route-key".into()));
    let config = chat.turn_config("kimi-coding-cn:m").unwrap();
    assert_eq!(config.fallback_models, ["kimi:x", "kimi:y"]);
}

#[test]
fn a_route_the_agent_loop_may_send_to_another_entry_is_dropped() {
    // The agent loop takes `kimi-coding` (its profile id) or `moonshot` before
    // `Kimi-Coding-CN` for the `kimi` route; no route refreshed that entry, so it would send
    // the key start-up read, replaced since.
    let kimi = [
        "KIMI_API_KEY",
        "KIMI_CODING_API_KEY",
        "KIMI_CN_API_KEY",
        "MOONSHOT_API_KEY",
    ];
    if !unset(&kimi) {
        return;
    }
    for other in ["kimi-coding", "moonshot"] {
        let mut config = GatewayConfig {
            fallback_models: vec!["kimi:x".into()],
            ..GatewayConfig::default()
        };
        let entry = |fields| serde_json::from_value::<LlmProviderConfig>(fields).unwrap();
        config
            .llm_providers
            .insert("Kimi-Coding-CN".into(), entry(json!({})));
        config
            .llm_providers
            .insert(other.into(), entry(json!({"api_key": "old"})));
        let chat = Chat::new(config);
        chat.keys.set("KIMI_CN_API_KEY", Some("cn".into()));
        chat.keys.set("KIMI_API_KEY", Some("new".into()));
        let config = chat.turn_config("kimi-coding-cn:m").unwrap();
        assert!(!config.llm_providers.contains_key("kimi"), "{other}");
        assert!(
            config.fallback_models.is_empty(),
            "kimi route kept beside {other}"
        );
    }
}

#[test]
fn a_route_the_turns_entry_serves_is_kept_although_its_added_entry_would_move_the_turn() {
    // `gemini`'s entry, added, would send `m` to `openai`; without it the agent loop finds
    // `google` for `gemini` by canonical id and sends the key this turn set there.
    if !unset(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]) {
        return;
    }
    let mut config = GatewayConfig {
        fallback_models: vec!["gemini:x".into()],
        ..GatewayConfig::default()
    };
    config.smart_model_routing.cheap_model =
        Some(serde_json::from_value(json!({"provider": "gemini", "model": "y"})).unwrap());
    let entry = serde_json::from_value(json!({})).unwrap();
    config.llm_providers.insert("google".into(), entry);
    let chat = Chat::new(config);
    chat.keys.set("GEMINI_API_KEY", Some("saved-key".into()));
    let config = chat.turn_config("m").unwrap();
    let (provider, _) = hermes_provider_runtime::resolve_provider_and_model(&config, "m");
    assert_eq!(provider, "google");
    assert!(!config.llm_providers.contains_key("gemini"));
    assert_eq!(
        config.llm_providers["google"].api_key.as_deref(),
        Some("saved-key")
    );
    assert_eq!(config.fallback_models, ["gemini:x"], "gemini route dropped");
    assert!(
        config.smart_model_routing.cheap_model.is_some(),
        "gemini cheap route dropped"
    );
}

#[test]
fn a_cheap_route_the_turns_entry_serves_is_kept_although_it_names_its_own_variable() {
    // With `GEMINI_API_KEY` cleared the agent loop reads `google`'s entry, which holds the key
    // saved here; so too after a `gemini` fallback kept the same way.
    if !unset(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]) {
        return;
    }
    for fallback in [None, Some("gemini:x")] {
        let mut config = GatewayConfig::default();
        config.fallback_models.extend(fallback.map(String::from));
        let cheap = json!({"provider": "gemini", "model": "y", "api_key_env": "GEMINI_API_KEY"});
        config.smart_model_routing.cheap_model = Some(serde_json::from_value(cheap).unwrap());
        let entry = serde_json::from_value(json!({})).unwrap();
        config.llm_providers.insert("google".into(), entry);
        let chat = Chat::new(config);
        chat.keys.set("GEMINI_API_KEY", Some("new".into()));
        let config = chat.turn_config("m").unwrap();
        assert_eq!(
            config.llm_providers["google"].api_key.as_deref(),
            Some("new")
        );
        assert_eq!(config.fallback_models.first().map(String::as_str), fallback);
        let cheap = config.smart_model_routing.cheap_model.as_ref();
        assert!(cheap.is_some(), "gemini cheap route dropped ({fallback:?})");
        assert_eq!(cheap.and_then(|c| c.api_key_env.as_deref()), None);
    }
}

/// A gateway whose turns run on `mock` and whose cheap model is `cheap` (`provider`, `model`,
/// `api_key_env`); `deepseek` holds a key written out in `config.yaml`.
fn chat_with_cheap(cheap: Value) -> Chat {
    let mut config = GatewayConfig::default();
    config.smart_model_routing.cheap_model = Some(serde_json::from_value(cheap).unwrap());
    let provider = |fields| serde_json::from_value::<LlmProviderConfig>(fields).unwrap();
    config
        .llm_providers
        .insert("mock".into(), provider(json!({})));
    config.llm_providers.insert(
        "deepseek".into(),
        provider(json!({"api_key": "sk-written"})),
    );
    Chat::new(config)
}

/// [`chat_with_cheap`] with a `custom` cheap model that reads its key from `PATH`, which the
/// process environment holds.
fn chat_with_custom_cheap() -> Chat {
    chat_with_cheap(json!({
        "provider": "custom",
        "base_url": "http://127.0.0.1:9/v1",
        "model": "mini",
        "api_key_env": "PATH",
    }))
}

#[test]
fn a_cheap_route_whose_own_variable_was_removed_is_dropped() {
    // The agent loop would send the removed key from the process environment.
    let chat = chat_with_custom_cheap();
    chat.keys.set("PATH", None);
    let config = chat.turn_config("mock:m").unwrap();
    assert!(
        config.smart_model_routing.cheap_model.is_none(),
        "custom cheap route kept"
    );
}

#[test]
fn a_cheap_route_whose_own_variable_in_another_case_was_removed_is_dropped() {
    // `PATH` removed; the cheap model names it in lower case, which Windows reads as the same
    // variable, so the agent loop would send the start-up key from the process environment.
    let chat = chat_with_cheap(json!({
        "provider": "custom",
        "base_url": "http://127.0.0.1:9/v1",
        "model": "mini",
        "api_key_env": "path",
    }));
    chat.keys.set("PATH", None);
    let config = chat.turn_config("mock:m").unwrap();
    assert_eq!(
        config.smart_model_routing.cheap_model.is_none(),
        cfg!(windows),
        "cheap route kept or dropped against the platform's case rule"
    );
}

#[test]
fn a_cheap_route_whose_own_variable_was_reread_unchanged_is_kept() {
    // `reload.env` records every key variable it reads, changed or not; the process
    // environment still holds this one's value.
    let chat = chat_with_custom_cheap();
    chat.keys.set("PATH", std::env::var("PATH").ok());
    let config = chat.turn_config("mock:m").unwrap();
    assert!(
        config.smart_model_routing.cheap_model.is_some(),
        "custom cheap route dropped"
    );
}

#[test]
fn a_cheap_route_whose_own_variable_changed_behind_a_written_key_is_dropped() {
    // `deepseek`'s key is written out in `config.yaml`, so its change reaches no entry.
    if !unset(&["DEEPSEEK_API_KEY"]) {
        return;
    }
    let chat = chat_with_cheap(json!({
        "provider": "deepseek",
        "model": "fast",
        "api_key_env": "DEEPSEEK_API_KEY",
    }));
    chat.keys.set("DEEPSEEK_API_KEY", Some("saved-key".into()));
    let config = chat.turn_config("mock:m").unwrap();
    assert!(
        config.smart_model_routing.cheap_model.is_none(),
        "deepseek cheap route kept"
    );
}
