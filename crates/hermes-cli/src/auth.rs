use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs::TryLockError, net::TcpListener};

use base64::engine::general_purpose::{
    URL_SAFE as BASE64_URL_SAFE, URL_SAFE_NO_PAD as BASE64_URL_SAFE_NO_PAD,
};
use base64::Engine as _;
use hermes_config::managed_gateway::auth::read_store_text;
use hermes_core::nous_urls::{trusted_nous_inference_url, trusted_nous_portal_url};
use hermes_core::secret_values::register_credential_json;
use hermes_core::AgentError;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

include!("auth/types.rs");

fn auth_json_path() -> PathBuf {
    hermes_config::paths::auth_json_override().unwrap_or_else(hermes_config::paths::auth_json_path)
}

fn load_auth_store(path: &Path) -> Result<AuthStore, AgentError> {
    if !path.exists() {
        return Ok(AuthStore::default());
    }
    let raw = read_store_text(path)
        .map_err(|e| AgentError::Io(format!("read {}: {}", path.display(), e)))?;
    if raw.trim().is_empty() {
        return Ok(AuthStore::default());
    }
    // From the whole file, as `AuthStore` drops keys it does not know.
    if let Ok(value) = serde_json::from_str::<Value>(&raw) {
        register_credential_json("auth", &value);
    }
    // serde's own message would quote a token it could not use.
    serde_json::from_str(&raw).map_err(|e| {
        let at = hermes_core::secret_values::json_error_at(&e);
        AgentError::Config(format!("parse {}: {at}", path.display()))
    })
}

fn config_error_to_io(e: hermes_core::ConfigError) -> AgentError {
    AgentError::Io(match e {
        hermes_core::ConfigError::ParseError(message) => message,
        other => other.to_string(),
    })
}

fn write_owner_only_atomic(path: &Path, raw: &str) -> Result<(), AgentError> {
    if path.parent().is_none() {
        return Err(AgentError::Io(format!(
            "credential path {} has no parent directory",
            path.display()
        )));
    }
    // The writer reports I/O failures as `ParseError`; keep only the message.
    hermes_config::atomic_write_owner_only(path, raw.as_bytes()).map_err(config_error_to_io)
}

pub use hermes_auth::probe_auth_store_write;

fn save_auth_store(path: &Path, store: &AuthStore) -> Result<(), AgentError> {
    if let Ok(value) = serde_json::to_value(store) {
        register_credential_json("auth", &value);
    }
    let mut raw = serde_json::to_string_pretty(store)
        .map_err(|e| AgentError::Config(format!("serialize auth store: {}", e)))?;
    raw.push('\n');
    write_owner_only_atomic(path, &raw)
}

fn auth_store_lock_path(path: &Path, suffix: &str) -> std::io::Result<PathBuf> {
    let mut lock_path = hermes_config::resolve_credential_link_target(path)?.into_os_string();
    lock_path.push(suffix);
    Ok(PathBuf::from(lock_path))
}

fn auth_store_lock_err(path: &Path, err: impl std::fmt::Display) -> AgentError {
    AgentError::Io(format!(
        "cannot lock the auth store {}: {err}",
        path.display()
    ))
}

fn open_auth_store_lock_file(path: &Path, suffix: &str) -> Result<std::fs::File, AgentError> {
    let refused = |e: std::io::Error| auth_store_lock_err(path, e);
    let lock_path = auth_store_lock_path(path, suffix).map_err(refused)?;
    lock_path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
        })
        .map_err(refused)
}

/// Takes an exclusive lock beside a resolved auth store (`<resolved store><suffix>`).
/// Released when the returned file drops.
fn lock_auth_store_file(path: &Path, suffix: &str) -> Result<std::fs::File, AgentError> {
    let file = open_auth_store_lock_file(path, suffix)?;
    file.lock().map_err(|e| auth_store_lock_err(path, e))?;
    Ok(file)
}

/// Acquires `.nous-refresh.lock` without holding a blocking-pool thread while waiting.
async fn acquire_nous_refresh_lock_async(path: &Path) -> Result<std::fs::File, AgentError> {
    let open_path = path.to_path_buf();
    let file = run_blocking_io(move || open_auth_store_lock_file(&open_path, ".nous-refresh.lock"))
        .await?;
    while let Err(err) = file.try_lock() {
        let wait = matches!(err, TryLockError::WouldBlock).then_some(());
        wait.ok_or_else(|| auth_store_lock_err(path, err))?;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(file)
}

/// Takes the exclusive lock `hermes-auth`'s token store uses: `<resolved store>.lock`, beside a
/// linked store's target. Released when the returned file drops.
fn lock_auth_store(path: &Path) -> Result<std::fs::File, AgentError> {
    lock_auth_store_file(path, ".lock")
}

/// Serialises Nous token refreshes without holding `auth.json.lock` across the network exchange.
fn lock_nous_refresh(path: &Path) -> Result<std::fs::File, AgentError> {
    lock_auth_store_file(path, ".nous-refresh.lock")
}

fn maybe_lock_nous_refresh(
    path: &Path,
    provider: &str,
) -> Result<Option<std::fs::File>, AgentError> {
    if provider == "nous" {
        return Ok(Some(lock_nous_refresh(path)?));
    }
    Ok(None)
}

fn auth_store_or_lock_exists(path: &Path, provider: &str) -> bool {
    if path.exists() {
        return true;
    }
    if auth_store_lock_path(path, ".lock").is_ok_and(|p| p.exists()) {
        return true;
    }
    provider == "nous" && auth_store_lock_path(path, ".nous-refresh.lock").is_ok_and(|p| p.exists())
}

/// Loads the store at `path`, applies `change` and saves it when `change` returns true, all
/// under the store lock, so concurrent saves keep each other's updates. Returns whether it
/// saved. Never call it around a network request: other saves wait on the lock.
fn update_auth_store(
    path: &Path,
    change: impl FnOnce(&mut AuthStore) -> bool,
) -> Result<bool, AgentError> {
    let _lock = lock_auth_store(path)?;
    let mut store = load_auth_store(path)?;
    if !change(&mut store) {
        return Ok(false);
    }
    store.updated_at = Some(hermes_core::time::now_rfc3339());
    save_auth_store(path, &store)?;
    Ok(true)
}

fn save_provider_auth_state_at(
    path: &Path,
    provider: &str,
    state: Value,
) -> Result<PathBuf, AgentError> {
    let provider = provider.trim().to_ascii_lowercase();
    update_auth_store(path, |store| {
        store.providers.insert(provider.clone(), state);
        store.active_provider = Some(provider);
        true
    })?;
    Ok(path.to_path_buf())
}

pub fn save_provider_auth_state(provider: &str, state: Value) -> Result<PathBuf, AgentError> {
    let path = auth_json_path();
    let provider = provider.trim().to_ascii_lowercase();
    let _refresh_lock = maybe_lock_nous_refresh(&path, &provider)?;
    save_provider_auth_state_at(&path, &provider, state)
}

pub fn read_provider_auth_state(provider: &str) -> Result<Option<Value>, AgentError> {
    let provider = provider.trim().to_ascii_lowercase();
    let path = auth_json_path();
    let store = load_auth_store(&path)?;
    if let Some(found) = store.providers.get(&provider).cloned() {
        return Ok(Some(found));
    }

    // Compatibility with upstream profile behavior: if the active auth store
    // does not include the provider, scan global/root auth stores before
    // reporting "missing".
    Ok(hermes_auth_store_discovery_paths()
        .into_iter()
        .filter(|candidate| candidate != &path)
        .find_map(|candidate| read_provider_auth_state_from_store_path(&candidate, &provider)))
}

fn clear_provider_auth_state_at(path: &Path, provider: &str) -> Result<bool, AgentError> {
    update_auth_store(path, |store| {
        if store.active_provider.as_deref() == Some(provider) {
            store.active_provider = None;
        }
        store.providers.remove(provider).is_some()
    })
}

pub fn clear_provider_auth_state(provider: &str) -> Result<bool, AgentError> {
    let path = auth_json_path();
    let provider = provider.trim().to_ascii_lowercase();
    if !auth_store_or_lock_exists(&path, &provider) {
        return Ok(false);
    }
    let _refresh_lock = maybe_lock_nous_refresh(&path, &provider)?;
    clear_provider_auth_state_at(&path, &provider)
}

#[cfg(test)]
static BLOCKING_SAVE_ENTERED: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>> =
    std::sync::Mutex::new(None);

async fn run_blocking_io<T, F>(work: F) -> Result<T, AgentError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AgentError> + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(work).await;
    joined.map_err(|e| AgentError::Io(e.to_string()))?
}

async fn run_blocking_with_refresh_lock<T, L, F>(lock: L, work: F) -> Result<T, AgentError>
where
    T: Send + 'static,
    L: Send + 'static,
    F: FnOnce() -> Result<T, AgentError> + Send + 'static,
{
    run_blocking_io(move || {
        let _hold = lock;
        #[cfg(test)]
        let _ = BLOCKING_SAVE_ENTERED
            .lock()
            .unwrap()
            .take()
            .map(|tx| tx.send(()));
        work()
    })
    .await
}

pub async fn clear_provider_auth_state_async(provider: &str) -> Result<bool, AgentError> {
    let path = auth_json_path();
    let provider = provider.trim().to_ascii_lowercase();
    let check_path = path.clone();
    let check_provider = provider.clone();
    let exists =
        run_blocking_io(move || Ok(auth_store_or_lock_exists(&check_path, &check_provider)))
            .await?;
    if !exists {
        return Ok(false);
    }
    let refresh_lock = if provider == "nous" {
        Some(acquire_nous_refresh_lock_async(&path).await?)
    } else {
        None
    };
    run_blocking_with_refresh_lock(refresh_lock, move || {
        clear_provider_auth_state_at(&path, &provider)
    })
    .await
}

async fn save_nous_auth_state_while_refreshing(
    path: PathBuf,
    state: &NousAuthState,
    refresh_lock: Option<std::sync::Arc<std::fs::File>>,
) -> Result<PathBuf, AgentError> {
    let value = serde_json::to_value(state)
        .map_err(|e| AgentError::Config(format!("encode state: {}", e)))?;
    run_blocking_with_refresh_lock(refresh_lock, move || {
        save_provider_auth_state_at(&path, "nous", value)
    })
    .await
}

pub async fn save_nous_auth_state_async(state: &NousAuthState) -> Result<PathBuf, AgentError> {
    let path = auth_json_path();
    let refresh_lock = std::sync::Arc::new(acquire_nous_refresh_lock_async(&path).await?);
    save_nous_auth_state_while_refreshing(path, state, Some(refresh_lock)).await
}

pub fn save_nous_auth_state(state: &NousAuthState) -> Result<PathBuf, AgentError> {
    let value = serde_json::to_value(state)
        .map_err(|e| AgentError::Config(format!("encode state: {}", e)))?;
    save_provider_auth_state("nous", value)
}

pub fn save_codex_auth_state(state: &CodexAuthState) -> Result<PathBuf, AgentError> {
    let value = serde_json::to_value(state)
        .map_err(|e| AgentError::Config(format!("encode state: {}", e)))?;
    save_provider_auth_state("openai-codex", value)
}

pub fn save_openai_auth_state(state: &CodexAuthState) -> Result<PathBuf, AgentError> {
    let value = serde_json::to_value(state)
        .map_err(|e| AgentError::Config(format!("encode state: {}", e)))?;
    save_provider_auth_state("openai", value)
}

fn existing_unique_paths(candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|path| path.is_file())
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

fn openai_oauth_discovery_paths(extra_env_vars: &[&str]) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut env_names = vec![
        "HERMES_OPENAI_OAUTH_FILE",
        "HERMES_CODEX_AUTH_FILE",
        "CODEX_AUTH_FILE",
    ];
    env_names.extend_from_slice(extra_env_vars);
    for env_name in env_names {
        if let Ok(path) = std::env::var(env_name) {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                candidates.push(PathBuf::from(trimmed));
            }
        }
    }
    if let Some(home) = crate::login_home() {
        candidates.push(home.join(".codex").join("auth.json"));
        candidates.push(home.join(".pi").join("agent").join("auth.json"));
    }
    existing_unique_paths(candidates)
}

fn hermes_auth_store_discovery_paths() -> Vec<PathBuf> {
    let mut candidates = vec![auth_json_path()];
    if let Some(home) = crate::login_home() {
        candidates.push(home.join(".hermes").join("auth.json"));
        candidates.push(home.join(".reformed-agent").join("auth.json"));
    }
    existing_unique_paths(candidates)
}

fn decode_jwt_exp_seconds(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let decoded = BASE64_URL_SAFE_NO_PAD.decode(payload).ok()?;
    let json: Value = serde_json::from_slice(&decoded).ok()?;
    json.get("exp").and_then(value_as_i64)
}

fn load_openai_oauth_import_from_path(path: &Path, base_url: &str) -> Option<OpenAiOAuthImport> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    register_credential_json("openai_oauth_file", &value);
    let parsed = ExternalOpenAiAuthFile::deserialize(&value).ok()?;
    let tokens = parsed.tokens?;
    let access_token = tokens
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let refresh_token = tokens
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let now_secs = jiff::Timestamp::now().as_second();
    let expires_in = tokens
        .id_token
        .as_deref()
        .and_then(decode_jwt_exp_seconds)
        .map(|exp| exp - now_secs)
        .filter(|remaining| *remaining > 0);
    let state = CodexAuthState {
        tokens: CodexTokens {
            access_token,
            refresh_token,
            expires_in,
        },
        base_url: base_url.to_string(),
        last_refresh: parsed
            .last_refresh
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(hermes_core::time::now_rfc3339),
        auth_mode: parsed.auth_mode.or_else(|| Some("chatgpt".to_string())),
        source: Some("discovered_external".to_string()),
    };
    Some(OpenAiOAuthImport {
        state,
        source_path: path.to_path_buf(),
    })
}

pub fn discover_existing_openai_oauth() -> Result<Option<OpenAiOAuthImport>, AgentError> {
    Ok(openai_oauth_discovery_paths(&[])
        .into_iter()
        .find_map(|path| load_openai_oauth_import_from_path(&path, DEFAULT_CODEX_BASE_URL)))
}

fn read_provider_auth_state_from_store_path(path: &Path, provider: &str) -> Option<Value> {
    let raw = read_store_text(path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    register_credential_json("auth", &parsed);
    parsed
        .get("providers")
        .and_then(Value::as_object)
        .and_then(|providers| providers.get(provider))
        .cloned()
}

fn load_codex_oauth_import_from_store(path: &Path) -> Option<OpenAiOAuthImport> {
    let value = read_provider_auth_state_from_store_path(path, "openai-codex")?;
    let mut state: CodexAuthState = serde_json::from_value(value).ok()?;
    if state.tokens.access_token.trim().is_empty() {
        return None;
    }
    if state.base_url.trim().is_empty() {
        state.base_url = DEFAULT_CODEX_BASE_URL.to_string();
    }
    if state.last_refresh.trim().is_empty() {
        state.last_refresh = hermes_core::time::now_rfc3339();
    }
    if state
        .auth_mode
        .as_deref()
        .map(str::trim)
        .is_none_or(|v| v.is_empty())
    {
        state.auth_mode = Some("chatgpt".to_string());
    }
    if state
        .source
        .as_deref()
        .map(str::trim)
        .is_none_or(|v| v.is_empty())
    {
        state.source = Some("discovered_auth_store".to_string());
    }
    Some(OpenAiOAuthImport {
        state,
        source_path: path.to_path_buf(),
    })
}

pub fn discover_existing_openai_codex_oauth() -> Result<Option<OpenAiOAuthImport>, AgentError> {
    Ok(
        openai_oauth_discovery_paths(&["HERMES_OPENAI_CODEX_OAUTH_FILE"])
            .into_iter()
            .find_map(|path| load_openai_oauth_import_from_path(&path, DEFAULT_CODEX_BASE_URL))
            .or_else(|| {
                hermes_auth_store_discovery_paths()
                    .into_iter()
                    .find_map(|path| load_codex_oauth_import_from_store(&path))
            }),
    )
}

fn anthropic_oauth_discovery_paths() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for env_name in [
        "HERMES_ANTHROPIC_OAUTH_FILE",
        "CLAUDE_CODE_CREDENTIALS_FILE",
        "HERMES_CLAUDE_CREDENTIALS_FILE",
    ] {
        if let Ok(path) = std::env::var(env_name) {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                candidates.push(PathBuf::from(trimmed));
            }
        }
    }
    if let Ok(claude_config_dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = claude_config_dir.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed).join(".credentials.json"));
        }
    }
    if let Some(home) = crate::login_home() {
        candidates.push(home.join(".claude").join(".credentials.json"));
        candidates.push(home.join(".hermes").join(".anthropic_oauth.json"));
    }
    existing_unique_paths(candidates)
}

fn normalize_unix_millis(timestamp: i64) -> i64 {
    if timestamp > 0 && timestamp < 10_000_000_000 {
        timestamp.saturating_mul(1000)
    } else {
        timestamp
    }
}

fn anthropic_keychain_source_path() -> PathBuf {
    PathBuf::from(format!(
        "macos-keychain://{}",
        ANTHROPIC_CLAUDE_CODE_KEYCHAIN_SERVICE
    ))
}

fn load_anthropic_oauth_import_from_claude_credentials_json(
    value: &Value,
    source_path: PathBuf,
    source: &str,
) -> Option<AnthropicOAuthImport> {
    let parsed = ExternalClaudeCredentialsFile::deserialize(value).ok()?;
    let oauth = parsed.claude_ai_oauth?;
    let access_token = oauth
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let refresh_token = oauth
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_at_ms = oauth.expires_at_ms.map(normalize_unix_millis);
    Some(AnthropicOAuthImport {
        state: AnthropicOAuthState {
            access_token,
            refresh_token,
            expires_at_ms,
        },
        source_path,
        source: source.to_string(),
    })
}

fn load_anthropic_oauth_import_from_keychain_payload(raw: &str) -> Option<AnthropicOAuthImport> {
    let value: Value = serde_json::from_str(raw).ok()?;
    register_credential_json("claude_keychain", &value);
    load_anthropic_oauth_import_from_claude_credentials_json(
        &value,
        anthropic_keychain_source_path(),
        "macos_keychain",
    )
}

#[cfg(target_os = "macos")]
fn run_anthropic_keychain_read() -> Option<String> {
    let mut child = Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            ANTHROPIC_CLAUDE_CODE_KEYCHAIN_SERVICE,
            "-w",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;

    let started = Instant::now();
    loop {
        if started.elapsed() >= ANTHROPIC_CLAUDE_CODE_KEYCHAIN_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait().ok()? {
            Some(status) => {
                let output = child.wait_with_output().ok()?;
                if !status.success() {
                    return None;
                }
                let stdout = String::from_utf8(output.stdout).ok()?;
                let trimmed = stdout.trim();
                if trimmed.is_empty() {
                    return None;
                }
                return Some(trimmed.to_string());
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn run_anthropic_keychain_read() -> Option<String> {
    None
}

fn load_anthropic_oauth_import_from_keychain() -> Option<AnthropicOAuthImport> {
    run_anthropic_keychain_read()
        .and_then(|raw| load_anthropic_oauth_import_from_keychain_payload(&raw))
}

fn load_anthropic_oauth_import_from_path(path: &Path) -> Option<AnthropicOAuthImport> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    register_credential_json("claude_credentials_file", &parsed);

    if let Some(imported) = load_anthropic_oauth_import_from_claude_credentials_json(
        &parsed,
        path.to_path_buf(),
        "claude_code_credentials_file",
    ) {
        return Some(imported);
    }

    let object = parsed.as_object()?;
    let access_token = object
        .get("access_token")
        .or_else(|| object.get("api_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let refresh_token = object
        .get("refresh_token")
        .or_else(|| object.get("refreshToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_at_ms = object
        .get("expires_at_ms")
        .or_else(|| object.get("expiresAt"))
        .or_else(|| object.get("expires"))
        .and_then(value_as_i64)
        .map(normalize_unix_millis);
    let source = object
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("discovered_external")
        .to_string();
    Some(AnthropicOAuthImport {
        state: AnthropicOAuthState {
            access_token,
            refresh_token,
            expires_at_ms,
        },
        source_path: path.to_path_buf(),
        source,
    })
}

fn load_anthropic_oauth_import_from_store(path: &Path) -> Option<AnthropicOAuthImport> {
    let value = read_provider_auth_state_from_store_path(path, "anthropic")?;
    let object = value.as_object()?;
    let access_token = object
        .get("access_token")
        .or_else(|| object.get("api_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let refresh_token = object
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_at_ms = object
        .get("expires_at_ms")
        .or_else(|| object.get("expires"))
        .and_then(value_as_i64)
        .map(normalize_unix_millis);
    let source = object
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("hermes_pkce")
        .to_string();
    Some(AnthropicOAuthImport {
        state: AnthropicOAuthState {
            access_token,
            refresh_token,
            expires_at_ms,
        },
        source_path: path.to_path_buf(),
        source,
    })
}

pub fn discover_existing_anthropic_oauth() -> Result<Option<AnthropicOAuthImport>, AgentError> {
    discover_existing_anthropic_oauth_with_keychain(load_anthropic_oauth_import_from_keychain())
}

fn discover_existing_anthropic_oauth_with_keychain(
    keychain_import: Option<AnthropicOAuthImport>,
) -> Result<Option<AnthropicOAuthImport>, AgentError> {
    Ok(keychain_import
        .or_else(|| {
            anthropic_oauth_discovery_paths()
                .into_iter()
                .find_map(|path| load_anthropic_oauth_import_from_path(&path))
        })
        .or_else(|| {
            hermes_auth_store_discovery_paths()
                .into_iter()
                .find_map(|path| load_anthropic_oauth_import_from_store(&path))
        }))
}

fn nous_oauth_discovery_paths() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("HERMES_NOUS_OAUTH_FILE") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    if let Some(home) = crate::login_home() {
        candidates.push(home.join(".hermes").join(".nous_oauth.json"));
    }
    existing_unique_paths(candidates)
}

fn parse_nous_oauth_state(value: Value) -> Option<NousAuthState> {
    let mut state: NousAuthState = serde_json::from_value(value).ok()?;
    state.runtime_api_key()?;
    // A stored URL may predate the allowlist or come from another tool's file; one outside it
    // heals to the operator's setting or the default instead of receiving a token.
    state.inference_base_url = trusted_nous_inference_url(&state.inference_base_url)
        .unwrap_or_else(default_nous_inference_url);
    state.portal_base_url =
        trusted_nous_portal_url(&state.portal_base_url).unwrap_or_else(default_nous_portal_url);
    Some(state)
}

/// The operator's `NOUS_INFERENCE_BASE_URL`, else the production inference URL.
fn default_nous_inference_url() -> String {
    env_or_default("NOUS_INFERENCE_BASE_URL", DEFAULT_NOUS_INFERENCE_URL)
        .trim_end_matches('/')
        .to_string()
}

/// The operator's `HERMES_PORTAL_BASE_URL` or `NOUS_PORTAL_BASE_URL`, else the production Portal.
fn default_nous_portal_url() -> String {
    env_or_default(
        "HERMES_PORTAL_BASE_URL",
        &env_or_default("NOUS_PORTAL_BASE_URL", DEFAULT_NOUS_PORTAL_URL),
    )
    .trim_end_matches('/')
    .to_string()
}

fn nous_auth_state_is_runtime_viable(state: &NousAuthState) -> bool {
    if state
        .refresh_token
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
    {
        return true;
    }
    nous_invoke_jwt_status(
        &state.access_token,
        state.scope.as_deref(),
        state.expires_at.as_deref(),
        state.trusted_obtained_at(),
        NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
    )
    .is_none()
}

pub fn read_nous_auth_state() -> Result<Option<NousAuthState>, AgentError> {
    if let Some(raw_state) = read_provider_auth_state("nous")? {
        if let Some(state) = parse_nous_oauth_state(raw_state) {
            return Ok(Some(state));
        }
    }
    Ok(discover_existing_nous_oauth()?.map(|imported| imported.state))
}

pub fn read_valid_nous_auth_state() -> Result<Option<NousAuthState>, AgentError> {
    Ok(read_nous_auth_state()?.filter(nous_auth_state_is_runtime_viable))
}

fn load_nous_oauth_import_from_path(path: &Path) -> Option<NousOAuthImport> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    register_credential_json("nous_oauth_file", &parsed);
    let state = parse_nous_oauth_state(parsed)?;
    Some(NousOAuthImport {
        state,
        source_path: path.to_path_buf(),
    })
}

fn load_nous_oauth_import_from_store(path: &Path) -> Option<NousOAuthImport> {
    let value = read_provider_auth_state_from_store_path(path, "nous")?;
    let state = parse_nous_oauth_state(value)?;
    Some(NousOAuthImport {
        state,
        source_path: path.to_path_buf(),
    })
}

pub fn discover_existing_nous_oauth() -> Result<Option<NousOAuthImport>, AgentError> {
    Ok(nous_oauth_discovery_paths()
        .into_iter()
        .find_map(|path| load_nous_oauth_import_from_path(&path))
        .or_else(|| {
            hermes_auth_store_discovery_paths()
                .into_iter()
                .find_map(|path| load_nous_oauth_import_from_store(&path))
        }))
}

fn parse_iso_timestamp_utc(raw: &str) -> Option<Timestamp> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if let Some(without_z) = trimmed.strip_suffix('Z') {
        format!("{without_z}+00:00")
    } else {
        trimmed.to_string()
    };
    if let Some(dt) = hermes_core::time::parse_rfc3339(&normalized) {
        return Some(dt);
    }
    jiff::civil::DateTime::strptime("%Y-%m-%dT%H:%M:%S", trimmed)
        .and_then(|naive| naive.to_zoned(jiff::tz::TimeZone::UTC))
        .map(|dt| dt.timestamp())
        .ok()
}

fn timestamp_is_expiring(expires_at: Option<&str>, skew_seconds: i64) -> bool {
    let Some(raw) = expires_at else {
        return true;
    };
    let Some(parsed) = parse_iso_timestamp_utc(raw) else {
        return true;
    };
    let remaining = parsed.duration_since(Timestamp::now()).as_secs();
    remaining <= skew_seconds.max(0)
}

/// A Nous access token's stored expiry, issued at `now`. A lifetime that ends
/// past year 9999 is refused: kept, it would read as never expiring.
fn nous_access_expires_at(now: Timestamp, expires_in: i64) -> Result<String, AgentError> {
    hermes_core::time::checked_plus_secs(now, expires_in)
        .map(|at| format!("{at:.0}"))
        .ok_or_else(|| {
            AgentError::AuthFailed(format!("Nous expires_in {expires_in} is out of range"))
        })
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    let payload = token.trim().split('.').nth(1)?;
    let decoded = BASE64_URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| BASE64_URL_SAFE.decode(payload))
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn collect_scope_values(scopes: &mut HashSet<String>, value: Option<&Value>) {
    match value {
        Some(Value::String(raw)) => {
            for part in raw.replace(',', " ").split_whitespace() {
                let cleaned = part.trim();
                if !cleaned.is_empty() {
                    scopes.insert(cleaned.to_string());
                }
            }
        }
        Some(Value::Array(values)) => {
            for item in values {
                collect_scope_values(scopes, Some(item));
            }
        }
        _ => {}
    }
}

fn collect_scope_string(scopes: &mut HashSet<String>, value: Option<&str>) {
    if let Some(raw) = value {
        collect_scope_values(scopes, Some(&Value::String(raw.to_string())));
    }
}

const MAX_OBTAINED_AT_FUTURE_SKEW_SECONDS: i64 = 5;

fn timestamp_from_epoch_secs(secs: f64) -> Option<Timestamp> {
    let whole = secs.floor();
    let nanos = ((secs - whole) * 1_000_000_000.0).round() as i64;
    Timestamp::from_second(whole as i64)
        .ok()?
        .checked_add(jiff::SignedDuration::from_nanos(nanos))
        .ok()
}

enum NousJwtDeadline {
    At(Timestamp),
    Expired,
    Unavailable,
}

fn trusted_arrival_timestamp(obtained_at: Option<&str>, now: Timestamp) -> Option<Timestamp> {
    let received = obtained_at.and_then(parse_iso_timestamp_utc)?;
    if received.duration_since(now)
        > jiff::SignedDuration::from_secs(MAX_OBTAINED_AT_FUTURE_SKEW_SECONDS)
    {
        return None;
    }
    Some(received)
}

/// Local-clock deadline for a Nous JWT, or [`NousJwtDeadline::Unavailable`] when
/// `exp` is absent or above `Timestamp::MAX`.
///
/// `exp` uses the issuer's clock; when the token carries `iat` (`exp > iat`) and trusted
/// arrival (`obtained_at`, within 5 s of now) is known, deadline is arrival plus issued lifetime.
/// When arrival is unknown or untrusted, any valid stored `fallback_expires_at` caps `exp`
/// (`min(exp, stored)`) so behind-clock tokens keep their tighter local bound.
/// Non-positive lifetimes (`exp <= iat`), pre-`Timestamp::MIN` expiries, and unparseable
/// stored bounds on unknown-arrival tokens return [`NousJwtDeadline::Expired`].
fn nous_jwt_deadline(
    claims: &Value,
    fallback_expires_at: Option<&str>,
    obtained_at: Option<&str>,
) -> NousJwtDeadline {
    let Some(exp_secs) = claims.get("exp").and_then(Value::as_f64) else {
        return NousJwtDeadline::Unavailable;
    };
    let iat_secs = claims.get("iat").and_then(Value::as_f64);
    if iat_secs.is_some_and(|iat| exp_secs <= iat) {
        return NousJwtDeadline::Expired;
    }
    let Some(exp) = timestamp_from_epoch_secs(exp_secs) else {
        return if exp_secs < 0.0 {
            NousJwtDeadline::Expired
        } else {
            NousJwtDeadline::Unavailable
        };
    };
    let now = Timestamp::now();
    if let Some(received) = trusted_arrival_timestamp(obtained_at, now) {
        if let Some(skewed) = iat_secs.and_then(|iat| {
            let lifetime = Duration::try_from_secs_f64(exp_secs - iat).ok()?;
            let delta = jiff::SignedDuration::try_from(lifetime).ok()?;
            received.checked_add(delta).ok()
        }) {
            return NousJwtDeadline::At(skewed);
        }
        return NousJwtDeadline::At(exp);
    }
    if let Some(raw_stored) = fallback_expires_at.map(str::trim).filter(|v| !v.is_empty()) {
        let Some(stored) = parse_iso_timestamp_utc(raw_stored) else {
            return NousJwtDeadline::Expired;
        };
        return NousJwtDeadline::At(exp.min(stored));
    }
    NousJwtDeadline::At(exp)
}

fn nous_invoke_jwt_status(
    token: &str,
    scope: Option<&str>,
    expires_at: Option<&str>,
    obtained_at: Option<&str>,
    min_ttl_seconds: i64,
) -> Option<&'static str> {
    let Some(claims) = decode_jwt_claims(token) else {
        return Some("access_token_not_jwt");
    };
    let mut scopes = HashSet::new();
    collect_scope_string(&mut scopes, scope);
    collect_scope_values(&mut scopes, claims.get("scope"));
    collect_scope_values(&mut scopes, claims.get("scp"));
    if !scopes.contains(NOUS_INFERENCE_INVOKE_SCOPE) {
        return Some("missing_inference_invoke_scope");
    }

    let skew = min_ttl_seconds.max(0);
    match nous_jwt_deadline(&claims, expires_at, obtained_at) {
        NousJwtDeadline::At(deadline) => {
            if deadline.duration_since(Timestamp::now()).as_secs() <= skew {
                return Some("invoke_jwt_expiring");
            }
            return None;
        }
        NousJwtDeadline::Expired => return Some("invoke_jwt_expiring"),
        NousJwtDeadline::Unavailable => {}
    }
    if timestamp_is_expiring(expires_at, skew) {
        return Some("invoke_jwt_expiry_unknown_or_expiring");
    }
    None
}

#[cfg(test)]
fn nous_invoke_jwt_is_usable(
    token: &str,
    scope: Option<&str>,
    expires_at: Option<&str>,
    obtained_at: Option<&str>,
    min_ttl_seconds: i64,
) -> bool {
    if token.trim().is_empty() {
        return false;
    }
    nous_invoke_jwt_status(token, scope, expires_at, obtained_at, min_ttl_seconds).is_none()
}

fn nous_jwt_expires_at(
    token: &str,
    fallback_expires_at: Option<&str>,
    obtained_at: Option<&str>,
) -> Option<String> {
    match decode_jwt_claims(token)
        .map(|claims| nous_jwt_deadline(&claims, fallback_expires_at, obtained_at))
    {
        Some(NousJwtDeadline::At(deadline)) => return Some(format!("{deadline:.0}")),
        Some(NousJwtDeadline::Expired) => return None,
        Some(NousJwtDeadline::Unavailable) | None => {}
    }
    fallback_expires_at
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn set_nous_agent_key_from_invoke_jwt(state: &mut NousAuthState) {
    let access_token = state.access_token.trim().to_string();
    if access_token.is_empty() {
        return;
    }
    let reused_obtained_at = state
        .agent_key_obtained_at
        .as_deref()
        .filter(|_| state.agent_key.as_deref() == Some(access_token.as_str()))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let access_obtained = state.trusted_obtained_at();
    let obtained_at = reused_obtained_at
        .or_else(|| access_obtained.map(str::to_string))
        .unwrap_or_else(|| format!("{:.0}", Timestamp::now()));

    let expires_at =
        nous_jwt_expires_at(&access_token, state.expires_at.as_deref(), access_obtained);
    let expires_in = expires_at
        .as_deref()
        .and_then(parse_iso_timestamp_utc)
        .map(|dt| dt.duration_since(Timestamp::now()).as_secs().max(0))
        .or(state.expires_in);

    if let Some(value) = expires_at.clone() {
        state.expires_at = Some(value);
        state.expires_in = expires_in;
    }
    state.agent_key = Some(access_token);
    state.agent_key_id = None;
    state.agent_key_expires_at = expires_at;
    state.agent_key_expires_in = expires_in;
    state.agent_key_reused = Some(false);
    state.agent_key_obtained_at = Some(obtained_at);
}

pub fn nous_auth_state_from_runtime_token(
    access_token: &str,
    refresh_token: Option<String>,
    token_type: Option<&str>,
    scope: Option<String>,
    expires_at: Option<String>,
) -> Result<NousAuthState, AgentError> {
    let access_token = access_token.trim().to_string();
    let scope = scope
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_NOUS_SCOPE.to_string());
    let expires_at = expires_at
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if expires_at
        .as_deref()
        .is_some_and(|exp| timestamp_is_expiring(Some(exp), NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS))
    {
        return Err(AgentError::AuthFailed(
            "Nous Portal access token is not a usable inference JWT (invoke_jwt_expiring). Re-authenticate with: hermes auth add nous"
                .into(),
        ));
    }
    let mut state = NousAuthState {
        portal_base_url: env_or_default("NOUS_PORTAL_BASE_URL", DEFAULT_NOUS_PORTAL_URL)
            .trim_end_matches('/')
            .to_string(),
        inference_base_url: env_or_default("NOUS_INFERENCE_BASE_URL", DEFAULT_NOUS_INFERENCE_URL)
            .trim_end_matches('/')
            .to_string(),
        client_id: DEFAULT_NOUS_CLIENT_ID.to_string(),
        scope: Some(scope),
        token_type: token_type
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Bearer")
            .to_string(),
        access_token,
        refresh_token,
        // Arrival time of a pre-existing runtime/vault token is unknown; leave empty and untrusted
        // so `nous_jwt_deadline` judges `exp` and any stricter `expires_at` directly.
        obtained_at: String::new(),
        obtained_at_trusted: false,
        expires_at,
        expires_in: None,
        agent_key: None,
        agent_key_id: None,
        agent_key_expires_at: None,
        agent_key_expires_in: None,
        agent_key_reused: None,
        agent_key_obtained_at: None,
    };
    assert_nous_invoke_jwt_usable(&state, None, NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS)?;
    set_nous_agent_key_from_invoke_jwt(&mut state);
    Ok(state)
}

fn assert_nous_invoke_jwt_usable(
    state: &NousAuthState,
    access_token: Option<&str>,
    min_ttl_seconds: i64,
) -> Result<(), AgentError> {
    let token = access_token.unwrap_or(state.access_token.as_str()).trim();
    let reason = if token.is_empty() {
        Some("access_token_not_jwt")
    } else {
        nous_invoke_jwt_status(
            token,
            state.scope.as_deref(),
            state.expires_at.as_deref(),
            state.trusted_obtained_at(),
            min_ttl_seconds,
        )
    };
    if let Some(reason) = reason {
        return Err(AgentError::AuthFailed(format!(
            "Nous Portal access token is not a usable inference JWT ({reason}). Re-authenticate with: hermes auth add nous"
        )));
    }
    Ok(())
}

#[cfg(test)]
async fn refresh_nous_access_token(
    state: &mut NousAuthState,
    client: &reqwest::Client,
) -> Result<(), AgentError> {
    refresh_nous_access_token_in(state, client, &auth_json_path(), None).await
}

async fn refresh_nous_access_token_in(
    state: &mut NousAuthState,
    client: &reqwest::Client,
    store: &Path,
    refresh_lock: Option<&std::sync::Arc<std::fs::File>>,
) -> Result<(), AgentError> {
    let refresh_token = state
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AgentError::AuthFailed(
                "Session expired and no refresh token is available for Nous OAuth.".into(),
            )
        })?
        .to_string();
    let client_id = if state.client_id.trim().is_empty() {
        DEFAULT_NOUS_CLIENT_ID.to_string()
    } else {
        state.client_id.trim().to_string()
    };
    let portal_base_url = state.portal_base_url.trim_end_matches('/').to_string();
    probe_auth_store_write(store)?;

    let response = client
        .post(format!("{portal_base_url}/api/oauth/token"))
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", client_id.as_str()),
        ])
        .send()
        .await
        .map_err(|e| AgentError::AuthFailed(format!("Nous OAuth refresh failed: {}", e)))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| AgentError::AuthFailed(format!("Nous OAuth refresh read failed: {}", e)))?;
    if !status.is_success() {
        let detail = extract_error_message(&body).unwrap_or(body);
        return Err(AgentError::AuthFailed(format!(
            "Nous OAuth refresh failed ({}): {}",
            status, detail
        )));
    }
    let raw: Value = serde_json::from_str(&body)
        .map_err(|e| AgentError::AuthFailed(format!("invalid Nous refresh response: {}", e)))?;

    // The Portal has spent the old single-use refresh token: save its replacement before anything
    // below can fail, including a field of an unexpected type, or the next refresh replays a spent
    // token and the user is signed out.
    let rotated = raw
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if rotated.is_some() {
        state.refresh_token = rotated.clone();
        save_nous_auth_state_while_refreshing(store.to_path_buf(), state, refresh_lock.cloned())
            .await?;
    }
    let payload: NousTokenResponse = serde_json::from_value(raw)
        .map_err(|e| AgentError::AuthFailed(format!("invalid Nous refresh response: {}", e)))?;

    let access_token = payload
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AgentError::AuthFailed("Nous OAuth refresh response missing access_token".into())
        })?
        .to_string();

    let now = Timestamp::now();
    // A lifetime out of range reads as absent, as a missing or non-integer one does, so the
    // access JWT's own `exp` bounds it; failing here would discard the refreshed tokens.
    let access_expires_at = payload
        .expires_in
        .filter(|v| *v > 0)
        .and_then(|secs| nous_access_expires_at(now, secs).ok());
    let access_expires_in = payload.expires_in.filter(|_| access_expires_at.is_some());

    state.access_token = access_token;
    state.refresh_token = rotated.or(Some(refresh_token));
    state.token_type = payload.token_type.unwrap_or_else(|| "Bearer".to_string());
    state.scope = payload.scope.or_else(|| state.scope.clone());
    state.obtained_at = format!("{now:.0}");
    state.obtained_at_trusted = true;
    state.expires_in = access_expires_in;
    state.expires_at = access_expires_at;
    if let Some(inference_url) = payload
        .inference_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state.inference_base_url =
            trusted_nous_inference_url(inference_url).unwrap_or_else(default_nous_inference_url);
    }
    state.portal_base_url = portal_base_url;
    state.client_id = client_id;
    Ok(())
}

fn require_nous_runtime_api_key(state: &NousAuthState) -> Result<String, AgentError> {
    state.runtime_api_key().ok_or_else(|| {
        AgentError::AuthFailed(
            "Failed to resolve a Nous runtime API key. Re-run `hermes portal`.".into(),
        )
    })
}

pub async fn resolve_nous_runtime_credentials(
    force_refresh: bool,
    refresh_if_expiring: bool,
    refresh_skew_seconds: i64,
    _min_key_ttl_seconds: u32,
) -> Result<NousRuntimeCredentials, AgentError> {
    // Held through the read, the exchange and the saves, so callers in this and other processes
    // spend each single-use refresh token once and read the one a peer has just saved, whilst
    // keeping `auth.json.lock` free for unrelated provider saves during the HTTP request.
    let store = auth_json_path();
    let refresh_lock = std::sync::Arc::new(acquire_nous_refresh_lock_async(&store).await?);
    let mut state = read_nous_auth_state()?.ok_or_else(|| {
        AgentError::AuthFailed("Hermes is not logged into Nous Portal. Run `hermes portal`.".into())
    })?;

    if state.client_id.trim().is_empty() {
        state.client_id = DEFAULT_NOUS_CLIENT_ID.to_string();
    }
    if state
        .scope
        .as_deref()
        .map(str::trim)
        .is_none_or(|v| v.is_empty())
    {
        state.scope = Some(DEFAULT_NOUS_SCOPE.to_string());
    }

    let timeout = default_http_timeout_seconds(15.0, 15.0);
    let client = reqwest::Client::builder()
        .user_agent(format!("reformed-agent/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs_f64(timeout))
        .build()
        .map_err(|e| AgentError::Io(format!("build Nous OAuth client: {}", e)))?;

    let invoke_jwt_status = nous_invoke_jwt_status(
        &state.access_token,
        state.scope.as_deref(),
        state.expires_at.as_deref(),
        state.trusted_obtained_at(),
        refresh_skew_seconds,
    );
    let should_refresh_access =
        force_refresh || (refresh_if_expiring && invoke_jwt_status.is_some());
    if should_refresh_access {
        if state
            .refresh_token
            .as_deref()
            .map(str::trim)
            .is_none_or(|v| v.is_empty())
        {
            let reason = if force_refresh {
                "force_refresh"
            } else {
                invoke_jwt_status.unwrap_or("access_unusable")
            };
            return Err(AgentError::AuthFailed(format!(
                "Nous Portal access token is not a usable inference JWT ({reason}) and no refresh token is available. Re-authenticate with: hermes auth add nous"
            )));
        }
        refresh_nous_access_token_in(&mut state, &client, &store, Some(&refresh_lock)).await?;
    }
    assert_nous_invoke_jwt_usable(&state, None, refresh_skew_seconds)?;
    set_nous_agent_key_from_invoke_jwt(&mut state);

    let _ = save_nous_auth_state_while_refreshing(store, &state, Some(refresh_lock)).await?;

    let api_key = require_nous_runtime_api_key(&state)?;
    let expires_at = state
        .agent_key_expires_at
        .clone()
        .or_else(|| state.expires_at.clone());
    let expires_in = expires_at
        .as_deref()
        .and_then(parse_iso_timestamp_utc)
        .map(|dt| dt.duration_since(Timestamp::now()).as_secs().max(0))
        .or(state.agent_key_expires_in)
        .or(state.expires_in);

    Ok(NousRuntimeCredentials {
        provider: "nous".to_string(),
        base_url: state.inference_base_url,
        api_key,
        key_id: state.agent_key_id,
        expires_at,
        expires_in,
        source: NOUS_AUTH_PATH_INVOKE_JWT.to_string(),
        refresh_token: state.refresh_token,
        token_type: state.token_type,
        scope: state.scope,
    })
}

include!("auth/provider_oauth.rs");

#[cfg(test)]
mod tests;

#[cfg(test)]
mod durability_tests;

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "auth_coverage_gen.rs"]
mod coverage_gen_auth;
