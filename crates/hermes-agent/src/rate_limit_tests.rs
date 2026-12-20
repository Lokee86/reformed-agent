use std::time::{Duration, Instant, SystemTime};

use jiff::Timestamp;
use reqwest::header::{HeaderMap, HeaderValue};

use super::*;

fn fixed_clock() -> (Instant, SystemTime) {
    let ts: Timestamp = "2026-12-18T12:34:00Z"
        .parse()
        .expect("valid fixed timestamp");
    (Instant::now(), SystemTime::from(ts))
}

fn headers_from(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for &(name, value) in pairs {
        map.append(name, HeaderValue::from_static(value));
    }
    map
}

#[test]
fn test_new_tracker_and_basic_state_transitions() {
    let tracker = RateLimitTracker::new();
    let t0 = Instant::now();
    assert!(tracker.should_wait().is_none());
    assert!(tracker.remaining().is_none());

    {
        let mut state = tracker.state.lock().expect("lock");
        state.remaining = Some(0);
        state.reset_at = t0.checked_add(Duration::from_secs(5));
    }
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(5)));
    assert_eq!(tracker.should_wait_at(t0 + Duration::from_secs(5)), None);

    {
        let mut state = tracker.state.lock().expect("lock");
        state.remaining = Some(10);
    }
    assert!(tracker.should_wait_at(t0).is_none());

    tracker.reset();
    assert!(tracker.remaining().is_none());
    assert!(tracker.should_wait_at(t0).is_none());
}

#[test]
fn test_retry_after_precedence_and_exhausted_default_backoff() {
    let tracker = RateLimitTracker::default();
    let (t0, sys0) = fixed_clock();

    let exhausted = headers_from(&[("x-ratelimit-remaining", "0")]);
    tracker.update_from_headers_at(&exhausted, t0, sys0);
    assert_eq!(tracker.remaining(), Some(0));
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(1)));

    let retry = headers_from(&[("x-ratelimit-remaining", "5"), ("retry-after", "3")]);
    tracker.update_from_headers_at(&retry, t0, sys0);
    assert_eq!(tracker.remaining(), Some(5));
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(3)));
    assert_eq!(tracker.should_wait_at(t0 + Duration::from_secs(4)), None);
}

#[test]
fn test_public_live_clock_wrappers() {
    let tracker = RateLimitTracker::new();
    let active = headers_from(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset", "2"),
        ("x-ratelimit-reset-requests", "5s"),
    ]);
    tracker.update_from_headers(&active);
    let wait = tracker.should_wait().expect("active reset wait");
    assert!(wait <= Duration::from_secs(2));

    let expired = headers_from(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "0")]);
    tracker.update_from_headers(&expired);
    assert!(tracker.should_wait().is_none());
}

#[test]
fn test_paired_x_ratelimit_buckets_ignore_unexhausted_resets() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let req_exhausted = headers_from(&[
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-reset-requests", "500ms"),
        ("x-ratelimit-remaining-tokens", "40000"),
        ("x-ratelimit-reset-tokens", "1m30s"),
    ]);
    tracker.update_from_headers_at(&req_exhausted, t0, sys0);
    assert_eq!(tracker.remaining(), Some(0));
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_millis(500)));

    let both_exhausted = headers_from(&[
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-reset-requests", "5s"),
        ("x-ratelimit-remaining-tokens", "0"),
        ("x-ratelimit-reset-tokens", "1m30s"),
    ]);
    tracker.update_from_headers_at(&both_exhausted, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(90)));

    let fallback_generic = headers_from(&[
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-remaining-tokens", "40000"),
        ("x-ratelimit-reset-tokens", "1m30s"),
        ("x-ratelimit-reset", "12"),
    ]);
    tracker.update_from_headers_at(&fallback_generic, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(12)));
}

#[test]
fn test_scoped_x_bucket_excludes_generic_with_capacity() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let req_active = headers_from(&[
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-reset-requests", "30s"),
    ]);
    tracker.update_from_headers_at(&req_active, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(30)));

    let generic_with_capacity = headers_from(&[
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-remaining", "5"),
        ("x-ratelimit-reset", "60"),
    ]);
    tracker.update_from_headers_at(&generic_with_capacity, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(1)));

    tracker.update_from_headers_at(&req_active, t0, sys0);
    let generic_capacity_malformed = headers_from(&[
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-remaining", "5"),
        ("x-ratelimit-reset", "NaN"),
    ]);
    tracker.update_from_headers_at(&generic_capacity_malformed, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(1)));

    let req_malformed_own = headers_from(&[
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-reset-requests", "NaN"),
        ("x-ratelimit-reset", "12"),
    ]);
    tracker.update_from_headers_at(&req_active, t0, sys0);
    tracker.update_from_headers_at(&req_malformed_own, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(30)));
}

#[test]
fn test_paired_anthropic_buckets_and_unified_window_status() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let per_minute_only = headers_from(&[
        ("anthropic-ratelimit-requests-remaining", "0"),
        ("anthropic-ratelimit-requests-reset", "2026-12-18T12:34:05Z"),
        ("anthropic-ratelimit-tokens-remaining", "50000"),
        ("anthropic-ratelimit-tokens-reset", "2026-12-18T12:35:00Z"),
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-25T12:34:00Z",
        ),
    ]);
    tracker.update_from_headers_at(&per_minute_only, t0, sys0);
    assert_eq!(tracker.remaining(), Some(0));
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(5)));

    let unified_rejected = headers_from(&[
        ("anthropic-ratelimit-requests-remaining", "50"),
        ("anthropic-ratelimit-requests-reset", "2026-12-18T12:34:05Z"),
        ("anthropic-ratelimit-unified-7d-status", "rejected"),
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-20T12:34:00Z",
        ),
    ]);
    tracker.update_from_headers_at(&unified_rejected, t0, sys0);
    assert_eq!(tracker.remaining(), Some(0));
    assert_eq!(
        tracker.should_wait_at(t0),
        Some(Duration::from_secs(2 * 86_400))
    );

    let unified_allowed = headers_from(&[
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-25T12:34:00Z",
        ),
    ]);
    tracker.update_from_headers_at(&unified_allowed, t0, sys0);
    assert_eq!(tracker.remaining(), None);
    assert_eq!(tracker.should_wait_at(t0), None);
}

#[test]
fn test_anthropic_status_validation_ignores_unrecognized_values() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let rejected = headers_from(&[
        ("anthropic-ratelimit-unified-7d-status", "rejected"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-20T12:34:00Z",
        ),
    ]);
    tracker.update_from_headers_at(&rejected, t0, sys0);
    assert_eq!(
        tracker.should_wait_at(t0),
        Some(Duration::from_secs(2 * 86_400))
    );

    let typo = headers_from(&[("anthropic-ratelimit-unified-7d-status", "rejetced")]);
    tracker.update_from_headers_at(&typo, t0, sys0);
    assert_eq!(tracker.remaining(), Some(0));
    assert_eq!(
        tracker.should_wait_at(t0),
        Some(Duration::from_secs(2 * 86_400))
    );

    let warning = headers_from(&[("anthropic-ratelimit-unified-7d-status", "allowed_warning")]);
    tracker.update_from_headers_at(&warning, t0, sys0);
    assert_eq!(tracker.remaining(), None);
    assert_eq!(tracker.should_wait_at(t0), None);
}

#[test]
fn test_generic_and_statusless_unified_resets_ignore_unexhausted_buckets() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let generic_with_unpaired_tokens = headers_from(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset", "2"),
        ("x-ratelimit-reset-tokens", "90s"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-25T12:34:00Z",
        ),
    ]);
    tracker.update_from_headers_at(&generic_with_unpaired_tokens, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(2)));

    let generic_no_reset_ignores_capacity_and_anthropic = headers_from(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-remaining-tokens", "40000"),
        ("x-ratelimit-reset-tokens", "1m30s"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-25T12:34:00Z",
        ),
    ]);
    tracker.update_from_headers_at(&generic_no_reset_ignores_capacity_and_anthropic, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(1)));

    let without_unified_status = headers_from(&[
        ("anthropic-ratelimit-requests-remaining", "0"),
        ("anthropic-ratelimit-requests-reset", "2026-12-18T12:34:05Z"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-25T12:34:00Z",
        ),
    ]);
    tracker.update_from_headers_at(&without_unified_status, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(5)));
}

#[test]
fn test_reset_only_and_malformed_reset_preserve_bucket_ownership() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let req_exhausted = headers_from(&[
        ("anthropic-ratelimit-requests-remaining", "0"),
        ("anthropic-ratelimit-requests-reset", "2026-12-18T12:34:05Z"),
    ]);
    tracker.update_from_headers_at(&req_exhausted, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(5)));

    let t1 = t0 + Duration::from_secs(1);
    let sys1 = sys0 + Duration::from_secs(1);
    let unrelated_reset = headers_from(&[(
        "anthropic-ratelimit-unified-7d-reset",
        "2026-12-25T12:34:00Z",
    )]);
    tracker.update_from_headers_at(&unrelated_reset, t1, sys1);
    assert_eq!(tracker.should_wait_at(t1), Some(Duration::from_secs(4)));

    let matching_reset =
        headers_from(&[("anthropic-ratelimit-requests-reset", "2026-12-18T12:34:09Z")]);
    tracker.update_from_headers_at(&matching_reset, t1, sys1);
    assert_eq!(tracker.should_wait_at(t1), Some(Duration::from_secs(8)));

    let unified_rejected = headers_from(&[
        ("anthropic-ratelimit-unified-7d-status", "rejected"),
        (
            "anthropic-ratelimit-unified-7d-reset",
            "2026-12-20T12:34:00Z",
        ),
    ]);
    tracker.update_from_headers_at(&unified_rejected, t0, sys0);
    assert_eq!(
        tracker.should_wait_at(t0),
        Some(Duration::from_secs(2 * 86_400))
    );

    let switched_malformed = headers_from(&[
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        ("anthropic-ratelimit-requests-remaining", "0"),
        ("anthropic-ratelimit-requests-reset", "NaN"),
    ]);
    tracker.update_from_headers_at(&switched_malformed, t1, sys1);
    assert_eq!(tracker.should_wait_at(t1), Some(Duration::from_secs(1)));
}

#[test]
fn test_stale_reset_cleared_for_exhausted_without_reset_and_bucket_switch() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let first = headers_from(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "2")]);
    tracker.update_from_headers_at(&first, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(2)));

    let t5 = t0 + Duration::from_secs(5);
    let second = headers_from(&[("x-ratelimit-remaining", "0")]);
    tracker.update_from_headers_at(&second, t5, sys0 + Duration::from_secs(5));
    assert_eq!(tracker.should_wait_at(t5), Some(Duration::from_secs(1)));

    let tokens_exhausted = headers_from(&[
        ("x-ratelimit-remaining-tokens", "0"),
        ("x-ratelimit-reset-tokens", "60s"),
    ]);
    tracker.update_from_headers_at(&tokens_exhausted, t5, sys0);
    assert_eq!(tracker.should_wait_at(t5), Some(Duration::from_secs(60)));

    let switched = headers_from(&[
        ("x-ratelimit-remaining-tokens", "50000"),
        ("x-ratelimit-reset-tokens", "60s"),
        ("x-ratelimit-remaining-requests", "0"),
    ]);
    tracker.update_from_headers_at(&switched, t5 + Duration::from_secs(1), sys0);
    assert_eq!(
        tracker.should_wait_at(t5 + Duration::from_secs(1)),
        Some(Duration::from_secs(1))
    );
}

#[test]
fn test_malformed_headers_preserve_valid_state_and_reset_only_updates() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let valid = headers_from(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset-tokens", "30s"),
        ("retry-after", "Fri, 18 Dec 2026 12:34:45 GMT"),
    ]);
    tracker.update_from_headers_at(&valid, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(45)));

    let mut malformed = headers_from(&[
        ("x-ratelimit-remaining", "-1"),
        ("x-ratelimit-reset", "NaN"),
        ("x-ratelimit-reset-requests", "-inf"),
        ("x-ratelimit-reset-tokens", "1m1m"),
        ("anthropic-ratelimit-requests-reset", "garbage"),
        ("retry-after", "inf"),
    ]);
    malformed.append(
        "retry-after",
        HeaderValue::from_bytes(&[0xff, 0xfe]).expect("non-utf8 header"),
    );
    tracker.update_from_headers_at(&malformed, t0, sys0);
    assert_eq!(tracker.remaining(), Some(0));
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(45)));

    let reset_only = headers_from(&[("x-ratelimit-reset", "10"), ("retry-after", "0")]);
    tracker.update_from_headers_at(&reset_only, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(10)));

    let malformed_reset_on_active =
        headers_from(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "NaN")]);
    tracker.update_from_headers_at(&malformed_reset_on_active, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(10)));

    let malformed_scoped_fallback = headers_from(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset-requests", "NaN"),
    ]);
    tracker.update_from_headers_at(&malformed_scoped_fallback, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(10)));

    let t20 = t0 + Duration::from_secs(20);
    tracker.update_from_headers_at(&malformed_reset_on_active, t20, sys0);
    assert_eq!(tracker.should_wait_at(t20), Some(Duration::from_secs(1)));
}

#[test]
fn test_mixed_valid_and_malformed_headers_and_generic_fallback_merge() {
    let tracker = RateLimitTracker::new();
    let (t0, sys0) = fixed_clock();

    let mixed = headers_from(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset-requests", "2s"),
        ("x-ratelimit-reset-tokens", "NaN"),
        ("retry-after", "inf"),
        ("retry-after", "12"),
    ]);
    tracker.update_from_headers_at(&mixed, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(12)));

    let merged_scoped = headers_from(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset-requests", "2s"),
        ("x-ratelimit-reset-tokens", "6s"),
        ("retry-after", "0"),
    ]);
    tracker.update_from_headers_at(&merged_scoped, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(6)));

    let short_reset = headers_from(&[
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset-requests", "-5s"),
        ("x-ratelimit-reset-tokens", "4s"),
        ("retry-after", "0"),
    ]);
    tracker.update_from_headers_at(&short_reset, t0, sys0);
    assert_eq!(tracker.should_wait_at(t0), Some(Duration::from_secs(4)));
}
