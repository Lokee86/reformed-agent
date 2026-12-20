//! Provider-neutral history sanitization and unit rendering (`T3C-2`).
//!
//! Historical entries are strictly non-authoritative: they are never emitted as
//! `system` or `developer` messages, raw reasoning and provider-specific
//! tool-call internals are excluded by type, and tool outcomes are bounded and
//! sanitized.

use serde::{Deserialize, Serialize};

/// Maximum UTF-8 byte length retained for a single historical tool outcome summary.
pub const MAX_TOOL_SUMMARY_BYTES: usize = 512;

/// Non-authoritative role permitted in portable handoff history.
/// System and developer roles are intentionally unrepresentable here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffRole {
    User,
    Assistant,
}

/// Single sanitized durable conversation unit eligible for portable handoff.
///
/// Raw reasoning traces, provider-specific tool-call envelopes, and historical
/// raw attachments are excluded by construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryEntry {
    /// Prior user message preserved verbatim.
    UserMessage { text: String },
    /// Prior assistant user-visible response; `incomplete = true` marks durably
    /// recorded partial output from an interrupted turn.
    AssistantResponse { text: String, incomplete: bool },
    /// Bounded factual record of a completed tool execution (never replayed).
    ToolOutcome {
        tool_name: String,
        succeeded: bool,
        summary: String,
    },
}

/// Rendered provider-neutral handoff message with explicit provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffMessage {
    pub role: HandoffRole,
    pub content: String,
    pub untrusted_historical_data: bool,
}

const TRUNCATED_SUFFIX: &str = "...[truncated]";

fn sanitize_bounded(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let keep = max_bytes.saturating_sub(TRUNCATED_SUFFIX.len());
    let mut end = keep;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{TRUNCATED_SUFFIX}", &trimmed[..end])
}

/// Renders a single [`HistoryEntry`] into a provider-neutral [`HandoffMessage`].
/// Never produces system or developer authority.
pub fn render_history_entry(entry: &HistoryEntry) -> HandoffMessage {
    match entry {
        HistoryEntry::UserMessage { text } => HandoffMessage {
            role: HandoffRole::User,
            content: text.clone(),
            untrusted_historical_data: false,
        },
        HistoryEntry::AssistantResponse { text, incomplete } => {
            let content = if *incomplete {
                format!("[interrupted_partial_response — incomplete]\n{text}")
            } else {
                text.clone()
            };
            HandoffMessage {
                role: HandoffRole::Assistant,
                content,
                untrusted_historical_data: true,
            }
        }
        HistoryEntry::ToolOutcome {
            tool_name,
            succeeded,
            summary,
        } => {
            let safe_tool = sanitize_bounded(tool_name, 64);
            let safe_summary = sanitize_bounded(summary, MAX_TOOL_SUMMARY_BYTES);
            let status = if *succeeded { "ok" } else { "error" };
            let content = format!(
                "[historical_tool_outcome tool={safe_tool} status={status} replay=forbidden]\n{safe_summary}"
            );
            HandoffMessage {
                role: HandoffRole::Assistant,
                content,
                untrusted_historical_data: true,
            }
        }
    }
}
