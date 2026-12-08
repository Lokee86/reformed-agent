//! Per-tool and global circuit breaker slot state machine.

use std::time::{Duration, Instant};

use super::types::BreakerState;

#[derive(Debug, Clone, Default)]
pub(super) struct Slot {
    pub(super) state: BreakerState,
    pub(super) consecutive_failures: u32,
    pub(super) generation: u64,
    pub(super) in_flight: u32,
    pub(super) active_probe_token: Option<u64>,
    pub(super) probe_started_at: Option<Instant>,
    pub(super) last_active: Option<Instant>,
}

impl Slot {
    pub(super) fn check_admission(
        &self,
        now: Instant,
        recovery: Duration,
        probe_timeout: Duration,
    ) -> Result<bool, u64> {
        match self.state {
            BreakerState::Closed => Ok(false),
            BreakerState::Open { opened_at } => {
                let elapsed = now.saturating_duration_since(opened_at);
                if elapsed >= recovery {
                    Ok(true)
                } else {
                    Err(recovery.saturating_sub(elapsed).as_millis() as u64)
                }
            }
            BreakerState::HalfOpen { probe_in_flight } => {
                if !probe_in_flight
                    || self
                        .probe_started_at
                        .is_some_and(|s| now.saturating_duration_since(s) >= probe_timeout)
                {
                    Ok(true)
                } else {
                    Err(recovery.as_millis() as u64)
                }
            }
        }
    }

    pub(super) fn reserve_probe(&mut self, token: u64, next_gen: u64, now: Instant) -> u64 {
        self.generation = next_gen;
        self.state = BreakerState::HalfOpen {
            probe_in_flight: true,
        };
        self.active_probe_token = Some(token);
        self.probe_started_at = Some(now);
        self.last_active = Some(now);
        self.generation
    }

    pub(super) fn reset(&mut self, next_gen: u64) {
        self.generation = next_gen;
        self.state = BreakerState::Closed;
        self.consecutive_failures = 0;
        self.active_probe_token = None;
        self.probe_started_at = None;
    }

    pub(super) fn record_success(
        &mut self,
        guard_gen: u64,
        probe_token: Option<u64>,
        next_gen: u64,
    ) {
        if self.generation != guard_gen {
            return;
        }
        let was_half_open = matches!(self.state, BreakerState::HalfOpen { .. });
        if was_half_open && (probe_token.is_none() || self.active_probe_token != probe_token) {
            return;
        }
        if was_half_open {
            self.generation = next_gen;
        }
        self.consecutive_failures = 0;
        self.state = BreakerState::Closed;
        self.active_probe_token = None;
        self.probe_started_at = None;
    }

    pub(super) fn record_failure(
        &mut self,
        threshold: u32,
        now: Instant,
        guard_gen: u64,
        probe_token: Option<u64>,
        next_gen: u64,
    ) {
        if self.generation != guard_gen {
            return;
        }
        let is_owner_probe = probe_token.is_some() && self.active_probe_token == probe_token;
        if matches!(self.state, BreakerState::HalfOpen { .. }) && !is_owner_probe {
            return;
        }
        if is_owner_probe || threshold > 0 {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            self.last_active = Some(now);
            if is_owner_probe || self.consecutive_failures >= threshold {
                self.generation = next_gen;
                self.state = BreakerState::Open { opened_at: now };
                self.active_probe_token = None;
                self.probe_started_at = None;
            }
        }
    }

    pub(super) fn release_probe_non_operational(
        &mut self,
        guard_gen: u64,
        probe_token: Option<u64>,
        next_gen: u64,
    ) {
        if self.generation == guard_gen
            && probe_token.is_some()
            && self.active_probe_token == probe_token
        {
            self.generation = next_gen;
            self.state = BreakerState::HalfOpen {
                probe_in_flight: false,
            };
            self.active_probe_token = None;
            self.probe_started_at = None;
        }
    }
}
