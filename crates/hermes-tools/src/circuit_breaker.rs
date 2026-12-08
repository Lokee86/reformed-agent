//! BeforeToolCall circuit breaker with independent per-tool and global state machines,
//! generation-safe probe ownership, bounded time-windowed identical-call loop detection,
//! and RAII admission guards.

mod hash;
mod slot;
mod types;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;

use self::hash::canonical_params_hash;
use self::slot::Slot;
use self::types::{trip, MAX_TRACKED_KEYS_CAP};
pub use self::types::{BreakerState, CircuitBreakerConfig, CircuitBreakerTripped, TripKind};

type IdenticalKey = (String, [u8; 32]);

struct CircuitBreakerInner {
    config: CircuitBreakerConfig,
    next_token: u64,
    next_gen: u64,
    global: Slot,
    tools: HashMap<String, Slot>,
    identical_calls: HashMap<IdenticalKey, VecDeque<Instant>>,
}

impl CircuitBreakerInner {
    fn alloc_token(&mut self) -> u64 {
        self.next_token = self.next_token.wrapping_add(1).max(1);
        self.next_token
    }

    fn alloc_gen(&mut self) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        self.next_gen
    }

    fn plan_tool_eviction(&self, incoming: &str) -> Result<Option<String>, CircuitBreakerTripped> {
        if self.tools.contains_key(incoming) || self.tools.len() < MAX_TRACKED_KEYS_CAP {
            return Ok(None);
        }
        if let Some(evict_key) = self
            .tools
            .iter()
            .filter(|(_, s)| {
                s.state == BreakerState::Closed && s.consecutive_failures == 0 && s.in_flight == 0
            })
            .min_by_key(|(_, s)| s.last_active)
            .map(|(k, _)| k.clone())
        {
            return Ok(Some(evict_key));
        }
        Err(trip(
            TripKind::ToolOpen,
            incoming,
            "tool circuit breaker tracking capacity exhausted".to_string(),
            0,
        ))
    }

    fn get_or_insert_tool_slot(&mut self, name: &str) -> &mut Slot {
        if !self.tools.contains_key(name) {
            let gen = self.alloc_gen();
            self.tools.insert(
                name.to_string(),
                Slot {
                    generation: gen,
                    ..Slot::default()
                },
            );
        }
        self.tools
            .get_mut(name)
            .expect("tool slot exists after insertion")
    }
}

fn lock_inner(mu: &Mutex<CircuitBreakerInner>) -> MutexGuard<'_, CircuitBreakerInner> {
    mu.lock().unwrap_or_else(|e| e.into_inner())
}

/// Thread-safe, clonable `BeforeToolCall` circuit breaker handle.
#[derive(Clone)]
pub struct CircuitBreaker {
    inner: Arc<Mutex<CircuitBreakerInner>>,
    max_identical_calls: u32,
    max_param_bytes: usize,
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }
}

impl CircuitBreaker {
    pub fn new(config: CircuitBreakerConfig) -> Self {
        let config = config.validated();
        let max_identical_calls = config.max_identical_calls;
        let max_param_bytes = config.max_param_bytes;
        Self {
            inner: Arc::new(Mutex::new(CircuitBreakerInner {
                config,
                next_token: 0,
                next_gen: 1,
                global: Slot {
                    generation: 1,
                    ..Slot::default()
                },
                tools: HashMap::new(),
                identical_calls: HashMap::new(),
            })),
            max_identical_calls,
            max_param_bytes,
        }
    }

    pub fn from_env() -> Self {
        Self::new(CircuitBreakerConfig::from_env())
    }

    pub fn global_state(&self) -> BreakerState {
        lock_inner(&self.inner).global.state
    }

    pub fn tool_state(&self, tool_name: &str) -> BreakerState {
        lock_inner(&self.inner)
            .tools
            .get(tool_name)
            .map_or(BreakerState::Closed, |s| s.state)
    }

    pub fn reset(&self) {
        let mut inner = lock_inner(&self.inner);
        let g = inner.alloc_gen();
        inner.global.reset(g);
        let keys: Vec<String> = inner.tools.keys().cloned().collect();
        for k in keys {
            let g = inner.alloc_gen();
            if let Some(slot) = inner.tools.get_mut(&k) {
                slot.reset(g);
            }
        }
        inner.identical_calls.clear();
    }

    pub fn reset_tool(&self, tool_name: &str) {
        let mut inner = lock_inner(&self.inner);
        let g = inner.alloc_gen();
        if let Some(slot) = inner.tools.get_mut(tool_name) {
            slot.reset(g);
        }
        inner.identical_calls.retain(|(n, _), _| n != tool_name);
    }

    pub fn before_call(
        &self,
        tool_name: &str,
        params: &Value,
    ) -> Result<AdmissionGuard, CircuitBreakerTripped> {
        let precomputed_hash = (self.max_identical_calls > 0)
            .then(|| canonical_params_hash(params, self.max_param_bytes))
            .flatten();
        let mut inner = lock_inner(&self.inner);
        let now = Instant::now();
        self.admit_locked(&mut inner, tool_name, precomputed_hash, now)
    }

    pub fn before_call_at(
        &self,
        tool_name: &str,
        params: &Value,
        now: Instant,
    ) -> Result<AdmissionGuard, CircuitBreakerTripped> {
        let precomputed_hash = (self.max_identical_calls > 0)
            .then(|| canonical_params_hash(params, self.max_param_bytes))
            .flatten();
        let mut inner = lock_inner(&self.inner);
        self.admit_locked(&mut inner, tool_name, precomputed_hash, now)
    }

    fn admit_locked(
        &self,
        inner: &mut CircuitBreakerInner,
        tool_name: &str,
        precomputed_hash: Option<[u8; 32]>,
        now: Instant,
    ) -> Result<AdmissionGuard, CircuitBreakerTripped> {
        let recovery = inner.config.recovery_timeout;
        let probe_timeout = inner.config.probe_timeout;

        let global_probe = inner
            .global
            .check_admission(now, recovery, probe_timeout)
            .map_err(|ms| {
                let n = inner.global.consecutive_failures;
                trip(
                    TripKind::GlobalOpen,
                    tool_name,
                    format!("global circuit breaker open after {n} operational failures"),
                    ms,
                )
            })?;

        let tool_probe = {
            let slot = inner.tools.get(tool_name);
            slot.map_or(Ok(false), |s| {
                s.check_admission(now, recovery, probe_timeout)
            })
            .map_err(|ms| {
                let n = slot.map_or(0, |s| s.consecutive_failures);
                trip(
                    TripKind::ToolOpen,
                    tool_name,
                    format!(
                        "tool '{tool_name}' circuit breaker open after {n} operational failures"
                    ),
                    ms,
                )
            })?
        };

        let evict_tool = inner.plan_tool_eviction(tool_name)?;

        let (max_id, window, max_keys) = (
            inner.config.max_identical_calls,
            inner.config.identical_call_window,
            inner.config.max_tracked_keys,
        );
        let identical_key = if let Some(hash) = precomputed_hash {
            let key = (tool_name.to_string(), hash);
            if let Some(entries) = inner.identical_calls.get(&key) {
                let mut active_count = 0usize;
                let mut oldest_active: Option<Instant> = None;
                for ts in entries {
                    if now.saturating_duration_since(*ts) < window {
                        if oldest_active.is_none() {
                            oldest_active = Some(*ts);
                        }
                        active_count += 1;
                    }
                }
                if active_count >= max_id as usize {
                    let ms = oldest_active.map_or(0, |o| {
                        window
                            .saturating_sub(now.saturating_duration_since(o))
                            .as_millis() as u64
                    });
                    let secs = window.as_secs();
                    return Err(trip(
                        TripKind::IdenticalCallLoop,
                        tool_name,
                        format!(
                            "identical call loop for '{tool_name}' ({max_id} calls in {secs}s)"
                        ),
                        ms,
                    ));
                }
            }
            Some(key)
        } else {
            None
        };

        if let Some(evict_key) = evict_tool {
            inner.tools.remove(&evict_key);
        }

        let (global_gen, global_probe_token) = if global_probe {
            let tok = inner.alloc_token();
            let g = inner.alloc_gen();
            (inner.global.reserve_probe(tok, g, now), Some(tok))
        } else {
            inner.global.last_active = Some(now);
            (inner.global.generation, None)
        };
        inner.global.in_flight = inner.global.in_flight.saturating_add(1);

        let (tool_gen, tool_probe_token) = if tool_probe {
            let tok = inner.alloc_token();
            let g = inner.alloc_gen();
            let slot = inner.get_or_insert_tool_slot(tool_name);
            slot.in_flight = slot.in_flight.saturating_add(1);
            (slot.reserve_probe(tok, g, now), Some(tok))
        } else {
            let slot = inner.get_or_insert_tool_slot(tool_name);
            slot.in_flight = slot.in_flight.saturating_add(1);
            slot.last_active = Some(now);
            (slot.generation, None)
        };

        if let Some(key) = identical_key {
            prune_identical_calls(&mut inner.identical_calls, &key, now, window, max_keys);
            inner.identical_calls.entry(key).or_default().push_back(now);
        }

        Ok(AdmissionGuard {
            inner: Arc::clone(&self.inner),
            tool_name: tool_name.to_string(),
            global_gen,
            global_probe_token,
            tool_gen,
            tool_probe_token,
            completed: false,
        })
    }
}

/// RAII guard for an admitted tool call. Records an operational failure on drop if not completed.
pub struct AdmissionGuard {
    inner: Arc<Mutex<CircuitBreakerInner>>,
    tool_name: String,
    global_gen: u64,
    global_probe_token: Option<u64>,
    tool_gen: u64,
    tool_probe_token: Option<u64>,
    completed: bool,
}

impl AdmissionGuard {
    pub fn complete_success(mut self) {
        self.completed = true;
        let mut inner = lock_inner(&self.inner);
        let g1 = inner.alloc_gen();
        inner.global.in_flight = inner.global.in_flight.saturating_sub(1);
        inner
            .global
            .record_success(self.global_gen, self.global_probe_token, g1);
        let g2 = inner.alloc_gen();
        if let Some(slot) = inner.tools.get_mut(&self.tool_name) {
            slot.in_flight = slot.in_flight.saturating_sub(1);
            slot.record_success(self.tool_gen, self.tool_probe_token, g2);
        }
    }

    pub fn complete_failure(self) {
        let now = Instant::now();
        self.complete_failure_at(now);
    }

    pub fn complete_failure_at(mut self, now: Instant) {
        self.completed = true;
        self.record_failure_locked(now);
    }

    pub fn complete_non_operational(mut self) {
        self.completed = true;
        let mut inner = lock_inner(&self.inner);
        let g1 = inner.alloc_gen();
        inner.global.in_flight = inner.global.in_flight.saturating_sub(1);
        inner
            .global
            .release_probe_non_operational(self.global_gen, self.global_probe_token, g1);
        let g2 = inner.alloc_gen();
        if let Some(slot) = inner.tools.get_mut(&self.tool_name) {
            slot.in_flight = slot.in_flight.saturating_sub(1);
            slot.release_probe_non_operational(self.tool_gen, self.tool_probe_token, g2);
        }
    }

    fn record_failure_locked(&self, now: Instant) {
        let mut inner = lock_inner(&self.inner);
        let (gt, tt) = (
            inner.config.max_consecutive_global_failures,
            inner.config.max_consecutive_tool_failures,
        );
        let g1 = inner.alloc_gen();
        inner.global.in_flight = inner.global.in_flight.saturating_sub(1);
        inner
            .global
            .record_failure(gt, now, self.global_gen, self.global_probe_token, g1);
        let g2 = inner.alloc_gen();
        if let Some(slot) = inner.tools.get_mut(&self.tool_name) {
            slot.in_flight = slot.in_flight.saturating_sub(1);
            slot.record_failure(tt, now, self.tool_gen, self.tool_probe_token, g2);
        }
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.record_failure_locked(Instant::now());
        }
    }
}

fn prune_identical_calls(
    map: &mut HashMap<IdenticalKey, VecDeque<Instant>>,
    incoming_key: &IdenticalKey,
    now: Instant,
    window: Duration,
    max_keys: usize,
) {
    map.retain(|_, q| {
        while q
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= window)
        {
            q.pop_front();
        }
        !q.is_empty()
    });
    if map.contains_key(incoming_key) {
        return;
    }
    while map.len() >= max_keys {
        let key = map
            .iter()
            .min_by_key(|(_, q)| q.back().copied())
            .map(|(k, _)| k.clone())
            .expect("map is non-empty when len >= max_keys >= 1");
        map.remove(&key);
    }
}

#[cfg(test)]
mod slot_tests;
