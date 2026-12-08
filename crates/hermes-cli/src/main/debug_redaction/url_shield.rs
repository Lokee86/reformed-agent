//! Temporary collision-free shielding for percent-encoded secret URL parameter
//! names whilst `hermes_intelligence::redact_sensitive_text` runs.

use super::{collect_url_matches, decode_percent_spans};

fn alpha_index(mut n: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'a' + (n & 0xf) as u8);
        n >>= 4;
        if n == 0 {
            break;
        }
    }
    String::from_utf8(out).unwrap()
}

fn decode_alpha_index(s: &str) -> usize {
    s.bytes()
        .rev()
        .fold(0usize, |acc, b| (acc << 4) | (b - b'a') as usize)
}

fn unique_shield_tag(text: &str) -> String {
    const BASE: &str = "~zzzurlkey";
    let bytes = text.as_bytes();
    let mut occupied = std::collections::HashSet::new();
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(BASE) {
        let idx_start = pos + rel + BASE.len();
        let mut end = idx_start;
        while end < bytes.len() && (b'a'..=b'p').contains(&bytes[end]) {
            end += 1;
        }
        if end > idx_start && bytes.get(end) == Some(&b'q') {
            occupied.insert(decode_alpha_index(&text[idx_start..end]));
        }
        pos = end;
    }
    let chosen = (0usize..).find(|n| !occupied.contains(n)).unwrap();
    format!("{BASE}{}q", alpha_index(chosen))
}

/// Scrubs PII in literal (unencoded) runs of a shielded key whilst preserving
/// exact percent-encoded source spans (`%5F`, `%2525...74`, `%2%35...74`).
fn scrub_shielded_key(raw: &str) -> String {
    let decoded = decode_percent_spans(raw);
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < decoded.len() {
        if decoded[i].depth > 0 {
            out.push_str(&raw[decoded[i].start..decoded[i].end]);
            i += 1;
        } else {
            let start = decoded[i].start;
            while i < decoded.len() && decoded[i].depth == 0 {
                i += 1;
            }
            let end = decoded[i - 1].end;
            out.push_str(&hermes_intelligence::redact_sensitive_text(
                &raw[start..end],
            ));
        }
    }
    out
}

fn shield_url_slice(slice: &str, tag: &str, out: &mut String, originals: &mut Vec<String>) {
    let decoded = decode_percent_spans(slice);
    let mut next_pct = vec![slice.len(); slice.len() + 1];
    for (i, &b) in slice.as_bytes().iter().enumerate().rev() {
        next_pct[i] = if b == b'%' { i } else { next_pct[i + 1] };
    }
    let mut key_spans: Vec<(usize, usize)> = collect_url_matches(&decoded, slice)
        .into_iter()
        .filter_map(|m| {
            let pct = next_pct[m.span_start];
            (pct < m.val_start).then_some((pct, m.val_start))
        })
        .collect();
    key_spans.sort_unstable();
    let mut copied = 0;
    for (start, end) in key_spans {
        if start < copied {
            continue;
        }
        out.push_str(&slice[copied..start]);
        out.push_str(tag);
        out.push_str(&alpha_index(originals.len()));
        out.push('~');
        originals.push(scrub_shielded_key(&slice[start..end]));
        copied = end;
    }
    out.push_str(&slice[copied..]);
}

pub(super) fn shield_encoded_secret_param_names(text: &str) -> (String, String, Vec<String>) {
    let tag = unique_shield_tag(text);
    let mut out = String::with_capacity(text.len());
    let mut originals = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        let span = rest
            .find(|c: char| c.is_whitespace() || "\"'<>".contains(c))
            .unwrap_or(rest.len());
        let slice = &rest[..span];
        if slice.contains('%') {
            shield_url_slice(slice, &tag, &mut out, &mut originals);
        } else {
            out.push_str(slice);
        }
        pos += span;
        if let Some(ch) = text[pos..].chars().next() {
            out.push(ch);
            pos += ch.len_utf8();
        }
    }
    (out, tag, originals)
}

pub(super) fn restore_shielded(text: &str, tag: &str, originals: &[String]) -> String {
    if originals.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(tag) {
        let start = pos + rel;
        let idx_start = start + tag.len();
        let idx_len = text[idx_start..].find('~').unwrap_or(0);
        let idx = decode_alpha_index(&text[idx_start..idx_start + idx_len]);
        out.push_str(&text[pos..start]);
        out.push_str(&originals[idx]);
        pos = idx_start + idx_len + 1;
    }
    out.push_str(&text[pos..]);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn alpha_index_roundtrips_multi_nibble() {
        assert_eq!(super::decode_alpha_index(&super::alpha_index(16)), 16);
    }
}
