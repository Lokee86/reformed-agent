//! Automatic compaction past the 80% threshold, gated by the refill watch.

use std::sync::{MutexGuard, PoisonError};

use super::AgentLoop;
use crate::context::refill_watch::{RefillGate, RefillWatch};
use crate::context::ContextManager;

impl AgentLoop {
    /// Compress when total chars exceed 80% of the context budget, unless
    /// the refill watch pauses it.
    pub(super) fn auto_compress_if_over_threshold(&self, ctx: &mut ContextManager) {
        let before = ctx.total_chars();
        if self.compaction_due(ctx) {
            self.compact_over_threshold(ctx, before);
        }
    }

    /// Whether `ctx` should compact now. Over the threshold, archives old
    /// tool results first, then asks the refill watch, which may pause it
    /// (warning once per pause).
    pub(super) fn compaction_due(&self, ctx: &mut ContextManager) -> bool {
        let total_chars = ctx.total_chars();
        let max_c = ctx.max_context_chars().max(1);
        let threshold = (max_c as f64 * 0.8) as usize;
        if total_chars <= threshold || self.prune_before_compression(ctx) {
            self.refill_watch()
                .note_reading(ctx.total_chars(), threshold);
            return false;
        }
        let gate = self.refill_watch().gate(total_chars, threshold, max_c);
        let RefillGate::Paused(warning) = gate else {
            return true;
        };
        if let Some(warning) = warning {
            tracing::warn!("{warning}");
            self.emit_status("lifecycle", &warning);
        }
        false
    }

    /// Compact `ctx`, which held `before_chars` before any archive.
    pub(super) fn compact_over_threshold(&self, ctx: &mut ContextManager, before_chars: usize) {
        let message = format!(
            "Context pressure at {}%, triggering compression",
            (before_chars * 100) / ctx.max_context_chars().max(1)
        );
        self.compress_with_status(ctx, &message, false, before_chars);
    }

    /// The rapid-refill watch over automatic compaction. Reset it when the
    /// conversation is reset or compacted by hand.
    pub fn refill_watch(&self) -> MutexGuard<'_, RefillWatch> {
        self.compaction_refill_watch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
