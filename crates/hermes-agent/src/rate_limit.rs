//! Rate limit tracking for LLM providers.
//!
//! Parses `x-ratelimit-*`, `anthropic-ratelimit-*`, and `retry-after` headers
//! from HTTP responses and tracks bounded rate limit state per provider.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::fmt::rfc2822::DateTimeParser as Rfc2822Parser;
use jiff::Timestamp;
use reqwest::header::HeaderMap;

pub mod error_body_reset;

pub use error_body_reset::{parse_reset_delay_from_error_body, resolve_retry_delay_from_sources};

use error_body_reset::{
    apply_retry_after_fallback, exhausted_fallback_wait, resolve_exhausted_deadline, ResetCandidate,
};

/// Default wait when remaining requests reach zero without a reset header.
const DEFAULT_EXHAUSTED_BACKOFF: Duration = Duration::from_secs(1);
/// Upper bound on any parsed wait duration (7 days = 604,800 s) to prevent overflow or stalls.
const MAX_RESET_WAIT: Duration = Duration::from_secs(604_800);

const NANOS_PER_SEC: u128 = 1_000_000_000;
const EPOCH_SECS_THRESHOLD: u128 = 1_000_000_000;

/// `(upper_exclusive, unit_nanos)` tiers for Unix epoch s / ms / us / ns detection.
const EPOCH_SCALES: &[(u128, u128)] = &[
    (1_000_000_000_000, 1_000_000_000),
    (1_000_000_000_000_000, 1_000_000),
    (1_000_000_000_000_000_000, 1_000),
    (1_000_000_000_000_000_000_000, 1),
];

const DURATION_UNITS: &[(&str, u8, u128)] = &[
    ("d", 0x01, 86_400_000_000_000),
    ("h", 0x02, 3_600_000_000_000),
    ("m", 0x04, 60_000_000_000),
    ("s", 0x08, 1_000_000_000),
    ("ms", 0x10, 1_000_000),
    ("us", 0x20, 1_000),
    ("\u{00b5}s", 0x20, 1_000),
    ("\u{03bc}s", 0x20, 1_000),
    ("ns", 0x40, 1),
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum BucketKey {
    Generic,
    XRequests,
    XTokens,
    Anthropic(String),
}

#[derive(Debug, Clone)]
enum HeaderField {
    Remaining(BucketKey),
    Status(BucketKey),
    Reset(BucketKey),
}

#[derive(Default)]
struct BucketInfo {
    remaining: Option<u64>,
    rejected: bool,
    has_status: bool,
    reset: Option<Duration>,
    has_raw_reset: bool,
}

impl BucketInfo {
    fn is_exhausted(&self) -> bool {
        self.rejected || self.remaining == Some(0)
    }

    fn record_remaining(&mut self, rem: u64) {
        self.remaining = Some(self.remaining.map_or(rem, |cur| cur.min(rem)));
    }

    fn record_status(&mut self, rejected: bool) {
        self.has_status = true;
        self.rejected |= rejected;
    }

    fn record_reset(&mut self, wait: Option<Duration>) {
        self.has_raw_reset = true;
        if let Some(dur) = wait {
            self.reset = Some(self.reset.map_or(dur, |cur| cur.max(dur)));
        }
    }
}

/// Tracks rate limit state for a single provider endpoint.
#[derive(Debug)]
pub struct RateLimitTracker {
    state: Mutex<RateLimitState>,
}

#[derive(Debug, Clone, Default)]
struct RateLimitState {
    /// Number of remaining requests or tokens before hitting the limit.
    remaining: Option<u64>,
    /// When the rate limit window resets (as an Instant).
    reset_at: Option<Instant>,
    /// Active exhausted buckets mapped to their individual reset deadlines.
    exhausted: BTreeMap<BucketKey, Option<Instant>>,
    /// Explicit retry-after deadline from the server.
    retry_after: Option<Instant>,
}

impl RateLimitTracker {
    /// Create a new rate limit tracker with no initial state.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RateLimitState::default()),
        }
    }

    /// Check if we should wait before making the next request.
    ///
    /// Returns `Some(duration)` if we need to wait, `None` if we can proceed.
    pub fn should_wait(&self) -> Option<Duration> {
        self.should_wait_at(Instant::now())
    }

    fn should_wait_at(&self, now: Instant) -> Option<Duration> {
        let state = self.state.lock().ok()?;
        if let Some(wait) = remaining_wait(state.retry_after, now) {
            return Some(wait);
        }
        if state.remaining == Some(0) {
            // A bucket with no known reset keeps the default backoff once known resets pass.
            let unknown = state.reset_at.is_none() || state.exhausted.values().any(Option::is_none);
            return remaining_wait(state.reset_at, now)
                .or(unknown.then_some(DEFAULT_EXHAUSTED_BACKOFF));
        }
        None
    }

    /// Update rate limit state from HTTP response headers.
    ///
    /// Pairs each bucket's remaining/status header with its corresponding reset header:
    /// - `x-ratelimit-remaining` / `x-ratelimit-reset`
    /// - `x-ratelimit-remaining-requests` / `x-ratelimit-reset-requests`
    /// - `x-ratelimit-remaining-tokens` / `x-ratelimit-reset-tokens`
    /// - `anthropic-ratelimit-*-remaining` or `anthropic-ratelimit-*-status` /
    ///   `anthropic-ratelimit-*-reset`
    /// - `retry-after`: delay seconds, compound duration, HTTP-date, or RFC 3339 timestamp
    pub fn update_from_headers(&self, headers: &HeaderMap) {
        self.update_from_headers_at(headers, Instant::now(), SystemTime::now());
    }

    /// Update rate limit state from HTTP response headers and an optional 429 error body.
    pub fn update_from_headers_and_body(&self, headers: &HeaderMap, error_body: Option<&str>) {
        self.update_from_response_at(headers, error_body, Instant::now(), SystemTime::now());
    }

    fn update_from_headers_at(&self, headers: &HeaderMap, now: Instant, now_system: SystemTime) {
        self.update_from_response_at(headers, None, now, now_system);
    }

    fn update_from_response_at(
        &self,
        headers: &HeaderMap,
        error_body: Option<&str>,
        now: Instant,
        now_system: SystemTime,
    ) {
        let _ = self.state.lock().ok().map(|mut state| {
            let buckets = collect_buckets(headers, now_system);
            let body_wait =
                error_body.and_then(|body| parse_reset_delay_from_error_body(body, now_system));
            apply_buckets(&mut state, &buckets, body_wait, now);
            apply_retry_after_fallback(&mut state, headers, &buckets, body_wait, now, now_system);
        });
    }

    /// Reset the rate limit state (e.g., after switching API keys).
    pub fn reset(&self) {
        if let Ok(mut state) = self.state.lock() {
            *state = RateLimitState::default();
        }
    }

    /// Get the current remaining request count, if known.
    pub fn remaining(&self) -> Option<u64> {
        self.state.lock().ok().and_then(|s| s.remaining)
    }
}

impl Default for RateLimitTracker {
    fn default() -> Self {
        Self::new()
    }
}

fn remaining_wait(deadline: Option<Instant>, now: Instant) -> Option<Duration> {
    deadline
        .and_then(|until| until.checked_duration_since(now))
        .filter(|wait| !wait.is_zero())
}

fn classify_header(name: &str) -> Option<HeaderField> {
    use BucketKey::{Generic, XRequests, XTokens};
    use HeaderField::{Remaining, Reset};
    const X_HEADERS: &[(&str, HeaderField)] = &[
        ("x-ratelimit-remaining", Remaining(Generic)),
        ("x-ratelimit-remaining-requests", Remaining(XRequests)),
        ("x-ratelimit-remaining-tokens", Remaining(XTokens)),
        ("x-ratelimit-reset", Reset(Generic)),
        ("x-ratelimit-reset-requests", Reset(XRequests)),
        ("x-ratelimit-reset-tokens", Reset(XTokens)),
    ];
    if let Some(rest) = name.strip_prefix("anthropic-ratelimit-") {
        return classify_anthropic_header(rest);
    }
    X_HEADERS
        .iter()
        .find(|(header, _)| *header == name)
        .map(|(_, field)| field.clone())
}

fn classify_anthropic_header(rest: &str) -> Option<HeaderField> {
    if let Some(scope) = rest.strip_suffix("-remaining").filter(|s| !s.is_empty()) {
        return Some(HeaderField::Remaining(BucketKey::Anthropic(
            scope.to_owned(),
        )));
    }
    if let Some(scope) = rest.strip_suffix("-status").filter(|s| !s.is_empty()) {
        return Some(HeaderField::Status(BucketKey::Anthropic(scope.to_owned())));
    }
    rest.strip_suffix("-reset")
        .filter(|s| !s.is_empty())
        .map(|scope| HeaderField::Reset(BucketKey::Anthropic(scope.to_owned())))
}

fn collect_buckets(headers: &HeaderMap, now_system: SystemTime) -> BTreeMap<BucketKey, BucketInfo> {
    let mut buckets = BTreeMap::new();
    for (name, value) in headers {
        if let Some(field) = classify_header(name.as_str()) {
            let raw = std::str::from_utf8(value.as_bytes()).ok();
            apply_header_field(&mut buckets, field, raw, now_system);
        }
    }
    buckets
}

fn apply_header_field(
    buckets: &mut BTreeMap<BucketKey, BucketInfo>,
    field: HeaderField,
    raw: Option<&str>,
    now_system: SystemTime,
) {
    match field {
        HeaderField::Remaining(key) => {
            if let Some(rem) = raw.and_then(|s| s.trim().parse::<u64>().ok()) {
                buckets.entry(key).or_default().record_remaining(rem);
            }
        }
        HeaderField::Status(key) => {
            if let Some(rejected) = raw.map(str::trim).and_then(parse_bucket_status) {
                buckets.entry(key).or_default().record_status(rejected);
            }
        }
        HeaderField::Reset(key) => {
            let wait = raw.and_then(|s| parse_reset_value_at(s, now_system));
            buckets.entry(key).or_default().record_reset(wait);
        }
    }
}

fn parse_bucket_status(status: &str) -> Option<bool> {
    if status.eq_ignore_ascii_case("rejected") {
        Some(true)
    } else if status.eq_ignore_ascii_case("allowed")
        || status.eq_ignore_ascii_case("allowed_warning")
    {
        Some(false)
    } else {
        None
    }
}

fn apply_buckets(
    state: &mut RateLimitState,
    buckets: &BTreeMap<BucketKey, BucketInfo>,
    body_wait: Option<Duration>,
    now: Instant,
) {
    if buckets.values().any(BucketInfo::is_exhausted) {
        apply_exhausted_buckets(state, buckets, body_wait, now);
    } else if let Some(min_rem) = buckets.values().filter_map(|info| info.remaining).min() {
        clear_exhaustion(state, Some(min_rem));
    } else if buckets.values().any(|info| info.has_status) {
        clear_exhaustion(state, None);
    } else {
        apply_reset_only_updates(state, buckets, now);
    }
}

fn clear_exhaustion(state: &mut RateLimitState, remaining: Option<u64>) {
    state.remaining = remaining;
    state.exhausted.clear();
    state.reset_at = None;
}

fn apply_exhausted_buckets(
    state: &mut RateLimitState,
    buckets: &BTreeMap<BucketKey, BucketInfo>,
    body_wait: Option<Duration>,
    now: Instant,
) {
    let mut next_exhausted = BTreeMap::new();
    let response_wait = exhausted_fallback_wait(buckets, body_wait);
    for (key, info) in buckets.iter().filter(|(_, info)| info.is_exhausted()) {
        let own = ResetCandidate {
            wait: info.reset,
            saw_raw: info.has_raw_reset,
        };
        let sibling = sibling_bucket_reset(key, buckets);
        let prev_active = state
            .exhausted
            .get(key)
            .copied()
            .flatten()
            .filter(|&deadline| remaining_wait(Some(deadline), now).is_some());
        let deadline = resolve_exhausted_deadline(own, sibling, response_wait, prev_active, now);
        next_exhausted.insert(key.clone(), deadline);
    }
    state.remaining = Some(0);
    state.reset_at = next_exhausted.values().copied().flatten().max();
    state.exhausted = next_exhausted;
}

fn apply_reset_only_updates(
    state: &mut RateLimitState,
    buckets: &BTreeMap<BucketKey, BucketInfo>,
    now: Instant,
) {
    for (key, deadline) in &mut state.exhausted {
        if let Some(wait) = buckets.get(key).and_then(|info| info.reset) {
            *deadline = now.checked_add(wait).or(*deadline);
        }
    }
    state.reset_at = state.exhausted.values().copied().flatten().max();
}

fn sibling_bucket_reset(
    key: &BucketKey,
    buckets: &BTreeMap<BucketKey, BucketInfo>,
) -> ResetCandidate {
    match key {
        BucketKey::Generic => buckets
            .iter()
            .filter(|(k, b)| {
                matches!(k, BucketKey::XRequests | BucketKey::XTokens) && b.remaining.is_none()
            })
            .fold(ResetCandidate::default(), |acc, (_, b)| ResetCandidate {
                wait: match (acc.wait, b.reset) {
                    (Some(a), Some(c)) => Some(a.max(c)),
                    (a, c) => a.or(c),
                },
                saw_raw: acc.saw_raw || b.has_raw_reset,
            }),
        BucketKey::XRequests | BucketKey::XTokens => buckets
            .get(&BucketKey::Generic)
            .filter(|g| g.remaining.is_none())
            .map_or(ResetCandidate::default(), |g| ResetCandidate {
                wait: g.reset,
                saw_raw: g.has_raw_reset,
            }),
        BucketKey::Anthropic(_) => ResetCandidate::default(),
    }
}

fn parse_retry_after_headers(headers: &HeaderMap, now_system: SystemTime) -> Option<Duration> {
    headers
        .get_all("retry-after")
        .iter()
        .filter_map(|value| std::str::from_utf8(value.as_bytes()).ok())
        .filter_map(|raw| parse_retry_after_at(raw, now_system))
        .max()
}

/// Parse a reset header value: relative seconds, Unix epoch (s/ms/us/ns),
/// RFC 3339 / ISO-8601 timestamp, RFC 9110 HTTP-date, or compound duration.
fn parse_reset_value_at(s: &str, now_system: SystemTime) -> Option<Duration> {
    parse_wait_value(s, now_system, true)
}

/// Parse a `retry-after` header value: delay seconds, RFC 9110 HTTP-date,
/// RFC 3339 / ISO-8601 timestamp, or compound duration.
fn parse_retry_after_at(s: &str, now_system: SystemTime) -> Option<Duration> {
    parse_wait_value(s, now_system, false)
}

fn parse_wait_value(s: &str, now_system: SystemTime, epoch_aware: bool) -> Option<Duration> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_plain_decimal(trimmed) {
        return Some(if epoch_aware {
            parse_numeric_reset(trimmed, now_system)
        } else {
            parse_numeric_retry_after(trimmed)
        });
    }
    if let Some(ts) = trimmed
        .parse::<Timestamp>()
        .ok()
        .or_else(|| parse_http_date(trimmed, now_system))
    {
        return duration_until_timestamp(ts, now_system);
    }
    parse_duration_string(trimmed).map(|wait| wait.min(MAX_RESET_WAIT))
}

fn parse_numeric_retry_after(s: &str) -> Duration {
    let (int_str, frac_str) = s.split_once('.').unwrap_or((s, ""));
    let Ok(secs) = int_str.parse::<u64>() else {
        return MAX_RESET_WAIT;
    };
    let frac_nanos = fractional_nanos(frac_str, NANOS_PER_SEC).min(NANOS_PER_SEC) as u64;
    Duration::from_secs(secs)
        .saturating_add(Duration::from_nanos(frac_nanos))
        .min(MAX_RESET_WAIT)
}

fn parse_http_date(s: &str, now_system: SystemTime) -> Option<Timestamp> {
    static RFC2822: Rfc2822Parser = Rfc2822Parser::new();
    if let Ok(ts) = RFC2822.parse_timestamp(s) {
        return Some(ts);
    }
    parse_rfc850_date(s, now_system).or_else(|| {
        let dt = jiff::civil::DateTime::strptime("%a %b %e %H:%M:%S %Y", s).ok()?;
        jiff::tz::Offset::UTC.to_timestamp(dt).ok()
    })
}

fn parse_rfc850_date(s: &str, now_system: SystemTime) -> Option<Timestamp> {
    let (weekday, rest) = s.split_once(", ")?;
    let (date_part, time_gmt) = rest.split_once(' ')?;
    let (day_month, yy_str) = date_part.rsplit_once('-')?;
    let year = resolve_rfc850_year(yy_str, now_system)?;
    let expanded = format!("{weekday}, {day_month}-{year:04} {time_gmt}");
    let dt = jiff::civil::DateTime::strptime("%A, %d-%b-%Y %H:%M:%S GMT", &expanded).ok()?;
    jiff::tz::Offset::UTC.to_timestamp(dt).ok()
}

fn resolve_rfc850_year(yy_str: &str, now_system: SystemTime) -> Option<i32> {
    if yy_str.len() != 2 || !is_ascii_digits(yy_str) {
        return None;
    }
    let two_digit: i32 = yy_str.parse().ok()?;
    let now_ts = Timestamp::try_from(now_system).ok()?;
    let max_year = i32::from(jiff::tz::Offset::UTC.to_datetime(now_ts).year()) + 50;
    Some(max_year - (max_year - two_digit).rem_euclid(100))
}

fn duration_until_timestamp(target: Timestamp, now_system: SystemTime) -> Option<Duration> {
    let now = Timestamp::try_from(now_system).ok()?;
    let delta = target.duration_since(now);
    if delta.is_negative() {
        return Some(Duration::ZERO);
    }
    Some(delta.unsigned_abs().min(MAX_RESET_WAIT))
}

fn parse_numeric_reset(s: &str, now_system: SystemTime) -> Duration {
    let (int_str, frac_str) = s.split_once('.').unwrap_or((s, ""));
    let Ok(int_val) = int_str.parse::<u128>() else {
        return MAX_RESET_WAIT;
    };
    if int_val < EPOCH_SECS_THRESHOLD {
        let nanos = int_val * NANOS_PER_SEC + fractional_nanos(frac_str, NANOS_PER_SEC);
        return nanos_to_duration(nanos).min(MAX_RESET_WAIT);
    }
    let Some(&(_, unit_nanos)) = EPOCH_SCALES.iter().find(|&&(limit, _)| int_val < limit) else {
        return MAX_RESET_WAIT;
    };
    let target_nanos = int_val * unit_nanos + fractional_nanos(frac_str, unit_nanos);
    let now_epoch = now_system
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    nanos_to_duration(target_nanos)
        .saturating_sub(now_epoch)
        .min(MAX_RESET_WAIT)
}

/// Parse a compound or single-unit duration string such as `1m30s`, `2h5m10s`,
/// `1h2m3.5s`, `500ms`, `250us`, `250µs`, `1d2h`, or plain seconds like `5`.
fn parse_duration_string(s: &str) -> Option<Duration> {
    let mut rest = s.trim();
    if rest.is_empty() {
        return None;
    }
    if is_plain_decimal(rest) {
        return decimal_to_duration(rest, NANOS_PER_SEC);
    }
    let mut total = Duration::ZERO;
    let mut seen_units = 0u8;
    for _ in 0..7 {
        if rest.is_empty() {
            return Some(total);
        }
        let (part, bit, next) = parse_duration_segment(rest)?;
        if (seen_units & bit) != 0 {
            return None;
        }
        seen_units |= bit;
        total = total.checked_add(part)?;
        rest = next;
    }
    rest.is_empty().then_some(total)
}

fn parse_duration_segment(rest: &str) -> Option<(Duration, u8, &str)> {
    let num_end = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    let after_num = &rest[num_end..];
    let unit_end = after_num
        .find(|c: char| c.is_ascii_digit() || c == '.')
        .unwrap_or(after_num.len());
    let (bit, unit_nanos) = lookup_duration_unit(&after_num[..unit_end])?;
    let part = decimal_to_duration(&rest[..num_end], unit_nanos)?;
    Some((part, bit, &after_num[unit_end..]))
}

fn lookup_duration_unit(unit: &str) -> Option<(u8, u128)> {
    DURATION_UNITS
        .iter()
        .find(|(name, _, _)| *name == unit)
        .map(|&(_, bit, nanos)| (bit, nanos))
}

fn decimal_to_duration(num_str: &str, unit_nanos: u128) -> Option<Duration> {
    if !is_plain_decimal(num_str) {
        return None;
    }
    let (int_str, frac_str) = num_str.split_once('.').unwrap_or((num_str, ""));
    let int_nanos = int_str.parse::<u128>().ok()?.checked_mul(unit_nanos)?;
    let frac_nanos = fractional_nanos(frac_str, unit_nanos);
    let total_nanos = int_nanos.checked_add(frac_nanos)?;
    let secs = u64::try_from(total_nanos / NANOS_PER_SEC).ok()?;
    let subsec_nanos = (total_nanos % NANOS_PER_SEC) as u32;
    Some(Duration::new(secs, subsec_nanos))
}

fn fractional_nanos(frac_str: &str, unit_nanos: u128) -> u128 {
    let mut frac_val = 0u128;
    let mut scale = 1u128;
    for byte in frac_str.bytes().take(15) {
        frac_val = frac_val * 10 + u128::from(byte - b'0');
        scale *= 10;
    }
    (frac_val * unit_nanos) / scale
}

fn is_plain_decimal(s: &str) -> bool {
    match s.split_once('.') {
        Some((int_part, frac_part)) => is_ascii_digits(int_part) && is_ascii_digits(frac_part),
        None => is_ascii_digits(s),
    }
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn nanos_to_duration(nanos: u128) -> Duration {
    let secs = (nanos / NANOS_PER_SEC) as u64;
    Duration::new(secs, (nanos % NANOS_PER_SEC) as u32)
}

#[cfg(test)]
#[path = "rate_limit_parsing_tests.rs"]
mod parsing_tests;
#[cfg(test)]
#[path = "rate_limit_tests.rs"]
mod tests;
