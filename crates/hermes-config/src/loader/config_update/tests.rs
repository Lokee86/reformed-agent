use super::*;
use crate::managed_gateway::test_lock::ENV_LOCK;
use tempfile::tempdir;

fn yaml(text: &str) -> Value {
    serde_yaml::from_str(text).unwrap()
}

#[test]
fn switch_does_not_transfer_endpoint_configuration_or_touch_future_settings() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let input = r#"
model:
  default: first
  provider: source
  base_url: https://source.invalid/v1
  api_mode: chat_completions
  api_key: source-sentinel
  key_env: SOURCE_ENV
  api_key_env: SECOND_ENV
  context_length: 1024
  persist_switch_by_default: true
  future_flag: kept
model.default: literal
llm_providers:
  target:
    base_url: https://target.invalid/v1
    api_key: ${TARGET_KEY}
future: {values: [false, 1, "01"]}
"#;
    fs::write(&path, input).unwrap();
    persist_model_selection(&path, "target:false").unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let actual = yaml(&text);
    let before = yaml(input);
    for key in ["model.default", "llm_providers", "future"] {
        assert_eq!(actual[key], before[key]);
    }
    assert_eq!(actual["model"], yaml(
        "default: 'false'\nprovider: target\npersist_switch_by_default: true\nfuture_flag: kept"
    ));
    assert!(!text.contains("source-sentinel"));
    let config = crate::load_user_config_file(&path).unwrap();
    assert_eq!(config.model.as_deref(), Some("target:false"));
    assert_eq!(
        config.llm_providers["target"].base_url.as_deref(),
        Some("https://target.invalid/v1")
    );
}

#[test]
fn reselect_keeps_comments_and_same_route_model_change_only_drops_context() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let initial = "# keep my comment\nmodel: {name: old, provider: 'custom:local', api_key_env: LOCAL_ENV, base_url: 'https://local.invalid', context_length: 8192}\n";
    fs::write(&path, initial).unwrap();
    persist_model_selection(&path, "local:old").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);
    persist_model_selection(&path, ":new").unwrap();
    let saved = yaml(&fs::read_to_string(path).unwrap());
    let mut expected = yaml(initial);
    expected["model"]["name"] = "new".into();
    expected["model"]
        .as_mapping_mut()
        .unwrap()
        .remove("context_length");
    assert_eq!(saved, expected);
}

#[test]
fn nested_selection_uses_runtime_precedence_and_keeps_an_independent_outer_route() {
    let mut root = yaml(
        r#"
model:
  provider: outer
  api_key_env: OUTER_ENV
  default: {model: one, provider: old, key_env: OLD_ENV, extra: 5}
  name: ignored
"#,
    );
    assert!(model::select(&mut root, "new:two", None).unwrap());
    assert_eq!(
        root["model"]["default"],
        yaml("{model: two, provider: new, extra: 5}")
    );
    assert_eq!(root["model"]["provider"], "outer");
    assert_eq!(root["model"]["api_key_env"], "OUTER_ENV");
    crate::python_yaml_compat::normalize_config_yaml_root(root.as_mapping_mut().unwrap());
    assert_eq!(root["model"], "new:two");
    assert_eq!(root["llm_providers"]["outer"]["api_key_env"], "OUTER_ENV");
    assert!(root["llm_providers"].get("new").is_none());
}

#[test]
fn mapping_edits_keep_the_active_spelling_and_unrelated_siblings() {
    for (initial, expected) in [
        ("{model: one, provider: a}", "{model: two, provider: b}"),
        (
            "{provider: a, context_length: 8}",
            "{default: two, provider: b}",
        ),
        (
            "{name: {default: one, extra: true}, provider: a}",
            "{name: {default: two, extra: true}, provider: b}",
        ),
        (
            "{default: {provider: a, model: one}}",
            "{default: {provider: b, model: two}}",
        ),
        (
            "{provider: a, default: {provider: a, extra: true}}",
            "{provider: b, default: {provider: b, model: two, extra: true}}",
        ),
        (
            "{default: {}, name: one}",
            "{default: {}, name: two, provider: b}",
        ),
    ] {
        let mut doc = yaml(&format!("model: {initial}"));
        assert!(model::select(&mut doc, "b:two", None).unwrap());
        assert_eq!(doc["model"], yaml(expected));
    }
}

#[test]
fn invalid_edits_and_lost_races_leave_the_other_document_untouched() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    for (text, selection) in [
        ("model: [broken", "new:second"),
        ("model: [first]", "new:second"),
        ("model: {default: [broken]}", "new:second"),
        ("model: first", "new: "),
        ("model: first", "new:bad\nname"),
        ("max_turns: -3", "new:second"),
    ] {
        fs::write(&path, text).unwrap();
        assert!(persist_model_selection(&path, selection).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
    let newer = "model: external";
    let (pending, _) = Update::open(&path).unwrap();
    fs::write(&path, newer).unwrap();
    assert!(pending.replace(Some("model: stale")).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), newer);

    let (pending, _) = Update::open(&path).unwrap();
    fs::rename(&path, home.path().join("previous")).unwrap();
    fs::write(&path, newer).unwrap();
    assert!(pending.replace(Some("model: stale")).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), newer);
}

#[test]
fn lock_timeout_aborted_edit_and_new_file_race_are_non_destructive() {
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let (pending, _) = Update::open(&path).unwrap();
    let err = lock_profile(&pending.target, Duration::ZERO).unwrap_err();
    assert!(matches!(err, ConfigError::MergeConflict(_)));
    drop(pending);
    assert!(!path.exists());
    let (pending, _) = Update::open(&path).unwrap();
    fs::write(&path, "model: first").unwrap();
    assert!(pending.replace(Some("model: second")).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "model: first");
    assert!(lock_path(&path).is_file());
}

#[test]
fn the_profile_lock_is_held_on_a_writable_handle() {
    let home = tempdir().unwrap();
    let target = home.path().canonicalize().unwrap().join("config.yaml");
    let lock = lock_profile(&target, Duration::ZERO).unwrap();
    // NFS refuses an exclusive lock on a descriptor this call would refuse.
    lock.set_len(0).unwrap();
    assert!(!target.exists());
}

#[test]
fn concurrent_model_and_key_edits_keep_complete_pairs_and_siblings() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    fs::write(&path, "model: {provider: a, default: first}\n").unwrap();
    let barrier = std::sync::Barrier::new(3);
    std::thread::scope(|scope| {
        for target in ["b:second", "c:third"] {
            let (barrier, path) = (&barrier, &path);
            scope.spawn(move || {
                barrier.wait();
                persist_model_selection(path, target).unwrap();
            });
        }
        barrier.wait();
        crate::set_user_config_value(home.path(), "future.answer", "42").unwrap();
    });
    let doc = yaml(&fs::read_to_string(&path).unwrap());
    assert_eq!(doc["future"]["answer"], 42);
    assert!(matches!(
        (
            doc["model"]["provider"].as_str(),
            doc["model"]["default"].as_str()
        ),
        (Some("b"), Some("second")) | (Some("c"), Some("third"))
    ));
}

#[cfg(unix)]
#[test]
fn symlink_aliases_share_the_lock_and_retargeting_cannot_redirect_a_pending_edit() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let home = tempdir().unwrap();
    let target = home.path().join("chosen.yaml");
    let alias = home.path().join("config.yaml");
    let other = home.path().join("other.yaml");
    fs::write(&target, "model: chosen").unwrap();
    fs::write(&other, "model: other").unwrap();
    symlink("chosen.yaml", &alias).unwrap();
    let (pending, _) = Update::open(&alias).unwrap();
    assert!(lock_profile(&target, Duration::ZERO).is_err());
    assert_eq!(
        fs::metadata(lock_path(&target))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    fs::remove_file(&alias).unwrap();
    symlink(&other, &alias).unwrap();
    assert!(pending.replace(Some("model: stale")).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "model: chosen");
    assert_eq!(fs::read_to_string(&other).unwrap(), "model: other");
    crate::set_user_config_value(home.path(), "model", "updated").unwrap();
    assert!(alias.is_symlink());
    assert_eq!(
        yaml(&fs::read_to_string(&other).unwrap())["model"],
        "updated"
    );
}

#[cfg(unix)]
#[test]
fn refuses_linked_locks_and_a_looping_config_symlink() {
    use std::os::unix::fs::symlink;
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let lock = lock_path(&path);
    let other = home.path().join("innocent");
    fs::write(&other, "unchanged").unwrap();
    symlink(&other, &lock).unwrap();
    assert!(Update::open(&path).is_err());
    fs::remove_file(&lock).unwrap();
    fs::hard_link(&other, &lock).unwrap();
    assert!(Update::open(&path).is_err());
    fs::remove_file(&lock).unwrap();
    symlink(&path, &path).unwrap();
    assert!(Update::open(&path).is_err());
    assert!(path.is_symlink());
    assert_eq!(fs::read_to_string(other).unwrap(), "unchanged");
}

#[test]
fn selection_keeps_a_managed_provider_nested_defaults_and_inline_routes() {
    // A managed provider accepts its own name, and a repeat changes nothing.
    let mut root = yaml("model: other:old\n");
    assert!(model::select(&mut root, "managed:new", Some("managed")).unwrap());
    assert_eq!(root["model"], "managed:new");
    assert!(!model::select(&mut root, "managed:new", None).unwrap());

    // An empty nested default is completed in place. An unknown shape is not.
    let mut root = yaml("model: {default: {default: null}}\n");
    assert!(model::select(&mut root, "new", None).unwrap());
    assert_eq!(root["model"]["default"]["default"], "new");
    let mut root = yaml("model: {default: {model: [1]}}\n");
    assert!(model::select(&mut root, "new", None).is_err());

    // A bare name cannot drop the provider of an inline endpoint.
    let inline = "model: {default: old, provider: p, base_url: https://p.invalid/v1}\n";
    let mut root = yaml(inline);
    assert!(model::clear_explicit_provider(&mut root).is_err());
    assert_eq!(root, yaml(inline));
}

#[test]
fn a_changed_managed_policy_or_a_failed_lock_stops_the_save() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    fs::write(&path, "model: first\n").unwrap();

    // The caller read a managed policy that is no longer the current one.
    let stale = serde_json::json!({});
    let (update, root) = Update::open(&path).unwrap();
    let result = save_selection(update, root, "second", Some(&stale), false);
    assert!(matches!(result, Err(ConfigError::MergeConflict(_))));
    assert_eq!(fs::read_to_string(&path).unwrap(), "model: first\n");

    // No lock file can be created in a missing folder.
    let missing = home.path().join("missing/config.yaml");
    assert!(lock_profile(&missing, Duration::ZERO).is_err());
    assert!(!home.path().join("missing").exists());

    let io = || std::io::Error::other("synthetic");
    assert!(matches!(
        lock_failed(TryLockError::WouldBlock),
        ConfigError::MergeConflict(_)
    ));
    assert!(matches!(
        lock_failed(TryLockError::Error(io())),
        ConfigError::ParseError(_)
    ));
    assert!(matches!(publish_failed(io()), ConfigError::ParseError(_)));
}

#[test]
fn a_new_provider_does_not_inherit_the_previous_inline_endpoint_on_reload() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempdir().unwrap();
    let path = home.path().join("config.yaml");
    let inline = "model: {default: first, provider: source, base_url: 'https://source.invalid/v1', api_key: source-sentinel}\n";
    fs::write(&path, inline).unwrap();

    let saved = persist_model_selection(&path, "elsewhere:second").unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains("source"), "{text}");
    // The selection stands. Its provider must bring its own endpoint and key.
    for config in [saved, crate::load_user_config_file(&path).unwrap()] {
        assert_eq!(config.model.as_deref(), Some("elsewhere:second"));
        let routes = serde_yaml::to_string(&config.llm_providers).unwrap();
        assert!(!routes.contains("source"), "{routes}");
    }
}
