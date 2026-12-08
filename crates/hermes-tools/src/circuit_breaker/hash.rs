//! Unambiguous, type-tagged, length-prefixed canonical JSON hashing with strict byte budgets.

use std::collections::BTreeMap;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Compute a collision-resistant SHA-256 fingerprint of a JSON parameter value within
/// `max_bytes` of hashed input. Returns `None` if the value exceeds `max_bytes` so
/// oversized distinct payloads never collide on a truncated prefix.
pub(super) fn canonical_params_hash(params: &Value, max_bytes: usize) -> Option<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut rem = max_bytes;
    if !hash_canonical_value(params, &mut hasher, &mut rem) {
        return None;
    }
    Some(hasher.finalize().into())
}

fn charge(rem: &mut usize, cost: usize) -> bool {
    if cost > *rem {
        *rem = 0;
        return false;
    }
    *rem -= cost;
    true
}

fn feed_exact(hasher: &mut Sha256, bytes: &[u8], rem: &mut usize) -> bool {
    if !charge(rem, bytes.len()) {
        return false;
    }
    hasher.update(bytes);
    true
}

fn feed_tagged_bytes(hasher: &mut Sha256, tag: u8, bytes: &[u8], rem: &mut usize) -> bool {
    let len_bytes = (bytes.len() as u64).to_le_bytes();
    if !charge(rem, 1 + len_bytes.len() + bytes.len()) {
        return false;
    }
    hasher.update([tag]);
    hasher.update(len_bytes);
    hasher.update(bytes);
    true
}

fn hash_canonical_value(value: &Value, hasher: &mut Sha256, rem: &mut usize) -> bool {
    match value {
        Value::Null => feed_exact(hasher, b"N", rem),
        Value::Bool(b) => feed_exact(hasher, if *b { b"B1" } else { b"B0" }, rem),
        Value::Number(n) => {
            let s = n.to_string();
            feed_tagged_bytes(hasher, b'D', s.as_bytes(), rem)
        }
        Value::String(s) => feed_tagged_bytes(hasher, b'S', s.as_bytes(), rem),
        Value::Array(arr) => {
            let len_bytes = (arr.len() as u64).to_le_bytes();
            if !charge(rem, 1 + len_bytes.len()) || arr.len() > *rem {
                return false;
            }
            hasher.update(b"A");
            hasher.update(len_bytes);
            for item in arr {
                if !hash_canonical_value(item, hasher, rem) {
                    return false;
                }
            }
            true
        }
        Value::Object(map) => {
            let len_bytes = (map.len() as u64).to_le_bytes();
            if !charge(rem, 1 + len_bytes.len()) || map.len() > *rem / 10 {
                return false;
            }
            let min_entries_cost = map.keys().try_fold(0usize, |acc, k| {
                let next = acc.checked_add(10usize.saturating_add(k.len()))?;
                (next <= *rem).then_some(next)
            });
            if min_entries_cost.is_none() {
                return false;
            }
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            hasher.update(b"O");
            hasher.update(len_bytes);
            for (k, v) in sorted {
                if !feed_tagged_bytes(hasher, b'K', k.as_bytes(), rem)
                    || !hash_canonical_value(v, hasher, rem)
                {
                    return false;
                }
            }
            true
        }
    }
}
