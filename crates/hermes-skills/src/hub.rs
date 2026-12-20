//! Skills Hub client for interacting with the agentskills.io API.

use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;
use tracing::{debug, instrument};

use hermes_core::types::{Skill, SkillMeta};

mod http;

use crate::skill::SkillError;
use http::{
    build_hub_endpoint, compute_deadline, ensure_2xx, read_bounded_body, require_clients,
    send_under_deadline, validate_skill_id, HubHttpClients, HUB_CONNECT_TIMEOUT,
    HUB_DOWNLOAD_MAX_BYTES, HUB_SEARCH_MAX_BYTES, HUB_TOTAL_TIMEOUT, HUB_UPLOAD_MAX_BYTES,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Default base URL for the Skills Hub API.
pub const DEFAULT_HUB_URL: &str = "https://agentskills.io/api/v1";
const HUB_TRUSTED_KEYS_ENV: &str = "HERMES_SKILLS_HUB_TRUSTED_KEYS";

// ---------------------------------------------------------------------------
// Hub API request / response types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct SearchRequest {
    query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<String>,
}

#[derive(Deserialize)]
struct SearchResponse {
    skills: Vec<SkillMeta>,
}

#[derive(Deserialize)]
struct DownloadResponse {
    skill: Skill,
    #[serde(default)]
    source_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrySkillMeta {
    pub name: String,
    pub description: String,
    pub source: String,
    pub identifier: String,
    pub trust_level: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClawHubBundle {
    pub name: String,
    pub version: Option<String>,
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClawHubFileRef {
    pub path: String,
    pub content: Option<String>,
    pub raw_url: Option<String>,
}

#[derive(Serialize)]
struct UploadRequest {
    name: String,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[derive(Deserialize)]
struct UploadResponse {
    id: String,
}

fn value_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
}

fn clawhub_tags(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(ToString::to_string)
            .collect(),
        Value::Object(map) => {
            let mut tags: Vec<String> = map
                .keys()
                .filter(|key| key.as_str() != "latest")
                .cloned()
                .collect();
            tags.sort();
            tags
        }
        _ => Vec::new(),
    }
}

pub fn clawhub_meta_from_payload(
    payload: &Value,
    fallback_slug: &str,
) -> Option<RegistrySkillMeta> {
    let skill = payload.get("skill").unwrap_or(payload);
    let identifier = value_str(skill, &["slug", "id", "identifier"])
        .unwrap_or(fallback_slug)
        .trim();
    if identifier.is_empty() {
        return None;
    }
    let name = value_str(skill, &["displayName", "display_name", "name", "slug"])
        .unwrap_or(identifier)
        .trim()
        .to_string();
    let description = value_str(skill, &["summary", "description"])
        .unwrap_or("")
        .trim()
        .to_string();
    let version = payload
        .get("latestVersion")
        .and_then(|v| value_str(v, &["version"]))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string);
    Some(RegistrySkillMeta {
        name,
        description,
        source: "clawhub".to_string(),
        identifier: identifier.to_string(),
        trust_level: "community".to_string(),
        tags: skill.get("tags").map(clawhub_tags).unwrap_or_default(),
        version,
    })
}

pub fn clawhub_metas_from_listing(payload: &Value) -> Vec<RegistrySkillMeta> {
    payload
        .get("items")
        .or_else(|| payload.get("skills"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let fallback = value_str(item, &["slug", "id", "identifier"]).unwrap_or("");
            clawhub_meta_from_payload(item, fallback)
        })
        .collect()
}

fn normalize_search_key(value: &str) -> String {
    value
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn clawhub_score(meta: &RegistrySkillMeta, query: &str) -> i32 {
    let q = normalize_search_key(query);
    if q.is_empty() {
        return 1;
    }
    let id = normalize_search_key(&meta.identifier);
    let name = normalize_search_key(&meta.name);
    let desc = meta.description.to_ascii_lowercase();
    if id == q || name == q {
        1000
    } else if id.starts_with(&q) || name.starts_with(&q) {
        800
    } else if id.contains(&q) || name.contains(&q) {
        650
    } else if desc.contains(&query.to_ascii_lowercase()) {
        250
    } else {
        0
    }
}

pub fn clawhub_finalize_search_results(
    query: &str,
    mut candidates: Vec<RegistrySkillMeta>,
    exact_slug: Option<RegistrySkillMeta>,
    limit: usize,
) -> Vec<RegistrySkillMeta> {
    let q = normalize_search_key(query);
    let best_score = candidates
        .iter()
        .map(|meta| clawhub_score(meta, query))
        .max()
        .unwrap_or(0);
    if let Some(exact) = exact_slug {
        let exact_id = normalize_search_key(&exact.identifier);
        if !q.is_empty() && (exact_id == q || best_score == 0) {
            if best_score == 0 {
                candidates = vec![exact];
            } else {
                candidates.retain(|meta| meta.identifier != exact.identifier);
                candidates.insert(0, exact);
            }
        }
    }
    candidates.sort_by(|a, b| {
        clawhub_score(b, query)
            .cmp(&clawhub_score(a, query))
            .then_with(|| a.identifier.cmp(&b.identifier))
    });
    candidates.dedup_by(|a, b| a.identifier == b.identifier);
    candidates.truncate(limit);
    candidates
}

pub fn clawhub_latest_version(payload: &Value) -> Option<String> {
    payload
        .get("latestVersion")
        .and_then(|v| value_str(v, &["version"]))
        .or_else(|| value_str(payload, &["version"]))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            payload
                .get("versions")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(|v| value_str(v, &["version"]))
                .map(ToString::to_string)
        })
}

pub fn clawhub_file_refs(payload: &Value) -> Vec<ClawHubFileRef> {
    let Some(files) = payload.get("files") else {
        return Vec::new();
    };
    match files {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                let path = value_str(item, &["path", "name"])?.trim();
                if path.is_empty() {
                    return None;
                }
                Some(ClawHubFileRef {
                    path: path.to_string(),
                    content: value_str(item, &["content"]).map(ToString::to_string),
                    raw_url: value_str(item, &["rawUrl", "raw_url"]).map(ToString::to_string),
                })
            })
            .collect(),
        Value::Object(map) => map
            .iter()
            .filter_map(|(path, content)| {
                if path.trim().is_empty() {
                    return None;
                }
                Some(ClawHubFileRef {
                    path: path.clone(),
                    content: content.as_str().map(ToString::to_string),
                    raw_url: None,
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// JWT claims for hub authentication
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct HubClaims {
    /// Subject – typically the agent or user ID.
    sub: String,
    /// Issued at (epoch seconds).
    iat: u64,
    /// Expiration (epoch seconds).
    exp: u64,
}

// ---------------------------------------------------------------------------
// SkillsHubClient
// ---------------------------------------------------------------------------

/// HTTP client for the Skills Hub at agentskills.io.
///
/// Uses JWT-based authentication for upload / privileged operations.
/// Download and search are unauthenticated (public).
pub struct SkillsHubClient {
    base_url: String,
    api_key: String,
    clients: Result<HubHttpClients, &'static str>,
    #[cfg(test)]
    test_timeout: Option<Duration>,
}

impl fmt::Debug for SkillsHubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SkillsHubClient")
            .field("base_url_configured", &!self.base_url.is_empty())
            .field("api_key_configured", &!self.api_key.is_empty())
            .field("http_ready", &self.clients.is_ok())
            .finish()
    }
}

fn jwt_encode_error(_: jsonwebtoken::errors::Error) -> SkillError {
    SkillError::HubError("JWT encoding failed".to_string())
}

impl SkillsHubClient {
    /// Create a new hub client.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_base_url(DEFAULT_HUB_URL, api_key)
    }

    /// Create a hub client with a custom base URL (useful for testing).
    pub fn with_base_url(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            clients: HubHttpClients::new(HUB_CONNECT_TIMEOUT),
            #[cfg(test)]
            test_timeout: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_overrides(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        clients: Result<HubHttpClients, &'static str>,
        test_timeout: Option<Duration>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            clients,
            test_timeout,
        }
    }

    fn request_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(timeout) = self.test_timeout {
            return timeout;
        }
        HUB_TOTAL_TIMEOUT
    }

    /// Generate a JWT token for authenticated requests.
    fn generate_token(&self) -> Result<String, SkillError> {
        use jsonwebtoken::{encode, EncodingKey, Header};
        use std::time::SystemTime;

        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let claims = HubClaims {
            sub: "hermes-agent".to_string(),
            iat: now,
            exp: now + 3600, // 1 hour
        };

        let key = EncodingKey::from_secret(self.api_key.as_bytes()).map_err(jwt_encode_error)?;
        encode(&Header::default(), &claims, &key).map_err(jwt_encode_error)
    }

    // -----------------------------------------------------------------------
    // Public API
    // -----------------------------------------------------------------------

    /// Search the hub for skills matching `query`, optionally filtered by category.
    #[instrument(skip_all)]
    pub async fn search_skills(
        &self,
        query: &str,
        category: Option<&str>,
    ) -> Result<Vec<SkillMeta>, SkillError> {
        let deadline = compute_deadline(self.request_timeout(), "Search request failed")?;
        let endpoint = build_hub_endpoint(&self.base_url, &["skills", "search"])?;
        let clients = require_clients(&self.clients, "Search request failed")?;
        let body = SearchRequest {
            query: query.to_string(),
            category: category.map(String::from),
        };
        let request = clients
            .for_endpoint(&endpoint)
            .post(endpoint.url)
            .json(&body);
        let resp = send_under_deadline(request, deadline, "Search request failed").await?;
        ensure_2xx(resp.status(), "Search failed")?;
        let bytes = read_bounded_body(
            resp,
            HUB_SEARCH_MAX_BYTES,
            deadline,
            "Search request failed",
        )
        .await?;
        let search_resp: SearchResponse = serde_json::from_slice(&bytes).map_err(|_| {
            SkillError::HubError("Failed to parse search response: invalid JSON".to_string())
        })?;
        Ok(search_resp.skills)
    }

    /// Download a skill from the hub by its ID.
    ///
    /// The ID is sent as one percent-encoded path segment. The reply must carry
    /// a `source_signature` that verifies against a key in
    /// `HERMES_SKILLS_HUB_TRUSTED_KEYS`; an unsigned or badly signed reply is refused.
    /// Success means the reply is a skill signed by a trusted key, not necessarily
    /// the skill named by `skill_id` or its newest revision, so a caller must
    /// compare `skill.name`. Even then an older signed revision of the same
    /// skill cannot be told apart, as `Skill` has no version field.
    #[instrument(skip_all)]
    pub async fn download_skill(&self, skill_id: &str) -> Result<Skill, SkillError> {
        let deadline = compute_deadline(self.request_timeout(), "Download request failed")?;
        validate_skill_id(skill_id)?;
        let endpoint = build_hub_endpoint(&self.base_url, &["skills", skill_id])?;
        let clients = require_clients(&self.clients, "Download request failed")?;
        let request = clients.for_endpoint(&endpoint).get(endpoint.url);
        let resp = send_under_deadline(request, deadline, "Download request failed").await?;
        ensure_2xx(resp.status(), "Download failed")?;
        let bytes = read_bounded_body(
            resp,
            HUB_DOWNLOAD_MAX_BYTES,
            deadline,
            "Download request failed",
        )
        .await?;
        let dl_resp: DownloadResponse = serde_json::from_slice(&bytes).map_err(|_| {
            SkillError::HubError("Failed to parse download response: invalid JSON".to_string())
        })?;

        let signature = dl_resp.source_signature.as_deref().ok_or_else(|| {
            SkillError::HubError(
                "Skills hub reply has no source_signature; refusing unsigned skill".to_string(),
            )
        })?;
        verify_skill_signature(&dl_resp.skill, signature)?;

        // Validate the downloaded skill through the guard.
        crate::guard::SkillGuard::default().validate_skill(&dl_resp.skill)?;

        Ok(dl_resp.skill)
    }

    /// Upload a skill to the hub. Returns the hub-assigned ID on success.
    #[instrument(skip_all)]
    pub async fn upload_skill(&self, skill: &Skill) -> Result<String, SkillError> {
        let deadline = compute_deadline(self.request_timeout(), "Upload request failed")?;
        let endpoint = build_hub_endpoint(&self.base_url, &["skills"])?;
        let clients = require_clients(&self.clients, "Upload request failed")?;
        let token = self.generate_token()?;
        let body = UploadRequest {
            name: skill.name.clone(),
            content: skill.content.clone(),
            category: skill.category.clone(),
            description: skill.description.clone(),
        };
        let request = clients
            .for_endpoint(&endpoint)
            .post(endpoint.url)
            .bearer_auth(&token)
            .json(&body);
        let resp = send_under_deadline(request, deadline, "Upload request failed").await?;
        ensure_2xx(resp.status(), "Upload failed")?;
        let bytes = read_bounded_body(
            resp,
            HUB_UPLOAD_MAX_BYTES,
            deadline,
            "Upload request failed",
        )
        .await?;
        let upload_resp: UploadResponse = serde_json::from_slice(&bytes).map_err(|_| {
            SkillError::HubError("Failed to parse upload response: invalid JSON".to_string())
        })?;
        Ok(upload_resp.id)
    }
}

// ---------------------------------------------------------------------------
// Signature verification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TrustedHubKey {
    key_id: Option<String>,
    key: VerifyingKey,
}

#[derive(Debug, Clone)]
struct ParsedSignature {
    key_id: Option<String>,
    signature: Signature,
}

/// Verify the integrity of a downloaded skill against its source signature.
///
/// Required signature format:
/// - `ed25519:<base64_signature>`
/// - `ed25519:<key_id>:<base64_signature>`
///
/// Trusted verification keys are read from `HERMES_SKILLS_HUB_TRUSTED_KEYS`,
/// a comma-separated list of:
/// - `<base64_or_hex_ed25519_pubkey>`
/// - `<key_id>=<base64_or_hex_ed25519_pubkey>`
fn verify_skill_signature(skill: &Skill, signature: &str) -> Result<(), SkillError> {
    let parsed = parse_ed25519_signature(signature)?;
    let trusted_keys = trusted_hub_public_keys_from_env()?;
    if trusted_keys.is_empty() {
        return Err(SkillError::HubError(format!(
            "Skills hub signature provided but {} is empty; refusing unsigned trust",
            HUB_TRUSTED_KEYS_ENV
        )));
    }
    verify_skill_signature_with_keys(skill, &parsed, &trusted_keys)
}

fn verify_skill_signature_with_keys(
    skill: &Skill,
    parsed: &ParsedSignature,
    trusted_keys: &[TrustedHubKey],
) -> Result<(), SkillError> {
    let payload = signed_skill_payload(skill)?;
    let mut checked = 0usize;
    for trusted in trusted_keys {
        if parsed.key_id.is_some() && trusted.key_id != parsed.key_id {
            continue;
        }
        checked += 1;
        if trusted
            .key
            .verify_strict(&payload, &parsed.signature)
            .is_ok()
        {
            return Ok(());
        }
    }

    if checked == 0 {
        return Err(SkillError::HubError(
            "No trusted hub key matched the response signature".to_string(),
        ));
    }
    Err(SkillError::HubError(
        "Skills hub signature verification failed".to_string(),
    ))
}

/// The signed bytes are compact JSON with keys in this order. A struct keeps
/// the order fixed whether or not serde_json's `preserve_order` is enabled.
#[derive(Serialize)]
struct SignedSkillPayload<'a> {
    category: &'a Option<String>,
    content: &'a str,
    description: &'a Option<String>,
    name: &'a str,
}

fn signed_skill_payload(skill: &Skill) -> Result<Vec<u8>, SkillError> {
    serde_json::to_vec(&SignedSkillPayload {
        category: &skill.category,
        content: &skill.content,
        description: &skill.description,
        name: &skill.name,
    })
    .map_err(|e| SkillError::HubError(format!("Failed to build signed payload: {}", e)))
}

fn parse_ed25519_signature(signature: &str) -> Result<ParsedSignature, SkillError> {
    let mut parts = signature.trim().splitn(4, ':');
    let (key_id, sig_b64) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("ed25519"), Some(sig), None, None) => (None, sig),
        (Some("ed25519"), Some(key_id), Some(sig), None) if !key_id.is_empty() => {
            (Some(key_id.to_string()), sig)
        }
        _ => {
            return Err(SkillError::HubError(
                "Invalid signature format; expected ed25519:<sig> or ed25519:<key_id>:<sig>"
                    .to_string(),
            ))
        }
    };
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(sig_b64.as_bytes())
        .map_err(|_| SkillError::HubError("Invalid base64 signature".to_string()))?;
    let sig_arr: [u8; 64] = sig_bytes
        .as_slice()
        .try_into()
        .map_err(|_| SkillError::HubError("ed25519 signature must be 64 bytes".to_string()))?;
    Ok(ParsedSignature {
        key_id,
        signature: Signature::from_bytes(&sig_arr),
    })
}

fn trusted_hub_public_keys_from_env() -> Result<Vec<TrustedHubKey>, SkillError> {
    let raw = std::env::var(HUB_TRUSTED_KEYS_ENV).unwrap_or_default();
    parse_trusted_hub_public_keys(&raw)
}

fn parse_trusted_hub_public_keys(raw: &str) -> Result<Vec<TrustedHubKey>, SkillError> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        // An unlabelled base64 key can end with '=' padding.
        let (key_id, key_raw) = if let Some((id, value)) =
            entry.split_once('=').filter(|(_, value)| !value.is_empty())
        {
            (Some(id.trim().to_string()), value.trim())
        } else {
            (None, entry)
        };
        let key_bytes = decode_base64_or_hex_32(key_raw)
            .map_err(|_| SkillError::HubError("Invalid trusted key entry".to_string()))?;
        let key = VerifyingKey::from_bytes(&key_bytes)
            .map_err(|_| SkillError::HubError("Invalid Ed25519 verifying key".to_string()))?;
        out.push(TrustedHubKey { key_id, key });
    }
    let count = out.len();
    debug!("Loaded {count} trusted skills-hub key(s) from {HUB_TRUSTED_KEYS_ENV}");
    Ok(out)
}

fn decode_base64_or_hex_32(raw: &str) -> Result<[u8; 32], String> {
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw.as_bytes()) {
        if bytes.len() == 32 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return Ok(out);
        }
    }
    if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        let mut out = [0u8; 32];
        let mut chars = raw.chars();
        for b in &mut out {
            let hi = chars
                .next()
                .ok_or_else(|| "missing high nibble".to_string())?;
            let lo = chars
                .next()
                .ok_or_else(|| "missing low nibble".to_string())?;
            let h = hi
                .to_digit(16)
                .ok_or_else(|| "invalid hex high nibble".to_string())?;
            let l = lo
                .to_digit(16)
                .ok_or_else(|| "invalid hex low nibble".to_string())?;
            *b = ((h << 4) | l) as u8;
        }
        return Ok(out);
    }
    Err("expected base64(32 bytes) or 64-char hex".to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod http_tests;

#[cfg(test)]
#[path = "hub/http_security_tests.rs"]
mod http_security_tests;

#[cfg(test)]
#[path = "hub/http_security_transport_tests.rs"]
mod http_security_transport_tests;

#[cfg(test)]
#[path = "hub/http_security_proxy_tests.rs"]
mod http_security_proxy_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn test_generate_token() {
        let client = SkillsHubClient::new("test-key-12345");
        let token = client.generate_token().unwrap();
        assert!(!token.is_empty());
    }

    #[test]
    fn generate_token_refuses_an_empty_key() {
        let client = SkillsHubClient::new("");
        assert!(matches!(
            client.generate_token(),
            Err(SkillError::HubError(_))
        ));
    }

    pub(super) const CHILD: &str = "HERMES_TEST_SKILLS_HUB_TRUST_CHILD";

    /// Re-runs one test of this Cargo test binary with an isolated environment
    /// holding only `CHILD=case` and the given trusted hub keys.
    pub(super) async fn run_with_trusted_keys(test: &str, case: &str, trusted_keys: &str) {
        let home = tempfile::tempdir().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let exe = std::env::current_exe().expect("Cargo test executable"); // nosemgrep: rust.lang.security.current-exe.current-exe
        let mut child = tokio::process::Command::new(&exe);
        child
            .env_clear()
            .env(CHILD, case)
            .env(HUB_TRUSTED_KEYS_ENV, trusted_keys)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .current_dir(home.path())
            .kill_on_drop(true)
            .args(["--exact", test]);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            child.env("LLVM_PROFILE_FILE", cwd.join(profile));
        }
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            child.env("SystemRoot", root);
        }
        let output = tokio::time::timeout(std::time::Duration::from_secs(20), child.output())
            .await
            .expect("skills hub trust fixture timed out")
            .expect("run skills hub trust fixture");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{case}: {stdout}\n{stderr}"
        );
    }

    #[tokio::test]
    async fn verify_skill_signature_reads_isolated_trust_config() {
        let skill = Skill {
            name: "test".to_string(),
            content: "hello".to_string(),
            category: None,
            description: None,
        };
        let signing = SigningKey::from_bytes(&[7u8; 32]);
        let payload = signed_skill_payload(&skill).unwrap();
        let base64 = base64::engine::general_purpose::STANDARD;
        if let Ok(case) = std::env::var(CHILD) {
            let encoded = base64.encode(signing.sign(&payload).to_bytes());
            let signature = if case == "named" {
                format!("ed25519:k1:{encoded}")
            } else {
                format!("ed25519:{encoded}")
            };
            struct EnableAllTrace;
            impl tracing::Subscriber for EnableAllTrace {
                fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                    true
                }
                fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                    tracing::span::Id::from_u64(1)
                }
                fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
                fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
                fn event(&self, _: &tracing::Event<'_>) {}
                fn enter(&self, _: &tracing::span::Id) {}
                fn exit(&self, _: &tracing::span::Id) {}
            }
            let result = tracing::subscriber::with_default(EnableAllTrace, || {
                let span = tracing::info_span!("t", k = tracing::field::Empty);
                span.record("k", 1u64);
                span.follows_from(&span);
                let _enter = span.enter();
                verify_skill_signature(&skill, &signature)
            });
            if case == "empty" {
                assert!(matches!(
                    result,
                    Err(SkillError::HubError(message)) if message.contains("is empty; refusing unsigned trust")
                ));
            } else {
                result.unwrap();
            }
            return;
        }

        let public = base64.encode(signing.verifying_key().as_bytes());
        let named = format!("k1={public}");
        for (case, value) in [
            ("unlabelled", public.as_str()),
            ("named", named.as_str()),
            ("empty", ""),
        ] {
            run_with_trusted_keys(
                "hub::tests::verify_skill_signature_reads_isolated_trust_config",
                case,
                value,
            )
            .await;
        }
    }

    #[test]
    fn signed_skill_payload_bytes_are_fixed() {
        let skill = Skill {
            name: "demo".to_string(),
            content: "hi".to_string(),
            category: Some("ops".to_string()),
            description: None,
        };
        assert_eq!(
            String::from_utf8(signed_skill_payload(&skill).unwrap()).unwrap(),
            r#"{"category":"ops","content":"hi","description":null,"name":"demo"}"#
        );
    }

    #[test]
    fn test_verify_skill_signature_bad_key_id() {
        let skill = Skill {
            name: "test".to_string(),
            content: "hello".to_string(),
            category: None,
            description: None,
        };
        let signing = SigningKey::from_bytes(&[8u8; 32]);
        let payload = signed_skill_payload(&skill).unwrap();
        let signature = signing.sign(&payload);
        let parsed = ParsedSignature {
            key_id: Some("wrong".to_string()),
            signature,
        };
        let trusted = vec![TrustedHubKey {
            key_id: Some("k1".to_string()),
            key: signing.verifying_key(),
        }];
        assert!(verify_skill_signature_with_keys(&skill, &parsed, &trusted).is_err());
    }

    #[test]
    fn test_verify_skill_signature_tampered_payload() {
        let skill = Skill {
            name: "test".to_string(),
            content: "hello".to_string(),
            category: None,
            description: None,
        };
        let signing = SigningKey::from_bytes(&[9u8; 32]);
        let mut other_skill = skill.clone();
        other_skill.content = "different".to_string();

        let payload = signed_skill_payload(&skill).unwrap();
        let signature = signing.sign(&payload);
        let parsed = ParsedSignature {
            key_id: None,
            signature,
        };
        let trusted = vec![TrustedHubKey {
            key_id: None,
            key: signing.verifying_key(),
        }];
        assert!(verify_skill_signature_with_keys(&other_skill, &parsed, &trusted).is_err());
    }

    #[test]
    fn verify_skill_signature_refuses_a_small_order_key() {
        let skill = Skill {
            name: "test".to_string(),
            content: "hello".to_string(),
            category: None,
            description: None,
        };
        // With the identity point as the key, R = basepoint and s = 1
        // satisfies the non-strict check for any message.
        let mut forged = [0u8; 64];
        forged[0] = 0x58;
        forged[1..32].fill(0x66);
        forged[32] = 1;
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let parsed = ParsedSignature {
            key_id: None,
            signature: Signature::from_bytes(&forged),
        };
        let trusted = vec![TrustedHubKey {
            key_id: None,
            key: VerifyingKey::from_bytes(&identity).unwrap(),
        }];
        assert!(verify_skill_signature_with_keys(&skill, &parsed, &trusted).is_err());
    }

    #[test]
    fn test_parse_ed25519_signature_formats() {
        let sig = base64::engine::general_purpose::STANDARD.encode([1u8; 64]);
        let with_kid = format!("ed25519:k1:{}", sig);
        let parsed = parse_ed25519_signature(&with_kid).unwrap();
        assert_eq!(parsed.key_id.as_deref(), Some("k1"));

        let without_kid = format!("ed25519:{}", sig);
        let parsed = parse_ed25519_signature(&without_kid).unwrap();
        assert!(parsed.key_id.is_none());
    }

    #[test]
    fn test_parse_ed25519_signature_invalid() {
        assert!(parse_ed25519_signature("deadbeef").is_err());
        assert!(parse_ed25519_signature("ed25519:not-base64").is_err());
        assert!(matches!(
            parse_ed25519_signature("ed25519:YQ=="),
            Err(SkillError::HubError(message)) if message == "ed25519 signature must be 64 bytes"
        ));
    }

    #[test]
    fn trusted_hub_config_accepts_padded_keys_and_labels() {
        let public = [
            0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64,
            0x07, 0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68,
            0xf7, 0x07, 0x51, 0x1a,
        ];
        let base64 = base64::engine::general_purpose::STANDARD.encode(public);
        let hex: String = public.iter().map(|byte| format!("{byte:02x}")).collect();
        let keys = parse_trusted_hub_public_keys(&format!(
            "  {base64}, , {hex}, preview = {base64}, stable={hex} "
        ))
        .unwrap();
        assert_eq!(keys.len(), 4);
        for (key, label) in keys
            .iter()
            .zip([None, None, Some("preview"), Some("stable")])
        {
            assert_eq!(key.key_id.as_deref(), label);
            assert_eq!(key.key.as_bytes(), &public);
        }
    }

    #[test]
    fn trusted_hub_config_rejects_malformed_entries() {
        assert!(parse_trusted_hub_public_keys("  ").unwrap().is_empty());
        assert!(matches!(
            parse_trusted_hub_public_keys("stable="),
            Err(SkillError::HubError(message)) if message.starts_with("Invalid trusted key entry")
        ));

        let mut invalid_public = [0u8; 32];
        invalid_public[0] = 2;
        let base64 = base64::engine::general_purpose::STANDARD.encode(invalid_public);
        assert!(matches!(
            parse_trusted_hub_public_keys(&format!("stable={base64}")),
            Err(SkillError::HubError(message)) if message.starts_with("Invalid Ed25519 verifying key")
        ));
    }

    #[test]
    fn test_decode_base64_or_hex_32() {
        let raw = [11u8; 32];
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        let got = decode_base64_or_hex_32(&b64).unwrap();
        assert_eq!(got, raw);

        let hex = raw.iter().map(|b| format!("{:02x}", b)).collect::<String>();
        let got = decode_base64_or_hex_32(&hex).unwrap();
        assert_eq!(got, raw);
    }

    #[test]
    fn clawhub_listing_maps_display_name_summary_and_tags() {
        let payload = serde_json::json!({
            "items": [
                {
                    "slug": "caldav-calendar",
                    "displayName": "CalDAV Calendar",
                    "summary": "Calendar integration",
                    "tags": ["calendar", "productivity"]
                }
            ]
        });
        let metas = clawhub_metas_from_listing(&payload);
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].identifier, "caldav-calendar");
        assert_eq!(metas[0].name, "CalDAV Calendar");
        assert_eq!(metas[0].description, "Calendar integration");
        assert_eq!(metas[0].tags, vec!["calendar", "productivity"]);
    }

    #[test]
    fn clawhub_nested_detail_payload_excludes_latest_tag() {
        let payload = serde_json::json!({
            "skill": {
                "slug": "self-improving-agent",
                "displayName": "self-improving-agent",
                "summary": "Captures learnings and errors for continuous improvement.",
                "tags": {"latest": "3.0.2", "automation": "3.0.2"}
            },
            "latestVersion": {"version": "3.0.2"}
        });
        let meta = clawhub_meta_from_payload(&payload, "self-improving-agent").unwrap();
        assert_eq!(meta.identifier, "self-improving-agent");
        assert_eq!(meta.version.as_deref(), Some("3.0.2"));
        assert_eq!(meta.tags, vec!["automation"]);
        assert!(meta.description.contains("continuous improvement"));
    }

    #[test]
    fn clawhub_finalize_repairs_irrelevant_cached_results_with_exact_slug() {
        let poisoned = RegistrySkillMeta {
            name: "Apple Music DJ".to_string(),
            description: "Unrelated".to_string(),
            source: "clawhub".to_string(),
            identifier: "apple-music-dj".to_string(),
            trust_level: "community".to_string(),
            tags: Vec::new(),
            version: None,
        };
        let exact = RegistrySkillMeta {
            name: "self-improving-agent".to_string(),
            description: "Captures learnings and errors for continuous improvement.".to_string(),
            source: "clawhub".to_string(),
            identifier: "self-improving-agent".to_string(),
            trust_level: "community".to_string(),
            tags: vec!["automation".to_string()],
            version: None,
        };
        let results =
            clawhub_finalize_search_results("self improving", vec![poisoned], Some(exact), 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].identifier, "self-improving-agent");
    }

    #[test]
    fn local_catalogue_ranks_exact_prefix_and_summary_matches() {
        let payload = serde_json::json!({
            "skills": [
                {"id": "summary", "description": "Write a report"},
                {"id": "weekly-report"},
                {"id": "report-z"},
                {"id": "report-a"},
                {"id": "report", "name": "Previous metadata"},
                {"id": "unrelated"},
                {"name": "Missing identifier"}
            ]
        });
        let candidates = clawhub_metas_from_listing(&payload);
        assert_eq!(candidates.len(), 6);
        let exact_payload = serde_json::json!({"display_name": "Updated metadata", "tags": 1});
        let exact = clawhub_meta_from_payload(&exact_payload, "report").unwrap();
        assert!(exact.tags.is_empty());
        let results = clawhub_finalize_search_results("report", candidates.clone(), Some(exact), 5);
        let ids = |rows: &[RegistrySkillMeta]| {
            rows.iter()
                .map(|row| row.identifier.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&results),
            ["report", "report-a", "report-z", "weekly-report", "summary"]
        );
        assert_eq!(results[0].name, "Updated metadata");
        assert_eq!(
            ids(&clawhub_finalize_search_results("   ", candidates, None, 3)),
            ["report", "report-a", "report-z"]
        );
    }

    #[test]
    fn local_catalogue_version_uses_the_first_listed_fallback() {
        let version = serde_json::json!({"version": " 2.0.1 "});
        assert_eq!(clawhub_latest_version(&version).as_deref(), Some("2.0.1"));
        let versions = serde_json::json!({
            "latestVersion": {"version": " "},
            "versions": [{"version": "1.2.0"}, {"version": "1.1.0"}]
        });
        assert_eq!(clawhub_latest_version(&versions).as_deref(), Some("1.2.0"));
        assert_eq!(
            clawhub_latest_version(&serde_json::json!({"versions": []})),
            None
        );
    }

    #[test]
    fn clawhub_version_and_files_support_inline_and_raw_refs() {
        let detail = serde_json::json!({"latestVersion": {"version": "1.0.1"}});
        assert_eq!(clawhub_latest_version(&detail).as_deref(), Some("1.0.1"));
        let version_payload = serde_json::json!({
            "files": [
                {"path": "SKILL.md", "rawUrl": "https://files.example/skill-md"},
                {"path": "README.md", "content": "hello"}
            ]
        });
        let refs = clawhub_file_refs(&version_payload);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].path, "SKILL.md");
        assert_eq!(
            refs[0].raw_url.as_deref(),
            Some("https://files.example/skill-md")
        );
        assert_eq!(refs[1].content.as_deref(), Some("hello"));

        let object_payload = serde_json::json!({"files": {"SKILL.md": "# Skill"}});
        let refs = clawhub_file_refs(&object_payload);
        assert_eq!(refs[0].path, "SKILL.md");
        assert_eq!(refs[0].content.as_deref(), Some("# Skill"));
    }

    #[test]
    fn test_default_hub_url() {
        assert_eq!(DEFAULT_HUB_URL, "https://agentskills.io/api/v1");
    }

    #[test]
    fn clawhub_helpers_cover_non_matching_exact_and_edge_file_refs() {
        let candidates = clawhub_metas_from_listing(&serde_json::json!({
            "skills": [{"id": "report", "description": "Match"}]
        }));
        let exact = clawhub_meta_from_payload(&serde_json::json!({}), "other").unwrap();
        let results = clawhub_finalize_search_results("report", candidates, Some(exact), 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].identifier, "report");

        assert!(clawhub_file_refs(&serde_json::json!({})).is_empty());
        assert!(clawhub_file_refs(&serde_json::json!({"files": [{"path": "  "}]})).is_empty());
        assert!(clawhub_file_refs(&serde_json::json!({"files": {"  ": "body"}})).is_empty());
        assert!(clawhub_file_refs(&serde_json::json!({"files": 42})).is_empty());
    }

    #[tokio::test]
    async fn hub_client_reports_transport_and_parse_errors() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = closed.local_addr().unwrap();
        drop(closed);
        let dead_client = SkillsHubClient::with_base_url(
            format!("http://{dead_addr}"),
            std::process::id().to_string(),
        );
        assert!(dead_client.search_skills("test", None).await.is_err());
        assert!(dead_client.download_skill("skill-1").await.is_err());
        let skill = Skill {
            name: "s".to_string(),
            content: "# S\n".to_string(),
            category: None,
            description: None,
        };
        assert!(dead_client.upload_skill(&skill).await.is_err());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut req = String::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                assert!(n > 0, "unexpected EOF reading hub headers");
                let parsed_len = line
                    .split_once(':')
                    .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok());
                if let Some(len) = parsed_len {
                    content_len = len;
                }
                req.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).await.unwrap();
            req.push_str(&String::from_utf8_lossy(&body));
            let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 8\r\n\r\nnot-json";
            reader.into_inner().write_all(resp).await.unwrap();
            req
        });
        let bad_json_client = SkillsHubClient::with_base_url(format!("http://{addr}"), "");
        let (search_res, req_res) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let res = bad_json_client.search_skills("test", None).await;
                let req = server.await.unwrap();
                (res, req)
            })
            .await
            .expect("hub mock exchange timed out");
        assert!(
            req_res.starts_with("POST /skills/search "),
            "unexpected hub req: {req_res}"
        );
        assert!(
            req_res.contains("\"query\":\"test\""),
            "missing query payload in hub req: {req_res}"
        );
        assert!(
            matches!(
                &search_res,
                Err(SkillError::HubError(msg)) if msg.starts_with("Failed to parse search response:")
            ),
            "unexpected hub parse error: {search_res:?}"
        );
    }
}
