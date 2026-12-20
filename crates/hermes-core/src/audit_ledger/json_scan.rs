//! Raw JSON duplicate-key scanner used prior to `serde_json` deserialization.

use std::collections::HashSet;

/// Maximum permitted JSON container nesting depth before failing closed.
const MAX_JSON_DEPTH: usize = 32;

/// Scans a raw JSON line to reject duplicate object keys and excessive nesting before `serde_json`.
pub(super) fn reject_duplicate_json_keys(input: &str) -> Result<(), (&'static str, String)> {
    let bytes = input.as_bytes();
    let mut pos = 0;
    scan_value(bytes, &mut pos, 0)?;
    skip_ws(bytes, &mut pos);
    if pos != bytes.len() {
        return Err((
            "malformed_record",
            "trailing characters after JSON object".into(),
        ));
    }
    Ok(())
}

fn skip_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() && matches!(b[*pos], b' ' | b'\t' | b'\n' | b'\r') {
        *pos += 1;
    }
}

fn scan_string(b: &[u8], pos: &mut usize) -> Result<String, (&'static str, String)> {
    if b.get(*pos) != Some(&b'"') {
        return Err(("malformed_record", "expected string".into()));
    }
    let start = *pos;
    *pos += 1;
    while *pos < b.len() {
        match b[*pos] {
            b'\\' => *pos += 2,
            b'"' => {
                *pos += 1;
                let slice = std::str::from_utf8(&b[start..*pos])
                    .map_err(|e| ("malformed_record", e.to_string()))?;
                return serde_json::from_str(slice)
                    .map_err(|e| ("malformed_record", e.to_string()));
            }
            _ => *pos += 1,
        }
    }
    Err(("malformed_record", "unterminated JSON string".into()))
}

fn scan_value(b: &[u8], pos: &mut usize, depth: usize) -> Result<(), (&'static str, String)> {
    if depth > MAX_JSON_DEPTH {
        return Err((
            "json_nesting_exceeded",
            format!("JSON nesting exceeds maximum depth {MAX_JSON_DEPTH}"),
        ));
    }
    skip_ws(b, pos);
    match b.get(*pos) {
        Some(b'{') => {
            *pos += 1;
            let mut seen = HashSet::new();
            skip_ws(b, pos);
            if b.get(*pos) == Some(&b'}') {
                *pos += 1;
                return Ok(());
            }
            loop {
                skip_ws(b, pos);
                let key = scan_string(b, pos)?;
                if !seen.insert(key.clone()) {
                    return Err(("duplicate_json_key", format!("duplicate JSON key '{key}'")));
                }
                skip_ws(b, pos);
                if b.get(*pos) != Some(&b':') {
                    return Err(("malformed_record", "expected ':' after object key".into()));
                }
                *pos += 1;
                scan_value(b, pos, depth + 1)?;
                skip_ws(b, pos);
                match b.get(*pos) {
                    Some(b',') => *pos += 1,
                    Some(b'}') => {
                        *pos += 1;
                        return Ok(());
                    }
                    _ => return Err(("malformed_record", "expected ',' or '}' in object".into())),
                }
            }
        }
        Some(b'[') => {
            *pos += 1;
            skip_ws(b, pos);
            if b.get(*pos) == Some(&b']') {
                *pos += 1;
                return Ok(());
            }
            loop {
                scan_value(b, pos, depth + 1)?;
                skip_ws(b, pos);
                match b.get(*pos) {
                    Some(b',') => *pos += 1,
                    Some(b']') => {
                        *pos += 1;
                        return Ok(());
                    }
                    _ => return Err(("malformed_record", "expected ',' or ']' in array".into())),
                }
            }
        }
        Some(b'"') => {
            scan_string(b, pos)?;
            Ok(())
        }
        Some(_) => {
            while *pos < b.len() && !matches!(b[*pos], b',' | b'}' | b']' | b' ' | b'\t') {
                *pos += 1;
            }
            Ok(())
        }
        None => Err(("malformed_record", "unexpected end of JSON".into())),
    }
}
