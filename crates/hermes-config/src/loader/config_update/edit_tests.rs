use super::*;
use crate::managed_gateway::test_lock::ENV_LOCK;
use tempfile::tempdir;

#[test]
fn an_in_place_edit_after_the_snapshot_survives_staging() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    fs::write(&path, "max_turns: 17\n").unwrap();
    let read = snapshot(&path).unwrap().unwrap();
    fs::write(&path, "max_turns: 18\n").unwrap();
    assert_eq!(crate::file_identity(&path), Some(read.identity));
    let result = replace_profile(&path, b"max_turns: 19\n", read);
    assert!(matches!(result, Err(ConfigError::MergeConflict(_))));
    assert_eq!(fs::read_to_string(&path).unwrap(), "max_turns: 18\n");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
}

#[test]
fn an_open_settings_form_cannot_undo_a_later_model_selection() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    fs::write(&path, "model: {default: first, provider: original}\n").unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    settings.tools_config.disabled.push("old".into());
    persist_model_selection(&path, "target:second").unwrap();
    let current = fs::read(&path).unwrap();
    assert!(matches!(
        edit.save(&settings),
        Err(ConfigError::MergeConflict(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), current);
}

#[test]
fn publication_refuses_a_target_created_after_the_last_snapshot() {
    let home = tempdir().unwrap();
    let path = home.path().canonicalize().unwrap().join("config.yaml");
    fs::write(&path, "model: earlier").unwrap();
    assert!(matches!(
        create_profile(&path, b"model: later"),
        Err(ConfigError::MergeConflict(_))
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "model: earlier");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
}

#[test]
fn first_use_is_read_only_and_checks_for_competing_creators() {
    let home = tempdir().unwrap();
    let path = home.path().join("new/config.yaml");
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    let (stale, pending) = UserConfigEdit::open(&path).unwrap();
    assert!(!path.parent().unwrap().exists());
    settings.max_turns = 37;
    edit.save(&settings).unwrap();
    assert!(matches!(
        pending.save(&stale),
        Err(ConfigError::MergeConflict(_))
    ));
    let current = fs::read_to_string(&path).unwrap();
    assert_eq!(current.trim(), "max_turns: 37");
}

#[test]
fn unrelated_edits_keep_nested_model_and_unrecognised_settings() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let raw =
        "# preserved on a no-op\nmodel: {default: old, provider: original, future: [1, '02']}\n\
               tools_config: {new_flag: true, disabled: [external]}\nfuture: {unknown: []}\n";
    fs::write(&path, raw).unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    edit.save(&settings).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    let (_, edit) = UserConfigEdit::open(&path).unwrap();
    settings.tools_config.disabled.push("file".into());
    edit.save(&settings).unwrap();
    let mut expected: Value = serde_yaml::from_str(raw).unwrap();
    expected["tools_config"]["disabled"]
        .as_sequence_mut()
        .unwrap()
        .push("file".into());
    let saved: Value = serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(saved, expected);
}

#[test]
fn platform_updates_do_not_shadow_a_root_level_platform_block() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    fs::write(
        &path,
        "telegram: {token: synthetic, enabled: false, future: 5}\n",
    )
    .unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    settings.platforms.get_mut("telegram").unwrap().enabled = true;
    edit.save(&settings).unwrap();
    let (settings, _) = UserConfigEdit::open(&path).unwrap();
    assert!(settings.platforms["telegram"].enabled);
    assert_eq!(
        settings.platforms["telegram"].token.as_deref(),
        Some("synthetic")
    );
    let saved: Value = serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(saved["platforms"]["telegram"]["future"].as_u64(), Some(5));
}

#[test]
fn profile_activation_changes_the_route_and_other_settings_together() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let raw =
        "model: {default: first, provider: old, base_url: https://old.invalid, future: yes}\n";
    fs::write(&path, raw).unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    settings.max_turns = 45;
    settings.model = None;
    assert!(edit.save(&settings).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    let (_, edit) = UserConfigEdit::open(&path).unwrap();
    settings.model = Some("new:second".into());
    edit.save(&settings).unwrap();
    let actual: Value = serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let expected: Value = serde_yaml::from_str(
        "model: {default: second, provider: new, future: yes}\nmax_turns: 45\n",
    )
    .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn setup_cannot_report_success_when_a_legacy_value_still_wins() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    // Without a legacy copy the same edit must be saved.
    let native =
        "llm_providers: {office: {base_url: 'https://old.invalid', api_key: synthetic-old}}\n";
    for input in [
        "model: {default: first, provider: office, base_url: 'https://old.invalid', api_key: synthetic-old}\n",
        "providers: {office: {url: 'https://old.invalid', api_key: synthetic-old}}\n",
        "custom_providers: [{name: office, base_url: 'https://old.invalid', api_key: synthetic-old}]\n",
        native,
    ] {
        let legacy = input != native;
        fs::write(&path, input).unwrap();
        let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
        let provider = settings.llm_providers.get_mut("office").unwrap();
        provider.api_key = Some("synthetic-new".into());
        provider.base_url = Some("https://new.invalid".into());
        match edit.save(&settings) {
            Ok(()) if !legacy => {
                let (after, _) = UserConfigEdit::open(&path).unwrap();
                let slot = &after.llm_providers["office"];
                assert_eq!(slot.api_key.as_deref(), Some("synthetic-new"));
                assert_eq!(slot.base_url.as_deref(), Some("https://new.invalid"));
            }
            Err(ConfigError::ValidationError(reason)) if legacy => {
                assert!(!reason.contains("synthetic-"));
                assert_eq!(fs::read_to_string(&path).unwrap(), input);
            }
            result => panic!("{input}: {result:?}"),
        }
    }
}

#[test]
fn editing_one_platform_keeps_other_root_blocks_in_place() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let raw = "telegram: {enabled: false, future: 5}\nplatforms: {api_server: {enabled: false}}\n";
    fs::write(&path, raw).unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    settings.platforms.get_mut("api_server").unwrap().enabled = true;
    edit.save(&settings).unwrap();
    let saved: Value = serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let mut expected: Value = serde_yaml::from_str(raw).unwrap();
    expected["platforms"]["api_server"]["enabled"] = Value::Bool(true);
    assert_eq!(saved, expected);
}

#[test]
fn enabling_slack_or_ntfy_is_not_mistaken_for_an_override() {
    let home = tempdir().unwrap();
    let existing = home.path().join("config.yaml");
    let raw = "platforms: {ntfy: {topic: x}, slack: {enabled: false, extra: {future: 1}}}\n";
    fs::write(&existing, raw).unwrap();
    for path in [home.path().join("fresh/config.yaml"), existing] {
        let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
        for name in ["slack", "ntfy"] {
            settings.platforms.entry(name.into()).or_default().enabled = true;
        }
        edit.save(&settings).unwrap();
        let (after, _) = UserConfigEdit::open(&path).unwrap();
        assert!(after.platforms["slack"].enabled && after.platforms["ntfy"].enabled);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("_enabled_explicit"), "{saved}");
    }
}

#[test]
fn switching_endpoints_never_carries_over_an_existing_credential() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    for field in [
        "api_key: synthetic-old",
        "api_key_env: SYNTHETIC_OFFICE_KEY",
        "credential_pool: [a, b]",
    ] {
        let raw =
            format!("llm_providers:\n  office: {{base_url: 'https://old.invalid', {field}}}\n");
        fs::write(&path, &raw).unwrap();
        let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
        let slot = settings.llm_providers.get_mut("office").unwrap();
        slot.base_url = Some("https://new.invalid".into());
        if !slot.credential_pool.is_empty() {
            slot.credential_pool = vec!["new".into(), "a".into()];
        }
        let error = edit.save(&settings).unwrap_err();
        assert!(matches!(error, ConfigError::ValidationError(_)));
        assert!(!error.to_string().contains("synthetic-old"));
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        let (_, edit) = UserConfigEdit::open(&path).unwrap();
        let slot = settings.llm_providers.get_mut("office").unwrap();
        slot.credential_pool.clear();
        slot.api_key_env = None;
        slot.api_key = Some("synthetic-replacement".into());
        edit.save(&settings).unwrap();
        let (settings, _) = UserConfigEdit::open(&path).unwrap();
        let slot = &settings.llm_providers["office"];
        assert_eq!(slot.base_url.as_deref(), Some("https://new.invalid"));
        assert_eq!(slot.api_key.as_deref(), Some("synthetic-replacement"));
    }
}

#[test]
fn moving_a_key_between_providers_cannot_change_its_destination() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    for field in [
        "api_key: synthetic-old",
        "api_key_env: SYNTHETIC_OFFICE_KEY",
        "credential_pool: [a, b]",
    ] {
        let raw =
            format!("llm_providers:\n  office: {{base_url: 'https://old.invalid', {field}}}\n");
        fs::write(&path, &raw).unwrap();
        let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
        let mut slot = settings.llm_providers.remove("office").unwrap();
        slot.base_url = Some("https://new.invalid".into());
        settings.llm_providers.insert("office2".into(), slot);
        assert!(matches!(
            edit.save(&settings),
            Err(ConfigError::ValidationError(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);

        let (_, edit) = UserConfigEdit::open(&path).unwrap();
        settings.llm_providers.get_mut("office2").unwrap().base_url =
            Some("https://old.invalid".into());
        edit.save(&settings).unwrap();
        let (saved, _) = UserConfigEdit::open(&path).unwrap();
        assert_eq!(saved.llm_providers, settings.llm_providers);
    }
}

#[test]
fn changing_the_spelling_of_a_binding_does_not_replace_the_key() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let raw = "llm_providers: {office: {api_key_env: SYNTHETIC_OFFICE_KEY}}\n";
    for value in ["${SYNTHETIC_OFFICE_KEY}", "synthetic_office_key"] {
        fs::write(&path, raw).unwrap();
        let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
        let slot = settings.llm_providers.get_mut("office").unwrap();
        slot.base_url = Some("https://new.invalid".into());
        if value.starts_with('$') {
            slot.api_key_env = None;
            slot.api_key = Some(value.into());
        } else {
            slot.api_key_env = Some(value.into());
        }
        let result = edit.save(&settings);
        if cfg!(windows) || value.starts_with('$') {
            assert!(matches!(result, Err(ConfigError::ValidationError(_))));
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn removing_a_provider_cannot_leave_a_legacy_copy_active() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    for raw in [
        "providers: {office: {url: 'https://old.invalid', api_key: synthetic-old}}\n",
        "model: {default: first, provider: office, api_key: synthetic-old}\n",
    ] {
        fs::write(&path, raw).unwrap();
        let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
        assert!(settings.llm_providers.remove("office").is_some());
        assert!(matches!(
            edit.save(&settings),
            Err(ConfigError::ValidationError(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    }
    fs::write(&path, "llm_providers: {office: {api_key: synthetic-old}}\n").unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    assert!(settings.llm_providers.remove("office").is_some());
    edit.save(&settings).unwrap();
    let (after, _) = UserConfigEdit::open(&path).unwrap();
    assert!(!after.llm_providers.contains_key("office"));
    assert!(!fs::read_to_string(path).unwrap().contains("synthetic-old"));
}

#[test]
fn adding_a_provider_key_keeps_unrecognised_provider_fields() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let input = "llm_providers: {office: {future: 1}, other: {flag: 2}}\n";
    fs::write(&path, input).unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    settings
        .llm_providers
        .entry("office".into())
        .or_default()
        .api_key = Some("synthetic".into());
    edit.save(&settings).unwrap();
    let saved: Value = serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(saved["llm_providers"]["office"]["future"].as_u64(), Some(1));
    assert_eq!(saved["llm_providers"]["other"]["flag"].as_u64(), Some(2));
    assert_eq!(saved["llm_providers"]["office"]["api_key"], "synthetic");
}

#[test]
fn redefining_a_server_drops_its_old_headers_and_keeps_untouched_servers() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let input = "mcp_servers:\n  - {name: z, command: echo, future: [1, 2]}\n  - {name: a, url: https://old.invalid, headers: {X-Test: synthetic}}\n";
    fs::write(&path, input).unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    settings.mcp_servers[1] = crate::McpServerEntry {
        name: "a".into(),
        url: Some("https://new.invalid".into()),
        ..Default::default()
    };
    settings.mcp_servers.swap(0, 1);
    edit.save(&settings).unwrap();
    let old: Value = serde_yaml::from_str(input).unwrap();
    let saved: Value = serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(saved["mcp_servers"][1], old["mcp_servers"][0]);
    assert_eq!(saved["mcp_servers"][0]["url"], "https://new.invalid");
    assert!(saved["mcp_servers"][0].get("headers").is_none());
}

#[test]
fn typed_profile_activation_assigns_the_same_model_in_flat_and_mapping_profiles() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    for input in [
        "model: old:first\n",
        "model: {provider: old, default: first, future: 1}\n",
        "model: {provider: old, default: {provider: nested, model: first}}\n",
    ] {
        fs::write(&path, input).unwrap();
        let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
        settings.model = Some("second".into());
        edit.save(&settings).unwrap();
        let (after, _) = UserConfigEdit::open(&path).unwrap();
        assert_eq!(after.model.as_deref(), Some("second"));
    }
}

#[test]
fn the_same_bytes_at_a_replaced_path_do_not_revalidate_an_old_edit() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let raw = "max_turns: 30\n";
    fs::write(&path, raw).unwrap();
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    settings.max_turns = 80;
    fs::rename(&path, home.path().join("renamed.yaml")).unwrap();
    fs::write(&path, raw).unwrap();
    assert!(matches!(
        edit.save(&settings),
        Err(ConfigError::MergeConflict(_))
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
}

#[test]
fn a_typed_edit_never_swaps_a_mapping_and_a_scalar() {
    let yaml = |text: &str| serde_yaml::from_str::<Value>(text).unwrap();
    // The profile holds a mapping where the settings held a scalar.
    let mut raw = yaml("{future: kept}");
    assert!(edit::apply_changes(&mut raw, &yaml("old"), &yaml("new")).is_err());
    assert_eq!(raw, yaml("{future: kept}"));
    // The profile holds a scalar where the settings hold a mapping.
    let mut raw = yaml("{section: plain}");
    let (old, new) = (yaml("{section: {a: 1}}"), yaml("{section: {a: 2}}"));
    assert!(edit::apply_changes(&mut raw, &old, &new).is_err());
    assert_eq!(raw, yaml("{section: plain}"));
}

#[test]
fn a_second_provider_reusing_a_key_needs_the_first_endpoint() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let raw = "llm_providers:\n  office: {base_url: 'https://office.invalid', api_key_env: SYNTHETIC_OFFICE_KEY}\n";
    fs::write(&path, raw).unwrap();

    // Without an endpoint of its own, the new name would pick the destination.
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    let mut second = settings.llm_providers["office"].clone();
    second.base_url = None;
    settings.llm_providers.insert("second".into(), second);
    let error = edit.save(&settings).unwrap_err();
    assert!(matches!(error, ConfigError::ValidationError(_)));
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);

    // At the first provider's endpoint the key goes where it already goes.
    let (mut settings, edit) = UserConfigEdit::open(&path).unwrap();
    let same = settings.llm_providers["office"].clone();
    settings.llm_providers.insert("second".into(), same);
    edit.save(&settings).unwrap();
    let (after, _) = UserConfigEdit::open(&path).unwrap();
    for name in ["office", "second"] {
        let provider = &after.llm_providers[name];
        assert_eq!(provider.base_url.as_deref(), Some("https://office.invalid"));
        assert_eq!(
            provider.api_key_env.as_deref(),
            Some("SYNTHETIC_OFFICE_KEY")
        );
    }
}
