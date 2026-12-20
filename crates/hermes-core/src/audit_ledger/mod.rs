//! Append-only decision ledger with independently verifiable internal integrity
//! and externally anchorable tamper evidence (C2C-3).
//!
//! Uses a strict RFC 8785 canonical NDJSON wire format (schema version 1) over
//! allowlisted typed fields produced by `V1-1B` execution authority.

mod fs_ops;
mod json_scan;
pub mod store;
pub mod verify;

pub use fs_ops::open_regular_file_nonblocking;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::authority::{
    validate_audit_token, ActionKind, DecisionOutcome, ExecutionAttendance, ExecutionOrigin,
};

pub const LEDGER_SCHEMA_VERSION: u32 = 1;
pub const GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";
pub const MAX_RECORD_BYTES: usize = 65_536;
pub const MAX_INTEROP_SEQ: u64 = 9_007_199_254_740_991; // 2^53 - 1

/// Content-addressed artifact descriptor bound to a ledger entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    pub kind: String,
    pub sha256: String,
    pub byte_length: u64,
}

/// Version 1 canonical ledger record (allowlisted fields only; no raw commands or secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerRecord {
    pub schema_version: u32,
    pub ledger_id: String,
    pub seq: u64,
    pub timestamp_utc: String,
    pub prev_hash: String,
    pub request_id: String,
    pub principal: String,
    pub origin: ExecutionOrigin,
    pub profile_id: String,
    pub attendance: ExecutionAttendance,
    pub action_kind: ActionKind,
    pub target_digest: String,
    pub decision: DecisionOutcome,
    pub policy_rule: String,
    pub policy_revision: String,
    pub reason: String,
    pub artifacts: Vec<ArtifactRef>,
    pub entry_hash: String,
}

/// Externally retainable checkpoint anchoring a ledger's identity, length, and head hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerCheckpoint {
    pub schema_version: u32,
    pub ledger_id: String,
    pub last_seq: u64,
    pub head_hash: String,
}

/// Validates a 64-character lowercase hexadecimal SHA-256 digest.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Computes lowercase hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_lower_hex(&hasher.finalize())
}

pub(crate) fn encode_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Maximum and minimum IEEE-754 binary64 exact integers per RFC 8785 (`±(2^53 - 1)`).
pub const MAX_SAFE_INT: i64 = MAX_INTEROP_SEQ as i64;
pub const MIN_SAFE_INT: i64 = -MAX_SAFE_INT;

/// Validates fixed UTC timestamp format `YYYY-MM-DDTHH:MM:SS.sssZ` and calendar validity.
pub fn is_valid_utc_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 24 {
        return false;
    }
    let digits = |idxs: &[usize]| idxs.iter().all(|&i| b[i].is_ascii_digit());
    digits(&[0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 22])
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'.'
        && b[23] == b'Z'
        && s.parse::<jiff::Timestamp>().is_ok()
}

/// Formats the current UTC timestamp in canonical `YYYY-MM-DDTHH:MM:SS.sssZ` format.
pub fn now_utc_canonical() -> String {
    let ts = jiff::Timestamp::now();
    let z = ts.to_zoned(jiff::tz::TimeZone::UTC);
    let ms = ts.subsec_nanosecond().clamp(0, 999_999_999) / 1_000_000;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        z.year(),
        z.month(),
        z.day(),
        z.hour(),
        z.minute(),
        z.second(),
        ms
    )
}

/// Escapes a JSON string per RFC 8785 (minimal escaping, lowercase hex `\u00xx`).
fn write_canonical_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Serialises a restricted JSON value (no floats) in RFC 8785 canonical form.
pub fn to_canonical_json(value: &serde_json::Value) -> Result<String, String> {
    let mut out = String::new();
    encode_canonical(value, &mut out)?;
    Ok(out)
}

fn encode_canonical(value: &serde_json::Value, out: &mut String) -> Result<(), String> {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                if u > MAX_INTEROP_SEQ {
                    return Err("integer exceeds RFC 8785 IEEE-754 safe range".into());
                }
                out.push_str(&u.to_string());
            } else if let Some(i) = n.as_i64() {
                if !(MIN_SAFE_INT..=MAX_SAFE_INT).contains(&i) {
                    return Err("integer exceeds RFC 8785 IEEE-754 safe range".into());
                }
                out.push_str(&i.to_string());
            } else {
                return Err(
                    "floating-point numbers are prohibited in canonical ledger JSON".into(),
                );
            }
        }
        serde_json::Value::String(s) => write_canonical_string(out, s),
        serde_json::Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                encode_canonical(item, out)?;
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            // Sort keys by UTF-16 code units (RFC 8785 §3.2.3).
            let mut sorted: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            sorted.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_string(out, k);
                out.push(':');
                encode_canonical(v, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Computes `SHA256(CanonicalJSON(record \ {entry_hash}))`.
pub fn compute_entry_hash(record: &LedgerRecord) -> Result<String, String> {
    let mut val = serde_json::to_value(record).map_err(|e| format!("serialize record: {e}"))?;
    let obj = val
        .as_object_mut()
        .ok_or("record must serialize to a JSON object")?;
    obj.remove("entry_hash");
    let canonical = to_canonical_json(&val)?;
    Ok(sha256_hex(canonical.as_bytes()))
}

/// Serialises a complete `LedgerRecord` to its exact RFC 8785 canonical JSON line (without trailing LF).
pub fn canonical_record_line(record: &LedgerRecord) -> Result<String, String> {
    let val = serde_json::to_value(record).map_err(|e| format!("serialize record: {e}"))?;
    let line = to_canonical_json(&val)?;
    if line.len() > MAX_RECORD_BYTES {
        return Err(format!(
            "canonical record exceeds maximum size ({} > {MAX_RECORD_BYTES})",
            line.len()
        ));
    }
    Ok(line)
}

/// Validates schema version, field allowlists, digest formats, and bounds of a record.
pub fn validate_record_fields(record: &LedgerRecord) -> Result<(), String> {
    if record.schema_version != LEDGER_SCHEMA_VERSION {
        return Err(format!(
            "unsupported schema_version {} (expected {LEDGER_SCHEMA_VERSION})",
            record.schema_version
        ));
    }
    if record.seq == 0 || record.seq > MAX_INTEROP_SEQ {
        return Err(format!(
            "seq {} outside valid range 1..={MAX_INTEROP_SEQ}",
            record.seq
        ));
    }
    if !is_valid_utc_timestamp(&record.timestamp_utc) {
        return Err("timestamp_utc must match YYYY-MM-DDTHH:MM:SS.sssZ".into());
    }
    for (name, val) in [
        ("ledger_id", record.ledger_id.as_str()),
        ("request_id", record.request_id.as_str()),
        ("principal", record.principal.as_str()),
        ("profile_id", record.profile_id.as_str()),
        ("policy_rule", record.policy_rule.as_str()),
        ("policy_revision", record.policy_revision.as_str()),
        ("reason", record.reason.as_str()),
    ] {
        validate_audit_token(val).map_err(|e| format!("invalid {name}: {e}"))?;
    }
    for (name, hex_val) in [
        ("prev_hash", record.prev_hash.as_str()),
        ("target_digest", record.target_digest.as_str()),
        ("entry_hash", record.entry_hash.as_str()),
    ] {
        if !is_valid_sha256_hex(hex_val) {
            return Err(format!("{name} must be 64 lowercase hex characters"));
        }
    }
    for art in &record.artifacts {
        validate_audit_token(&art.kind).map_err(|e| format!("invalid artifact kind: {e}"))?;
        if !is_valid_sha256_hex(&art.sha256) {
            return Err("artifact sha256 must be 64 lowercase hex characters".into());
        }
        if art.byte_length > MAX_INTEROP_SEQ {
            return Err("artifact byte_length exceeds RFC 8785 IEEE-754 safe range".into());
        }
    }
    Ok(())
}

/// Helper to build a BTreeMap-backed canonical JSON checkpoint string.
pub fn canonical_checkpoint_json(cp: &LedgerCheckpoint) -> Result<String, String> {
    let mut map = BTreeMap::new();
    map.insert("head_hash", serde_json::Value::String(cp.head_hash.clone()));
    map.insert("last_seq", serde_json::Value::from(cp.last_seq));
    map.insert("ledger_id", serde_json::Value::String(cp.ledger_id.clone()));
    map.insert("schema_version", serde_json::Value::from(cp.schema_version));
    let val = serde_json::to_value(map).map_err(|e| e.to_string())?;
    to_canonical_json(&val)
}
