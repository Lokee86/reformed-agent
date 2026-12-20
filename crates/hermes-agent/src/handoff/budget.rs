//! Conservative deterministic token budgeting for portable handoffs (`T3C-2`).

use serde::{Deserialize, Serialize};

use super::build::HandoffError;

/// Default portable-history token cap (`REFORMED_HANDOFF_TOKEN_CAP`).
pub const DEFAULT_HANDOFF_TOKEN_CAP: u64 = 16_000;
/// Minimum allowed handoff token cap.
pub const MIN_HANDOFF_TOKEN_CAP: u64 = 1_024;
/// Maximum allowed handoff token cap.
pub const MAX_HANDOFF_TOKEN_CAP: u64 = 64_000;
/// Conservative fallback token cost for an image attachment.
pub const FALLBACK_IMAGE_TOKENS: u64 = 8_192;
/// Conservative fallback token cost for a non-image attachment.
pub const FALLBACK_ATTACHMENT_TOKENS: u64 = 4_096;
/// Fixed per-message serialization and role framing overhead.
pub const MESSAGE_ENVELOPE_OVERHEAD_TOKENS: u64 = 16;

/// Parses `REFORMED_HANDOFF_TOKEN_CAP`, clamping valid values to
/// `[MIN_HANDOFF_TOKEN_CAP, MAX_HANDOFF_TOKEN_CAP]` and falling back to
/// `DEFAULT_HANDOFF_TOKEN_CAP` when unset or unparseable.
pub fn parse_handoff_token_cap(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(MIN_HANDOFF_TOKEN_CAP, MAX_HANDOFF_TOKEN_CAP))
        .unwrap_or(DEFAULT_HANDOFF_TOKEN_CAP)
}

/// Kind of current-turn attachment carried into a destination provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    Other,
}

/// Budget and capability descriptor for a single current-turn attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentBudgetSpec {
    pub kind: AttachmentKind,
    /// Provider-reported token cost when known; falls back to conservative constants.
    pub provider_tokens: Option<u64>,
    /// Whether the destination provider can represent this attachment safely.
    pub supported_by_destination: bool,
}

/// Conservative UTF-8 text estimate: 1 token per UTF-8 byte plus fixed envelope overhead.
pub fn estimate_text_tokens(text: &str) -> u64 {
    (text.len() as u64).saturating_add(MESSAGE_ENVELOPE_OVERHEAD_TOKENS)
}

/// Estimates token cost for a current-turn attachment, failing explicitly when
/// the destination provider cannot represent it.
pub fn estimate_attachment_tokens(spec: &AttachmentBudgetSpec) -> Result<u64, HandoffError> {
    if !spec.supported_by_destination {
        return Err(HandoffError::UnsupportedAttachment { kind: spec.kind });
    }
    Ok(spec.provider_tokens.unwrap_or(match spec.kind {
        AttachmentKind::Image => FALLBACK_IMAGE_TOKENS,
        AttachmentKind::Other => FALLBACK_ATTACHMENT_TOKENS,
    }))
}

/// Inputs to `B_history = min(C_handoff, W - S - P - O - M)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffBudgetInput {
    /// Configured handoff cap `C_handoff` (clamped to `[1024, 64000]`).
    pub handoff_cap: u64,
    /// Destination model total context window `W`.
    pub destination_context_window: u64,
    /// System instructions, tool schemas and protocol overhead `S`.
    pub system_overhead_tokens: u64,
    /// New user prompt and current attachments `P`.
    pub new_prompt_tokens: u64,
    /// Reserved output tokens `O`.
    pub reserved_output_tokens: u64,
    /// Safety margin `M`.
    pub safety_margin_tokens: u64,
}

/// Computes the available portable-history budget `B_history`.
///
/// Fails explicitly when mandatory prompt/system/output/margin tokens exceed
/// the destination model's context window.
pub fn compute_history_budget(input: &HandoffBudgetInput) -> Result<u64, HandoffError> {
    let clamped_cap = input
        .handoff_cap
        .clamp(MIN_HANDOFF_TOKEN_CAP, MAX_HANDOFF_TOKEN_CAP);
    let mandatory = input
        .system_overhead_tokens
        .checked_add(input.new_prompt_tokens)
        .and_then(|v| v.checked_add(input.reserved_output_tokens))
        .and_then(|v| v.checked_add(input.safety_margin_tokens))
        .ok_or(HandoffError::BudgetOverflow)?;
    let remaining = input
        .destination_context_window
        .checked_sub(mandatory)
        .ok_or(HandoffError::MandatoryContentExceedsContext {
            required: mandatory,
            available: input.destination_context_window,
        })?;
    Ok(clamped_cap.min(remaining))
}
