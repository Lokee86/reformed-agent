//! Session metadata from an ACP client. The client is untrusted, so each
//! value is refused unless it is safe to store and to echo back in session
//! listings.

use std::collections::HashMap;

use serde_json::{Map, Value};
use url::Url;

use super::param_str_any;
use crate::session::SessionMetaUpdate;

const MAX_HOME_LEN: usize = 4096;
const MAX_BASE_URL_LEN: usize = 2048;
const MAX_FIELD_LEN: usize = 512;

/// Checks one trimmed, non-empty value; the first argument names the field.
type Check = fn(&str, &str) -> Result<(), String>;

fn check_len_and_controls(field: &str, raw: &str, max_len: usize) -> Result<(), String> {
    if raw.len() > max_len {
        return Err(format!("invalid {field}: exceeds maximum length"));
    }
    if raw.chars().any(char::is_control) {
        return Err(format!("invalid {field}: contains control characters"));
    }
    Ok(())
}

fn check_text(field: &str, raw: &str) -> Result<(), String> {
    check_len_and_controls(field, raw, MAX_FIELD_LEN)
}

fn check_home(field: &str, raw: &str) -> Result<(), String> {
    check_len_and_controls(field, raw, MAX_HOME_LEN)?;
    // Windows reads any 2 leading separators, in either spelling, as UNC.
    if matches!(raw.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..]) {
        return Err(format!(
            "invalid {field}: UNC and device paths are not allowed"
        ));
    }
    // ':' also ends a drive prefix, as in `C:..\etc`.
    if raw.split(['/', '\\', ':']).any(|segment| segment == "..") {
        return Err(format!(
            "invalid {field}: parent directory traversal is not allowed"
        ));
    }
    Ok(())
}

fn check_base_url(field: &str, raw: &str) -> Result<(), String> {
    check_len_and_controls(field, raw, MAX_BASE_URL_LEN)?;
    if raw.chars().any(char::is_whitespace) {
        return Err(format!("invalid {field}: contains whitespace"));
    }
    let parsed = Url::parse(raw).map_err(|_| format!("invalid {field}: malformed URL"))?;
    let host_ok = parsed.host_str().is_some_and(|host| !host.is_empty());
    if !matches!(parsed.scheme(), "http" | "https") || !host_ok {
        return Err(format!(
            "invalid {field}: require http or https with non-empty host"
        ));
    }
    // The parser finds user-info in every spelling it accepts, such as
    // `http:user@host`; the raw test catches the empty user-info of
    // `https://@host`, which the parser drops.
    let authority = raw
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(rest))
        .unwrap_or_default();
    if authority.contains('@') || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "invalid {field}: embedded credentials are not allowed"
        ));
    }
    Ok(())
}

/// Accepts exactly the names the CLI's `validate_profile_name` accepts, so
/// every profile it creates can be opened here.
fn check_profile(field: &str, raw: &str) -> Result<(), String> {
    if matches!(raw, "." | "..")
        || !raw
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(format!(
            "invalid {field} '{raw}': use letters, numbers, '-', '_' or '.'"
        ));
    }
    Ok(())
}

/// Returns the first non-blank value under `keys`, trimmed, if `check`
/// accepts it.
fn opt_field(
    p: &Map<String, Value>,
    field: &str,
    keys: &[&str],
    check: Check,
) -> Result<Option<String>, String> {
    param_str_any(p, keys)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| check(field, value).map(|()| value.to_string()))
        .transpose()
}

pub(super) fn session_meta_from_params(
    p: &Map<String, Value>,
) -> Result<SessionMetaUpdate, String> {
    let model = opt_field(p, "model", &["model", "modelId", "model_id"], check_text)?;
    let provider = opt_field(p, "provider", &["provider"], check_text)?;
    let api_mode = opt_field(p, "apiMode", &["apiMode", "api_mode"], check_text)?;
    let base_url = opt_field(p, "baseUrl", &["baseUrl", "base_url"], check_base_url)?;
    let profile = opt_field(p, "profile", &["profile"], check_profile)?;
    let home = opt_field(
        p,
        "home",
        &["home", "homeDir", "home_dir", "profileHome", "profile_home"],
        check_home,
    )?;
    let title = opt_field(p, "title", &["title"], check_text)?;
    let mut config_options = HashMap::new();
    for (key, aliases) in [
        (
            "reasoning_effort",
            &["reasoningEffort", "reasoning_effort"][..],
        ),
        ("service_tier", &["serviceTier", "service_tier"][..]),
    ] {
        if let Some(value) = opt_field(p, key, aliases, check_text)? {
            config_options.insert(key.to_string(), value);
        }
    }
    Ok(SessionMetaUpdate {
        model,
        provider,
        api_mode,
        base_url,
        profile,
        home,
        title,
        config_options,
        ..SessionMetaUpdate::default()
    })
}

#[cfg(test)]
mod tests;
