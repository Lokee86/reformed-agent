//! URL-bound MCP authentication storage and hardened secret-file persistence.
//!
//! Stores per-server tokens in `mcp_auth.json` bound to each HTTP server's
//! canonical URL (including query parameters) and origin, using anchored
//! handle-pinned directory traversal, exclusive locking, and protected atomic
//! staging under `mcp-tokens/` with owner-only permissions (`0o600` on Unix;
//! protected owner-only DACL on Windows).

use std::fmt;
use std::path::{Path, PathBuf};

use hermes_core::AgentError;
use reqwest::Url;
use serde_json::{Map, Value};

use crate::mcp_config::redact_display;

#[path = "mcp_auth_probe.rs"]
mod probe;
#[path = "mcp_auth_storage.rs"]
mod storage;

pub(crate) use probe::probe_mcp_http_server_in;
#[cfg(test)]
pub(crate) use probe::{
    build_probe_client_builder, is_loopback_http_bearer_target, probe_mcp_http_server,
    probe_mcp_http_server_with_client,
};

#[cfg(test)]
pub(crate) use storage::MCP_CONFIG_GEN_FILENAME;
use storage::{
    acquire_auth_lock, has_existing_auth_or_stage, open_anchored_parent, open_unanchored_parent,
    read_mcp_auth_text_pinned, sweep_stale_stage_temps, write_mcp_auth_bytes_locked,
    McpAuthLockGuard, PinnedAuthTarget,
};
pub(crate) use storage::{with_mcp_config_lock_in, McpConfigLockGuard};

/// Filename of the MCP authentication store under the profile home directory.
pub const MCP_AUTH_FILENAME: &str = "mcp_auth.json";

/// Maximum accepted size of `mcp_auth.json` in bytes (1 MiB).
pub const MAX_MCP_AUTH_BYTES: u64 = 1_048_576;

const REDACTED_TOKEN: &str = "[REDACTED]";
const REDACTED_INVALID_URL: &str = "[REDACTED_URL]";

fn redact_url_for_debug(raw: &str) -> String {
    let Ok(parsed) = Url::parse(raw) else {
        return REDACTED_INVALID_URL.to_string();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return REDACTED_INVALID_URL.to_string();
    }
    let origin_and_path = format!("{}{}", parsed.origin().ascii_serialization(), parsed.path());
    redact_display(&origin_and_path)
}

/// Canonicalised HTTP/HTTPS MCP server URL and origin used to bind stored tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalMcpServerUrl {
    /// Normalised `scheme://host[:port][path][?query]` without userinfo or
    /// fragment, preserving case-sensitive paths (including trailing slashes)
    /// and query parameters verbatim.
    pub url: String,
    /// ASCII serialisation of the `(scheme, host, port)` origin tuple.
    pub origin: String,
}

/// Validated HTTP/HTTPS MCP server URL safe to probe with `reqwest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedMcpProbeUrl {
    /// Parsed URL guaranteed to use `http://` or `https://` without embedded
    /// credentials or fragments.
    pub request_url: Url,
    /// Canonical URL and origin without fragment, preserving exact paths and
    /// query strings.
    pub canonical: CanonicalMcpServerUrl,
    /// True when `request_url` uses `https://` or loopback `http://`
    /// (`localhost`, `127.0.0.1`, or `::1`).
    pub allows_bearer_auth: bool,
}

/// Outcome of resolving a stored MCP auth token for a configured HTTP server URL.
#[derive(Clone, PartialEq, Eq)]
pub enum McpAuthLookup {
    /// Stored token matches the configured server's canonical URL and origin.
    Bound {
        /// Bearer token ready for an `Authorization` header.
        token: String,
        /// Canonical server URL recorded alongside the token.
        server_url: String,
    },
    /// No `mcp_auth.json` file or no saved entry for this server name.
    Missing,
    /// Saved entry has no bound `server_url` (legacy or non-HTTP entry); refused fail-closed.
    UnboundLegacy,
    /// Saved entry is bound to a different server URL or origin; refused fail-closed.
    UrlMismatch {
        /// Stored URL (redacted if unparseable) recorded on disk.
        stored_url: String,
        /// Canonical URL currently configured for the server.
        expected_url: String,
    },
}

impl fmt::Debug for McpAuthLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bound { server_url, .. } => f
                .debug_struct("Bound")
                .field("token", &REDACTED_TOKEN)
                .field("server_url", &redact_url_for_debug(server_url))
                .finish(),
            Self::Missing => f.write_str("Missing"),
            Self::UnboundLegacy => f.write_str("UnboundLegacy"),
            Self::UrlMismatch {
                stored_url,
                expected_url,
            } => f
                .debug_struct("UrlMismatch")
                .field("stored_url", &redact_url_for_debug(stored_url))
                .field("expected_url", &redact_url_for_debug(expected_url))
                .finish(),
        }
    }
}

impl McpAuthLookup {
    /// Returns an actionable, secret-free re-authentication prompt when a stored
    /// token was refused due to missing or mismatched server URL binding.
    #[must_use]
    pub fn reauth_prompt(&self, server_name: &str) -> Option<String> {
        let shown = redact_display(server_name);
        match self {
            Self::Bound { .. } | Self::Missing => None,
            Self::UnboundLegacy => Some(format!(
                "stored MCP auth token for '{shown}' has no bound server URL; \
                 run `hermes mcp login {shown}` to re-authenticate"
            )),
            Self::UrlMismatch { .. } => Some(format!(
                "stored MCP auth token for '{shown}' is bound to a different server URL; \
                 run `hermes mcp login {shown}` to re-authenticate"
            )),
        }
    }
}

fn allows_bearer_transport(parsed: &Url) -> bool {
    parsed.scheme() == "https"
        || matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Validates an HTTP/HTTPS MCP server URL before constructing an outbound probe.
///
/// Rejects non-HTTP(S) schemes, non-canonical authority delimiters, control
/// characters, backslashes, and embedded userinfo credentials. Strips fragments
/// and default ports (`80` / `443`) while preserving case-sensitive paths
/// (including trailing slashes) and query strings verbatim.
pub fn validate_mcp_probe_url(raw: &str) -> Result<ValidatedMcpProbeUrl, AgentError> {
    if raw.bytes().any(|b| b.is_ascii_control() || b == b'\\') {
        return Err(AgentError::Config("invalid MCP server URL".into()));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AgentError::Config("invalid MCP server URL".into()));
    }
    let mut parsed = Url::parse(trimmed).map_err(|_| {
        AgentError::Config(format!(
            "invalid MCP server URL '{}'",
            redact_display(trimmed)
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AgentError::Config(format!(
            "MCP server URL must use http or https, got '{}'",
            parsed.scheme()
        )));
    }
    if has_embedded_authority_credentials(trimmed, &parsed) {
        return Err(AgentError::Config(
            "MCP server URL must use http(s)://host without embedded credentials".into(),
        ));
    }
    parsed.set_fragment(None);
    let origin = parsed.origin().ascii_serialization();
    let mut url = format!("{origin}{}", parsed.path());
    if let Some(query) = parsed.query() {
        url.push('?');
        url.push_str(query);
    }
    let allows_bearer_auth = allows_bearer_transport(&parsed);
    Ok(ValidatedMcpProbeUrl {
        request_url: parsed,
        canonical: CanonicalMcpServerUrl { url, origin },
        allows_bearer_auth,
    })
}

/// Canonicalises an MCP server URL for bearer-token binding.
///
/// Enforces all checks from [`validate_mcp_probe_url`] and additionally
/// requires `https://`, permitting cleartext `http://` only for loopback hosts
/// (`localhost`, `127.0.0.1`, or `::1`).
pub fn canonicalize_mcp_server_url(raw: &str) -> Result<CanonicalMcpServerUrl, AgentError> {
    let validated = validate_mcp_probe_url(raw)?;
    if !validated.allows_bearer_auth {
        return Err(AgentError::Config(
            "MCP server auth requires https:// or loopback http:// (localhost, 127.0.0.1, ::1)"
                .into(),
        ));
    }
    Ok(validated.canonical)
}

fn has_embedded_authority_credentials(trimmed: &str, parsed: &Url) -> bool {
    let has_parsed_userinfo = (parsed.username(), parsed.password()) != ("", None);
    let Some(rest) = trimmed
        .get(parsed.scheme().len()..)
        .and_then(|after| after.strip_prefix("://"))
    else {
        return true;
    };
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    has_parsed_userinfo || authority.is_empty() || authority.contains('@')
}

fn parse_mcp_auth_object(path: &Path, raw: &str) -> Result<Map<String, Value>, AgentError> {
    let parsed: Value = serde_json::from_str(raw).map_err(|err| {
        let at = hermes_core::secret_values::json_error_at(&err);
        AgentError::Config(format!("invalid {}: {at}", path.display()))
    })?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(AgentError::Config(format!(
            "{} root must be a JSON object",
            path.display()
        ))),
    }
}

fn validate_token_value(raw: &str) -> Result<String, AgentError> {
    let token = raw.trim();
    if token.is_empty() {
        return Err(AgentError::Config("Empty token; aborting mcp login".into()));
    }
    if token.bytes().any(|b| b.is_ascii_control()) {
        return Err(AgentError::Config(
            "MCP auth token must not contain control characters".into(),
        ));
    }
    Ok(token.to_string())
}

fn serialize_mcp_auth_map(
    map: &Map<String, Value>,
    allow_compact_fallback: bool,
) -> Result<String, AgentError> {
    let pretty = serde_json::to_string_pretty(map).expect("serializing JSON object cannot fail");
    if pretty.len() as u64 <= MAX_MCP_AUTH_BYTES {
        return Ok(pretty);
    }
    if allow_compact_fallback {
        let compact = serde_json::to_string(map).expect("serializing JSON object cannot fail");
        if compact.len() as u64 <= MAX_MCP_AUTH_BYTES {
            return Ok(compact);
        }
    }
    Err(AgentError::Config(format!(
        "MCP auth payload exceeds {MAX_MCP_AUTH_BYTES} bytes"
    )))
}

fn build_auth_entry(token: String, bound: Option<&CanonicalMcpServerUrl>) -> Value {
    let mut entry = Map::new();
    entry.insert("token".into(), Value::String(token));
    if let Some(canonical) = bound {
        entry.insert("server_url".into(), Value::String(canonical.url.clone()));
        entry.insert(
            "server_origin".into(),
            Value::String(canonical.origin.clone()),
        );
    }
    entry.insert(
        "updated_at".into(),
        Value::String(hermes_core::time::now_rfc3339()),
    );
    Value::Object(entry)
}

fn store_mcp_auth_token_with_target(
    target: &PinnedAuthTarget,
    server_name: &str,
    token: String,
    bound: Option<CanonicalMcpServerUrl>,
    verify_under_lock: impl FnOnce() -> Result<(), AgentError>,
) -> Result<Option<CanonicalMcpServerUrl>, AgentError> {
    let lock = acquire_auth_lock(target)?;
    verify_under_lock()?;
    let mut map = match read_mcp_auth_text_pinned(target)? {
        Some(raw) => parse_mcp_auth_object(&target.target_path, &raw)?,
        None => Map::new(),
    };
    map.insert(
        server_name.to_string(),
        build_auth_entry(token, bound.as_ref()),
    );
    let payload = serialize_mcp_auth_map(&map, false)?;
    write_mcp_auth_bytes_locked(target, &lock, payload.as_bytes())?;
    Ok(bound)
}

/// Stores an MCP auth token anchored under `config_dir`, running
/// `verify_under_lock` while holding the exclusive auth-store lock before
/// reading and publishing `mcp_auth.json`.
pub(crate) fn store_mcp_auth_token_verified_in(
    config_dir: &Path,
    path: &Path,
    server_name: &str,
    token: &str,
    server_url: Option<&str>,
    verify_under_lock: impl FnOnce() -> Result<(), AgentError>,
) -> Result<Option<CanonicalMcpServerUrl>, AgentError> {
    let token = validate_token_value(token)?;
    let bound = server_url.map(canonicalize_mcp_server_url).transpose()?;
    let target = open_anchored_parent(config_dir, path)?;
    store_mcp_auth_token_with_target(&target, server_name, token, bound, verify_under_lock)
}

/// Stores an MCP auth token for `server_name` in `path` anchored at `config_dir`.
pub fn store_mcp_auth_token_in(
    config_dir: &Path,
    path: &Path,
    server_name: &str,
    token: &str,
    server_url: Option<&str>,
) -> Result<Option<CanonicalMcpServerUrl>, AgentError> {
    store_mcp_auth_token_verified_in(config_dir, path, server_name, token, server_url, || Ok(()))
}

/// Stores an MCP auth token for `server_name` in `path`, binding HTTP servers
/// to their canonical `server_url` and `server_origin` using hardened atomic
/// owner-only writes staged inside `mcp-tokens/`.
pub fn store_mcp_auth_token(
    path: &Path,
    server_name: &str,
    token: &str,
    server_url: Option<&str>,
) -> Result<Option<CanonicalMcpServerUrl>, AgentError> {
    let token = validate_token_value(token)?;
    let bound = server_url.map(canonicalize_mcp_server_url).transpose()?;
    let target = open_unanchored_parent(path)?;
    store_mcp_auth_token_with_target(&target, server_name, token, bound, || Ok(()))
}

fn remove_matching_auth_keys(map: &mut Map<String, Value>, server_name: &str) -> bool {
    let before = map.len();
    let trimmed = server_name.trim();
    map.retain(|key, _| {
        if trimmed.is_empty() {
            key != server_name
        } else {
            key.trim() != trimmed
        }
    });
    map.len() != before
}

fn remove_mcp_auth_entry_locked(
    target: &PinnedAuthTarget,
    lock: &McpAuthLockGuard,
    server_name: &str,
) -> Result<bool, AgentError> {
    sweep_stale_stage_temps(&lock.stage_dir, &lock.stage_path, &target.file_name)?;
    let Some(raw) = read_mcp_auth_text_pinned(target)? else {
        return Ok(false);
    };
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&raw) else {
        return Ok(false);
    };
    if !remove_matching_auth_keys(&mut map, server_name) {
        return Ok(false);
    }
    let payload = serialize_mcp_auth_map(&map, true)?;
    write_mcp_auth_bytes_locked(target, lock, payload.as_bytes())?;
    Ok(true)
}

/// Returns true when either the auth file or staging directory already exists
/// under `config_dir`, inspected relative to the pinned parent handle.
pub(crate) fn has_existing_auth_or_stage_in(
    config_dir: &Path,
    path: &Path,
) -> Result<bool, AgentError> {
    let target = open_anchored_parent(config_dir, path)?;
    Ok(has_existing_auth_or_stage(&target))
}

/// Retires any saved auth entry for `server_name` first and then executes
/// `after_auth_removed` under the same exclusive auth-store lock so config
/// deletion and credential retirement share a commit boundary with `login`.
pub(crate) fn with_mcp_auth_remove_lock_in<R>(
    config_dir: &Path,
    path: &Path,
    server_name: &str,
    after_auth_removed: impl FnOnce() -> Result<R, AgentError>,
) -> Result<(bool, R), AgentError> {
    let target = open_anchored_parent(config_dir, path)?;
    let lock = acquire_auth_lock(&target)?;
    let removed_auth = remove_mcp_auth_entry_locked(&target, &lock, server_name)?;
    let result = after_auth_removed()?;
    Ok((removed_auth, result))
}

fn remove_mcp_auth_with_target(
    target: &PinnedAuthTarget,
    server_name: &str,
) -> Result<bool, AgentError> {
    if !has_existing_auth_or_stage(target) {
        return Ok(false);
    }
    let lock = acquire_auth_lock(target)?;
    remove_mcp_auth_entry_locked(target, &lock, server_name)
}

/// Removes any saved MCP auth entry for `server_name` from `path` anchored at
/// `config_dir`.
pub fn remove_mcp_auth_entry_in(
    config_dir: &Path,
    path: &Path,
    server_name: &str,
) -> Result<bool, AgentError> {
    let target = open_anchored_parent(config_dir, path)?;
    remove_mcp_auth_with_target(&target, server_name)
}

/// Removes any saved MCP auth entry for `server_name` from `path` using
/// hardened atomic owner-only writes. Returns `Ok(true)` when an entry was
/// removed, or `Ok(false)` when the file or entry was absent (or non-object).
pub fn remove_mcp_auth_entry(path: &Path, server_name: &str) -> Result<bool, AgentError> {
    let target = open_unanchored_parent(path)?;
    remove_mcp_auth_with_target(&target, server_name)
}

fn resolve_bound_with_target(
    target: &PinnedAuthTarget,
    server_name: &str,
    expected: &CanonicalMcpServerUrl,
) -> Result<McpAuthLookup, AgentError> {
    let Some(raw) = read_mcp_auth_text_pinned(target)? else {
        return Ok(McpAuthLookup::Missing);
    };
    let map = parse_mcp_auth_object(&target.target_path, &raw)?;
    let Some(entry_val) = map.get(server_name) else {
        return Ok(McpAuthLookup::Missing);
    };
    evaluate_auth_entry(entry_val, expected)
}

/// Resolves a stored MCP auth token for `server_name` against `configured_url`
/// anchored at `config_dir`.
pub fn resolve_bound_mcp_auth_token_in(
    config_dir: &Path,
    path: &Path,
    server_name: &str,
    configured_url: &str,
) -> Result<McpAuthLookup, AgentError> {
    let expected = canonicalize_mcp_server_url(configured_url)?;
    let target = open_anchored_parent(config_dir, path)?;
    resolve_bound_with_target(&target, server_name, &expected)
}

/// Resolves a stored MCP auth token for `server_name` against `configured_url`.
///
/// Refuses fail-closed whenever the stored entry lacks a bound `server_url` or
/// its canonical URL/origin differs from `configured_url`.
pub fn resolve_bound_mcp_auth_token(
    path: &Path,
    server_name: &str,
    configured_url: &str,
) -> Result<McpAuthLookup, AgentError> {
    let expected = canonicalize_mcp_server_url(configured_url)?;
    let target = open_unanchored_parent(path)?;
    resolve_bound_with_target(&target, server_name, &expected)
}

fn evaluate_auth_entry(
    entry_val: &Value,
    expected: &CanonicalMcpServerUrl,
) -> Result<McpAuthLookup, AgentError> {
    let Some(entry) = entry_val.as_object() else {
        return Err(AgentError::Config(
            "MCP auth entry must be a JSON object".into(),
        ));
    };
    let token = entry
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.bytes().any(|b| b.is_ascii_control()))
        .ok_or_else(|| AgentError::Config("MCP auth entry has invalid token".into()))?;
    match entry.get("server_url") {
        None | Some(Value::Null) => Ok(McpAuthLookup::UnboundLegacy),
        Some(Value::String(stored_raw)) => Ok(check_bound_url(entry, stored_raw, token, expected)),
        Some(_) => Err(AgentError::Config(
            "MCP auth entry field 'server_url' must be a string".into(),
        )),
    }
}

fn check_bound_url(
    entry: &Map<String, Value>,
    stored_raw: &str,
    token: &str,
    expected: &CanonicalMcpServerUrl,
) -> McpAuthLookup {
    let Ok(stored) = canonicalize_mcp_server_url(stored_raw) else {
        return McpAuthLookup::UrlMismatch {
            stored_url: redact_display(stored_raw),
            expected_url: expected.url.clone(),
        };
    };
    let origin_ok = match entry.get("server_origin") {
        None | Some(Value::Null) => true,
        Some(Value::String(origin)) => origin == &expected.origin,
        Some(_) => false,
    };
    if origin_ok && stored.url == expected.url {
        McpAuthLookup::Bound {
            token: token.to_string(),
            server_url: stored.url,
        }
    } else {
        McpAuthLookup::UrlMismatch {
            stored_url: stored.url,
            expected_url: expected.url.clone(),
        }
    }
}

async fn run_blocking<T: Send + 'static>(
    op: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    tokio::task::spawn_blocking(op)
        .await
        .expect("MCP auth blocking task did not panic")
}

/// Async wrapper around [`store_mcp_auth_token`] running filesystem I/O on the blocking pool.
pub async fn store_mcp_auth_token_async(
    path: PathBuf,
    server_name: String,
    token: String,
    server_url: Option<String>,
) -> Result<Option<CanonicalMcpServerUrl>, AgentError> {
    run_blocking(move || store_mcp_auth_token(&path, &server_name, &token, server_url.as_deref()))
        .await
}

/// Async wrapper around [`remove_mcp_auth_entry`] running filesystem I/O on the blocking pool.
pub async fn remove_mcp_auth_entry_async(
    path: PathBuf,
    server_name: String,
) -> Result<bool, AgentError> {
    run_blocking(move || remove_mcp_auth_entry(&path, &server_name)).await
}

/// Async wrapper around [`resolve_bound_mcp_auth_token`] running filesystem I/O on the blocking pool.
pub async fn resolve_bound_mcp_auth_token_async(
    path: PathBuf,
    server_name: String,
    configured_url: String,
) -> Result<McpAuthLookup, AgentError> {
    run_blocking(move || resolve_bound_mcp_auth_token(&path, &server_name, &configured_url)).await
}

/// Async wrapper around [`resolve_bound_mcp_auth_token_in`] running filesystem I/O on the blocking pool.
pub async fn resolve_bound_mcp_auth_token_in_async(
    config_dir: PathBuf,
    path: PathBuf,
    server_name: String,
    configured_url: String,
) -> Result<McpAuthLookup, AgentError> {
    run_blocking(move || {
        resolve_bound_mcp_auth_token_in(&config_dir, &path, &server_name, &configured_url)
    })
    .await
}

#[cfg(test)]
fn write_mcp_auth_bytes(path: &Path, bytes: &[u8]) -> Result<(), AgentError> {
    let target = open_unanchored_parent(path)?;
    let lock = acquire_auth_lock(&target)?;
    write_mcp_auth_bytes_locked(&target, &lock, bytes)
}

#[cfg(test)]
#[path = "mcp_auth_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mcp_auth_r2_tests.rs"]
mod r2_tests;

#[cfg(test)]
pub(crate) use r2_tests::create_dir_link;

#[cfg(test)]
#[path = "mcp_auth_storage_r4_tests.rs"]
mod r4_storage_tests;
