//! Unified auth module: PKCE helpers, token store, and refresh manager.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo,
        clippy::unreachable
    )
)]

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use hermes_core::time::{checked_plus_secs, now_plus_secs};
use hermes_core::AgentError;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use url::{form_urlencoded, Host, Url};

pub mod credential_view;
pub mod grants;
mod store_key;

pub use credential_view::{CredentialView, RedactedSecret};
pub use grants::{AuthGrant, DelegateRequest, GrantError, GrantScope};

const TOKEN_STORE_ENVELOPE_VERSION: u8 = 1;
const TOKEN_STORE_KEY_BYTES: usize = 32;
const TOKEN_STORE_NONCE_BYTES: usize = 12;
const TOKEN_STORE_KEY_ENV: &str = "HERMES_TOKEN_STORE_KEY_B64";

type TokenCache = HashMap<String, OAuthCredential>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthCredential {
    pub provider: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub scope: Option<String>,
    #[serde(default, with = "hermes_core::time::serde_utc::option")]
    pub expires_at: Option<Timestamp>,
}

impl OAuthCredential {
    pub fn is_expired(&self, leeway_secs: i64) -> bool {
        match self.expires_at {
            Some(exp) => now_plus_secs(leeway_secs) >= exp,
            None => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenStoreEnvelope {
    version: u8,
    nonce_b64: String,
    ciphertext_b64: String,
}

#[derive(Debug, Clone)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

pub fn generate_pkce_pair() -> PkcePair {
    let verifier = uuid::Uuid::new_v4().to_string().replace('-', "");
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    PkcePair {
        verifier,
        challenge,
    }
}

#[derive(Clone)]
pub struct FileTokenStore {
    path: PathBuf,
    key: Arc<[u8; TOKEN_STORE_KEY_BYTES]>,
    cache: Arc<RwLock<TokenCache>>,
}

impl FileTokenStore {
    /// Opens the store at `path`. Its sealing key lives in the operating system's credential
    /// store where one is usable, otherwise in an owner-only key file beside it (`<store>.key`).
    pub async fn new(path: impl AsRef<Path>) -> Result<Self, AgentError> {
        Self::open(path.as_ref(), store_key::platform_vault()).await
    }

    async fn open(
        path: &Path,
        vault: Option<Arc<dyn store_key::KeyVault>>,
    ) -> Result<Self, AgentError> {
        let path = path.to_path_buf();
        let key = store_key::load(&path, vault).await?;
        let (initial, migrate_legacy) = load_token_cache(&path, &key).await?;
        register_secrets(&initial);
        let store = Self {
            path,
            key: Arc::new(key),
            cache: Arc::new(RwLock::new(initial)),
        };
        if migrate_legacy {
            // Rewrite legacy plaintext content to encrypted envelope format.
            store.update(|_| {}).await?;
        }
        Ok(store)
    }

    pub async fn get(&self, provider: &str) -> Option<OAuthCredential> {
        self.cache.read().await.get(provider).cloned()
    }

    pub async fn upsert(&self, credential: OAuthCredential) -> Result<(), AgentError> {
        self.update(|cache| {
            cache.insert(credential.provider.clone(), credential);
        })
        .await
    }

    pub async fn remove(&self, provider: &str) -> Result<(), AgentError> {
        self.update(|cache| {
            cache.remove(provider);
        })
        .await
    }

    /// Applies `change` to the store as it is on disk now and writes it, holding the lock file
    /// the agent's OAuth refresh takes (`tokens.json.lock` beside the resolved store), so a token
    /// another process saved since this store was opened is kept.
    async fn update(&self, change: impl FnOnce(&mut TokenCache)) -> Result<(), AgentError> {
        let _lock = lock_store_file(&self.path).await?;
        let (mut current, _) = load_token_cache(&self.path, &self.key).await?;
        change(&mut current);
        register_secrets(&current);
        *self.cache.write().await = current;
        self.flush().await
    }

    pub async fn list_providers(&self) -> Vec<String> {
        let mut providers: Vec<String> = self.cache.read().await.keys().cloned().collect();
        providers.sort();
        providers
    }

    async fn flush(&self) -> Result<(), AgentError> {
        let content = {
            let cache = self.cache.read().await;
            let envelope = encrypt_token_cache(&self.key, &cache)?;
            serde_json::to_vec_pretty(&envelope).map_err(|e| AgentError::Config(e.to_string()))?
        };
        write_file_private(&self.path, &content).await
    }
}

/// Registers every token in `cache` for exact-value masking, so a token
/// shows up masked in tool output and errors whatever its shape.
fn register_secrets(cache: &TokenCache) {
    if let Ok(value) = serde_json::to_value(cache) {
        hermes_core::secret_values::register_credential_json("auth.tokens", &value);
    }
}

/// Creates the store directory and takes an exclusive lock on `<resolved store>.lock`.
pub async fn lock_store_file(path: &Path) -> Result<std::fs::File, AgentError> {
    // An explicit sealing key skips key file creation, so the first write may
    // still need the directory. Never create the target of a dangling link.
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let target = tokio::fs::canonicalize(path)
        .await
        .unwrap_or_else(|_| path.to_path_buf());
    lock_resolved_store(&target)
        .await
        .map_err(|e| AgentError::Io(format!("cannot lock the token store: {e}")))
}

/// Waits for an exclusive lock on `<store>.lock`, where `store` is the token
/// store's resolved path, and holds it until the file drops. The CLI login
/// and the agent's OAuth refresh both lock here.
pub async fn lock_resolved_store(store: &Path) -> std::io::Result<std::fs::File> {
    let mut lock_path = store.as_os_str().to_os_string();
    lock_path.push(".lock");
    tokio::task::spawn_blocking(move || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock()?;
        Ok::<_, std::io::Error>(file)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Fails with the error a save of `path` would hit (unwritable folder, full
/// disk) by staging the current file's size plus room for new tokens beside
/// it, so a single-use refresh token is never spent without room to save its
/// successor. A preflight, not a guarantee: the disk can still fill before
/// the save. A missing folder passes, as the save creates it. A linked store
/// is probed where the save writes: beside the link's target.
fn probe_target_dir(target: &Path) -> Option<&Path> {
    let parent = target.parent()?;
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    dir.exists().then_some(dir)
}

pub fn probe_auth_store_write(path: &Path) -> Result<(), AgentError> {
    let refused = |e: std::io::Error| {
        AgentError::Io(format!("cannot stage a write for {}: {e}", path.display()))
    };
    let target = hermes_config::resolve_credential_link_target(path).map_err(refused)?;
    hermes_config::check_owner_only_hard_links(path, &target).map_err(refused)?;
    let Some(dir) = probe_target_dir(&target) else {
        return Ok(());
    };
    const CHUNK: [u8; 8192] = [0; 8192];
    let mut remaining = std::fs::metadata(&target)
        .map_or(0, |meta| meta.len())
        .saturating_add(4096);
    tempfile::NamedTempFile::new_in(dir)
        .and_then(|mut staged| {
            while remaining > 0 {
                let n = remaining.min(CHUNK.len() as u64) as usize;
                staged.write_all(&CHUNK[..n])?;
                remaining -= n as u64;
            }
            staged.as_file().sync_all()
        })
        .map_err(refused)
}

async fn load_token_cache(
    path: &Path,
    key: &[u8; TOKEN_STORE_KEY_BYTES],
) -> Result<(TokenCache, bool), AgentError> {
    if !tokio::fs::try_exists(path)
        .await
        .map_err(|e| AgentError::Io(e.to_string()))?
    {
        return Ok((HashMap::new(), false));
    }
    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| AgentError::Io(e.to_string()))?;
    if raw.trim().is_empty() {
        return Ok((HashMap::new(), false));
    }

    if let Ok(envelope) = serde_json::from_str::<TokenStoreEnvelope>(&raw) {
        let cache = decrypt_token_cache(key, &envelope)?;
        return Ok((cache, false));
    }

    // serde's own message would quote a token it could not use.
    let legacy: TokenCache = serde_json::from_str(&raw)
        .map_err(|e| AgentError::Config(hermes_core::secret_values::json_error_at(&e)))?;
    let display_path = path.display();
    tracing::warn!(path = %display_path, "Legacy plaintext token store detected; migrating to encrypted format");
    Ok((legacy, true))
}

fn encrypt_token_cache(
    key: &[u8; TOKEN_STORE_KEY_BYTES],
    cache: &TokenCache,
) -> Result<TokenStoreEnvelope, AgentError> {
    let plaintext = serde_json::to_vec(cache).map_err(|e| AgentError::Config(e.to_string()))?;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| AgentError::Config(e.to_string()))?;
    let nonce_bytes: [u8; TOKEN_STORE_NONCE_BYTES] = rand::random();
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_ref())
        .map_err(|_| AgentError::AuthFailed("failed to encrypt token store".into()))?;
    Ok(TokenStoreEnvelope {
        version: TOKEN_STORE_ENVELOPE_VERSION,
        nonce_b64: base64::engine::general_purpose::STANDARD.encode(nonce_bytes),
        ciphertext_b64: base64::engine::general_purpose::STANDARD.encode(ciphertext),
    })
}

fn decrypt_token_cache(
    key: &[u8; TOKEN_STORE_KEY_BYTES],
    envelope: &TokenStoreEnvelope,
) -> Result<TokenCache, AgentError> {
    if envelope.version != TOKEN_STORE_ENVELOPE_VERSION {
        return Err(AgentError::Config(format!(
            "unsupported token store envelope version: {}",
            envelope.version
        )));
    }
    let nonce = base64::engine::general_purpose::STANDARD
        .decode(envelope.nonce_b64.trim())
        .map_err(|e| AgentError::Config(format!("invalid token store nonce: {}", e)))?;
    if nonce.len() != TOKEN_STORE_NONCE_BYTES {
        return Err(AgentError::Config(format!(
            "invalid token store nonce length: {}",
            nonce.len()
        )));
    }
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(envelope.ciphertext_b64.trim())
        .map_err(|e| AgentError::Config(format!("invalid token store payload: {}", e)))?;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| AgentError::Config(e.to_string()))?;
    let plaintext = cipher
        .decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
        .map_err(|_| AgentError::AuthFailed("failed to decrypt token store".into()))?;
    serde_json::from_slice::<TokenCache>(&plaintext)
        .map_err(|e| AgentError::Config(hermes_core::secret_values::json_error_at(&e)))
}

fn decode_store_key(encoded: &str) -> Result<[u8; TOKEN_STORE_KEY_BYTES], AgentError> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| AgentError::Config(format!("invalid {}: {}", TOKEN_STORE_KEY_ENV, e)))?;
    if decoded.len() != TOKEN_STORE_KEY_BYTES {
        return Err(AgentError::Config(format!(
            "{} must decode to exactly {} bytes (got {})",
            TOKEN_STORE_KEY_ENV,
            TOKEN_STORE_KEY_BYTES,
            decoded.len()
        )));
    }
    let mut key = [0u8; TOKEN_STORE_KEY_BYTES];
    key.copy_from_slice(&decoded);
    Ok(key)
}

/// Atomically replaces the file at `path`, preserving any symbolic link to it.
/// On Unix the staged file is created with owner-only permissions.
pub async fn write_file_private(path: &Path, content: &[u8]) -> Result<(), AgentError> {
    let owned_path = path.to_path_buf();
    let owned_content = content.to_vec();
    tokio::task::spawn_blocking(move || {
        hermes_config::atomic_write_owner_only(&owned_path, &owned_content)
    })
    .await
    .map_err(|e| AgentError::Io(e.to_string()))?
    .map_err(|e| AgentError::Io(e.to_string()))
}

#[cfg(all(test, unix))]
fn private_create_new_options() -> tokio::fs::OpenOptions {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    options.mode(0o600);
    options
}

pub type RefreshHandler = Arc<
    dyn Fn(
            String,
            String,
        ) -> futures::future::BoxFuture<'static, Result<OAuthCredential, AgentError>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct AuthManager {
    store: FileTokenStore,
    refresh_handlers: Arc<RwLock<HashMap<String, RefreshHandler>>>,
}

impl AuthManager {
    pub fn new(store: FileTokenStore) -> Self {
        Self {
            store,
            refresh_handlers: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn register_refresh_handler(&self, provider: &str, handler: RefreshHandler) {
        self.refresh_handlers
            .write()
            .await
            .insert(provider.to_string(), handler);
    }

    pub async fn save_credential(&self, credential: OAuthCredential) -> Result<(), AgentError> {
        self.store.upsert(credential).await
    }

    pub async fn get_access_token(&self, provider: &str) -> Result<Option<String>, AgentError> {
        let Some(mut credential) = self.store.get(provider).await else {
            return Ok(None);
        };

        if credential.is_expired(30) {
            let Some(refresh_token) = credential.refresh_token.clone() else {
                return Ok(None);
            };
            let handler = self
                .refresh_handlers
                .read()
                .await
                .get(provider)
                .cloned()
                .ok_or_else(|| {
                    AgentError::AuthFailed(format!("no refresh handler for {}", provider))
                })?;
            credential = handler(provider.to_string(), refresh_token).await?;
            self.store.upsert(credential.clone()).await?;
        }

        Ok(Some(credential.access_token))
    }
}

/// OAuth2 authorization server metadata plus public client id (PKCE public client).
#[derive(Debug, Clone)]
pub struct OAuth2Endpoints {
    pub authorize_url: String,
    /// Final HTTPS token endpoint. Numeric HTTP loopback addresses are allowed for local use.
    pub token_url: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub client_secret: Option<String>,
    pub client_auth_method: OAuth2ClientAuthMethod,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OAuth2ClientAuthMethod {
    #[default]
    ClientSecretBasic,
    ClientSecretPost,
}

/// Build the browser `authorization_url` (code challenge S256 + state CSRF token).
pub fn build_authorization_url(
    endpoints: &OAuth2Endpoints,
    pkce: &PkcePair,
    state: &str,
) -> Result<String, AgentError> {
    let mut url = Url::parse(&endpoints.authorize_url)
        .map_err(|e| AgentError::Config(format!("invalid authorize_url: {}", e)))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("response_type", "code");
        q.append_pair("client_id", &endpoints.client_id);
        q.append_pair("redirect_uri", &endpoints.redirect_uri);
        q.append_pair("code_challenge", &pkce.challenge);
        q.append_pair("code_challenge_method", "S256");
        q.append_pair("state", state);
        if !endpoints.scopes.is_empty() {
            q.append_pair("scope", &endpoints.scopes.join(" "));
        }
    }
    Ok(url.into())
}

#[derive(Debug, Deserialize)]
struct TokenEndpointJson {
    access_token: String,
    #[serde(default)]
    token_type: Option<String>,
    expires_in: Option<i64>,
    refresh_token: Option<String>,
    scope: Option<String>,
}

/// When a token issued now with `expires_in` seconds expires. A lifetime that
/// ends past year 9999 is refused: kept, it would read as never expiring.
fn token_expires_at(expires_in: Option<i64>) -> Result<Option<Timestamp>, AgentError> {
    expires_in
        .map(|secs| {
            checked_plus_secs(Timestamp::now(), secs).ok_or_else(|| {
                AgentError::AuthFailed(format!("token expires_in {secs} is out of range"))
            })
        })
        .transpose()
}

fn oauth_basic_component(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn oauth_client_secret(endpoints: &OAuth2Endpoints) -> Option<&str> {
    endpoints
        .client_secret
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn oauth_token_request(endpoint: &str) -> Result<reqwest::RequestBuilder, AgentError> {
    let url = Url::parse(endpoint)
        .map_err(|_| AgentError::Config("OAuth token endpoint is not a valid URL".into()))?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(AgentError::Config(
            "OAuth token endpoint must omit user information and fragments".into(),
        ));
    }
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    let builder = match url.scheme() {
        "https" if url.host().is_some() => builder,
        "http" if loopback => builder.no_proxy(),
        _ => {
            return Err(AgentError::Config(
                "OAuth token endpoint requires HTTPS or a numeric HTTP loopback address".into(),
            ));
        }
    };
    let client = builder
        .build()
        .map_err(|_| AgentError::Io("Could not initialise the OAuth token client".into()))?;
    Ok(client.post(url).header("Accept", "application/json"))
}

fn apply_oauth_client_auth(
    request: reqwest::RequestBuilder,
    endpoints: &OAuth2Endpoints,
    form: &mut Vec<(&'static str, String)>,
) -> reqwest::RequestBuilder {
    let Some(secret) = oauth_client_secret(endpoints) else {
        return request;
    };
    match endpoints.client_auth_method {
        OAuth2ClientAuthMethod::ClientSecretPost => {
            form.push(("client_secret", secret.to_string()));
            request
        }
        OAuth2ClientAuthMethod::ClientSecretBasic => {
            let userpass = format!(
                "{}:{}",
                oauth_basic_component(&endpoints.client_id),
                oauth_basic_component(secret)
            );
            request.header(
                "Authorization",
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(userpass)
                ),
            )
        }
    }
}

async fn oauth_token_endpoint_error(response: reqwest::Response, operation: &str) -> AgentError {
    let status = response.status().as_u16();
    let detail = match standard_oauth_error_code(response).await {
        Some(code) => format!("{operation} failed (HTTP {status}): {code}"),
        None => format!("{operation} failed (HTTP {status})"),
    };
    AgentError::AuthFailed(detail)
}

async fn standard_oauth_error_code(mut response: reqwest::Response) -> Option<&'static str> {
    const MAX_OAUTH_ERROR_BYTES: usize = 8 * 1024;

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_OAUTH_ERROR_BYTES - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    #[derive(serde::Deserialize)]
    struct TokenEndpointError {
        error: String,
    }
    let error: TokenEndpointError = serde_json::from_slice(&body).ok()?;
    // Keep RFC 6749 codes for recovery decisions without exposing provider text.
    const STANDARD_CODES: [&str; 6] = [
        "invalid_request",
        "invalid_client",
        "invalid_grant",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
    ];
    STANDARD_CODES.into_iter().find(|code| *code == error.error)
}

/// Exchange `authorization_code` + PKCE verifier at `token_url` (RFC 6749, form body).
pub async fn exchange_authorization_code(
    provider_id: &str,
    endpoints: &OAuth2Endpoints,
    code: &str,
    code_verifier: &str,
) -> Result<OAuthCredential, AgentError> {
    let request = oauth_token_request(&endpoints.token_url)?;
    let mut pairs = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code.to_string()),
        ("redirect_uri", endpoints.redirect_uri.clone()),
        ("client_id", endpoints.client_id.clone()),
        ("code_verifier", code_verifier.to_string()),
    ];
    let request = apply_oauth_client_auth(request, endpoints, &mut pairs);
    let resp = request
        .form(&pairs)
        .send()
        .await
        .map_err(|e| AgentError::Io(e.without_url().to_string()))?;

    if !resp.status().is_success() {
        return Err(oauth_token_endpoint_error(resp, "token exchange").await);
    }

    let body: TokenEndpointJson = resp
        .json()
        .await
        .map_err(|e| AgentError::Io(e.to_string()))?;
    let expires_at = token_expires_at(body.expires_in)?;
    Ok(OAuthCredential {
        provider: provider_id.to_string(),
        access_token: body.access_token,
        refresh_token: body.refresh_token,
        token_type: body.token_type.unwrap_or_else(|| "Bearer".to_string()),
        scope: body.scope,
        expires_at,
    })
}

/// Refresh an access token using `refresh_token` (RFC 6749, public client).
pub async fn exchange_refresh_token(
    provider_id: &str,
    endpoints: &OAuth2Endpoints,
    refresh_token: &str,
) -> Result<OAuthCredential, AgentError> {
    let request = oauth_token_request(&endpoints.token_url)?;
    let mut pairs = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.to_string()),
        ("client_id", endpoints.client_id.clone()),
    ];
    let request = apply_oauth_client_auth(request, endpoints, &mut pairs);
    let resp = request
        .form(&pairs)
        .send()
        .await
        .map_err(|e| AgentError::Io(e.without_url().to_string()))?;

    if !resp.status().is_success() {
        return Err(oauth_token_endpoint_error(resp, "token refresh").await);
    }

    let body: TokenEndpointJson = resp
        .json()
        .await
        .map_err(|e| AgentError::Io(e.to_string()))?;
    let expires_at = token_expires_at(body.expires_in)?;
    Ok(OAuthCredential {
        provider: provider_id.to_string(),
        access_token: body.access_token,
        refresh_token: body
            .refresh_token
            .or_else(|| Some(refresh_token.to_string())),
        token_type: body.token_type.unwrap_or_else(|| "Bearer".to_string()),
        scope: body.scope,
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn oauth_token_request_requires_https_or_numeric_loopback() {
        for endpoint in [
            "https://id.example/token?tenant=fixture",
            "http://127.0.0.1:7654/token",
            "http://[::1]:7654/token",
        ] {
            let request = oauth_token_request(endpoint).unwrap().build().unwrap();
            assert_eq!(request.url().as_str(), endpoint);
        }
        for endpoint in [
            "http://id.example/token",
            "http://localhost/token",
            "http://0.0.0.0/token",
            "file:///oauth/token",
            "https://name@id.example/token",
            "https://id.example/token#fragment",
            "unparseable",
        ] {
            assert!(matches!(
                oauth_token_request(endpoint),
                Err(AgentError::Config(_))
            ));
        }
    }

    #[test]
    fn authorization_url_contains_pkce_and_state() {
        let endpoints = OAuth2Endpoints {
            authorize_url: "https://example.com/oauth/authorize".to_string(),
            token_url: "https://example.com/oauth/token".to_string(),
            client_id: "cid".to_string(),
            redirect_uri: "http://127.0.0.1/cb".to_string(),
            scopes: vec!["openid".to_string()],
            client_secret: None,
            client_auth_method: OAuth2ClientAuthMethod::default(),
        };
        let pkce = generate_pkce_pair();
        let url = build_authorization_url(&endpoints, &pkce, "state-xyz").unwrap();
        assert!(url.contains("code_challenge="));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=state-xyz"));
        assert!(url.contains("client_id=cid"));
        assert!(url.contains("scope=openid"));
    }

    #[test]
    fn authorization_url_allows_http_redirect_with_arbitrary_host() {
        let endpoints = OAuth2Endpoints {
            authorize_url: "https://example.com/oauth/authorize".to_string(),
            token_url: "https://example.com/oauth/token".to_string(),
            client_id: "cid".to_string(),
            redirect_uri: "http://hermes.internal:9119/auth/callback".to_string(),
            scopes: vec!["openid".to_string()],
            client_secret: None,
            client_auth_method: OAuth2ClientAuthMethod::default(),
        };
        let pkce = generate_pkce_pair();
        let url = build_authorization_url(&endpoints, &pkce, "state-xyz").unwrap();
        assert!(url.contains("redirect_uri=http%3A%2F%2Fhermes.internal%3A9119%2Fauth%2Fcallback"));
    }

    fn sample_credential(provider: &str, access_token: &str) -> OAuthCredential {
        OAuthCredential {
            provider: provider.to_string(),
            access_token: access_token.to_string(),
            refresh_token: Some("refresh-token".to_string()),
            token_type: "Bearer".to_string(),
            scope: Some("openid".to_string()),
            expires_at: None,
        }
    }

    #[path = "storage_contract_tests.rs"]
    mod storage_contract_tests;

    #[path = "store_key_tests.rs"]
    mod store_key_tests;

    #[path = "store_key_move_tests.rs"]
    mod store_key_move_tests;

    #[path = "store_key_setting_tests.rs"]
    mod store_key_setting_tests;

    #[cfg(unix)]
    #[tokio::test]
    async fn file_token_store_writes_through_a_symlink_and_keeps_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let real = dir.path().join("vault").join("tokens.json");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        let link = dir.path().join("tokens.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let store = FileTokenStore::new(&link).await.unwrap();
        store
            .upsert(sample_credential("openai", "super-secret-token"))
            .await
            .unwrap();

        assert!(link.is_symlink(), "the token store link was replaced");
        let raw = std::fs::read_to_string(&real).unwrap();
        assert!(serde_json::from_str::<TokenStoreEnvelope>(&raw).is_ok());
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn private_write_refuses_a_link_whose_target_folder_is_missing() {
        let dir = tempdir().unwrap();
        // As a link into a file system that is not mounted leaves it.
        let missing = dir.path().join("unmounted");
        let link = dir.path().join("tokens.json");
        std::os::unix::fs::symlink(missing.join("tokens.json"), &link).unwrap();

        let _lock = lock_store_file(&link).await.unwrap();
        assert!(
            !missing.exists(),
            "locking created the link's target folder"
        );
        assert!(write_file_private(&link, b"secret").await.is_err());
        assert!(!missing.exists(), "the link's target folder was created");
        assert!(link.is_symlink());
    }

    /// A login writes the store as it is on disk, so a token another process saved (the agent
    /// rotating a refresh token) since this store was opened is kept.
    #[tokio::test]
    async fn file_token_store_keeps_what_another_writer_saved_since_it_opened() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json");
        let refresh = FileTokenStore::new(&path).await.unwrap();
        let login = FileTokenStore::new(&path).await.unwrap();
        refresh
            .upsert(sample_credential("openai", "rotated"))
            .await
            .unwrap();
        login
            .upsert(sample_credential("anthropic", "signed-in"))
            .await
            .unwrap();
        login.remove("nobody").await.unwrap();

        let reopened = FileTokenStore::new(&path).await.unwrap();
        assert_eq!(
            reopened.get("openai").await.map(|c| c.access_token),
            Some("rotated".to_string())
        );
        assert_eq!(
            reopened.get("anthropic").await.map(|c| c.access_token),
            Some("signed-in".to_string())
        );
        assert_eq!(login.list_providers().await, ["anthropic", "openai"]);
    }

    /// Whilst the agent's refresh holds `tokens.json.lock`, a login waits for it.
    #[tokio::test]
    async fn file_token_store_writes_wait_for_the_refresh_lock() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json");
        let store = FileTokenStore::new(&path).await.unwrap();
        store
            .upsert(sample_credential("openai", "first"))
            .await
            .unwrap();
        // As the agent's refresh takes it.
        let refresh = lock_resolved_store(&std::fs::canonicalize(&path).unwrap())
            .await
            .unwrap();

        let login = store.upsert(sample_credential("openai", "second"));
        tokio::pin!(login);
        let waited =
            tokio::time::timeout(std::time::Duration::from_millis(300), login.as_mut()).await;
        assert!(waited.is_err(), "the write did not wait for the lock");
        drop(refresh);
        login.await.unwrap();
        let reopened = FileTokenStore::new(&path).await.unwrap();
        assert_eq!(
            reopened.get("openai").await.map(|c| c.access_token),
            Some("second".to_string())
        );
    }

    #[test]
    fn probe_auth_store_write_stages_beside_the_store_and_leaves_nothing() {
        let tmp = tempdir().unwrap();
        let store = tmp.path().join("tokens.json");
        std::fs::write(&store, vec![b'x'; 12 * 1024]).unwrap();

        probe_auth_store_write(&store).unwrap();

        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(left, vec![store]);
    }

    #[test]
    fn probe_auth_store_write_probes_current_dir_for_bare_relative_path() {
        assert_eq!(
            probe_target_dir(Path::new("probe-bare-relative-tokens.json")),
            Some(Path::new("."))
        );
        assert_eq!(probe_target_dir(Path::new("")), None);
        probe_auth_store_write(Path::new("probe-bare-relative-tokens.json")).unwrap();
        probe_auth_store_write(Path::new("")).unwrap();
    }

    #[test]
    fn probe_auth_store_write_refuses_an_exposed_hard_linked_store() {
        let tmp = tempdir().unwrap();
        let store = tmp.path().join("tokens.json");
        let alias = tmp.path().join("tokens-alias.json");
        std::fs::write(&store, "{}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        std::fs::hard_link(&store, &alias).unwrap();

        let err = probe_auth_store_write(&store).unwrap_err();
        assert!(
            matches!(&err, AgentError::Io(message) if message.contains("2 hard links")),
            "{err:?}"
        );
    }

    #[test]
    fn probe_auth_store_write_passes_a_folder_the_save_will_create() {
        let tmp = tempdir().unwrap();
        let missing = tmp.path().join("auth");

        probe_auth_store_write(&missing.join("tokens.json")).unwrap();

        assert!(!missing.exists());
    }

    #[test]
    fn probe_auth_store_write_refuses_a_location_it_cannot_write() {
        let tmp = tempdir().unwrap();
        let blocker = tmp.path().join("not-a-folder");
        std::fs::write(&blocker, "").unwrap();
        let store = blocker.join("tokens.json");

        let err = probe_auth_store_write(&store).unwrap_err();

        assert!(
            matches!(&err, AgentError::Io(message) if message.contains("cannot stage a write")),
            "{err:?}"
        );
    }

    // The save writes beside a linked store's target, so the probe looks there too.
    #[cfg(unix)]
    #[test]
    fn probe_auth_store_write_refuses_a_link_whose_target_folder_is_missing() {
        let tmp = tempdir().unwrap();
        let store = tmp.path().join("tokens.json");
        let target = tmp.path().join("missing").join("tokens.json");
        std::os::unix::fs::symlink(target, &store).unwrap();

        let err = probe_auth_store_write(&store).unwrap_err();

        assert!(
            matches!(&err, AgentError::Io(message) if message.contains("cannot stage a write")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn file_token_store_write_fails_when_its_lock_file_cannot_be_opened() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json");
        let store = FileTokenStore::new(&path).await.unwrap();
        let lock = dir.path().join("tokens.json.lock");
        let _ = std::fs::remove_file(&lock);
        std::fs::create_dir(&lock).unwrap();

        let err = store
            .upsert(sample_credential("openai", "unlocked"))
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("cannot lock the token store"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn file_token_store_encrypts_and_roundtrips() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json");

        let store = FileTokenStore::new(&path).await.unwrap();
        store
            .upsert(sample_credential("openai", "super-secret-token"))
            .await
            .unwrap();

        let raw = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(!raw.contains("super-secret-token"));
        let envelope: TokenStoreEnvelope = serde_json::from_str(&raw).unwrap();
        assert_eq!(envelope.version, TOKEN_STORE_ENVELOPE_VERSION);
        assert!(tokio::fs::try_exists(path.with_extension("key"))
            .await
            .unwrap());

        let reopened = FileTokenStore::new(&path).await.unwrap();
        let got = reopened.get("openai").await.unwrap();
        assert_eq!(got.access_token, "super-secret-token");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn private_create_new_options_creates_owner_only_temp_before_write() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncWriteExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json.tmp");

        let mut file = private_create_new_options().open(&path).await.unwrap();
        let mode = tokio::fs::metadata(&path)
            .await
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        file.write_all(b"secret").await.unwrap();
    }

    #[tokio::test]
    async fn file_token_store_migrates_legacy_plaintext() {
        // Isolate the process so `tracing-core`'s callsite interest cache cannot
        // observe another thread without a subscriber whilst this test runs.
        const CHILD: &str = "HERMES_TEST_MIGRATE_LEGACY_PLAINTEXT";
        const TEST: &str = "tests::file_token_store_migrates_legacy_plaintext";
        if !storage_contract_tests::enter_isolated(CHILD, TEST, |_| {}).await {
            return;
        }

        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json");
        let log = dir.path().join("migration.log");
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(std::fs::File::create(&log).unwrap())
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();

        let mut legacy = HashMap::new();
        legacy.insert(
            "anthropic".to_string(),
            sample_credential("anthropic", "legacy-token"),
        );
        let legacy_json = serde_json::to_string_pretty(&legacy).unwrap();
        tokio::fs::write(&path, legacy_json).await.unwrap();

        let store = FileTokenStore::new(&path).await.unwrap();
        let got = store.get("anthropic").await.unwrap();
        assert_eq!(got.access_token, "legacy-token");

        let raw = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(!raw.contains("legacy-token"));
        let envelope: TokenStoreEnvelope = serde_json::from_str(&raw).unwrap();
        assert_eq!(envelope.version, TOKEN_STORE_ENVELOPE_VERSION);
        let warning = std::fs::read_to_string(log).unwrap();
        assert!(warning.contains("Legacy plaintext token store detected"));
        assert!(warning.contains("tokens.json"));
        assert!(!warning.contains("legacy-token"));
    }

    #[tokio::test]
    async fn file_token_store_lists_providers_sorted() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json");
        let store = FileTokenStore::new(&path).await.unwrap();

        store
            .upsert(sample_credential("nous", "n-1"))
            .await
            .unwrap();
        store
            .upsert(sample_credential("openai", "o-1"))
            .await
            .unwrap();
        store
            .upsert(sample_credential("anthropic", "a-1"))
            .await
            .unwrap();

        let providers = store.list_providers().await;
        assert_eq!(providers, vec!["anthropic", "nous", "openai"]);
    }

    // Fixture tokens are built at run time, so no source line looks like a
    // credential to a secret scanner.

    #[tokio::test]
    async fn file_token_store_registers_its_tokens_for_masking() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json");
        let loaded = format!("store-loaded-{}", "3".repeat(12));
        let saved = format!("store-saved-{}", "4".repeat(12));
        let mut legacy = HashMap::new();
        legacy.insert(
            "anthropic".to_string(),
            sample_credential("anthropic", &loaded),
        );
        tokio::fs::write(&path, serde_json::to_string(&legacy).unwrap())
            .await
            .unwrap();

        let store = FileTokenStore::new(&path).await.unwrap();
        assert!(hermes_core::secret_values::find(&loaded).is_some());

        store
            .upsert(sample_credential("openai", &saved))
            .await
            .unwrap();
        assert!(hermes_core::secret_values::find(&saved).is_some());
    }

    #[tokio::test]
    async fn a_token_never_shows_in_a_token_store_parse_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.json");
        let token = format!("store-unparsed-{}", "5".repeat(12));
        // A credential where the legacy format wants an object: serde's own
        // message would quote it.
        tokio::fs::write(&path, serde_json::json!({ "anthropic": token }).to_string())
            .await
            .unwrap();

        // `err().expect`: a token store has no `Debug` to print.
        let err = FileTokenStore::new(&path)
            .await
            .err()
            .expect("a store holding a bare string loaded")
            .to_string();

        assert!(!err.contains(&token), "{err}");
        assert!(err.contains("line 1"), "{err}");
    }

    #[test]
    fn a_token_never_shows_in_a_decrypted_store_parse_error() {
        let key: [u8; TOKEN_STORE_KEY_BYTES] = rand::random();
        let nonce: [u8; TOKEN_STORE_NONCE_BYTES] = rand::random();
        let token = format!("store-decrypted-{}", "8".repeat(12));
        let plaintext = serde_json::json!({ "anthropic": token }).to_string();
        let ciphertext = Aes256Gcm::new_from_slice(&key)
            .unwrap()
            .encrypt(Nonce::from_slice(&nonce), plaintext.as_bytes())
            .unwrap();
        let envelope = TokenStoreEnvelope {
            version: TOKEN_STORE_ENVELOPE_VERSION,
            nonce_b64: base64::engine::general_purpose::STANDARD.encode(nonce),
            ciphertext_b64: base64::engine::general_purpose::STANDARD.encode(ciphertext),
        };

        let err = decrypt_token_cache(&key, &envelope)
            .expect_err("a store holding a bare string decrypted")
            .to_string();

        assert!(!err.contains(&token), "{err}");
        assert!(err.contains("line 1"), "{err}");
    }
}
