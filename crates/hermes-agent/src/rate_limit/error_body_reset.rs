//! Rate-limit reset extraction from 429 error bodies and expired-wait fallback resolution.
//!
//! Extracts positive, bounded retry waits from JSON error envelopes (including nested
//! serialized JSON error strings and OpenRouter `metadata.headers`) and human-readable
//! error prose, distinguishing absolute Unix-epoch/ISO-8601/HTTP-date instants from
//! relative durations and falling through expired or malformed reset candidates.

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};

use super::{
    collect_buckets, decimal_to_duration, fractional_nanos, is_plain_decimal, nanos_to_duration,
    parse_duration_string, parse_http_date, parse_retry_after_headers, remaining_wait,
    sibling_bucket_reset, BucketInfo, BucketKey, RateLimitState, EPOCH_SCALES,
    EPOCH_SECS_THRESHOLD, MAX_RESET_WAIT, NANOS_PER_SEC,
};

/// Maximum 429 error body size inspected for reset hints (64 KiB).
const MAX_ERROR_BODY_BYTES: usize = 65_536;
/// Maximum recursion depth for nested serialized JSON error strings.
const MAX_NESTED_JSON_DEPTH: u8 = 3;
/// Maximum bytes after each prose trigger or key inspected for its value, keeping scans linear.
const MAX_HINT_TAIL: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueKind {
    Instant,
    DelayOrInstant,
    Millis,
}

const TEXT_FIELD_KEYS: &str = "message error_description error detail";
const NESTED_JSON_KEYS: &str = "error message error_description detail";
const INSTANT_TRIGGERS: &str = "resets at|reset at|try again at|retry at|available at";
const DURATION_TRIGGERS: &str = "try again in|retry in|retry after|resets in|reset in|wait";

const PROSE_UNIT_GROUPS: &[(&str, u8, u128)] = &[
    ("d day days", 0x01, 86_400_000_000_000),
    ("h hr hrs hour hours", 0x02, 3_600_000_000_000),
    ("m min mins minute minutes", 0x04, 60_000_000_000),
    ("s sec secs second seconds", 0x08, 1_000_000_000),
    ("ms msec msecs millisecond milliseconds", 0x10, 1_000_000),
    ("us \u{00b5}s \u{03bc}s", 0x20, 1_000),
    ("ns", 0x40, 1),
];

/// Parsed reset candidate for a single rate-limit bucket header.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ResetCandidate {
    pub(super) wait: Option<Duration>,
    pub(super) saw_raw: bool,
}

/// Extract a usable positive reset delay from a 429 error body.
///
/// Supports structured JSON payloads (`error.reset_at`, `reset_at`, `resets_at`,
/// `reset_time`, `resets_in_seconds`, `retry_after`, `retry_after_ms`, `retryAfter`,
/// OpenRouter `metadata.headers`, and nested serialized JSON error strings) as well
/// as human-readable prose (`"try again in 12s"`, `"try again in 2m30s"`,
/// `"retry after 45 seconds"`, `"reset at 2026-12-18T13:00:00Z"`).
///
/// Unix epoch values (`>= 1_000_000_000` for seconds, `>= 1_000_000_000_000` for
/// milliseconds) and ISO-8601/HTTP-date timestamps are interpreted strictly as
/// instants relative to `now_system`. Malformed, non-finite, negative, zero, and
/// already-expired (`<= now_system`) values return `None` so later candidates apply.
#[must_use]
pub fn parse_reset_delay_from_error_body(body: &str, now_system: SystemTime) -> Option<Duration> {
    let trimmed = (body.len() <= MAX_ERROR_BODY_BYTES)
        .then(|| body.trim())
        .filter(|s| !s.is_empty())?;
    if trimmed.starts_with('{') {
        if let Ok(root) = serde_json::from_str::<Map<String, Value>>(trimmed) {
            return extract_from_json_object(&root, now_system, 0);
        }
    }
    extract_embedded_json_delay(trimmed, now_system, 0)
        .or_else(|| parse_reset_delay_from_text(trimmed, now_system))
}

/// Resolve the best usable positive retry wait across response headers and an optional 429 body.
///
/// Sources are evaluated with expired/malformed fallthrough in precedence order:
/// 1. `retry-after` header(s)
/// 2. Exhausted bucket reset headers (falling through expired own resets to unpaired siblings)
/// 3. Remaining standalone reset headers (excluding unexhausted buckets and statusless unified windows)
/// 4. Structured and prose reset hints from `error_body`
#[must_use]
pub fn resolve_retry_delay_from_sources(
    headers: &HeaderMap,
    error_body: Option<&str>,
    now_system: SystemTime,
) -> Option<Duration> {
    if let Some(wait) = positive_wait(parse_retry_after_headers(headers, now_system)) {
        return Some(wait);
    }
    let buckets = collect_buckets(headers, now_system);
    exhausted_buckets_positive_wait(&buckets)
        .or_else(|| standalone_reset_wait(&buckets))
        .or_else(|| error_body.and_then(|b| parse_reset_delay_from_error_body(b, now_system)))
}

/// Resolve the deadline for a single exhausted bucket with expired-wait fallthrough.
pub(super) fn resolve_exhausted_deadline(
    own: ResetCandidate,
    sibling: ResetCandidate,
    response_wait: Option<Duration>,
    prev_active: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    if let Some(dur) = positive_wait(own.wait) {
        return now.checked_add(dur).or(prev_active);
    }
    let fallback = positive_wait(sibling.wait).or(response_wait);
    if own.wait.is_some() {
        return fallback.and_then(|d| now.checked_add(d)).or(Some(now));
    }
    if own.saw_raw {
        return prev_active.or_else(|| fallback.and_then(|d| now.checked_add(d)));
    }
    fallback
        .and_then(|d| now.checked_add(d).or(prev_active))
        .or_else(|| sibling.wait.map(|_| now))
        .or_else(|| sibling.saw_raw.then_some(prev_active).flatten())
}

/// Apply `retry-after` headers with expired-wait fallthrough to standalone headers or body wait.
pub(super) fn apply_retry_after_fallback(
    state: &mut RateLimitState,
    headers: &HeaderMap,
    buckets: &BTreeMap<BucketKey, BucketInfo>,
    body_wait: Option<Duration>,
    now: Instant,
    now_system: SystemTime,
) {
    let retry_after = parse_retry_after_headers(headers, now_system);
    if let Some(wait) = positive_wait(retry_after) {
        state.retry_after = now.checked_add(wait).or(state.retry_after);
        return;
    }
    if retry_after.is_some() {
        state.retry_after = Some(now);
    }
    let active_reset = state.remaining == Some(0) && remaining_wait(state.reset_at, now).is_some();
    if active_reset || (!headers.contains_key("retry-after") && body_wait.is_none()) {
        return;
    }
    let fb = standalone_reset_wait(buckets).or_else(|| positive_wait(body_wait));
    state.retry_after = fb.and_then(|w| now.checked_add(w)).or(state.retry_after);
}

fn positive_wait(wait: Option<Duration>) -> Option<Duration> {
    wait.filter(|d| !d.is_zero())
}

fn clamp_positive(dur: Duration) -> Option<Duration> {
    (!dur.is_zero()).then(|| dur.min(MAX_RESET_WAIT))
}

fn exhausted_buckets_positive_wait(buckets: &BTreeMap<BucketKey, BucketInfo>) -> Option<Duration> {
    buckets
        .iter()
        .filter(|(_, info)| info.is_exhausted())
        .filter_map(|(k, b)| {
            positive_wait(b.reset).or_else(|| positive_wait(sibling_bucket_reset(k, buckets).wait))
        })
        .max()
}

/// Response-wide wait for exhausted buckets without their own: standalone resets, then the body.
///
/// Applies only when no exhausted bucket or its sibling supplies a positive header wait, so the
/// tracker follows the same source order as [`resolve_retry_delay_from_sources`].
pub(super) fn exhausted_fallback_wait(
    buckets: &BTreeMap<BucketKey, BucketInfo>,
    body_wait: Option<Duration>,
) -> Option<Duration> {
    exhausted_buckets_positive_wait(buckets)
        .is_none()
        .then(|| standalone_reset_wait(buckets).or(body_wait))
        .flatten()
}

fn standalone_reset_wait(buckets: &BTreeMap<BucketKey, BucketInfo>) -> Option<Duration> {
    buckets
        .iter()
        .filter(|(k, b)| {
            b.remaining.is_none()
                && !b.has_status
                && !matches!(k, BucketKey::Anthropic(s) if s.starts_with("unified"))
        })
        .filter_map(|(_, b)| positive_wait(b.reset))
        .max()
}

fn extract_from_json_object(
    root: &Map<String, Value>,
    now: SystemTime,
    depth: u8,
) -> Option<Duration> {
    let scopes = [
        root.get("error").and_then(Value::as_object),
        root.get("detail").and_then(Value::as_object),
        Some(root),
    ];
    let nested = |t: &str| extract_embedded_json_delay(t, now, depth + 1);
    let prose = |t: &str| {
        (!t.trim().starts_with('{'))
            .then(|| parse_reset_delay_from_text(t, now))
            .flatten()
    };
    extract_json_fields(&scopes, now)
        .or_else(|| extract_metadata_header_wait(&scopes, now))
        .or_else(|| {
            (depth < MAX_NESTED_JSON_DEPTH)
                .then(|| scan_json_strings(&scopes, NESTED_JSON_KEYS, nested))
                .flatten()
        })
        .or_else(|| scan_json_strings(&scopes, TEXT_FIELD_KEYS, prose))
}

fn extract_json_fields(
    scopes: &[Option<&Map<String, Value>>],
    now: SystemTime,
) -> Option<Duration> {
    use ValueKind::{DelayOrInstant, Instant, Millis};
    const GROUPS: &[(&str, ValueKind)] = &[
        (
            "resets_at reset_at reset_time resetsAt resetAt resetTime",
            Instant,
        ),
        (
            "resets_in_seconds reset_in_seconds resets_in reset_in",
            DelayOrInstant,
        ),
        (
            "retry_after_ms retryAfterMs resets_in_ms reset_in_ms",
            Millis,
        ),
        ("retry_after retryAfter", DelayOrInstant),
    ];
    GROUPS.iter().find_map(|&(keys, kind)| {
        scopes.iter().flatten().find_map(|s| {
            keys.split(' ')
                .find_map(|k| parse_json_scalar(s.get(k)?, kind, now))
        })
    })
}

fn parse_json_scalar(value: &Value, kind: ValueKind, now: SystemTime) -> Option<Duration> {
    match value {
        Value::String(s) => parse_value_str(s, kind, now),
        Value::Number(num) => parse_value_str(&num.to_string(), kind, now),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

fn extract_metadata_header_wait(
    scopes: &[Option<&Map<String, Value>>],
    now: SystemTime,
) -> Option<Duration> {
    scopes.iter().flatten().find_map(|scope| {
        let headers = scope.get("metadata")?.get("headers")?.as_object()?;
        ["retry-after", "x-ratelimit-reset"].iter().find_map(|&t| {
            headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(t))
                .find_map(|(_, v)| parse_json_scalar(v, ValueKind::DelayOrInstant, now))
        })
    })
}

fn scan_json_strings<F>(
    scopes: &[Option<&Map<String, Value>>],
    keys: &str,
    parse: F,
) -> Option<Duration>
where
    F: Fn(&str) -> Option<Duration>,
{
    scopes.iter().flatten().find_map(|s| {
        keys.split(' ')
            .find_map(|k| s.get(k).and_then(Value::as_str).and_then(&parse))
    })
}

fn extract_embedded_json_delay(text: &str, now: SystemTime, depth: u8) -> Option<Duration> {
    let (start, end) = (text.find('{')?, text.rfind('}')?);
    serde_json::from_str::<Map<String, Value>>(text.get(start..=end)?)
        .ok()
        .and_then(|root| extract_from_json_object(&root, now, depth))
}

fn parse_value_str(s: &str, kind: ValueKind, now: SystemTime) -> Option<Duration> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_plain_decimal(trimmed) {
        return parse_decimal_by_kind(trimmed, kind, now);
    }
    if let Some(wait) = parse_scientific_by_kind(trimmed, kind, now) {
        return Some(wait);
    }
    if kind == ValueKind::Millis {
        return None;
    }
    if let Some(ts) = trimmed
        .parse::<Timestamp>()
        .ok()
        .or_else(|| parse_http_date(trimmed, now))
    {
        return positive_duration_until(ts, now);
    }
    (kind == ValueKind::DelayOrInstant)
        .then(|| parse_duration_string(trimmed).and_then(clamp_positive))
        .flatten()
}

fn parse_decimal_by_kind(s: &str, kind: ValueKind, now: SystemTime) -> Option<Duration> {
    if kind == ValueKind::Millis {
        return decimal_to_duration(s, 1_000_000).and_then(clamp_positive);
    }
    let (int_str, frac_str) = s.split_once('.').unwrap_or((s, ""));
    let int_val: u128 = int_str.parse().ok()?;
    if int_val >= EPOCH_SECS_THRESHOLD {
        let &(_, ns) = EPOCH_SCALES.iter().find(|&&(lim, _)| int_val < lim)?;
        let target = nanos_to_duration(int_val * ns + fractional_nanos(frac_str, ns));
        return wait_until_epoch(target, now);
    }
    (kind != ValueKind::Instant)
        .then(|| decimal_to_duration(s, NANOS_PER_SEC).and_then(clamp_positive))
        .flatten()
}

/// Rewrite `<decimal>e<exponent>` as a plain decimal so it takes the exact integer path.
fn parse_scientific_by_kind(s: &str, kind: ValueKind, now: SystemTime) -> Option<Duration> {
    let (mantissa, exp) = s.split_once(['e', 'E'])?;
    let exp: i8 = exp.parse().ok()?;
    if !is_plain_decimal(mantissa) {
        return None;
    }
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{int}{frac}");
    let point = int.len() as isize + isize::from(exp);
    let decimal = match usize::try_from(point) {
        Ok(p) if p >= digits.len() => format!("{digits}{}", "0".repeat(p - digits.len())),
        Ok(p) if p > 0 => format!("{}.{}", &digits[..p], &digits[p..]),
        _ => format!("0.{}{digits}", "0".repeat(point.unsigned_abs())),
    };
    parse_decimal_by_kind(&decimal, kind, now)
}

fn wait_until_epoch(target: Duration, now: SystemTime) -> Option<Duration> {
    let now_epoch = now.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    target.checked_sub(now_epoch).and_then(clamp_positive)
}

fn positive_duration_until(target: Timestamp, now: SystemTime) -> Option<Duration> {
    let now_ts = Timestamp::try_from(now).ok()?;
    (target > now_ts)
        .then(|| target.duration_since(now_ts).unsigned_abs())
        .and_then(clamp_positive)
}

fn parse_reset_delay_from_text(text: &str, now: SystemTime) -> Option<Duration> {
    use ValueKind::{DelayOrInstant, Instant, Millis};
    const KV_GROUPS: &[(&str, ValueKind)] = &[
        ("resets_at reset_at reset_time", Instant),
        ("retry_after_ms retryafterms resets_in_ms", Millis),
        ("resets_in_seconds retry_after retryafter", DelayOrInstant),
    ];
    let lower = text.to_ascii_lowercase();
    scan_word_matches(text, &lower, INSTANT_TRIGGERS.split('|'), |_, tail| {
        strip_trigger_sep(tail).and_then(|r| extract_instant_from_prefix(r, now))
    })
    .or_else(|| {
        scan_word_matches(text, &lower, DURATION_TRIGGERS.split('|'), |trig, tail| {
            strip_trigger_sep(tail).and_then(|r| parse_duration_trigger_tail(trig, r, now))
        })
    })
    .or_else(|| {
        KV_GROUPS.iter().find_map(|&(keys, kind)| {
            scan_word_matches(text, &lower, keys.split(' '), |_, tail| {
                extract_kv_value(tail).and_then(|raw| parse_value_str(raw, kind, now))
            })
        })
    })
}

fn scan_word_matches<'a, I, F>(text: &str, lower: &str, needles: I, on_match: F) -> Option<Duration>
where
    I: IntoIterator<Item = &'a str>,
    F: Fn(&str, &str) -> Option<Duration>,
{
    for needle in needles {
        for (start, _) in lower.match_indices(needle) {
            if has_preceding_word_byte(lower, start) {
                continue;
            }
            let tail = &text[start + needle.len()..];
            let cut = tail.floor_char_boundary(MAX_HINT_TAIL);
            // Drop a token that crosses the bound rather than read its truncated prefix.
            let split = tail[cut..].starts_with(char::is_alphanumeric);
            let bounded = tail[..cut].trim_end_matches(|c: char| split && c.is_alphanumeric());
            if let Some(wait) = on_match(needle, bounded) {
                return Some(wait);
            }
        }
    }
    None
}

fn has_preceding_word_byte(lower: &str, idx: usize) -> bool {
    idx.checked_sub(1)
        .is_some_and(|i| lower.as_bytes()[i].is_ascii_alphanumeric() || lower.as_bytes()[i] == b'_')
}

fn strip_trigger_sep(tail: &str) -> Option<&str> {
    let first = tail.as_bytes().first().copied()?;
    matches!(first, b' ' | b'\t' | b'\r' | b'\n' | b':' | b'=')
        .then(|| tail.trim_start_matches([' ', '\t', '\r', '\n', ':', '=', '"', '\'']))
}

fn parse_duration_trigger_tail(trigger: &str, rest: &str, now: SystemTime) -> Option<Duration> {
    if let Some(wait) = parse_prose_duration(rest) {
        return Some(wait);
    }
    if trigger != "retry after" {
        return None;
    }
    extract_instant_from_prefix(rest, now).or_else(|| {
        let tok = take_value_token(rest);
        let unit_follows = rest[tok.len()..]
            .trim_start_matches([' ', '\t'])
            .starts_with(|c: char| c.is_alphanumeric() || matches!(c, '/' | '_' | '-'));
        (is_plain_decimal(tok) && !unit_follows)
            .then(|| parse_decimal_by_kind(tok, ValueKind::DelayOrInstant, now))
            .flatten()
    })
}

fn extract_instant_from_prefix(rest: &str, now: SystemTime) -> Option<Duration> {
    parse_value_str(take_value_token(rest), ValueKind::Instant, now).or_else(|| {
        let bound = rest
            .find(['\n', '\r', ';', ')', ']', '}', '"', '\''])
            .unwrap_or(rest.len());
        let slice = &rest[..bound];
        let cand = slice.find("GMT").map_or_else(
            || slice.trim().trim_end_matches(['.', ',', '!', '?']),
            |i| slice[..i + 3].trim(),
        );
        parse_http_date(cand, now).and_then(|ts| positive_duration_until(ts, now))
    })
}

fn take_value_token(rest: &str) -> &str {
    let end = rest
        .find([' ', '\t', '\r', '\n', ',', ';', ')', ']', '}', '"', '\''])
        .unwrap_or(rest.len());
    rest[..end].trim_end_matches(['.', '!', '?'])
}

fn parse_prose_duration(input: &str) -> Option<Duration> {
    let (mut rest, mut total, mut seen) = (input, Duration::ZERO, 0u8);
    for _ in 0..PROSE_UNIT_GROUPS.len() {
        let Some((part, bit, next)) = parse_prose_segment(rest) else {
            break;
        };
        if (seen & bit) != 0 {
            return None;
        }
        seen |= bit;
        total = part.and_then(|p| total.checked_add(p))?;
        rest = next;
        let Some(after_sep) = advance_prose_separator(rest) else {
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                continue;
            }
            break;
        };
        rest = after_sep;
    }
    clamp_positive(total)
}

/// Parse one `<number><unit>` segment; the inner `None` marks a value too large for a `Duration`.
fn parse_prose_segment(rest: &str) -> Option<(Option<Duration>, u8, &str)> {
    let num_end = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    let num_str = &rest[..num_end];
    if !is_plain_decimal(num_str) {
        return None;
    }
    let (unit, after_unit) = split_prose_unit(rest[num_end..].trim_start_matches([' ', '\t']))?;
    let lower = unit.to_ascii_lowercase();
    let &(_, bit, ns) = PROSE_UNIT_GROUPS
        .iter()
        .find(|(names, _, _)| names.split(' ').any(|n| n == lower))?;
    Some((decimal_to_duration(num_str, ns), bit, after_unit))
}

fn split_prose_unit(after_num: &str) -> Option<(&str, &str)> {
    let unit_end = after_num
        .char_indices()
        .take_while(|&(_, ch)| ch.is_ascii_alphabetic() || matches!(ch, '\u{00b5}' | '\u{03bc}'))
        .last()
        .map(|(i, ch)| i + ch.len_utf8())?;
    let after_unit = &after_num[unit_end..];
    let bad = after_unit
        .as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'_' | b'/' | b'-'));
    (!bad).then_some((&after_num[..unit_end], after_unit))
}

fn advance_prose_separator(rest: &str) -> Option<&str> {
    let trimmed = rest.trim_start_matches([' ', '\t', ',']);
    if trimmed.len() == rest.len() {
        return None;
    }
    let next = trimmed
        .get(..3)
        .filter(|p| p.eq_ignore_ascii_case("and"))
        .and_then(|_| trimmed[3..].strip_prefix([' ', '\t']))
        .map_or(trimmed, |s| s.trim_start_matches([' ', '\t']));
    next.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_digit)
        .then_some(next)
}

fn extract_kv_value(after_key: &str) -> Option<&str> {
    let val_start = after_key
        .trim_start_matches(['\'', '"', ' ', '\t'])
        .strip_prefix([':', '='])?
        .trim_start_matches([' ', '\t']);
    if let Some(q) = val_start
        .bytes()
        .next()
        .filter(|&b| b == b'\'' || b == b'"')
    {
        let inner = &val_start[1..];
        return Some(&inner[..inner.find(q as char)?]);
    }
    let end = val_start
        .find([' ', '\t', '\r', '\n', ',', '}', ']', ')', ';'])
        .unwrap_or(val_start.len());
    (!val_start[..end].is_empty()).then_some(&val_start[..end])
}

#[cfg(test)]
#[path = "error_body_reset_tests.rs"]
mod tests;
