//! Pure deterministic portable provider/model handoff builder (`T3C-2`).
//!
//! Transforms durable conversation state into a budgeted, provider-neutral
//! handoff plan without LLM summarization, never promoting historical data to
//! system/developer authority and never truncating mandatory user inputs.

pub mod budget;
pub mod build;
pub mod history;
#[cfg(test)]
mod tests;

pub use budget::{
    compute_history_budget, estimate_attachment_tokens, estimate_text_tokens,
    parse_handoff_token_cap, AttachmentBudgetSpec, AttachmentKind, HandoffBudgetInput,
    DEFAULT_HANDOFF_TOKEN_CAP, FALLBACK_ATTACHMENT_TOKENS, FALLBACK_IMAGE_TOKENS,
    MAX_HANDOFF_TOKEN_CAP, MESSAGE_ENVELOPE_OVERHEAD_TOKENS, MIN_HANDOFF_TOKEN_CAP,
};
pub use build::{
    build_handoff, HandoffError, HandoffPlan, HandoffRequest, SessionRetrievalPointer,
};
pub use history::{
    render_history_entry, HandoffMessage, HandoffRole, HistoryEntry, MAX_TOOL_SUMMARY_BYTES,
};
