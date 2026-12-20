//! Profile directory selection, override expansion, and implicit upstream-link refusal
//! matching `hermes-config` before single-instance lock acquisition or child launch.

use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

const DEFAULT_HOME_DIR: &str = ".reformed-agent";
const EARLIER_HOME_DIR: &str = ".hermes-agent-ultra";
const UPSTREAM_HOME_DIR: &str = ".hermes";
const HOME_DATA_MARKERS: [&str; 7] = [
    "config.yaml",
    "cli-config.yaml",
    "gateway.json",
    "state.db",
    "auth.json",
    ".env",
    "profiles",
];

fn holds_profile_data(dir: &Path) -> bool {
    HOME_DATA_MARKERS
        .iter()
        .any(|marker| dir.join(marker).exists())
}

fn earlier_home_hint(earlier: &Path) -> String {
    if earlier.is_dir() {
        format!(
            " Your earlier home {} is still there; set HERMES_HOME={} to keep using it.",
            earlier.display(),
            earlier.display()
        )
    } else {
        String::new()
    }
}

fn canonical_or_original(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn refuse_upstream_link_with(
    home: &Path,
    upstream: &Path,
    hint: &str,
    resolve: &dyn Fn(&Path) -> PathBuf,
) -> Result<(), String> {
    if !resolve(home).starts_with(resolve(upstream)) {
        return Ok(());
    }
    Err(format!(
        "Refusing to start: {} resolves into upstream Hermes's home {}, so this agent would \
         write upstream's files. Remove the link, or set HERMES_HOME={} to share that home on purpose.{hint}",
        home.display(),
        upstream.display(),
        upstream.display()
    ))
}

pub(crate) fn select_default_profile_dir_with(
    user_home: &Path,
    resolve: &dyn Fn(&Path) -> PathBuf,
) -> Result<PathBuf, String> {
    let own = user_home.join(DEFAULT_HOME_DIR);
    let earlier = user_home.join(EARLIER_HOME_DIR);
    let upstream = user_home.join(UPSTREAM_HOME_DIR);
    if holds_profile_data(&own) || !holds_profile_data(&earlier) {
        refuse_upstream_link_with(&own, &upstream, &earlier_home_hint(&earlier), resolve)?;
        return Ok(own);
    }
    refuse_upstream_link_with(&earlier, &upstream, "", resolve)?;
    Ok(earlier)
}

pub(crate) fn detect_fallback_home_with(
    lookup: &dyn Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(lookup)
        .find(|home| !home.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn user_home_dir_with(lookup: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    match detect_fallback_home_with(lookup) {
        Some(path) => path,
        None => PathBuf::from("."),
    }
}

/// Returns the user's home directory (`HOME`, else `USERPROFILE`, ignoring empty values; `.`
/// when neither is set), matching `hermes_config::paths::user_home_dir`.
#[must_use]
pub fn user_home_dir() -> PathBuf {
    user_home_dir_with(&|key| env::var_os(key))
}

pub(crate) fn expand_env_vars_with(input: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((before, after)) = rest.split_once('$') {
        output.push_str(before);
        let (name, reference) = parse_var_reference(after);
        match (!name.is_empty()).then(|| lookup(name)).flatten() {
            Some(value) => output.push_str(&value),
            None => {
                output.push('$');
                output.push_str(reference);
            }
        }
        rest = &after[reference.len()..];
    }
    output.push_str(rest);
    output
}

fn parse_var_reference(after: &str) -> (&str, &str) {
    match after.strip_prefix('{') {
        Some(braced) => match braced.find('}') {
            Some(end) => (&braced[..end], &after[..end + 2]),
            None => ("", ""),
        },
        None => {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], &after[..end])
        }
    }
}

fn expand_leading_tilde(expanded: &str, user_home: &Path) -> PathBuf {
    match expanded.strip_prefix('~') {
        Some("") => user_home.to_path_buf(),
        Some(rest) if rest.starts_with(std::path::is_separator) => {
            user_home.join(rest.trim_start_matches(std::path::is_separator))
        }
        _ => PathBuf::from(expanded),
    }
}

pub(crate) fn expand_home_spelling_with(
    raw: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    user_home: &Path,
) -> PathBuf {
    let expanded = expand_env_vars_with(raw, lookup);
    expand_leading_tilde(&expanded, user_home)
}

fn expand_override_with(
    raw: &OsStr,
    lookup: &dyn Fn(&str) -> Option<String>,
    user_home: &Path,
) -> Option<OsString> {
    let lossy = raw.to_string_lossy();
    let trimmed = lossy.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = expand_home_spelling_with(trimmed, lookup, user_home);
    (!path.as_os_str().is_empty()).then(|| path.into_os_string())
}

pub(crate) fn select_home_override_with(
    candidates: [Option<OsString>; 3],
    lookup: &dyn Fn(&str) -> Option<String>,
    user_home: &Path,
) -> Option<OsString> {
    candidates
        .into_iter()
        .flatten()
        .find_map(|raw| expand_override_with(&raw, lookup, user_home))
}

/// Returns the first non-blank profile override in engine precedence order (`HERMES_HOME`,
/// `REFORMED_AGENT_HOME`, `HERMES_AGENT_ULTRA_HOME`) with `$VAR`, `${VAR}`, and leading `~`
/// expanded identically to `hermes-config`.
#[must_use]
pub fn select_home_override(
    hermes_home: Option<OsString>,
    reformed_home: Option<OsString>,
    ultra_home: Option<OsString>,
) -> Option<OsString> {
    let home = user_home_dir();
    select_home_override_with(
        [hermes_home, reformed_home, ultra_home],
        &|name| env::var(name).ok(),
        &home,
    )
}

/// Resolves the active Reformed Agent profile directory from an explicit override or user home
/// fallback matching `hermes-config` (expanding leading `~`, defaulting to `~/.reformed-agent`,
/// adopting an existing populated `~/.hermes-agent-ultra` only when `~/.reformed-agent` holds no
/// profile data, and refusing implicit links into upstream `~/.hermes`).
pub fn resolve_home_dir(
    env_override: Option<OsString>,
    fallback_home: Option<PathBuf>,
) -> Result<PathBuf, String> {
    if let Some(raw) = env_override {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            let base = fallback_home.unwrap_or_else(user_home_dir);
            return Ok(expand_leading_tilde(&trimmed, &base));
        }
    }
    match fallback_home {
        Some(home) => select_default_profile_dir_with(&home, &canonical_or_original),
        None => Err("could not determine home directory; set HERMES_HOME".to_owned()),
    }
}
