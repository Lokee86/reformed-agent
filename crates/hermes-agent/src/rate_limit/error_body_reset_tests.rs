use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use reqwest::header::{HeaderMap, HeaderValue};

use super::super::MAX_RESET_WAIT;
use super::{
    parse_reset_delay_from_error_body, resolve_retry_delay_from_sources, MAX_ERROR_BODY_BYTES,
};

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn fixed_clock() -> (Instant, SystemTime, u128) {
    let ts: Timestamp = "2026-12-18T12:34:00Z"
        .parse()
        .expect("valid fixed timestamp");
    (Instant::now(), SystemTime::from(ts), ts.as_second() as u128)
}

fn headers_from(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for &(name, value) in pairs {
        map.append(name, HeaderValue::from_static(value));
    }
    map
}

fn assert_str_waits(sys0: SystemTime, cases: &[(&str, Duration)]) {
    for &(body, expected) in cases {
        assert_eq!(
            parse_reset_delay_from_error_body(body, sys0),
            Some(expected),
            "body={body}"
        );
    }
}

fn assert_owned_waits(sys0: SystemTime, cases: &[(String, Duration)]) {
    for (body, expected) in cases {
        assert_eq!(
            parse_reset_delay_from_error_body(body, sys0),
            Some(*expected),
            "body={body}"
        );
    }
}

fn assert_body_none(sys0: SystemTime, bodies: &[&str]) {
    for &body in bodies {
        assert_eq!(
            parse_reset_delay_from_error_body(body, sys0),
            None,
            "expected None for body={body:?}"
        );
    }
}

#[test]
fn test_json_epoch_instant_units_and_timestamps() {
    let (_, sys0, now_secs) = fixed_clock();
    let ns_future = (now_secs + 9) * 1_000_000_000 + 500_000_000;
    let ms_future = (now_secs + 45) * 1_000 + 250;
    let dynamic = [
        (
            format!(r#"{{"error":{{"reset_at":{}}}}}"#, now_secs + 120),
            secs(120),
        ),
        (
            format!(r#"{{"error":{{"reset_at":"{}"}}}}"#, now_secs + 120),
            secs(120),
        ),
        (
            format!(r#"{{"resets_at":{}.5}}"#, now_secs + 30),
            ms(30_500),
        ),
        (format!(r#"{{"resets_at":{ms_future}}}"#), ms(45_250)),
        (
            format!(r#"{{"reset_time":"{}"}}"#, (now_secs + 12) * 1_000_000),
            secs(12),
        ),
        (format!(r#"{{"resetAt":"{ns_future}"}}"#), ms(9_500)),
        (format!(r#"{{"reset_at":"{}e0"}}"#, now_secs + 60), secs(60)),
    ];
    assert_owned_waits(sys0, &dynamic);
    assert_str_waits(
        sys0,
        &[
            (
                r#"{"error":{"reset_at":"2026-12-18T13:00:00Z"}}"#,
                secs(26 * 60),
            ),
            (r#"{"resetsAt":"Fri, 18 Dec 2026 12:35:30 GMT"}"#, secs(90)),
            (r#"{"resetTime":"2099-01-01T00:00:00Z"}"#, MAX_RESET_WAIT),
        ],
    );
}

#[test]
fn test_json_durations_and_epoch_vs_delay_distinction() {
    let (_, sys0, now_secs) = fixed_clock();
    assert_str_waits(
        sys0,
        &[
            (r#"{"error":{"resets_in_seconds":45}}"#, secs(45)),
            (r#"{"error":{"resets_in":"2m30s"}}"#, secs(150)),
            (r#"{"error":{"retry_after_ms":4500}}"#, ms(4_500)),
            (r#"{"retryAfterMs":"1.5e3"}"#, ms(1_500)),
            (r#"{"retry_after_ms":900000000}"#, MAX_RESET_WAIT),
            (r#"{"retry_after":45}"#, secs(45)),
            (r#"{"retryAfter":"1.25"}"#, ms(1_250)),
            (r#"{"retry_after":"2.5e1"}"#, secs(25)),
            (r#"{"retry_after":"2026-12-18T12:35:00Z"}"#, secs(60)),
        ],
    );
    assert_owned_waits(
        sys0,
        &[
            (format!(r#"{{"retry_after":{}}}"#, now_secs + 75), secs(75)),
            (
                format!(r#"{{"retryAfter":{}}}"#, (now_secs + 20) * 1_000),
                secs(20),
            ),
        ],
    );
}

#[test]
fn test_json_precedence_envelope_detail_and_metadata_headers() {
    let (_, sys0, now_secs) = fixed_clock();
    assert_str_waits(
        sys0,
        &[
            (
                r#"{"error":{"reset_at":"2026-12-18T12:36:00Z","resets_in_seconds":15}}"#,
                secs(120),
            ),
            (
                r#"{"error":{"reset_at":"2026-12-18T12:34:00Z","resets_in_seconds":45}}"#,
                secs(45),
            ),
            (
                r#"{"error":{"reset_at":1500000000,"retry_after":0},"retry_after":30}"#,
                secs(30),
            ),
            (r#"{"detail":{"retry_after":18}}"#, secs(18)),
        ],
    );
    let openrouter = format!(
        r#"{{"error":{{"metadata":{{"headers":{{"X-RateLimit-Reset":"{}"}}}}}}}}"#,
        (now_secs + 50) * 1_000
    );
    assert_eq!(
        parse_reset_delay_from_error_body(&openrouter, sys0),
        Some(secs(50))
    );
}

#[test]
fn test_nested_serialized_json_and_depth_cap() {
    let (_, sys0, now_secs) = fixed_clock();
    let nested = format!(r#"{{"error":"{{\"reset_at\":{}}}"}}"#, now_secs + 95);
    assert_eq!(
        parse_reset_delay_from_error_body(&nested, sys0),
        Some(secs(95))
    );
    let prefixed = r#"HTTP 429: {"error":{"message":"upstream: {\"retry_after_ms\":3500}"}}"#;
    assert_eq!(
        parse_reset_delay_from_error_body(prefixed, sys0),
        Some(ms(3_500))
    );
    let mut depth3 = r#"{"retry_after":12}"#.to_string();
    for _ in 0..3 {
        depth3 = serde_json::json!({ "error": depth3 }).to_string();
    }
    assert_eq!(
        parse_reset_delay_from_error_body(&depth3, sys0),
        Some(secs(12))
    );
    let depth4 = serde_json::json!({ "error": depth3 }).to_string();
    assert_eq!(parse_reset_delay_from_error_body(&depth4, sys0), None);
}

#[test]
fn test_prose_durations_and_units() {
    let (_, sys0, _) = fixed_clock();
    assert_str_waits(
        sys0,
        &[
            ("Rate limit exceeded. Try again in 12s.", secs(12)),
            ("Please try again in 2m30s", secs(150)),
            ("Please try again in 2m 30s", secs(150)),
            ("Please try again in 1 hour and 15 minutes.", secs(4_500)),
            ("Please try again in 1d, 2h 3m 4s", secs(93_784)),
            ("Please retry after 45 seconds.", secs(45)),
            ("Please retry after 500 milliseconds", ms(500)),
            (
                "Please retry after 250\u{00b5}s",
                Duration::from_micros(250),
            ),
            (
                "Please retry after 250\u{03bc}s",
                Duration::from_micros(250),
            ),
            ("Retry after 30.", secs(30)),
            (
                "Try again in a moment. Quota resets in 8 hours.",
                secs(28_800),
            ),
            ("preset in 5s; wait 18s", secs(18)),
        ],
    );
}

#[test]
fn test_prose_instants_kv_fields_and_json_message_fallback() {
    let (_, sys0, now_secs) = fixed_clock();
    assert_str_waits(
        sys0,
        &[
            ("Retry after 2026-12-18T12:35:00Z", secs(60)),
            ("Quota reset at 2026-12-18T13:00:00Z.", secs(26 * 60)),
            (
                "Quota resets at Fri, 18 Dec 2026 12:35:00 GMT; wait",
                secs(60),
            ),
            ("Available at Fri Dec 18 12:35:15 2026.", secs(75)),
            (
                "Reset at 2026-12-18T12:00:00Z, retry after 20 seconds.",
                secs(20),
            ),
            ("Error: {'resets_in_seconds': 35}", secs(35)),
            ("Error: retry_after_ms=2500, status=429", ms(2_500)),
            ("Error: {'retry_after_ms': '2500'}", ms(2_500)),
            (r#"Error: retry_after_ms="1500""#, ms(1_500)),
            (
                r#"{"error":{"reset_at":"NaN","retry_after":-5,"message":"Retry after 45 seconds"}}"#,
                secs(45),
            ),
        ],
    );
    let kv_epoch = format!("Error: reset_at={}", now_secs + 40);
    assert_eq!(
        parse_reset_delay_from_error_body(&kv_epoch, sys0),
        Some(secs(40))
    );
}

#[test]
fn test_rejects_malformed_json_values_and_expired_instants() {
    let (_, sys0, now_secs) = fixed_clock();
    let oversized = "x".repeat(MAX_ERROR_BODY_BYTES + 1);
    let past_epoch = format!(r#"{{"reset_at":{}}}"#, now_secs - 1);
    let exact_now = format!(r#"{{"reset_at":{now_secs}}}"#);
    assert_body_none(
        sys0,
        &[
            "",
            "   \t\n ",
            &oversized,
            r#"{"reset_at":true}"#,
            r#"{"reset_at":null}"#,
            r#"{"reset_at":[]}"#,
            r#"{"reset_at":{}}"#,
            r#"{"reset_at":""}"#,
            r#"{"reset_at":"NaN"}"#,
            r#"{"reset_at":"Infinity"}"#,
            r#"{"reset_at":"-Infinity"}"#,
            r#"{"reset_at":"1e309"}"#,
            r#"{"reset_at":"-1e5"}"#,
            r#"{"reset_at":120}"#,
            r#"{"reset_at":0}"#,
            r#"{"reset_at":-5}"#,
            r#"{"reset_at":1000000000}"#,
            r#"{"reset_at":1500000000}"#,
            r#"{"reset_at":1500000000000}"#,
            r#"{"reset_at":"1000000000000000000000"}"#,
            r#"{"reset_at":"9999999999999999999999999999999999999999"}"#,
            r#"{"reset_at":"2026-12-18T12:34:00Z"}"#,
            r#"{"reset_at":"2026-12-18T12:00:00Z"}"#,
            &past_epoch,
            &exact_now,
            r#"{"reset_at":"1e2"}"#,
            r#"{"reset_at":"1e25"}"#,
        ],
    );
}

#[test]
fn test_rejects_malformed_durations_prose_and_kv_edge_cases() {
    let (_, sys0, _) = fixed_clock();
    assert_body_none(
        sys0,
        &[
            r#"{"retry_after":0}"#,
            r#"{"retry_after":-12}"#,
            r#"{"retry_after":"NaN"}"#,
            r#"{"retry_after":"Infinity"}"#,
            r#"{"retry_after":"1000000000"}"#,
            r#"{"retry_after":"1e309"}"#,
            r#"{"retry_after":"0s"}"#,
            r#"{"retry_after_ms":0}"#,
            r#"{"retry_after_ms":-100}"#,
            r#"{"retry_after_ms":"NaN"}"#,
            r#"{"retry_after_ms":"12s"}"#,
            r#"{"retry_after_ms":"1e309"}"#,
            r#"{"retry_after_ms":"1."}"#,
            "try again in -12s",
            "try again in 0s",
            "try again in NaN seconds",
            "try again in Infinity seconds",
            "try again in 1m1m",
            "try again in 12s/req",
            "try again in 12s_extra",
            "try again in 18446744073709551615s 1s",
            "waiting 12s",
            "preset in 12s",
            "retry after -45",
            "retry after 0",
            "retry after 45abc",
            "Error: {'resets_in_seconds': -120}",
            "Error: {'resets_in_seconds': 'unterminated}",
            "Error: resets_in_seconds:",
            "broken } before { braces",
            "{unclosed json",
            "{invalid json}",
            "my_reset_at=2026-12-18T13:00:00Z",
        ],
    );
    let pre_epoch = UNIX_EPOCH.checked_sub(secs(5)).unwrap_or(UNIX_EPOCH);
    assert_eq!(
        parse_reset_delay_from_error_body(r#"{"reset_at":1000000005}"#, pre_epoch),
        Some(MAX_RESET_WAIT)
    );
}

#[test]
fn test_scientific_epoch_at_millis_tier_boundary() {
    let sys = UNIX_EPOCH + secs(999_999_970);
    assert_eq!(
        parse_reset_delay_from_error_body(r#"{"reset_at":"1e12"}"#, sys),
        Some(secs(30))
    );
}

#[test]
fn test_resolve_retry_delay_from_sources_header_precedence() {
    let (_, sys0, _) = fixed_clock();
    let body = Some(r#"{"error":{"reset_at":"2026-12-18T12:35:00Z"}}"#);

    let h_ra = headers_from(&[
        ("retry-after", "20"),
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset", "15"),
    ]);
    assert_eq!(
        resolve_retry_delay_from_sources(&h_ra, body, sys0),
        Some(secs(20))
    );

    let h_expired_ra = headers_from(&[
        ("retry-after", "Fri, 18 Dec 2026 12:00:00 GMT"),
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset", "15"),
    ]);
    assert_eq!(
        resolve_retry_delay_from_sources(&h_expired_ra, body, sys0),
        Some(secs(15))
    );

    let h_sibling = headers_from(&[
        ("retry-after", "0"),
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-reset-requests", "2026-12-18T12:00:00Z"),
        ("x-ratelimit-reset", "12"),
    ]);
    assert_eq!(
        resolve_retry_delay_from_sources(&h_sibling, body, sys0),
        Some(secs(12))
    );
}

#[test]
fn test_resolve_retry_delay_from_sources_standalone_body_and_exhausted_none() {
    let (_, sys0, now_secs) = fixed_clock();
    let body = Some(r#"{"error":{"reset_at":"2026-12-18T12:35:00Z"}}"#);

    let h_standalone = headers_from(&[
        ("retry-after", "0"),
        ("anthropic-ratelimit-requests-reset", "2026-12-18T12:34:25Z"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-25T12:34:00Z",
        ),
    ]);
    assert_eq!(
        resolve_retry_delay_from_sources(&h_standalone, body, sys0),
        Some(secs(25))
    );

    let expired_epoch = format!("{}", now_secs - 5);
    let mut h_all_expired = headers_from(&[
        ("retry-after", "0"),
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-remaining-tokens", "50000"),
        ("x-ratelimit-reset-tokens", "90s"),
    ]);
    h_all_expired.append(
        "x-ratelimit-reset",
        HeaderValue::from_str(&expired_epoch).expect("valid header value"),
    );
    assert_eq!(
        resolve_retry_delay_from_sources(&h_all_expired, body, sys0),
        Some(secs(60))
    );
    assert_eq!(
        resolve_retry_delay_from_sources(&h_all_expired, Some(r#"{"reset_at":"NaN"}"#), sys0),
        None
    );
    assert_eq!(
        resolve_retry_delay_from_sources(&HeaderMap::new(), None, sys0),
        None
    );
}

#[test]
fn test_scientific_values_take_exact_decimal_path() {
    let (_, sys0, _) = fixed_clock();
    assert_str_waits(
        sys0,
        &[
            (r#"{"retry_after":"5e-1"}"#, ms(500)),
            (r#"{"retry_after":"5e-2"}"#, ms(50)),
            (r#"{"retry_after":"15E-1"}"#, ms(1_500)),
            (r#"{"retry_after":"1.5e1"}"#, secs(15)),
            (r#"{"retry_after_ms":"1.5e4"}"#, secs(15)),
        ],
    );
    let sys = UNIX_EPOCH + secs(1_700_000_000) + Duration::from_nanos(210);
    let expired = r#"{"reset_at":"1700000000.0000002e0","retry_after":5}"#;
    assert_eq!(
        parse_reset_delay_from_error_body(expired, sys),
        Some(secs(5))
    );
    assert_eq!(
        parse_reset_delay_from_error_body(r#"{"reset_at":"17000000000000003e-7"}"#, sys),
        Some(Duration::from_nanos(90))
    );
}

#[test]
fn test_prose_all_units_overflow_and_bare_number_with_unit() {
    let (_, sys0, _) = fixed_clock();
    let all_units = secs(93_784) + ms(5) + Duration::from_micros(6) + Duration::from_nanos(7);
    assert_str_waits(
        sys0,
        &[
            ("try again in 1d2h3m4s5ms6us7ns", all_units),
            ("try again in 1m 18446744073709551616s; wait 2s", secs(2)),
            ("try again in 2m 3 requests", secs(120)),
            ("Retry after 45 ms/req; wait 2s", secs(2)),
            ("Retry after 45 /min; wait 2s", secs(2)),
        ],
    );
}

#[test]
fn test_prose_scan_bounds_each_match_tail() {
    let (_, sys0, _) = fixed_clock();
    let date = "Fri, 18 Dec 2026 12:35:00 GMT";
    let near = format!("reset at {}{date}", " ".repeat(200));
    let far = format!("reset at {}{date}", " ".repeat(300));
    let split_char = format!("reset at {}\u{00b5}", " ".repeat(255));
    let repeated_trigger = "reset at x ".repeat(5_957);
    let repeated_key = "retry_after=".repeat(5_400);
    assert_eq!(
        parse_reset_delay_from_error_body(&near, sys0),
        Some(secs(60))
    );
    assert_body_none(sys0, &[&far, &split_char, &repeated_trigger, &repeated_key]);
    let token_at = |pad: usize| format!("try again in{}1ms; wait 2s", " ".repeat(pad));
    assert_owned_waits(sys0, &[(token_at(253), ms(1)), (token_at(254), secs(2))]);
}

#[path = "error_body_reset_tracker_tests.rs"]
mod tracker;
