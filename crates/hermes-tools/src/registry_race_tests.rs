use std::sync::{Arc, Barrier};

use async_trait::async_trait;
use hermes_core::sync::RwLockExt;
use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};
use serde_json::{json, Value};

use super::rwlock_tests::{dispatch_result, register_text, FailOnceHandler};
use super::{ToolRegistry, WeakToolRegistry};
use crate::circuit_breaker::{BreakerState, CircuitBreaker, CircuitBreakerConfig};
use crate::tool_policy::{ToolPolicyEngine, ToolPolicyMode};

/// When dropped, registers a replacement `fail_once` tool and records one
/// failure against it, i.e. it acts in the window after `deregister` releases
/// the registry write guard.
struct ReregisterOnDrop {
    registry: WeakToolRegistry,
}

#[async_trait]
impl ToolHandler for ReregisterOnDrop {
    async fn execute(&self, _params: Value) -> Result<String, ToolError> {
        Ok(String::new())
    }

    fn schema(&self) -> ToolSchema {
        tool_schema(
            "fail_once",
            "Re-registers on drop",
            JsonSchema::new("object"),
        )
    }
}

impl Drop for ReregisterOnDrop {
    fn drop(&mut self) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        let handler: Arc<dyn ToolHandler> = Arc::new(FailOnceHandler);
        registry.register(
            "fail_once",
            "test",
            handler.schema(),
            handler,
            Arc::new(|| true),
            vec![],
            false,
            "Replacement tool",
            "F",
            None,
        );
        registry
            .circuit_breaker()
            .before_call("fail_once", &json!({}))
            .expect("replacement admitted")
            .complete_failure();
    }
}

#[test]
fn deregister_does_not_reset_replacement_tool_circuit_breaker() {
    let registry = ToolRegistry::new();
    registry.set_circuit_breaker(CircuitBreaker::new(CircuitBreakerConfig {
        max_consecutive_tool_failures: 1,
        max_consecutive_global_failures: 10,
        max_identical_calls: 0,
        ..CircuitBreakerConfig::default()
    }));
    let handler: Arc<dyn ToolHandler> = Arc::new(ReregisterOnDrop {
        registry: registry.downgrade(),
    });
    registry.register(
        "fail_once",
        "test",
        handler.schema(),
        handler,
        Arc::new(|| true),
        vec![],
        false,
        "Original tool",
        "F",
        None,
    );

    // Dropping the removed entry re-registers `fail_once` and opens its breaker.
    assert!(registry.deregister("fail_once"));
    assert_eq!(
        registry
            .get_tool("fail_once")
            .expect("replacement")
            .description,
        "Replacement tool"
    );
    assert!(matches!(
        registry.circuit_breaker().tool_state("fail_once"),
        BreakerState::Open { .. }
    ));
}

#[test]
fn policy_counter_snapshots_stay_consistent_during_concurrent_simulated_calls() {
    const THREADS: u64 = 4;
    const CALLS: u64 = 250;
    let registry = ToolRegistry::new();
    let decision = ToolPolicyEngine::new(ToolPolicyMode::Simulate)
        .with_denylist(&["echo"])
        .evaluate("echo", &json!({}));
    assert!(decision.allow && decision.simulated);

    let barrier = Arc::new(Barrier::new(THREADS as usize + 1));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let reg = registry.clone();
            let start = Arc::clone(&barrier);
            let decision = decision.clone();
            std::thread::spawn(move || {
                start.wait();
                for _ in 0..CALLS {
                    let recorded = reg
                        .inner
                        .read_or_recover()
                        .policy_counters
                        .record(&decision);
                    assert_eq!(
                        recorded.allow, recorded.simulate,
                        "torn record: {recorded:?}"
                    );
                }
            })
        })
        .collect();

    barrier.wait();
    while handles.iter().any(|handle| !handle.is_finished()) {
        let snapshot = registry.policy_counters();
        assert_eq!(
            snapshot.allow, snapshot.simulate,
            "torn snapshot: {snapshot:?}"
        );
    }
    for handle in handles {
        handle.join().expect("recorder thread");
    }
    let total = registry.policy_counters();
    assert_eq!(total.allow, THREADS * CALLS);
    assert_eq!(total.simulate, THREADS * CALLS);
}

#[tokio::test]
async fn unregistered_dispatch_consumes_single_shot_raw_mode() {
    let registry = ToolRegistry::new();
    register_text(
        &registry,
        "ansi",
        "core",
        "\u{1b}[31mred\u{1b}[0m",
        true,
        None,
    );
    registry.set_raw_mode_once();

    let missing = registry.dispatch_async_outcome("missing", json!({})).await;
    assert!(missing.is_error());
    assert!(!registry.raw_mode_state().once_pending);
    // The next registered dispatch is filtered, not raw.
    assert_eq!(dispatch_result(&registry, "ansi").await, "red");
}
