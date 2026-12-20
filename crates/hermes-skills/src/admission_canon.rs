//! Strict idempotent canonicalisation, hex key/signature decoding and duplicate-key JSON validation.

use std::collections::HashSet;
use std::fmt;

pub(super) use hermes_core::audit_ledger::sha256_hex;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use url::Url;

use super::AdmissionError;
use crate::store::MAX_SKILL_NAME_LENGTH;

pub(super) struct NoDupJson;

impl<'de> Deserialize<'de> for NoDupJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = NoDupJson;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON without duplicate keys")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(NoDupJson)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(NoDupJson)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(NoDupJson)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(NoDupJson)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(NoDupJson)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(NoDupJson)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<NoDupJson>()?.is_some() {}
                Ok(NoDupJson)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                while let Some(k) = map.next_key::<String>()? {
                    if !seen.insert(k.clone()) {
                        return Err(de::Error::custom(format!("duplicate JSON key '{k}'")));
                    }
                    let _: NoDupJson = map.next_value()?;
                }
                Ok(NoDupJson)
            }
        }
        deserializer.deserialize_any(V)
    }
}

pub(super) fn decode_fixed_hex<const N: usize>(
    raw: &str,
    label: &str,
) -> Result<[u8; N], AdmissionError> {
    let norm = raw.trim();
    if norm.len() != N * 2 || !norm.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AdmissionError::InvalidInput(format!(
            "{label} must be {} hex chars",
            N * 2
        )));
    }
    let mut out = [0u8; N];
    let bytes = norm.as_bytes();
    for i in 0..N {
        let hi = hex_nibble(bytes[i * 2]);
        let lo = hex_nibble(bytes[i * 2 + 1]);
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        _ => b - b'A' + 10,
    }
}

/// Canonicalises a skill identifier (`[a-z0-9._-]`, 1..=128 chars, rejecting `.` and `..`).
pub fn canonicalize_skill_id(raw: &str) -> Result<String, AdmissionError> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty()
        || norm == "."
        || norm.contains("..")
        || norm.len() > MAX_SKILL_NAME_LENGTH
        || !norm.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
    {
        return Err(AdmissionError::InvalidInput(format!(
            "invalid skill_id '{raw}'"
        )));
    }
    Ok(norm)
}

/// Canonicalises a strict HTTPS repository URL with guaranteed idempotence:
/// `canonicalize_repo_url(&canonicalize_repo_url(s)?)? == canonicalize_repo_url(s)?`.
///
/// Well-known case-insensitive Git hosts (`github.com`, `gitlab.com`, `bitbucket.org`,
/// `codeberg.org`) fold path case before stripping at most one `.git` suffix. Generic
/// hosts preserve exact path case and `.git` suffix and reject ambiguous trailing slashes.
pub fn canonicalize_repo_url(raw: &str) -> Result<String, AdmissionError> {
    if !raw.starts_with("https://")
        || raw.contains(['%', '\\'])
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(AdmissionError::InvalidInput(
            "invalid or non-HTTPS repo_url".into(),
        ));
    }
    let parsed =
        Url::parse(raw).map_err(|_| AdmissionError::InvalidInput("malformed repo_url".into()))?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AdmissionError::InvalidInput(
            "repo_url must not include userinfo, port, query or fragment".into(),
        ));
    }
    let raw_after_scheme = &raw["https://".len()..];
    let Some((raw_host, raw_path)) = raw_after_scheme.split_once('/') else {
        return Err(AdmissionError::InvalidInput("repo_url missing path".into()));
    };
    if raw_host.contains([':', '@']) || raw_host.ends_with('.') || raw_host.is_empty() {
        return Err(AdmissionError::InvalidInput(
            "repo_url has invalid host".into(),
        ));
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty() && !h.ends_with('.'))
        .ok_or_else(|| AdmissionError::InvalidInput("repo_url missing host".into()))?
        .to_ascii_lowercase();
    let known_case_insensitive_host = matches!(
        host.as_str(),
        "github.com" | "gitlab.com" | "bitbucket.org" | "codeberg.org"
    );
    let path = if known_case_insensitive_host {
        let folded = raw_path.trim_end_matches('/').to_ascii_lowercase();
        let stripped = folded.strip_suffix(".git").unwrap_or(&folded);
        if stripped.ends_with(".git") || stripped.ends_with('/') {
            return Err(AdmissionError::InvalidInput(
                "repo_url has ambiguous suffix".into(),
            ));
        }
        stripped.to_owned()
    } else {
        if raw_path.ends_with('/') {
            return Err(AdmissionError::InvalidInput(
                "generic-host repo_url must not end with trailing slash".into(),
            ));
        }
        raw_path.to_owned()
    };
    if path.is_empty()
        || path.chars().any(|c| c.is_control() || c.is_whitespace())
        || path
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(AdmissionError::InvalidInput(
            "repo_url has invalid path".into(),
        ));
    }
    Ok(format!("https://{host}/{path}"))
}

/// Canonicalises a full 40-character lowercase Git commit SHA.
pub fn canonicalize_commit_sha(raw: &str) -> Result<String, AdmissionError> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.len() != 40 || !norm.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AdmissionError::InvalidInput(
            "commit_sha must be 40 hex chars".into(),
        ));
    }
    Ok(norm)
}

/// Canonicalises a 64-character lowercase SHA-256 hex digest.
pub fn canonicalize_sha256(raw: &str) -> Result<String, AdmissionError> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.len() != 64 || !norm.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AdmissionError::InvalidInput(
            "content_sha256 must be 64 hex chars".into(),
        ));
    }
    Ok(norm)
}

/// Canonicalises a relative POSIX subdirectory path, rejecting boundary whitespace,
/// traversal, control chars and Windows-reserved characters without silent trimming.
pub fn canonicalize_subdir(raw: &str) -> Result<String, AdmissionError> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || raw.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
    {
        return Err(AdmissionError::InvalidInput("invalid subdir path".into()));
    }
    let parts: Vec<&str> = raw.trim_end_matches('/').split('/').collect();
    if parts.is_empty()
        || parts.iter().any(|p| {
            p.is_empty()
                || *p == "."
                || *p == ".."
                || p.ends_with('.')
                || p.starts_with(char::is_whitespace)
                || p.ends_with(char::is_whitespace)
        })
    {
        return Err(AdmissionError::InvalidInput(
            "invalid subdir segment".into(),
        ));
    }
    Ok(parts.join("/"))
}
