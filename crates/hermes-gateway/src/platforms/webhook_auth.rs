//! Strict Webhook V2, pinned-scheme authentication, and HTTP header/framing parser.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum allowed clock skew (in seconds) for timestamped webhook schemes.
pub const REPLAY_WINDOW_SECS: i64 = 300;
const INSECURE_NO_AUTH_SENTINEL: &str = "INSECURE_NO_AUTH";

/// Injectable Unix-epoch-seconds clock for deterministic timestamp tests.
pub type WebhookClock = Arc<dyn Fn() -> Option<i64> + Send + Sync>;

/// Production system clock returning Unix epoch seconds, or `None` on clock error.
pub fn system_clock() -> WebhookClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
    })
}

/// Pinned signature verification scheme for a webhook endpoint or route.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookSignatureScheme {
    /// Hermes Webhook V2 (`X-Webhook-Signature-V2` + `X-Webhook-Timestamp`).
    #[default]
    Generic,
    /// GitHub (`X-Hub-Signature-256`).
    Github,
    /// Linear (`Linear-Signature`).
    Linear,
    /// GitLab (`X-Gitlab-Token` — static shared token; replay digest covers raw body only).
    Gitlab,
    /// Svix / Standard Webhooks (`svix-id`, `svix-timestamp`, `svix-signature`).
    Svix,
}

const ALL_AUTH_HEADERS: &[&str] = &[
    "x-webhook-signature",
    "x-signature",
    "x-webhook-signature-v2",
    "x-webhook-timestamp",
    "x-hub-signature-256",
    "linear-signature",
    "x-gitlab-token",
    "svix-id",
    "svix-timestamp",
    "svix-signature",
];

/// Case-insensitive HTTP header map preserving duplicate header occurrences.
#[derive(Debug, Clone, Default)]
pub struct ParsedHeaders {
    inner: HashMap<String, Vec<String>>,
}

impl ParsedHeaders {
    /// Strictly parses an HTTP/1.x request head (request line + headers before `\r\n\r\n`).
    /// Rejects non-UTF-8, bare `\r`/`\n`, obs-fold, invalid token names, whitespace before `:`,
    /// control bytes in values, unsupported `Transfer-Encoding`, and malformed/duplicate `Content-Length`.
    pub fn parse_strict(header_bytes: &[u8]) -> Result<(String, String, Self), &'static str> {
        let text = std::str::from_utf8(header_bytes).map_err(|_| "non-utf8 request head")?;
        let mut lines = text.split("\r\n");
        let request_line = lines.next().ok_or("missing request line")?;
        if request_line.contains('\r') || request_line.contains('\n') {
            return Err("bare CR/LF in request line");
        }
        let mut parts = request_line.split(' ');
        let method = parts.next().ok_or("missing method")?;
        let target = parts.next().ok_or("missing target")?;
        let version = parts.next().ok_or("missing HTTP version")?;
        if parts.next().is_some()
            || method.is_empty()
            || !method.bytes().all(is_tchar)
            || !target.starts_with('/')
            || target.bytes().any(|b| b <= 0x20 || b == 0x7f)
            || (version != "HTTP/1.1" && version != "HTTP/1.0")
        {
            return Err("malformed request line");
        }

        let mut inner: HashMap<String, Vec<String>> = HashMap::new();
        for line in lines {
            if line.is_empty() {
                return Err("unexpected empty line in headers");
            }
            if line.contains('\r') || line.contains('\n') {
                return Err("bare CR/LF in header line");
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                return Err("obs-fold header rejected");
            }
            let (name, raw_val) = line.split_once(':').ok_or("missing colon in header")?;
            if name.is_empty() || !name.bytes().all(is_tchar) {
                return Err("invalid header name");
            }
            let val = raw_val.trim_matches(|c| c == ' ' || c == '\t');
            if val.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
                return Err("control character in header value");
            }
            inner
                .entry(name.to_ascii_lowercase())
                .or_default()
                .push(val.to_string());
        }

        let parsed = Self { inner };
        if parsed.contains("transfer-encoding") {
            return Err("transfer-encoding is not supported");
        }
        const SINGLETON_HEADERS: &[&str] = &[
            "host",
            "authorization",
            "x-webhook-secret",
            "x-hermes-timestamp",
            "x-hermes-signature",
            "x-github-event",
            "x-github-delivery",
            "x-gitlab-event",
            "x-gitlab-event-uuid",
            "x-webhook-event",
            "x-webhook-delivery",
            "stripe-signature",
            "x-slack-request-timestamp",
            "x-slack-signature",
            "webhook-id",
            "webhook-timestamp",
            "webhook-signature",
            "idempotency-key",
        ];
        for key in ALL_AUTH_HEADERS
            .iter()
            .chain(SINGLETON_HEADERS.iter())
            .copied()
        {
            parsed.unique(key)?;
        }
        Ok((method.to_string(), target.to_string(), parsed))
    }

    /// Strictly parses `Content-Length`, rejecting duplicates and non-canonical digits.
    pub fn strict_content_length(&self) -> Result<Option<usize>, &'static str> {
        let Some(vals) = self.inner.get("content-length") else {
            return Ok(None);
        };
        if vals.len() != 1 {
            return Err("duplicate content-length header");
        }
        let raw = vals[0].as_str();
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err("invalid content-length value");
        }
        let len = raw
            .parse::<usize>()
            .map_err(|_| "content-length overflow")?;
        Ok(Some(len))
    }

    /// Returns the sole value for `name` iff it appeared exactly once.
    pub fn single(&self, name: &str) -> Option<&str> {
        let values = self.inner.get(name)?;
        (values.len() == 1).then_some(values[0].as_str())
    }

    /// Returns the sole value for `name`, returning `Err` if duplicated.
    pub fn unique(&self, name: &str) -> Result<Option<&str>, &'static str> {
        match self.inner.get(name) {
            None => Ok(None),
            Some(vals) if vals.len() == 1 => Ok(Some(vals[0].as_str())),
            Some(_) => Err("duplicate header"),
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.inner.contains_key(name)
    }

    pub fn values(&self, name: &str) -> Option<&[String]> {
        self.inner.get(name).map(Vec::as_slice)
    }
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// True for blank secrets, all-NUL/whitespace keys, blank decoded `whsec_` keys,
/// or the retired `INSECURE_NO_AUTH` sentinel.
pub fn is_rejected_secret(secret: &str) -> bool {
    let trimmed = secret.trim();
    if trimmed.is_empty() || trimmed == INSECURE_NO_AUTH_SENTINEL {
        return true;
    }
    let blank = |key: &[u8]| key.iter().all(|&b| b == 0 || b.is_ascii_whitespace());
    let svix_key = secret.strip_prefix("whsec_").and_then(|encoded| {
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
    });
    blank(secret.as_bytes()) || svix_key.is_some_and(|key| blank(&key))
}

/// Strict canonical ASCII decimal Unix epoch seconds (no sign, whitespace, or leading zeros).
pub fn parse_canonical_timestamp(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    raw.parse::<i64>().ok()
}

/// Returns true iff `|now - ts| <= REPLAY_WINDOW_SECS` without arithmetic overflow.
pub fn within_replay_window(ts: i64, now: i64) -> bool {
    now.checked_sub(ts)
        .and_then(i64::checked_abs)
        .is_some_and(|delta| delta <= REPLAY_WINDOW_SECS)
}

/// Rejects any `Content-Encoding` header other than absent or single `"identity"`.
pub fn content_encoding_allowed(headers: &ParsedHeaders) -> bool {
    match headers.values("content-encoding") {
        None => true,
        Some(vals) => vals.len() == 1 && vals[0].eq_ignore_ascii_case("identity"),
    }
}

fn has_foreign_auth_headers(headers: &ParsedHeaders, allowed: &[&str]) -> bool {
    ALL_AUTH_HEADERS
        .iter()
        .any(|h| !allowed.contains(h) && headers.contains(h))
}

/// Verifies a request against the route's pinned signature scheme using a single
/// caller-supplied `now_secs` reading (consistent with replay-store retention).
/// Returns `Some(authenticated_replay_digest_hex)` on valid authentication, or `None`.
pub fn verify_pinned_auth(
    scheme: WebhookSignatureScheme,
    headers: &ParsedHeaders,
    body: &[u8],
    secret: &str,
    now_secs: i64,
) -> Option<String> {
    if is_rejected_secret(secret) || !content_encoding_allowed(headers) {
        return None;
    }
    match scheme {
        WebhookSignatureScheme::Generic => verify_generic_v2(headers, body, secret, now_secs),
        WebhookSignatureScheme::Github => verify_github(headers, body, secret),
        WebhookSignatureScheme::Linear => verify_linear(headers, body, secret),
        WebhookSignatureScheme::Gitlab => verify_gitlab(headers, body, secret),
        WebhookSignatureScheme::Svix => verify_svix(headers, body, secret, now_secs),
    }
}

fn verify_generic_v2(
    headers: &ParsedHeaders,
    body: &[u8],
    secret: &str,
    now_secs: i64,
) -> Option<String> {
    const ALLOWED: &[&str] = &["x-webhook-signature-v2", "x-webhook-timestamp"];
    if has_foreign_auth_headers(headers, ALLOWED) {
        return None;
    }
    let timestamp = headers.single("x-webhook-timestamp")?;
    let signature = headers.single("x-webhook-signature-v2")?;
    let ts = parse_canonical_timestamp(timestamp)?;
    if !within_replay_window(ts, now_secs) {
        return None;
    }
    let expected = decode_strict_lower_hex_32(signature)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.verify_slice(&expected).ok()?;
    Some(sha256_parts(&[b"v2:", timestamp.as_bytes(), b".", body]))
}

fn verify_github(headers: &ParsedHeaders, body: &[u8], secret: &str) -> Option<String> {
    const ALLOWED: &[&str] = &["x-hub-signature-256"];
    if has_foreign_auth_headers(headers, ALLOWED) {
        return None;
    }
    let sig = headers.single("x-hub-signature-256")?;
    let hex = sig.strip_prefix("sha256=")?;
    let expected = decode_strict_lower_hex_32(hex)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(body);
    mac.verify_slice(&expected).ok()?;
    // Replay identity uses only HMAC-authenticated raw body bytes (never unauthenticated delivery headers).
    Some(sha256_parts(&[b"github:", body]))
}

fn verify_linear(headers: &ParsedHeaders, body: &[u8], secret: &str) -> Option<String> {
    const ALLOWED: &[&str] = &["linear-signature"];
    if has_foreign_auth_headers(headers, ALLOWED) {
        return None;
    }
    let sig = headers.single("linear-signature")?;
    let expected = decode_strict_lower_hex_32(sig)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(body);
    mac.verify_slice(&expected).ok()?;
    Some(sha256_parts(&[b"linear:", body]))
}

fn verify_gitlab(headers: &ParsedHeaders, body: &[u8], secret: &str) -> Option<String> {
    const ALLOWED: &[&str] = &["x-gitlab-token"];
    if has_foreign_auth_headers(headers, ALLOWED) {
        return None;
    }
    let token = headers.single("x-gitlab-token")?;
    if !constant_time_eq(token.as_bytes(), secret.as_bytes()) {
        return None;
    }
    // GitLab's static shared-token scheme does not cryptographically bind payload or timestamp;
    // replay identity covers the raw body bytes only within the 600s retention window.
    Some(sha256_parts(&[b"gitlab:", body]))
}

fn verify_svix(
    headers: &ParsedHeaders,
    body: &[u8],
    secret: &str,
    now_secs: i64,
) -> Option<String> {
    const ALLOWED: &[&str] = &["svix-id", "svix-timestamp", "svix-signature"];
    if has_foreign_auth_headers(headers, ALLOWED) {
        return None;
    }
    let msg_id = headers.single("svix-id")?;
    let timestamp = headers.single("svix-timestamp")?;
    let signature = headers.single("svix-signature")?;
    let ts = parse_canonical_timestamp(timestamp)?;
    if !within_replay_window(ts, now_secs) {
        return None;
    }
    let key = if let Some(encoded) = secret.strip_prefix("whsec_") {
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?
    } else {
        secret.as_bytes().to_vec()
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).ok()?;
    mac.update(msg_id.as_bytes());
    mac.update(b".");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    let matched = signature.split_whitespace().any(|part| {
        part.strip_prefix("v1,")
            .or_else(|| part.strip_prefix("v1="))
            .and_then(|encoded| {
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .ok()
            })
            .is_some_and(|candidate| constant_time_eq(&candidate, &digest))
    });
    if !matched {
        return None;
    }
    Some(sha256_parts(&[
        b"svix:",
        msg_id.as_bytes(),
        b".",
        timestamp.as_bytes(),
        b".",
        body,
    ]))
}

/// Decodes a strict 64-character lowercase ASCII hexadecimal SHA-256 digest.
fn decode_strict_lower_hex_32(input: &str) -> Option<[u8; 32]> {
    let bytes = input.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble_lower(pair[0])?;
        let lo = hex_nibble_lower(pair[1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble_lower(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

fn sha256_parts(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}
