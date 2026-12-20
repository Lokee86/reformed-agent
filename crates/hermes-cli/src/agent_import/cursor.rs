/// Parses a Cursor `.mdc`/`.md` rule file: strips YAML frontmatter so metadata
/// never leaks into memory entries, and prefixes entries from scoped rules
/// (`alwaysApply: false` or non-empty `globs`) with an explicit scope tag.
pub(super) fn parse_cursor_rule(stem: &str, text: &str) -> Vec<String> {
    let (scope_prefix, body) = if let Some(rest) = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))
    {
        if let Some((fm_raw, after)) = rest
            .split_once("\r\n---\r\n")
            .or_else(|| rest.split_once("\n---\n"))
            .or_else(|| rest.split_once("\r\n---"))
            .or_else(|| rest.split_once("\n---"))
        {
            let map = serde_yaml::from_str::<serde_yaml::Mapping>(fm_raw).ok();
            let always_apply = map
                .as_ref()
                .and_then(|m| m.get(serde_yaml::Value::String("alwaysApply".into())))
                .and_then(|v| v.as_bool());
            let globs = map
                .as_ref()
                .and_then(|m| m.get(serde_yaml::Value::String("globs".into())))
                .and_then(|v| match v {
                    serde_yaml::Value::String(s) if !s.trim().is_empty() => {
                        Some(s.trim().to_owned())
                    }
                    serde_yaml::Value::Sequence(seq) => {
                        let joined: Vec<&str> = seq
                            .iter()
                            .filter_map(|x| x.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        (!joined.is_empty()).then(|| joined.join(", "))
                    }
                    _ => None,
                });
            let prefix = match (globs, always_apply) {
                (Some(g), _) => Some(format!("[cursor-rule scope: globs={g}] ")),
                (None, Some(false)) => {
                    Some(format!("[cursor-rule scope: {stem}, alwaysApply=false] "))
                }
                _ => None,
            };
            (prefix, after)
        } else {
            (None, text)
        }
    } else {
        (None, text)
    };
    let entries = super::markdown_entries(body);
    match scope_prefix {
        Some(prefix) => entries
            .into_iter()
            .map(|e| format!("{prefix}{e}"))
            .collect(),
        None => entries,
    }
}
