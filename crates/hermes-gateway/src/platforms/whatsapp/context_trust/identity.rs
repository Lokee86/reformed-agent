//! WhatsApp identity parsing, trust normalization, and prompt-safe sanitization.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NormalizedTrustId {
    NonUserJid(String),
    User(String),
    Opaque(String),
}

pub(in crate::platforms::whatsapp) fn clean_str(raw: &str) -> Option<&str> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

pub(super) fn raw_identity_str(value: Option<&Value>) -> Option<String> {
    let raw = value.and_then(Value::as_str)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if raw.chars().any(char::is_control) {
        Some(raw.to_string())
    } else {
        Some(trimmed.to_string())
    }
}

pub(super) fn is_broadcast_or_newsletter(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    lower == "status@broadcast" || lower.ends_with("@newsletter")
}

pub(super) fn is_non_user_jid(value: &str) -> bool {
    is_broadcast_or_newsletter(value) || value.trim().to_ascii_lowercase().ends_with("@g.us")
}

pub(super) fn normalize_trust_id(value: &str) -> Option<NormalizedTrustId> {
    let trimmed = clean_str(value)?;
    if trimmed == "*" {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(non_user) = parse_non_user_jid(&lower) {
        return Some(NormalizedTrustId::NonUserJid(non_user));
    }
    if lower.contains('@') {
        return parse_user_jid(&lower).map(NormalizedTrustId::User);
    }
    normalize_plain_trust_id(&lower)
}

pub(in crate::platforms::whatsapp) fn is_valid_cloud_recipient(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    if lower.contains('@') {
        return parse_user_jid(&lower).is_some() || parse_non_user_jid(&lower).is_some();
    }
    is_valid_formatted_phone(raw)
}

fn parse_non_user_jid(lower: &str) -> Option<String> {
    if lower == "status@broadcast" {
        return Some(lower.to_string());
    }
    let local = lower
        .strip_suffix("@g.us")
        .or_else(|| lower.strip_suffix("@newsletter"))?;
    let valid = !local.is_empty()
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    valid.then(|| lower.to_string())
}

fn parse_user_jid(lower: &str) -> Option<String> {
    let prefix = lower
        .strip_suffix("@s.whatsapp.net")
        .or_else(|| lower.strip_suffix("@lid"))?;
    let base = match prefix.split_once(':') {
        Some((base, device))
            if !device.is_empty() && device.bytes().all(|b| b.is_ascii_digit()) =>
        {
            base
        }
        Some(_) => return None,
        None => prefix,
    };
    let digits = base.strip_prefix('+').unwrap_or(base);
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.to_string())
}

fn is_valid_formatted_phone(raw: &str) -> bool {
    let body = raw.strip_prefix('+').unwrap_or(raw);
    body.chars()
        .all(|ch| ch.is_ascii_digit() || matches!(ch, ' ' | '-' | '(' | ')' | '.'))
        && body.bytes().any(|b| b.is_ascii_digit())
}

fn normalize_plain_trust_id(lower: &str) -> Option<NormalizedTrustId> {
    if is_valid_formatted_phone(lower) {
        let digits: String = lower.chars().filter(char::is_ascii_digit).collect();
        return Some(NormalizedTrustId::User(digits));
    }
    lower
        .chars()
        .any(|ch| ch.is_ascii_alphanumeric())
        .then(|| NormalizedTrustId::Opaque(lower.to_string()))
}

pub(in crate::platforms::whatsapp) fn is_allowlisted_id(
    allowlist: &[String],
    candidate: &str,
) -> bool {
    let Some(normalized) = normalize_trust_id(candidate) else {
        return false;
    };
    allowlist
        .iter()
        .any(|entry| normalize_trust_id(entry).as_ref() == Some(&normalized))
}

fn is_bidi_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub(super) fn sanitize_context_text(raw: &str) -> String {
    raw.replace("\r\n", "\n")
        .replace(['\r', '\u{2028}', '\u{2029}'], "\n")
        .chars()
        .filter(|&ch| (!ch.is_control() || matches!(ch, '\n' | '\t')) && !is_bidi_format_char(ch))
        .collect()
}

pub(super) fn sanitize_inline_field(raw: &str) -> String {
    raw.chars()
        .filter(|&ch| {
            !ch.is_control()
                && !is_bidi_format_char(ch)
                && !matches!(ch, '\u{2028}' | '\u{2029}' | '[' | ']' | '(' | ')' | ';')
        })
        .collect::<String>()
        .trim()
        .to_string()
}
