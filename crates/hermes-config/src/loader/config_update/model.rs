use super::super::expand_env_refs_in_str;
use super::ConfigError;
use crate::python_yaml_compat::{canonical_custom_provider_name, model_default};
use serde_yaml::{Mapping, Value};

/// Keep provider-owned settings in the raw layer. The runtime resolves the
/// target's own llm_providers or custom_providers entry when it next loads.
pub(super) fn select(
    root: &mut Value,
    selection: &str,
    managed_provider: Option<&str>,
) -> Result<bool, ConfigError> {
    let selection = selection.trim();
    let (route, name) = selection.split_once(':').unwrap_or(("", selection));
    let name = name.trim();
    if name.is_empty() || selection.chars().any(char::is_control) {
        return Err(ConfigError::ValidationError(
            "invalid model selection".into(),
        ));
    }
    let provider = Some(route.trim()).filter(|p| !p.is_empty());
    if let (Some(p), Some(required)) = (provider, managed_provider) {
        if p != required {
            return Err(ConfigError::ValidationError(
                "the model provider is managed".into(),
            ));
        }
    }
    let provider = provider.or(managed_provider);
    let current = &mut root["model"];
    match current {
        Value::Mapping(block) => select_in_block(block, provider, name),
        Value::String(_) | Value::Null => {
            let next = provider.map_or_else(|| name.to_owned(), |p| format!("{p}:{name}"));
            if current
                .as_str()
                .is_some_and(|s| expand_env_refs_in_str(s).trim() == next)
            {
                return Ok(false);
            }
            *current = Value::String(next);
            Ok(true)
        }
        _ => Err(invalid_block()),
    }
}

fn invalid_block() -> ConfigError {
    ConfigError::ValidationError("cannot safely update this model block".into())
}

fn provider_of(block: &Mapping) -> Option<String> {
    let raw = block.get("provider")?.as_str()?;
    let expanded = expand_env_refs_in_str(raw);
    Some(canonical_custom_provider_name(&expanded)).filter(|p| !p.is_empty())
}

// A provider-only default can be completed in place when none of the other
// model aliases supplies a name. Never overwrite an unknown container.
fn model_slot(block: &Mapping) -> Result<(&'static str, Option<&'static str>), ConfigError> {
    if let Some(current) = model_default(block) {
        // Runtime expansion happens before alias selection. Editing an empty
        // template here could activate a different provider with the old key.
        if expand_env_refs_in_str(current.name).trim().is_empty() {
            return Err(invalid_block());
        }
        return Ok((current.field, current.nested_field));
    }
    let field = "default";
    match block.get(field) {
        Some(Value::Mapping(inner)) => {
            let name = if inner.contains_key("default") {
                "default"
            } else {
                "model"
            };
            if matches!(inner.get(name), None | Some(Value::Null | Value::String(_))) {
                Ok((field, Some(name)))
            } else {
                Err(invalid_block())
            }
        }
        None | Some(Value::Null | Value::String(_)) => Ok((field, None)),
        _ => Err(invalid_block()),
    }
}

// A named profile assigns its exact model. A bare name does not request
// the previous profile's provider. Never silently detach inline credentials.
pub(super) fn clear_explicit_provider(root: &mut Value) -> Result<(), ConfigError> {
    let Some(block) = root.get_mut("model").and_then(Value::as_mapping_mut) else {
        return Ok(());
    };
    let (field, inner) = model_slot(block)?;
    let clear = |map: &mut Mapping| {
        if ROUTE_SETTINGS.iter().any(|key| map.contains_key(*key)) {
            return Err(ConfigError::ValidationError(
                "specify a provider for a profile with inline connection settings".into(),
            ));
        }
        map.remove("provider");
        map.remove("context_length");
        Ok(())
    };
    clear(block)?;
    if inner.is_some() {
        let item = block
            .get_mut(field)
            .and_then(Value::as_mapping_mut)
            .ok_or_else(invalid_block)?;
        clear(item)?;
    }
    Ok(())
}

fn select_in_block(
    block: &mut Mapping,
    provider: Option<&str>,
    name: &str,
) -> Result<bool, ConfigError> {
    let (field, inner) = model_slot(block)?;
    let nested = block
        .get(field)
        .and_then(Value::as_mapping)
        .and_then(provider_of);
    let outer = provider_of(block);
    let previous = nested.as_deref().or(outer.as_deref());
    let change = provider.filter(|_| provider != previous);
    if change.is_some() && previous.is_some_and(|p| p.contains("${")) {
        return Err(invalid_block());
    }
    if change.is_none()
        && model_default(block).is_some_and(|s| expand_env_refs_in_str(s.name).trim() == name)
    {
        return Ok(false);
    }

    // When a nested provider overrides a different outer one, the outer
    // credentials still belong to that separate provider.
    let separate_outer = nested.is_some() && outer.is_some() && outer != nested;
    block.remove("context_length");
    if let Some(next) = change.filter(|_| !separate_outer) {
        remove_route_settings(block);
        if nested.is_none() || outer.is_some() {
            block.insert("provider".into(), next.into());
        }
    }
    if let Some(key) = inner {
        let entry = block
            .get_mut(field)
            .and_then(Value::as_mapping_mut)
            .ok_or_else(invalid_block)?;
        entry.remove("context_length");
        if let Some(next) = change {
            remove_route_settings(entry);
            if nested.is_some() {
                entry.insert("provider".into(), next.into());
            }
        }
        entry.insert(key.into(), name.into());
    } else {
        block.insert(field.into(), name.into());
    }
    Ok(true)
}

const ROUTE_SETTINGS: [&str; 5] = ["base_url", "api_mode", "api_key", "key_env", "api_key_env"];

fn remove_route_settings(block: &mut Mapping) {
    for key in ROUTE_SETTINGS {
        block.remove(key);
    }
}
