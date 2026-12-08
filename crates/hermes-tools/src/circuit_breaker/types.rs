//! Configuration, state, and structured trip types for [`super::CircuitBreaker`].

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub(super) const MAX_THRESHOLD: u32 = 1_000;
pub(super) const MAX_DURATION_SECS: u64 = 3_600;
pub(super) const MAX_PARAM_BYTES_CAP: usize = 1_048_576;
pub(super) const MAX_TRACKED_KEYS_CAP: usize = 4_096;

/// Configuration for [`super::CircuitBreaker`]. `0` disables a threshold rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    pub max_consecutive_tool_failures: u32,
    pub max_consecutive_global_failures: u32,
    pub max_identical_calls: u32,
    pub identical_call_window: Duration,
    pub recovery_timeout: Duration,
    pub probe_timeout: Duration,
    pub max_param_bytes: usize,
    pub max_tracked_keys: usize,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            max_consecutive_tool_failures: 5,
            max_consecutive_global_failures: 12,
            max_identical_calls: 16,
            identical_call_window: Duration::from_secs(60),
            recovery_timeout: Duration::from_secs(30),
            probe_timeout: Duration::from_secs(60),
            max_param_bytes: 65_536,
            max_tracked_keys: 256,
        }
    }
}

fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(default)
}

impl CircuitBreakerConfig {
    /// Load validated config from env (`0` disables; invalid falls back to defaults; extreme capped).
    pub fn from_env() -> Self {
        let mut c = Self::default();
        c.max_consecutive_tool_failures = env_parse(
            "HERMES_CIRCUIT_BREAKER_TOOL_FAILURES",
            c.max_consecutive_tool_failures,
        );
        c.max_consecutive_global_failures = env_parse(
            "HERMES_CIRCUIT_BREAKER_GLOBAL_FAILURES",
            c.max_consecutive_global_failures,
        );
        c.max_identical_calls = env_parse(
            "HERMES_CIRCUIT_BREAKER_IDENTICAL_CALLS",
            c.max_identical_calls,
        );
        c.identical_call_window = Duration::from_secs(env_parse(
            "HERMES_CIRCUIT_BREAKER_IDENTICAL_WINDOW_SECS",
            c.identical_call_window.as_secs(),
        ));
        c.recovery_timeout = Duration::from_secs(env_parse(
            "HERMES_CIRCUIT_BREAKER_RECOVERY_SECS",
            c.recovery_timeout.as_secs(),
        ));
        c.probe_timeout = Duration::from_secs(env_parse(
            "HERMES_CIRCUIT_BREAKER_PROBE_TIMEOUT_SECS",
            c.probe_timeout.as_secs(),
        ));
        c.validated()
    }

    pub fn validated(mut self) -> Self {
        let cap_dur = Duration::from_secs(MAX_DURATION_SECS);
        self.max_consecutive_tool_failures = self.max_consecutive_tool_failures.min(MAX_THRESHOLD);
        self.max_consecutive_global_failures =
            self.max_consecutive_global_failures.min(MAX_THRESHOLD);
        self.max_identical_calls = self.max_identical_calls.min(MAX_THRESHOLD);
        self.identical_call_window = self.identical_call_window.min(cap_dur);
        self.recovery_timeout = self.recovery_timeout.min(cap_dur);
        self.probe_timeout = self.probe_timeout.clamp(Duration::from_secs(1), cap_dur);
        self.max_param_bytes = self.max_param_bytes.clamp(256, MAX_PARAM_BYTES_CAP);
        self.max_tracked_keys = self.max_tracked_keys.clamp(1, MAX_TRACKED_KEYS_CAP);
        self
    }
}

/// Explicit state of a single circuit breaker (global or per-tool).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BreakerState {
    #[default]
    Closed,
    Open {
        opened_at: Instant,
    },
    HalfOpen {
        probe_in_flight: bool,
    },
}

/// Reason a call was rejected by the circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TripKind {
    ToolOpen,
    GlobalOpen,
    IdenticalCallLoop,
}

/// Structured rejection details returned when [`super::CircuitBreaker::before_call`] denies admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitBreakerTripped {
    pub kind: TripKind,
    pub tool: String,
    pub reason: String,
    pub retry_after_ms: u64,
}

impl CircuitBreakerTripped {
    pub fn to_error_json(&self) -> String {
        serde_json::json!({
            "error": format!("Circuit breaker tripped: {}", self.reason),
            "circuit_breaker": {
                "tripped": true,
                "kind": self.kind,
                "tool": self.tool,
                "reason": self.reason,
                "retry_after_ms": self.retry_after_ms,
            }
        })
        .to_string()
    }
}

pub(super) fn trip(
    kind: TripKind,
    tool: &str,
    reason: String,
    retry_after_ms: u64,
) -> CircuitBreakerTripped {
    CircuitBreakerTripped {
        kind,
        tool: tool.to_string(),
        reason,
        retry_after_ms,
    }
}
