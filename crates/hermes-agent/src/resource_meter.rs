//! Compact per-turn resource accounting meter (C2C-1).
//!
//! Records input, output and cached tokens, tool-call counts and elapsed wall
//! time for a single turn and renders a one-line summary when
//! `display.turn_resource_meter` is enabled.

use std::time::Duration;

/// Deterministic per-turn resource usage snapshot.
///
/// Accounting contract (matching `UsageStats`):
/// - `input_tokens` is total prompt tokens (including any cache-read tokens).
/// - `cached_tokens` is the cached subset of `input_tokens` (`cache_read_tokens`).
/// - `output_tokens` is completion tokens.
/// - [`Self::total_tokens`] returns `input_tokens + output_tokens` without double-counting `cached_tokens`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnResourceMeter {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub tool_calls: u32,
    pub elapsed_ms: u64,
}

impl TurnResourceMeter {
    /// Creates an empty meter for a new turn.
    pub const fn new() -> Self {
        Self {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            tool_calls: 0,
            elapsed_ms: 0,
        }
    }

    /// Accumulates token counts from a provider response (`cached` is clamped to `input`).
    pub fn record_tokens(&mut self, input: u64, output: u64, cached: u64) {
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.output_tokens = self.output_tokens.saturating_add(output);
        self.cached_tokens = self.cached_tokens.saturating_add(cached.min(input));
    }

    /// Records a completed tool invocation.
    pub fn record_tool_call(&mut self) {
        self.tool_calls = self.tool_calls.saturating_add(1);
    }

    /// Records elapsed turn duration.
    pub fn set_elapsed(&mut self, duration: Duration) {
        self.elapsed_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    }

    /// Total prompt + completion tokens processed on this turn (`cached_tokens` is already a subset of `input_tokens`).
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Renders a concise one-line status string, or `None` when disabled.
    pub fn format_if_enabled(&self, enabled: bool) -> Option<String> {
        if !enabled {
            return None;
        }
        let secs = self.elapsed_ms as f64 / 1000.0;
        let tool_word = if self.tool_calls == 1 {
            "tool"
        } else {
            "tools"
        };
        if self.cached_tokens > 0 {
            Some(format!(
                "[meter] {} in / {} out ({} cached) | {} {} | {:.1}s",
                self.input_tokens,
                self.output_tokens,
                self.cached_tokens,
                self.tool_calls,
                tool_word,
                secs
            ))
        } else {
            Some(format!(
                "[meter] {} in / {} out | {} {} | {:.1}s",
                self.input_tokens, self.output_tokens, self.tool_calls, tool_word, secs
            ))
        }
    }
}
