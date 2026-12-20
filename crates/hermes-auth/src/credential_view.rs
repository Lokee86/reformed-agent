//! Secret-safe credential read models and redacted secret wrappers (`T3C-5`).
//!
//! Ensures credentials passed to status endpoints, diagnostics, logs or UI
//! read models can never accidentally serialize raw access tokens, refresh
//! tokens, or arbitrary unvalidated metadata strings.

use std::fmt;

use jiff::Timestamp;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::OAuthCredential;

/// Wrapper for an in-memory secret string that never implements `Serialize` and
/// always renders as `[REDACTED]` in `Debug` and `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedSecret(String);

impl RedactedSecret {
    /// Wraps a raw secret string.
    #[must_use]
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// Explicitly exposes the underlying secret at an authorized trust boundary.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Returns an 8-hex-character HMAC-SHA-256 prefix keyed by a caller-supplied
    /// 256-bit secret key (e.g., per-process CSPRNG key) so low-entropy secrets
    /// cannot be offline-verified or correlated across key domains.
    #[must_use]
    pub fn keyed_fingerprint_prefix(&self, key: &[u8; 32]) -> String {
        hmac_sha256_prefix(key, self.0.as_bytes())
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

fn hmac_sha256_prefix(key: &[u8; 32], msg: &[u8]) -> String {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let digest = outer.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

const REDACTED_META: &str = "[REDACTED_METADATA]";
const MAX_SCOPE_LEN: usize = 256;

const ALLOWED_PROVIDERS: &[&str] = &[
    "anthropic",
    "bedrock",
    "copilot",
    "gemini",
    "github",
    "ollama",
    "openai",
    "openai-codex",
    "openrouter",
    "qwen",
    "vertex",
    "vllm",
];

const ALLOWED_TOKEN_TYPES: &[&str] = &["Bearer", "Basic", "DPoP", "MAC", "OAuth"];

const ALLOWED_SCOPES: &[&str] = &[
    "api",
    "chat",
    "email",
    "models",
    "offline_access",
    "openid",
    "profile",
    "read",
    "write",
];

fn allowlist_single(raw: &str, allowed: &[&str]) -> String {
    let trimmed = raw.trim();
    allowed
        .iter()
        .find(|&&item| item.eq_ignore_ascii_case(trimmed))
        .map_or_else(|| REDACTED_META.to_owned(), |&item| item.to_owned())
}

fn allowlist_scopes(raw: &str) -> String {
    if raw.len() > MAX_SCOPE_LEN {
        return REDACTED_META.to_owned();
    }
    let mut out = Vec::new();
    for tok in raw.split_whitespace() {
        let Some(&canon) = ALLOWED_SCOPES.iter().find(|&&s| s == tok) else {
            return REDACTED_META.to_owned();
        };
        out.push(canon);
    }
    if out.is_empty() {
        return REDACTED_META.to_owned();
    }
    out.join(" ")
}

/// Serializable, secret-free read model of a stored credential.
///
/// Fields are private and strictly allowlisted on construction so neither raw
/// tokens nor arbitrary opaque secrets embedded in metadata can reach `Debug`
/// or `Serialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CredentialView {
    provider: String,
    token_type: String,
    scope: Option<String>,
    has_access_token: bool,
    has_refresh_token: bool,
    #[serde(default, with = "hermes_core::time::serde_utc::option")]
    expires_at: Option<Timestamp>,
}

impl CredentialView {
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    #[must_use]
    pub fn token_type(&self) -> &str {
        &self.token_type
    }

    #[must_use]
    pub fn scope(&self) -> Option<&str> {
        self.scope.as_deref()
    }

    #[must_use]
    pub fn has_access_token(&self) -> bool {
        self.has_access_token
    }

    #[must_use]
    pub fn has_refresh_token(&self) -> bool {
        self.has_refresh_token
    }

    #[must_use]
    pub fn expires_at(&self) -> Option<Timestamp> {
        self.expires_at
    }
}

impl From<&OAuthCredential> for CredentialView {
    fn from(cred: &OAuthCredential) -> Self {
        Self {
            provider: allowlist_single(&cred.provider, ALLOWED_PROVIDERS),
            token_type: allowlist_single(&cred.token_type, ALLOWED_TOKEN_TYPES),
            scope: cred.scope.as_deref().map(allowlist_scopes),
            has_access_token: !cred.access_token.is_empty(),
            has_refresh_token: cred.refresh_token.as_deref().is_some_and(|t| !t.is_empty()),
            expires_at: cred.expires_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_secret_never_leaks_and_uses_256bit_hmac_fingerprint() {
        let canary = "opaque-secret-CANARY";
        let secret = RedactedSecret::new(canary);
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(secret.expose_secret(), canary);
        let fp_a = secret.keyed_fingerprint_prefix(&[0x11u8; 32]);
        let fp_b = secret.keyed_fingerprint_prefix(&[0x22u8; 32]);
        assert_eq!(fp_a.len(), 8);
        assert_ne!(fp_a, fp_b);
        assert!(!fp_a.contains("CANARY"));
    }

    #[test]
    fn credential_view_serializes_allowlisted_metadata_without_leaking_tokens() {
        let access_canary = "access-CANARY-112233";
        let refresh_canary = "refresh-CANARY-445566";
        let cred = OAuthCredential {
            provider: "anthropic".to_owned(),
            access_token: access_canary.to_owned(),
            refresh_token: Some(refresh_canary.to_owned()),
            token_type: "Bearer".to_owned(),
            scope: Some("openid read".to_owned()),
            expires_at: None,
        };
        let view = CredentialView::from(&cred);
        let json = serde_json::to_string(&view).expect("serialize");
        let debug = format!("{view:?}");
        assert!(!json.contains(access_canary));
        assert!(!json.contains(refresh_canary));
        assert!(!debug.contains(access_canary));
        assert!(!debug.contains(refresh_canary));
        assert_eq!(view.provider(), "anthropic");
        assert_eq!(view.token_type(), "Bearer");
        assert_eq!(view.scope(), Some("openid read"));
        assert!(view.has_access_token());
        assert!(view.has_refresh_token());
        assert_eq!(view.expires_at(), None);
    }

    #[test]
    fn credential_view_redacts_arbitrary_opaque_secrets_in_metadata() {
        let opaque_a = "my-custom-opaque-secret";
        let opaque_b = "short-pin-4921";
        let opaque_c = "custom-tenant-secret";
        let cred = OAuthCredential {
            provider: opaque_a.to_owned(),
            access_token: "tok".to_owned(),
            refresh_token: None,
            token_type: opaque_b.to_owned(),
            scope: Some(format!("read {opaque_c}")),
            expires_at: None,
        };
        let view = CredentialView::from(&cred);
        let json = serde_json::to_string(&view).expect("serialize");
        let debug = format!("{view:?}");
        for forbidden in [opaque_a, opaque_b, opaque_c] {
            assert!(!json.contains(forbidden));
            assert!(!debug.contains(forbidden));
        }
        assert_eq!(view.provider(), REDACTED_META);
        assert_eq!(view.token_type(), REDACTED_META);
        assert_eq!(view.scope(), Some(REDACTED_META));
        assert_eq!(allowlist_scopes("   "), REDACTED_META);
        assert_eq!(allowlist_scopes("READ"), REDACTED_META);
        assert_eq!(allowlist_scopes(&"read ".repeat(100)), REDACTED_META);
    }
}
