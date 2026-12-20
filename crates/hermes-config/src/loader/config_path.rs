//! Resolve literal model and room names before traversing nested config keys.
use serde_yaml::{Mapping, Value};

use super::{yaml_to_config_error, ConfigError};

fn split_config_key(key: &str) -> Result<Vec<String>, ConfigError> {
    let mut parts = Vec::new();
    let mut segments = key.split('.');
    let mut part = segments.next().unwrap_or_default().to_string();
    for segment in segments {
        // Immediately before a dot, each pair represents a literal backslash.
        // An unmatched backslash escapes the dot. Keep all other slashes.
        let slashes = part.len() - part.trim_end_matches('\\').len();
        part.truncate(part.len() - slashes.div_ceil(2));
        if slashes.is_multiple_of(2) {
            parts.push(part);
            part = segment.to_string();
        } else {
            part.push('.');
            part.push_str(segment);
        }
    }
    parts.push(part);
    if parts.iter().any(|part| part.trim().is_empty()) {
        return Err(ConfigError::ValidationError(
            "config key segments must not be empty".to_string(),
        ));
    }
    if parts[0] == "llm" {
        parts[0] = "llm_providers".to_string();
    }
    Ok(parts)
}

// An existing model or room name can consume more than one dotted segment.
// An escaped dot already belongs to its segment and cannot be split again.
fn literal_path_len(mut name: &str, parts: &[String]) -> Option<usize> {
    for (index, part) in parts.iter().enumerate() {
        let rest = name.strip_prefix(part.as_str())?;
        if rest.is_empty() {
            return Some(index + 1);
        }
        name = rest.strip_prefix('.')?;
    }
    None
}

fn yaml_mapping_key(map: &Mapping, parts: &[String]) -> Result<(Value, usize), ConfigError> {
    let prefix = format!("{}.", parts[0]);
    let mut shadowed = false;
    let mut best = None;
    for key in map.keys() {
        // The document passed the string-key round trip check. Retain the
        // original YAML type when a key such as 16 was written without quotes.
        let rendered;
        let name = if let Some(text) = key.as_str() {
            text
        } else {
            rendered = serde_yaml::to_string(key).map_err(yaml_to_config_error)?;
            rendered.trim_end()
        };
        if let Some(count) = literal_path_len(name, parts) {
            if best.is_none_or(|(_, n)| count > n) {
                best = Some((key, count));
            }
        }
        shadowed |= name.starts_with(&prefix);
    }
    if let Some((key, count)) = best {
        return Ok((key.clone(), count));
    }
    if shadowed && parts.len() > 1 {
        return Err(ConfigError::ValidationError(format!(
            "cannot create nested key {:?} beside a dotted key; escape literal dots with \\.",
            parts[0]
        )));
    }
    Ok((Value::String(parts[0].clone()), 1))
}

fn existing_item<'a>(
    list: &'a mut [Value],
    head: &str,
    nested: bool,
) -> Result<&'a mut Value, ConfigError> {
    let item = head
        .parse::<usize>()
        .ok()
        .and_then(|index| list.get_mut(index))
        .ok_or_else(|| {
            ConfigError::ValidationError(format!("expected an existing list index, got {head:?}"))
        })?;
    if nested && !item.is_mapping() && !item.is_sequence() {
        return Err(ConfigError::ValidationError(format!(
            "cannot navigate into a scalar at list index {head}"
        )));
    }
    Ok(item)
}

/// Returns whether the value changed, so a no-op leaves comments intact.
pub(super) fn set_yaml_path(
    mut current: &mut Value,
    key: &str,
    new_value: Value,
) -> Result<bool, ConfigError> {
    let path = split_config_key(key)?;
    let mut parts = path.as_slice();
    // Match yaml_serde's nesting limit. Count actual containers, since a
    // single model name can contain several dots.
    let mut depth = 0;
    while let Some((head, tail)) = parts.split_first() {
        depth += 1;
        if depth > 128 {
            return Err(ConfigError::ValidationError(
                "config path exceeds the YAML nesting limit".to_string(),
            ));
        }
        if let Value::Sequence(list) = current {
            current = existing_item(list, head, !tail.is_empty())?;
            parts = tail;
            continue;
        }
        if !current.is_mapping() {
            // Preserve the CLI's ability to start a new list at index zero.
            // Never allocate a list to match an arbitrary user-supplied index.
            if head.bytes().all(|c| c.is_ascii_digit()) {
                if head != "0" {
                    return Err(ConfigError::ValidationError(
                        "a new list must start at index 0".to_string(),
                    ));
                }
                *current = Value::Sequence(vec![Value::Null]);
                current = &mut current[0];
                parts = tail;
                continue;
            }
            *current = Value::Mapping(Mapping::new());
        }
        let map = current.as_mapping_mut().expect("mapping");
        let (key, consumed) = yaml_mapping_key(map, parts)?;
        current = map.entry(key).or_insert(Value::Null);
        parts = &parts[consumed..];
    }
    if *current == new_value {
        return Ok(false);
    }
    *current = new_value;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::{set_user_config_value, ConfigError};

    #[test]
    fn a_literal_key_longer_than_the_requested_path_is_not_a_match() {
        let parts = ["a".to_owned(), "b".to_owned()];
        assert_eq!(super::literal_path_len("a.b.c", &parts), None);
        assert_eq!(super::literal_path_len("a.b", &parts), Some(2));
    }

    #[test]
    fn config_set_prefers_the_longest_literal_key_and_can_create_escaped_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "future: {m: old, m.2: {label: keep}, m.2.beta: {label: old}, missing: other}\n",
        )
        .unwrap();

        set_user_config_value(dir.path(), "future.m.2.beta.label", "new").unwrap();
        let first: serde_json::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(first["future"]["m.2.beta"]["label"], "new");
        set_user_config_value(dir.path(), r"future.m\.2.label", "changed").unwrap();
        set_user_config_value(dir.path(), r"future.a\.b\path.label", "created").unwrap();
        set_user_config_value(dir.path(), "future.m.2.beta", "flat").unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        let value: serde_json::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            value["future"],
            serde_json::json!({
                "m":"old", "m.2":{"label":"changed"}, "m.2.beta":"flat",
                "missing":"other", r"a.b\path":{"label":"created"}
            })
        );
    }

    #[test]
    fn a_literal_dotted_key_does_not_override_a_bridged_setting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "terminal: {timeout: 10}\nterminal.timeout: 20\n").unwrap();
        let saved = set_user_config_value(dir.path(), "terminal.timeout", "30").unwrap();
        assert!(saved.wrote_config());
        assert!(!saved.wrote_env());
        assert!(!dir.path().join(".env").exists());
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(value["terminal.timeout"], 30);
        assert_eq!(value["terminal"]["timeout"], 10);
    }

    #[test]
    fn config_paths_can_end_a_segment_with_a_backslash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            r"future: {'root\': {label: old}, 'root.label': keep}",
        )
        .unwrap();
        set_user_config_value(dir.path(), r"future.root\\.label", "new").unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        let value: serde_json::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(value["future"]["root\\"]["label"], "new");
        assert_eq!(value["future"]["root.label"], "keep");
    }

    #[test]
    fn config_set_preserves_mapping_keys_that_look_like_indices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "future: {16: old, '2': old, false: old, null: old, 1.5: old, spare: keep}\n",
        )
        .unwrap();
        for key in ["16", "2", "false", "null", "1.5", "7"] {
            set_user_config_value(dir.path(), &format!("future.{key}"), "changed").unwrap();
        }
        let actual: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let expected: serde_yaml::Value = serde_yaml::from_str(
            "future: {16: changed, '2': changed, false: changed, null: changed, 1.5: changed, spare: keep, '7': changed}\n",
        )
        .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn config_set_refuses_shadowing_and_invalid_list_paths_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let original = "future: {m.2: keep, xs: [one], empty: []}\n";
        std::fs::write(&path, original).unwrap();
        for key in [
            "future.m.3.label",
            "future.xs.a",
            "future.xs.1.label",
            "future.xs.18446744073709551616",
            "future.empty.0",
            "future.missing.2",
            "future.xs.0.name",
            ".future",
            "future.",
            "future..label",
            "future. .label",
        ] {
            let error = set_user_config_value(dir.path(), key, "x").unwrap_err();
            assert!(matches!(error, ConfigError::ValidationError(_)), "{key}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original, "{key}");
        }
        set_user_config_value(dir.path(), "future.xs.0", "new").unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        let value: serde_json::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(value["future"]["xs"], serde_json::json!(["new"]));
    }

    #[test]
    fn config_set_preserves_comments_on_noop_and_refuses_unreadable_depth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let original = "# keep this note\nfuture: [one] # and this\n";
        std::fs::write(&path, original).unwrap();
        set_user_config_value(dir.path(), "future.0", "one").unwrap();
        let deep = "nested.".repeat(128) + "value";
        assert!(set_user_config_value(dir.path(), &deep, "new").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        set_user_config_value(dir.path(), "rows.0.title", "new").unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        let value: serde_json::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(value["rows"][0]["title"], "new");
    }
}
