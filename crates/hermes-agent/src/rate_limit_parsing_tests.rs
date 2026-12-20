use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use reqwest::header::{HeaderMap, HeaderValue};

use super::*;

fn fixed_clock() -> (Instant, SystemTime, u128) {
    let ts: Timestamp = "2026-12-18T12:34:00Z"
        .parse()
        .expect("valid fixed timestamp");
    (Instant::now(), SystemTime::from(ts), ts.as_second() as u128)
}

#[test]
fn test_parse_duration_string_valid_and_compound() {
    let cases = [
        ("5", Duration::from_secs(5)),
        ("1.5", Duration::from_millis(1_500)),
        ("0.005", Duration::from_millis(5)),
        ("100ns", Duration::from_nanos(100)),
        ("250us", Duration::from_micros(250)),
        ("250\u{00b5}s", Duration::from_micros(250)),
        ("250\u{03bc}s", Duration::from_micros(250)),
        ("200ms", Duration::from_millis(200)),
        ("500ms", Duration::from_millis(500)),
        ("1s", Duration::from_secs(1)),
        ("1.5s", Duration::from_millis(1_500)),
        ("2m", Duration::from_secs(120)),
        ("1m30s", Duration::from_secs(90)),
        ("2h5m10s", Duration::from_secs(7_510)),
        ("1h2m3.5s", Duration::from_millis(3_723_500)),
        ("1d2h", Duration::from_secs(93_600)),
        (" 1s500ms250us100ns ", Duration::new(1, 500_250_100)),
        (
            "1d2h3m4s500ms250us100ns",
            Duration::new(93_784, 500_250_100),
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(
            parse_duration_string(input),
            Some(expected),
            "input={input}"
        );
    }
}

#[test]
fn test_parse_duration_string_rejects_malformed_and_overflow() {
    let invalid = [
        "",
        "   ",
        "-1",
        "-1s",
        "-0",
        "+5s",
        "NaN",
        "NaNs",
        "inf",
        "-inf",
        "infinity",
        "s",
        "ms",
        ".",
        ".5s",
        "1.s",
        "1.2.3s",
        "1m30",
        "1m 30s",
        "1m-30s",
        "1d1d",
        "1h1h",
        "1m1m",
        "1s1s",
        "1ms1ms",
        "10us20\u{00b5}s",
        "10\u{03bc}s20us",
        "1ns1ns",
        "1d2h3m4s500ms250us100ns1s",
        "1e5s",
        "1sfoo",
        "1w",
        "99999999999999999999s",
        "9999999999999999999999999999999999999999s",
        "18446744073709551615s1s",
    ];
    for input in invalid {
        assert_eq!(parse_duration_string(input), None, "input={input}");
    }
}

#[test]
fn test_unix_epoch_units_relative_seconds_and_saturation() {
    let (_, sys0, now_secs) = fixed_clock();
    assert_eq!(MAX_RESET_WAIT, Duration::from_secs(604_800));
    let cases = [
        ("10".to_string(), Duration::from_secs(10)),
        ("0.25".to_string(), Duration::from_millis(250)),
        ("1.25".to_string(), Duration::from_millis(1_250)),
        ("999999999".to_string(), MAX_RESET_WAIT),
        ("1000000000".to_string(), Duration::ZERO),
        ("1000000000000".to_string(), Duration::ZERO),
        (format!("{}", now_secs + 42), Duration::from_secs(42)),
        (
            format!("{}.5", now_secs + 10),
            Duration::from_millis(10_500),
        ),
        (
            format!("{}", (now_secs + 42) * 1_000 + 250),
            Duration::from_millis(42_250),
        ),
        (
            format!("{}", (now_secs + 42) * 1_000_000 + 250_000),
            Duration::from_millis(42_250),
        ),
        (
            format!("{}", (now_secs + 42) * 1_000_000_000 + 250_000_000),
            Duration::from_millis(42_250),
        ),
        ("1500000000".to_string(), Duration::ZERO),
        ("1500000000000".to_string(), Duration::ZERO),
        ("4000000000".to_string(), MAX_RESET_WAIT),
        ("1000000000000000000000".to_string(), MAX_RESET_WAIT),
        (
            "9999999999999999999999999999999999999999".to_string(),
            MAX_RESET_WAIT,
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(
            parse_reset_value_at(&input, sys0),
            Some(expected),
            "{input}"
        );
    }
}

#[test]
fn test_iso8601_and_rfc9110_http_date_parsing() {
    let (_, sys0, _) = fixed_clock();
    let valid = [
        ("2026-12-18T12:34:56Z", Duration::from_secs(56)),
        ("2026-12-18T12:34:56z", Duration::from_secs(56)),
        ("2026-12-18 12:34:56Z", Duration::from_secs(56)),
        ("2026-12-18T12:34:56.250Z", Duration::from_millis(56_250)),
        ("2026-12-18T14:34:56+02:00", Duration::from_secs(56)),
        ("2026-12-18T07:34:56-05:00", Duration::from_secs(56)),
        ("Fri, 18 Dec 2026 12:34:56 GMT", Duration::from_secs(56)),
        ("Friday, 18-Dec-26 12:34:56 GMT", Duration::from_secs(56)),
        ("Fri Dec 18 12:34:56 2026", Duration::from_secs(56)),
        ("Sun Nov  6 08:49:37 1994", Duration::ZERO),
        ("2026-12-18T12:00:00Z", Duration::ZERO),
        ("Fri, 18 Dec 2026 12:00:00 GMT", Duration::ZERO),
        ("2099-01-01T00:00:00Z", MAX_RESET_WAIT),
        ("Thu, 01 Jan 2099 00:00:00 GMT", MAX_RESET_WAIT),
    ];
    for (input, expected) in valid {
        assert_eq!(parse_reset_value_at(input, sys0), Some(expected), "{input}");
        assert_eq!(parse_retry_after_at(input, sys0), Some(expected), "{input}");
    }
}

#[test]
fn test_rfc850_two_digit_year_sliding_window() {
    let (_, sys0, _) = fixed_clock();
    let y2069: Timestamp = "2069-12-31T23:59:55Z"
        .parse()
        .expect("valid 2069 timestamp");
    let sys2069 = SystemTime::from(y2069);

    assert_eq!(
        parse_retry_after_at("Wednesday, 01-Jan-70 00:00:05 GMT", sys2069),
        Some(Duration::from_secs(10))
    );
    assert_eq!(
        parse_retry_after_at("Wed, 01 Jan 2070 00:00:05 GMT", sys2069),
        Some(Duration::from_secs(10))
    );
    assert_eq!(
        parse_retry_after_at("Thursday, 01-Jan-70 00:00:05 GMT", sys2069),
        None
    );
    assert_eq!(
        parse_retry_after_at("Wednesday, 01-Jan-76 00:00:00 GMT", sys0),
        Some(MAX_RESET_WAIT)
    );
    assert_eq!(
        parse_retry_after_at("Saturday, 01-Jan-77 00:00:00 GMT", sys0),
        Some(Duration::ZERO)
    );
    assert_eq!(
        parse_retry_after_at("Friday, 18-Dec-2026 12:34:56 GMT", sys0),
        None
    );
    assert_eq!(
        parse_retry_after_at("Monday, 18-Dec-+6 12:34:56 GMT", sys0),
        None
    );
}

#[test]
fn test_invalid_timestamps_and_retry_after_bounds() {
    let (_, sys0, _) = fixed_clock();
    let invalid = [
        "",
        "2026-12-18T12:34:56",
        "2026-13-45T99:99:99Z",
        "Mon, 18 Dec 2026 12:34:56 GMT",
        "Fri, 32 Dec 2026 12:34:56 GMT",
        "not-a-date",
        "NaN",
        "inf",
        "-inf",
        "-5",
    ];
    for input in invalid {
        assert_eq!(parse_reset_value_at(input, sys0), None, "reset={input}");
        assert_eq!(parse_retry_after_at(input, sys0), None, "retry={input}");
    }
    let valid_retry = [
        ("0.005", Duration::from_millis(5)),
        ("1.25", Duration::from_millis(1_250)),
        ("1m30s", Duration::from_secs(90)),
        ("1500000000", MAX_RESET_WAIT),
        ("9999999999999999999999999999999999999999", MAX_RESET_WAIT),
    ];
    for (input, expected) in valid_retry {
        assert_eq!(parse_retry_after_at(input, sys0), Some(expected), "{input}");
    }
}

#[test]
fn test_utf8_microsecond_headers_and_edge_clocks() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0, _) = fixed_clock();

    let mut utf8_reset = HeaderMap::new();
    utf8_reset.append(
        "x-ratelimit-remaining-requests",
        HeaderValue::from_static("0"),
    );
    utf8_reset.append(
        "x-ratelimit-reset-requests",
        HeaderValue::from_bytes("250\u{00b5}s".as_bytes()).expect("utf8 micro header"),
    );
    tracker.update_from_headers_at(&utf8_reset, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_micros(250)));

    let mut utf8_retry = HeaderMap::new();
    utf8_retry.append(
        "retry-after",
        HeaderValue::from_bytes("250\u{03bc}s".as_bytes()).expect("utf8 greek mu header"),
    );
    tracker.reset();
    tracker.update_from_headers_at(&utf8_retry, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_micros(250)));

    let mut bad_utf8 = HeaderMap::new();
    bad_utf8.append("x-ratelimit-remaining", HeaderValue::from_static("0"));
    bad_utf8.append(
        "x-ratelimit-reset",
        HeaderValue::from_bytes(&[0xff, 0xfe]).expect("non-utf8 reset"),
    );
    tracker.reset();
    tracker.update_from_headers_at(&bad_utf8, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(1)));

    assert!(classify_header("anthropic-ratelimit-reset").is_none());
    assert!(classify_header("anthropic-ratelimit--remaining").is_none());
    assert!(classify_header("anthropic-ratelimit--status").is_none());
    assert!(classify_header("anthropic-ratelimit--reset").is_none());
    assert!(classify_header("anthropic-ratelimit-unified-7d-reset").is_some());

    let pre_epoch = UNIX_EPOCH
        .checked_sub(Duration::from_secs(10))
        .unwrap_or(UNIX_EPOCH);
    assert_eq!(
        parse_reset_value_at("1000000005", pre_epoch),
        Some(MAX_RESET_WAIT)
    );
}
