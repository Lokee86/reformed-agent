use super::*;
use serde_json::json;

#[test]
fn half_open_non_owner_success_and_failure_are_ignored() {
    let now = Instant::now();
    let mut slot = Slot {
        state: BreakerState::HalfOpen {
            probe_in_flight: true,
        },
        consecutive_failures: 1,
        generation: 7,
        in_flight: 1,
        active_probe_token: Some(42),
        probe_started_at: Some(now),
        last_active: Some(now),
    };
    slot.record_success(7, None, 8);
    slot.record_success(7, Some(99), 8);
    assert_eq!(
        slot.state,
        BreakerState::HalfOpen {
            probe_in_flight: true
        }
    );
    slot.record_failure(1, now, 7, None, 8);
    slot.record_failure(1, now, 7, Some(99), 8);
    assert_eq!(
        slot.state,
        BreakerState::HalfOpen {
            probe_in_flight: true
        }
    );
}

#[test]
fn bound_tools_evicts_closed_idle_slot_and_assigns_unique_generation() {
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        max_consecutive_tool_failures: 3,
        max_consecutive_global_failures: 0,
        max_identical_calls: 0,
        ..CircuitBreakerConfig::default()
    });
    let base = Instant::now();
    // Hold an in-flight guard on tool_0 so it cannot be evicted while active.
    let g_active = cb.before_call_at("tool_0", &json!({}), base).unwrap();
    for i in 1..MAX_TRACKED_KEYS_CAP {
        let name = format!("tool_{i}");
        let ts = base + Duration::from_millis(i as u64);
        cb.before_call_at(&name, &json!({}), ts)
            .unwrap()
            .complete_success();
    }
    let old_gen_tool_1 = lock_inner(&cb.inner)
        .tools
        .get("tool_1")
        .unwrap()
        .generation;
    // Inserting one more tool deterministically evicts oldest idle tool_1 (not in-flight tool_0).
    let ts_over = base + Duration::from_millis(MAX_TRACKED_KEYS_CAP as u64 + 1);
    cb.before_call_at("tool_overflow", &json!({}), ts_over)
        .unwrap()
        .complete_success();
    {
        let inner = lock_inner(&cb.inner);
        assert_eq!(inner.tools.len(), MAX_TRACKED_KEYS_CAP);
        assert!(inner.tools.contains_key("tool_0"));
        assert!(!inner.tools.contains_key("tool_1"));
    }
    g_active.complete_success();
    // Recreating evicted tool_1 assigns a strictly higher generation.
    cb.before_call_at("tool_1", &json!({}), ts_over + Duration::from_millis(1))
        .unwrap()
        .complete_success();
    let new_gen_tool_1 = lock_inner(&cb.inner)
        .tools
        .get("tool_1")
        .unwrap()
        .generation;
    assert!(new_gen_tool_1 > old_gen_tool_1);
}

#[test]
fn saturated_non_evictable_slots_reject_new_tool_admissions() {
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        max_consecutive_tool_failures: 1,
        max_consecutive_global_failures: 0,
        max_identical_calls: 2,
        max_tracked_keys: 1,
        ..CircuitBreakerConfig::default()
    });
    let base = Instant::now();
    for i in 0..MAX_TRACKED_KEYS_CAP {
        let name = format!("open_tool_{i}");
        cb.before_call_at(&name, &json!({"i": i}), base)
            .unwrap()
            .complete_failure_at(base);
    }
    let history_before = lock_inner(&cb.inner).identical_calls.len();
    assert_eq!(history_before, 1);
    let err = cb
        .before_call_at("extra_tool", &json!({"x": 1}), base)
        .err()
        .expect("saturated capacity must reject new tool");
    assert_eq!(err.kind, TripKind::ToolOpen);
    let inner = lock_inner(&cb.inner);
    assert_eq!(inner.tools.len(), MAX_TRACKED_KEYS_CAP);
    assert_eq!(inner.identical_calls.len(), history_before);
}

#[test]
fn concurrent_closed_success_does_not_discard_subsequent_failures() {
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        max_consecutive_tool_failures: 2,
        max_consecutive_global_failures: 0,
        max_identical_calls: 0,
        ..CircuitBreakerConfig::default()
    });
    let base = Instant::now();
    let g_ok = cb
        .before_call_at("concurrent_tool", &json!({}), base)
        .unwrap();
    let g_fail1 = cb
        .before_call_at("concurrent_tool", &json!({}), base)
        .unwrap();
    let g_fail2 = cb
        .before_call_at("concurrent_tool", &json!({}), base)
        .unwrap();

    g_ok.complete_success();
    g_fail1.complete_failure_at(base);
    g_fail2.complete_failure_at(base);

    assert!(matches!(
        cb.tool_state("concurrent_tool"),
        BreakerState::Open { .. }
    ));
}

#[test]
fn canonical_params_hash_returns_none_on_budget_exhaustion_and_avoids_false_loop() {
    assert!(hash::canonical_params_hash(&json!({"a": "xxxx", "b": true}), 0).is_none());
    assert!(hash::canonical_params_hash(&json!({"a": "xxxxxx", "b": "yyyyyy"}), 4).is_none());
    let empty_objs = Value::Array(vec![json!({}); 200]);
    assert!(hash::canonical_params_hash(&empty_objs, 64).is_none());
    let mut big_obj = serde_json::Map::new();
    for i in 0..100 {
        big_obj.insert(format!("k{i}"), json!(i));
    }
    assert!(hash::canonical_params_hash(&Value::Object(big_obj), 32).is_none());

    // Distinct oversized payloads sharing a long prefix must not collide or trip IdenticalCallLoop.
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        max_identical_calls: 1,
        max_param_bytes: 256,
        max_consecutive_tool_failures: 0,
        max_consecutive_global_failures: 0,
        ..CircuitBreakerConfig::default()
    });
    let prefix = "x".repeat(400);
    let p1 = json!({"payload": format!("{prefix}-A")});
    let p2 = json!({"payload": format!("{prefix}-B")});
    let base = Instant::now();
    cb.before_call_at("big_tool", &p1, base)
        .unwrap()
        .complete_success();
    cb.before_call_at("big_tool", &p2, base)
        .unwrap()
        .complete_success();
}

#[test]
fn identical_call_rejection_does_not_evict_tool_slots() {
    let base = Instant::now();
    let cfg = CircuitBreakerConfig {
        max_identical_calls: 1,
        identical_call_window: Duration::from_secs(60),
        max_param_bytes: 256,
        ..CircuitBreakerConfig::default()
    };
    let cb = CircuitBreaker::new(cfg);
    // Admit tool_0 once so its identical-call history reaches threshold (1).
    let params = serde_json::json!({"k": "v"});
    cb.before_call_at("tool_0", &params, base)
        .unwrap()
        .complete_success();
    // Fill capacity + 1 so tool_0 is evicted from tools map, while its identical-call entry stays
    // (oversized params bypass identical-call tracking without evicting tool_0's hash entry).
    let oversized = serde_json::json!({"pad": "x".repeat(400)});
    for i in 1..=MAX_TRACKED_KEYS_CAP {
        let t = base + Duration::from_millis(i as u64);
        cb.before_call_at(&format!("tool_{i}"), &oversized, t)
            .unwrap()
            .complete_success();
    }
    let before_keys: std::collections::BTreeSet<String> = {
        let inner = lock_inner(&cb.inner);
        assert!(!inner.tools.contains_key("tool_0"));
        inner.tools.keys().cloned().collect()
    };
    // Re-admitting tool_0 with identical params must fail with IdenticalCallLoop WITHOUT evicting any slot.
    let err = cb
        .before_call_at("tool_0", &params, base + Duration::from_secs(1))
        .err()
        .expect("identical call loop must reject");
    assert_eq!(err.kind, TripKind::IdenticalCallLoop);
    let after_keys: std::collections::BTreeSet<String> = {
        let inner = lock_inner(&cb.inner);
        inner.tools.keys().cloned().collect()
    };
    assert_eq!(before_keys, after_keys);
}
