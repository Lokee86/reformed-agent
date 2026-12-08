//! Regression tests for CircuitBreaker generation safety, probe ownership, timeouts and hashing
//! (B3, B4, S6, S7, S8, S11).

use std::time::{Duration, Instant};

use hermes_tools::circuit_breaker::{BreakerState, CircuitBreaker, CircuitBreakerConfig, TripKind};
use serde_json::json;

#[test]
fn stale_success_cannot_close_open_or_half_open_circuit() {
    let base = Instant::now();
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        max_consecutive_tool_failures: 1,
        max_consecutive_global_failures: 1,
        max_identical_calls: 0,
        recovery_timeout: Duration::from_secs(10),
        probe_timeout: Duration::from_secs(30),
        ..CircuitBreakerConfig::default()
    });

    // Two concurrent calls admitted while Closed
    let stale = cb.before_call_at("tool_a", &json!({}), base).unwrap();
    let failing = cb.before_call_at("tool_a", &json!({}), base).unwrap();

    // Second call fails and opens both global & tool circuits
    failing.complete_failure_at(base);
    assert!(matches!(cb.global_state(), BreakerState::Open { .. }));
    assert!(matches!(cb.tool_state("tool_a"), BreakerState::Open { .. }));

    // Stale success from earlier generation MUST NOT close Open circuit
    stale.complete_success();
    assert!(matches!(cb.global_state(), BreakerState::Open { .. }));
    assert!(matches!(cb.tool_state("tool_a"), BreakerState::Open { .. }));

    // Advance past recovery_timeout: probe admitted; stale non-op/success from another pre-trip call cannot disturb it
    let probe_t = base + Duration::from_secs(11);
    let probe = cb.before_call_at("tool_a", &json!({}), probe_t).unwrap();
    assert_eq!(
        cb.tool_state("tool_a"),
        BreakerState::HalfOpen {
            probe_in_flight: true
        }
    );
    // Second concurrent call rejected while probe is in flight
    let err = cb
        .before_call_at("tool_a", &json!({}), probe_t)
        .err()
        .expect("probe in flight must reject");
    assert_eq!(err.kind, TripKind::GlobalOpen);

    // Legitimate probe succeeds -> closes both
    probe.complete_success();
    assert_eq!(cb.global_state(), BreakerState::Closed);
    assert_eq!(cb.tool_state("tool_a"), BreakerState::Closed);
}

#[test]
fn reset_and_reset_tool_invalidate_outstanding_guards_and_probes() {
    let base = Instant::now();
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        max_consecutive_tool_failures: 1,
        max_consecutive_global_failures: 5,
        max_identical_calls: 0,
        recovery_timeout: Duration::from_secs(5),
        probe_timeout: Duration::from_secs(30),
        ..CircuitBreakerConfig::default()
    });

    // Admit call, then reset_tool before it fails
    let old_guard = cb.before_call_at("t1", &json!({}), base).unwrap();
    cb.reset_tool("t1");
    old_guard.complete_failure_at(base);
    assert_eq!(
        cb.tool_state("t1"),
        BreakerState::Closed,
        "stale guard after reset_tool must not trip tool"
    );

    // Trip t1, admit HalfOpen probe, then reset() globally and admit a new probe cycle
    cb.before_call_at("t1", &json!({}), base)
        .unwrap()
        .complete_failure_at(base);
    assert!(matches!(cb.tool_state("t1"), BreakerState::Open { .. }));
    let old_probe = cb
        .before_call_at("t1", &json!({}), base + Duration::from_secs(6))
        .unwrap();
    cb.reset();
    assert_eq!(cb.tool_state("t1"), BreakerState::Closed);

    // Old probe completing non-operationally must NOT flip Closed back to HalfOpen
    old_probe.complete_non_operational();
    assert_eq!(cb.tool_state("t1"), BreakerState::Closed);
}

#[test]
fn hung_half_open_probe_expires_and_admits_fresh_probe() {
    let base = Instant::now();
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        max_consecutive_tool_failures: 1,
        max_consecutive_global_failures: 0,
        max_identical_calls: 0,
        recovery_timeout: Duration::from_secs(5),
        probe_timeout: Duration::from_secs(10),
        ..CircuitBreakerConfig::default()
    });

    cb.before_call_at("slow", &json!({}), base)
        .unwrap()
        .complete_failure_at(base);
    let hung_probe = cb
        .before_call_at("slow", &json!({}), base + Duration::from_secs(6))
        .unwrap();

    // Still blocked before probe_timeout elapses
    assert!(cb
        .before_call_at("slow", &json!({}), base + Duration::from_secs(10))
        .is_err());

    // After probe_timeout (10s), a fresh probe is admitted and the hung probe is invalidated
    let fresh_probe = cb
        .before_call_at("slow", &json!({}), base + Duration::from_secs(17))
        .expect("expired probe must allow fresh probe");

    // Hung probe failing late must NOT re-open the fresh probe's slot
    hung_probe.complete_failure_at(base + Duration::from_secs(17));
    assert_eq!(
        cb.tool_state("slow"),
        BreakerState::HalfOpen {
            probe_in_flight: true
        }
    );

    fresh_probe.complete_success();
    assert_eq!(cb.tool_state("slow"), BreakerState::Closed);
}

#[test]
fn canonical_param_hashing_is_unambiguous_and_before_call_works() {
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        max_consecutive_tool_failures: 0,
        max_consecutive_global_failures: 0,
        max_identical_calls: 1,
        identical_call_window: Duration::from_secs(60),
        recovery_timeout: Duration::from_secs(5),
        probe_timeout: Duration::from_secs(10),
        max_param_bytes: 256,
        max_tracked_keys: 16,
    });

    // Structurally distinct objects MUST NOT collide
    cb.before_call("hash_test", &json!({"a": 1, "b": 2}))
        .expect("first object allowed")
        .complete_success();
    cb.before_call("hash_test", &json!({"a:1,b": 2}))
        .expect("distinct object with delimiter chars in key must not collide")
        .complete_success();

    // Identical object still trips identical-call loop
    let err = cb
        .before_call("hash_test", &json!({"b": 2, "a": 1}))
        .err()
        .expect("reordered identical object must trip");
    assert_eq!(err.kind, TripKind::IdenticalCallLoop);

    // Array element exhausting remaining budget right before Null/Bool (hash.rs:31,66).
    let arr_payload = json!(["x".repeat(238), null, true]);
    cb.before_call("hash_arr", &arr_payload)
        .expect("array budget exhaustion handled cleanly")
        .complete_success();

    // Object with single oversized key triggers min_entries_cost bailout (hash.rs:81).
    let mut map = serde_json::Map::new();
    map.insert("k".repeat(300), json!(1));
    cb.before_call("hash_obj", &serde_json::Value::Object(map))
        .expect("oversized object key bailout handled cleanly")
        .complete_success();
}
