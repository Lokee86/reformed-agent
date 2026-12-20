//! Strict, typed V1 managed policy schema with duplicate-key and unknown-field rejection.

use std::collections::{BTreeSet, HashSet};
use std::fmt;

use hermes_core::authority::PermissionMode;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use url::Url;

/// Only supported managed policy schema version in V1.
pub const MANAGED_POLICY_SCHEMA_VERSION: u32 = 1;
/// Hard byte cap on a managed policy JSON file (256 KiB).
pub const MAX_POLICY_BYTES: u64 = 256 * 1024;

/// Fail-closed error variants for managed policy loading and validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedPolicyError {
    /// Policy file or parent directory failed OS trust/ownership/ACL verification.
    UntrustedLocation(String),
    /// Policy file is a symlink, junction, reparse point, or non-regular file.
    UnsafeFileType(String),
    /// Policy file exists but could not be read.
    Unreadable(String),
    /// Policy file exceeded [`MAX_POLICY_BYTES`].
    TooLarge { bytes: u64, limit: u64 },
    /// Malformed JSON, duplicate key, or unknown field.
    InvalidJson(String),
    /// Unsupported `schema_version` value.
    UnsupportedVersion(u32),
    /// Semantic validation failure on a field value.
    InvalidValue(String),
}

impl fmt::Display for ManagedPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UntrustedLocation(m) => write!(f, "untrusted managed policy location: {m}"),
            Self::UnsafeFileType(m) => write!(f, "unsafe managed policy file type: {m}"),
            Self::Unreadable(m) => write!(f, "failed to read managed policy: {m}"),
            Self::TooLarge { bytes, limit } => {
                write!(f, "managed policy exceeds {limit}-byte limit ({bytes} bytes)")
            }
            Self::InvalidJson(m) => write!(f, "invalid managed policy JSON: {m}"),
            Self::UnsupportedVersion(v) => write!(
                f,
                "unsupported managed policy schema_version {v} (expected {MANAGED_POLICY_SCHEMA_VERSION})"
            ),
            Self::InvalidValue(m) => write!(f, "invalid managed policy value: {m}"),
        }
    }
}

impl std::error::Error for ManagedPolicyError {}

/// Typed security ceilings enforced by machine-level managed policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedPolicyLimits {
    #[serde(default)]
    pub max_permission_mode: Option<PermissionMode>,
    #[serde(default)]
    pub allowed_providers: Option<Vec<String>>,
    #[serde(default)]
    pub allow_remote_access: Option<bool>,
    #[serde(default)]
    pub telemetry: Option<bool>,
    #[serde(default)]
    pub require_zero_data_retention: Option<bool>,
}

/// Validated machine-level managed policy document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedPolicy {
    pub schema_version: u32,
    pub organization: String,
    /// Display-only support URL metadata. Never opened or fetched automatically.
    #[serde(default)]
    pub support_url: Option<String>,
    #[serde(default)]
    pub limits: ManagedPolicyLimits,
}

/// Wrapper that validates JSON syntax and rejects duplicate object keys at every depth.
pub(crate) struct NoDupJson;

impl<'de> Deserialize<'de> for NoDupJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = NoDupJson;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("valid JSON without duplicate object keys")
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
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format!("duplicate JSON key '{key}'")));
                    }
                    let _: NoDupJson = map.next_value()?;
                }
                Ok(NoDupJson)
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

/// Wrapper that enforces a JSON object (rejecting arrays/scalars) and rejects duplicate keys.
pub(super) struct StrictObjectJson;

impl<'de> Deserialize<'de> for StrictObjectJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor;

        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = StrictObjectJson;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object without duplicate keys")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format!("duplicate JSON key '{key}'")));
                    }
                    let _: NoDupJson = map.next_value()?;
                }
                Ok(StrictObjectJson)
            }
        }

        deserializer.deserialize_any(ObjectVisitor)
    }
}

/// Wrapper enforcing a JSON object at document root and for `limits`, with recursive duplicate-key rejection.
pub(super) struct StrictPolicyRootJson;

impl<'de> Deserialize<'de> for StrictPolicyRootJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RootVisitor;

        impl<'de> Visitor<'de> for RootVisitor {
            type Value = StrictPolicyRootJson;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a managed policy JSON object without duplicate keys")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format!("duplicate JSON key '{key}'")));
                    }
                    if key == "limits" {
                        let _: StrictObjectJson = map.next_value()?;
                    } else {
                        let _: NoDupJson = map.next_value()?;
                    }
                }
                Ok(StrictPolicyRootJson)
            }
        }

        deserializer.deserialize_any(RootVisitor)
    }
}

/// Parses and validates a managed policy JSON document, rejecting non-object roots/limits,
/// duplicate keys, unknown fields, unsupported schema versions and invalid field values.
pub fn parse_managed_policy_json(raw: &str) -> Result<ManagedPolicy, ManagedPolicyError> {
    serde_json::from_str::<StrictPolicyRootJson>(raw)
        .map_err(|e| ManagedPolicyError::InvalidJson(e.to_string()))?;
    let mut policy: ManagedPolicy =
        serde_json::from_str(raw).map_err(|e| ManagedPolicyError::InvalidJson(e.to_string()))?;
    if policy.schema_version != MANAGED_POLICY_SCHEMA_VERSION {
        return Err(ManagedPolicyError::UnsupportedVersion(
            policy.schema_version,
        ));
    }
    let org = policy.organization.trim();
    if org.is_empty() || org.len() > 256 || org.chars().any(char::is_control) {
        return Err(ManagedPolicyError::InvalidValue(
            "organization must be a non-empty single-line string (<= 256 chars)".into(),
        ));
    }
    policy.organization = org.to_owned();

    if let Some(ref url_raw) = policy.support_url {
        let trimmed = url_raw.trim();
        let parsed = Url::parse(trimmed).map_err(|_| {
            ManagedPolicyError::InvalidValue("support_url must be a valid URL".into())
        })?;
        if !matches!(parsed.scheme(), "https" | "http") {
            return Err(ManagedPolicyError::InvalidValue(
                "support_url must use https or http scheme".into(),
            ));
        }
        policy.support_url = Some(trimmed.to_owned());
    }

    if let Some(ref providers) = policy.limits.allowed_providers {
        let mut norm = BTreeSet::new();
        for p in providers {
            let t = p.trim();
            if t.is_empty()
                || t.len() > 64
                || !t
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(ManagedPolicyError::InvalidValue(format!(
                    "invalid provider identifier '{p}'"
                )));
            }
            norm.insert(t.to_ascii_lowercase());
        }
        policy.limits.allowed_providers = Some(norm.into_iter().collect());
    }

    Ok(policy)
}
