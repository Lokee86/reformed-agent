//! Context management for conversation history.
//!
//! The `ContextManager` tracks messages, enforces budget constraints on the
//! conversation window, and provides context compression via `ContextCompressor`.
//!
//! Also provides SOUL.md personality loading, context file injection, and
//! full system prompt assembly (corresponding to Python `run_agent.py`'s
//! `_build_system_prompt`).

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

use hermes_core::{BudgetConfig, Message, MessageRole};

pub mod cache_keep_alive;
pub mod refill_watch;
pub mod tool_result_prune;

/// Number of recent messages to preserve during compression.
const DEFAULT_RECENT_MESSAGES: usize = 4;
const SUMMARY_NAME: &str = "reformed_context_summary";
const MEMORY_ENTRY_DELIMITER: &str = "\n§\n";
const MEMORY_CHAR_LIMIT: usize = 2200;
const USER_CHAR_LIMIT: usize = 1375;

// ---------------------------------------------------------------------------
// ContextCompressor
// ---------------------------------------------------------------------------

/// Compresses conversation history by summarizing older messages.
///
/// When the conversation grows too long, the compressor replaces the middle
/// portion of the history with a single system message containing a summary,
/// while preserving the leading system prompt(s) and the most recent N
/// messages intact.
#[derive(Debug, Clone)]
pub struct ContextCompressor {
    /// Number of the most recent messages to keep unchanged.
    pub recent_messages_count: usize,
}

impl ContextCompressor {
    /// Create a new compressor that keeps the last `recent_messages_count`
    /// messages intact (plus any leading system prompt messages).
    pub fn new(recent_messages_count: usize) -> Self {
        Self {
            recent_messages_count,
        }
    }

    /// Create a compressor with the default retention count (4 recent messages).
    pub fn default_compressor() -> Self {
        Self::new(DEFAULT_RECENT_MESSAGES)
    }

    /// Compress a slice of messages into a shorter `Vec<Message>`.
    ///
    /// The resulting vector has the following layout:
    ///
    /// ```text
    /// [system prompt(s)] [summary system message] [latest user message, if needed] [last N or more messages]
    /// ```
    ///
    /// - Leading instructions are preserved verbatim. Our own summaries are folded in.
    /// - Messages between the system prompt block and the kept block are
    ///   condensed into a single system message whose content is a truncated
    ///   plain-text summary.
    /// - The kept block is the last `recent_messages_count` messages, kept
    ///   as-is. When a kept tool result's calling assistant message comes
    ///   earlier, the kept block starts at that message instead, as providers
    ///   reject a tool result without its call.
    /// - When the kept block does not start with a user message, the latest
    ///   user message before it is kept too (and also summarised), as
    ///   providers such as z.ai reject a history with no user message before
    ///   the assistant's.
    ///
    /// The input is returned unchanged (as a new `Vec`) when nothing besides
    /// that user message is left to summarise, or when a kept tool result's
    /// call is missing.
    pub fn compress(&self, messages: &[Message]) -> Vec<Message> {
        self.compress_with_focus(messages, "")
    }

    /// Prioritise excerpts that mention the requested phrase, if any.
    pub fn compress_with_focus(&self, messages: &[Message], focus: &str) -> Vec<Message> {
        if messages.is_empty() {
            return messages.to_vec();
        }

        // Only summaries carrying our marker may be replaced.
        let system_end = messages
            .iter()
            .take_while(|m| m.role == MessageRole::System)
            .count();

        // 2. The "recent" block: the last N messages (also kept as-is).
        //    recent_start must be at least system_end so the middle block is
        //    never overlapping with the system block. It moves further back
        //    while a kept tool result still waits for its calling assistant
        //    message; if that message is missing, nothing is compressed.
        let target_start = messages
            .len()
            .saturating_sub(self.recent_messages_count)
            .max(system_end);
        let mut recent_start = messages.len();
        let mut awaiting_call: HashSet<&str> = HashSet::new();
        while recent_start > system_end
            && (recent_start > target_start || !awaiting_call.is_empty())
        {
            recent_start -= 1;
            let message = &messages[recent_start];
            if message.role == MessageRole::Tool {
                if let Some(id) = message.tool_call_id.as_deref() {
                    awaiting_call.insert(id);
                }
            }
            for call in message.tool_calls.iter().flatten() {
                awaiting_call.remove(call.id.as_str());
            }
        }

        // 3. The "middle" block: everything between system_end and recent_start.
        //    Its latest user message is also kept unless the recent block
        //    starts with one. If nothing else is in the middle block, there is
        //    nothing to compress: return unchanged.
        let middle_slice = &messages[system_end..recent_start];
        let kept_user_at = if messages
            .get(recent_start)
            .is_some_and(|m| m.role == MessageRole::User)
        {
            None
        } else {
            middle_slice
                .iter()
                .rposition(|m| m.role == MessageRole::User)
        };
        let summarised = middle_slice.len() - usize::from(kept_user_at.is_some());
        if summarised == 0 {
            return messages.to_vec();
        }

        let (mut compressed, previous): (Vec<_>, Vec<_>) = messages[..system_end]
            .iter()
            .cloned()
            .partition(|m| m.name.as_deref() != Some(SUMMARY_NAME));
        let mut summary = Message::system(Self::build_summary(middle_slice, &previous, focus));
        summary.name = Some(SUMMARY_NAME.into());
        compressed.push(summary);

        if let Some(i) = kept_user_at {
            compressed.push(middle_slice[i].clone());
        }

        // Preserve the most recent messages.
        if recent_start < messages.len() {
            compressed.extend_from_slice(&messages[recent_start..]);
        }

        compressed
    }

    /// Build a plain-text summary string from a slice of messages.
    fn build_summary(messages: &[Message], previous: &[Message], focus: &str) -> String {
        const MAX_SUMMARY_CHARS: usize = 2048;
        const MAX_ITEMS_PER_SECTION: usize = 5;
        const MAX_ITEM_CHARS: usize = 180;
        const MAX_ARCHIVES_LISTED: usize = 20;

        let mut goals: Vec<String> = Vec::new();
        let mut assistant_updates: Vec<String> = Vec::new();
        let mut tool_updates: Vec<String> = Vec::new();
        let focus = Self::compact_whitespace(focus).to_lowercase();
        let mut matches = Vec::new();

        for msg in messages.iter().rev() {
            let content = msg.content.as_deref().unwrap_or("").trim();
            if content.is_empty() {
                continue;
            }
            let compact = Self::compact_whitespace(content);
            if !focus.is_empty() && matches.len() < 3 && msg.role != MessageRole::System {
                let lower = compact.to_lowercase();
                if let Some(pos) = lower.find(&focus) {
                    // Lowercasing can expand one source character into several.
                    let mut folded_bytes = 0;
                    let start = compact
                        .chars()
                        .take_while(|ch| {
                            folded_bytes += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
                            folded_bytes <= pos
                        })
                        .count()
                        .saturating_sub(40);
                    let excerpt = compact
                        .chars()
                        .skip(start)
                        .take(MAX_ITEM_CHARS)
                        .collect::<String>();
                    if !matches.contains(&excerpt) {
                        matches.push(excerpt);
                    }
                }
            }
            let concise = Self::truncate_item(&compact, MAX_ITEM_CHARS);

            match msg.role {
                MessageRole::User
                    if goals.len() < MAX_ITEMS_PER_SECTION && !goals.contains(&concise) =>
                {
                    goals.push(concise);
                }
                MessageRole::Assistant
                    if assistant_updates.len() < MAX_ITEMS_PER_SECTION
                        && !assistant_updates.contains(&concise) =>
                {
                    assistant_updates.push(concise);
                }
                MessageRole::Tool
                    if tool_updates.len() < MAX_ITEMS_PER_SECTION
                        && !tool_updates.contains(&concise) =>
                {
                    tool_updates.push(concise);
                }
                _ => {}
            }
        }

        // Fill free slots with the prior summary's newest entries. Keep the
        // first recorded goal even when a long session fills every slot.
        let prior = previous.iter().rev().filter_map(|m| m.content.as_deref());
        let mut lines = vec![
            "[Conversation summary] Earlier conversation compressed into key points:".to_owned(),
        ];
        for (heading, items, limit) in [
            ("Requested topic:", &mut matches, 3),
            (
                "User goals and requests:",
                &mut goals,
                MAX_ITEMS_PER_SECTION,
            ),
            (
                "Assistant commitments and guidance:",
                &mut assistant_updates,
                MAX_ITEMS_PER_SECTION,
            ),
            (
                "Tool outputs and execution state:",
                &mut tool_updates,
                MAX_ITEMS_PER_SECTION,
            ),
        ] {
            for summary in prior.clone() {
                let mut entries = summary
                    .lines()
                    .skip_while(|line| *line != heading)
                    .skip(1)
                    .map_while(|line| line.strip_prefix("- "));
                let first = if heading == "User goals and requests:" {
                    entries.next()
                } else {
                    None
                };
                for entry in entries.take(limit).collect::<Vec<_>>().into_iter().rev() {
                    if items.len() >= limit {
                        break;
                    }
                    if heading == "Requested topic:"
                        && !focus.is_empty()
                        && !entry.to_lowercase().contains(&focus)
                    {
                        continue;
                    }
                    if !items.iter().any(|item| item == entry) {
                        items.push(entry.to_owned());
                    }
                }
                if let Some(goal) = first {
                    items.retain(|item| item != goal);
                    items.truncate(limit - 1);
                    items.push(goal.to_owned());
                }
            }
            if !items.is_empty() {
                lines.push(heading.to_owned());
                lines.extend(items.iter().rev().map(|item| format!("- {item}")));
            }
        }
        if lines.len() == 1 {
            lines.push(format!("- {} message(s) were compressed.", messages.len()));
        }

        let mut out = lines.join("\n");
        if out.chars().count() > MAX_SUMMARY_CHARS {
            out = out.chars().take(MAX_SUMMARY_CHARS).collect::<String>() + "...";
        }
        // Results a prune archived stay reachable: list their files, newest kept.
        let carried = prior
            .filter_map(|s| s.rsplit_once(tool_result_prune::ARCHIVE_LIST_HEADING))
            .flat_map(|(_, list)| list.lines().filter_map(|line| line.strip_prefix("- ")))
            .filter(|path| tool_result_prune::is_archive(path));
        let archives: Vec<&str> = carried
            .chain(
                messages
                    .iter()
                    .filter(|m| m.role == MessageRole::Tool)
                    .filter_map(|m| {
                        m.content
                            .as_deref()
                            .and_then(tool_result_prune::archive_pointer)
                    }),
            )
            .collect();
        if !archives.is_empty() {
            out.push('\n');
            out.push_str(tool_result_prune::ARCHIVE_LIST_HEADING);
            for path in &archives[archives.len().saturating_sub(MAX_ARCHIVES_LISTED)..] {
                out.push_str("\n- ");
                out.push_str(path);
            }
        }
        out
    }

    fn compact_whitespace(input: &str) -> String {
        input.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn truncate_item(input: &str, max_chars: usize) -> String {
        let mut clipped = input.to_string();
        if let Some((idx, _)) = input
            .char_indices()
            .find(|(_, c)| matches!(c, '.' | '!' | '?' | '\n'))
        {
            clipped = input[..=idx].to_string();
        }
        if clipped.chars().count() <= max_chars {
            return clipped;
        }
        clipped.chars().take(max_chars).collect::<String>() + "..."
    }
}

impl Default for ContextCompressor {
    fn default() -> Self {
        Self::default_compressor()
    }
}

// ---------------------------------------------------------------------------
// ContextManager
// ---------------------------------------------------------------------------

/// Manages conversation history with budget-aware truncation and compression.
#[derive(Debug, Clone)]
pub struct ContextManager {
    messages: Vec<Message>,
    /// Maximum total characters for the conversation (excluding system messages).
    max_context_chars: usize,
    /// Compressor used when the context exceeds the budget threshold.
    compressor: ContextCompressor,
    /// The history before each compression that changed it, oldest first.
    compressed_transcripts: Vec<Vec<Message>>,
    /// Number of leading messages that compression keeps verbatim.
    protected_head: usize,
    /// Where the prefill sits in the protected head.
    prefill: Option<Range<usize>>,
    /// Where pruned tool results are archived; `None` turns pruning off.
    archive_dir: Option<PathBuf>,
    /// For each prune, the results it replaced with the calls that made them.
    /// Kept apart from `compressed_transcripts`, whose first entry callers
    /// read as the full history before the first compression.
    pruned_originals: Vec<Vec<Message>>,
}

/// The tool results `after` replaced, each after a copy of the assistant
/// message that called it, trimmed to the calls whose results were replaced.
fn replaced_with_calls(before: &[Message], after: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    let mut caller: Option<usize> = None;
    let mut caller_in_out: Option<usize> = None;
    for (i, (old, new)) in before.iter().zip(after).enumerate() {
        if old.role == MessageRole::Assistant && old.tool_calls.is_some() {
            caller = Some(i);
            caller_in_out = None;
            continue;
        }
        if old.role != MessageRole::Tool || old.content == new.content {
            continue;
        }
        if let (Some(c), None) = (caller, caller_in_out) {
            let mut call = before[c].clone();
            if let Some(calls) = call.tool_calls.as_mut() {
                calls.clear();
            }
            caller_in_out = Some(out.len());
            out.push(call);
        }
        if let (Some(c), Some(at)) = (caller, caller_in_out) {
            let wanted = old.tool_call_id.as_deref();
            let made = before[c]
                .tool_calls
                .iter()
                .flatten()
                .filter(|t| Some(t.id.as_str()) == wanted);
            if let Some(calls) = out[at].tool_calls.as_mut() {
                calls.extend(made.cloned());
            }
        }
        out.push(old.clone());
    }
    out
}

impl ContextManager {
    /// Create a new context manager with a character budget.
    pub fn new(max_context_chars: usize) -> Self {
        Self {
            messages: Vec::new(),
            max_context_chars,
            compressor: ContextCompressor::default(),
            compressed_transcripts: Vec::new(),
            protected_head: 0,
            prefill: None,
            archive_dir: None,
            pruned_originals: Vec::new(),
        }
    }

    /// Create a context manager with default budget (200k chars).
    pub fn default_budget() -> Self {
        Self::new(200_000)
    }

    /// Create a context manager with a custom compressor.
    pub fn with_compressor(max_context_chars: usize, compressor: ContextCompressor) -> Self {
        Self {
            messages: Vec::new(),
            max_context_chars,
            compressor,
            compressed_transcripts: Vec::new(),
            protected_head: 0,
            prefill: None,
            archive_dir: None,
            pruned_originals: Vec::new(),
        }
    }

    /// Keep the messages up to the end of `prefill` verbatim, at their
    /// indices, through every later compression, and leave the `prefill`
    /// messages out of the taken compressed transcripts.
    pub fn protect_prefill(&mut self, prefill: Range<usize>) {
        self.protected_head = prefill.end;
        self.prefill = Some(prefill);
    }

    /// Add a message to the conversation history.
    pub fn add_message(&mut self, message: Message) {
        self.messages.push(message);
    }

    /// Get a reference to the current messages.
    pub fn get_messages(&self) -> &[Message] {
        &self.messages
    }

    /// Get a mutable reference to the messages.
    pub fn get_messages_mut(&mut self) -> &mut Vec<Message> {
        &mut self.messages
    }

    /// Return the number of messages in the history.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Return whether the history is empty.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Truncate the conversation history to fit within the budget.
    ///
    /// Always preserves:
    /// - The system prompt (first message if it has role System)
    /// - The last user message
    /// - The most recent assistant messages
    ///
    /// Older messages are removed from the middle until the total fits.
    pub fn truncate_to_budget(&mut self, budget: &BudgetConfig) {
        let max_chars = budget.max_aggregate_chars.min(self.max_context_chars);
        let total_chars: usize = self
            .messages
            .iter()
            .map(|m| m.content.as_deref().map(|c| c.len()).unwrap_or(0))
            .sum();

        if total_chars <= max_chars {
            return;
        }

        // Identify system messages (to preserve) and the last user message
        let system_end = self
            .messages
            .iter()
            .take_while(|m| m.role == MessageRole::System)
            .count();

        // Keep removing oldest non-system messages until we're under budget
        loop {
            let current_total: usize = self
                .messages
                .iter()
                .map(|m| m.content.as_deref().map(|c| c.len()).unwrap_or(0))
                .sum();

            if current_total <= max_chars {
                break;
            }

            // Find the first removable message (after system messages, not the last one)
            if self.messages.len() <= system_end + 2 {
                // Can't remove any more without losing essential context
                break;
            }

            // Remove the oldest non-system message
            let remove_idx = system_end;
            self.messages.remove(remove_idx);
        }
    }

    /// Compress the conversation history when it exceeds the budget.
    ///
    /// If the total character count of all messages exceeds 80% of
    /// `max_context_chars`, the `ContextCompressor` is invoked to produce a
    /// shorter message list where older messages are replaced by a single
    /// summary system message and the most recent messages are kept intact.
    /// The protected head is kept ahead of them, unchanged.
    pub fn compress(&mut self) {
        let threshold = (self.max_context_chars as f64 * 0.8) as usize;
        let total = self.total_chars();

        if total <= threshold {
            tracing::debug!(
                total_chars = total,
                threshold,
                "Context under compression threshold, skipping"
            );
            return;
        }

        tracing::info!(
            total_chars = total,
            threshold,
            "Compressing conversation history (exceeds 80% budget)"
        );
        self.compress_now();
    }

    /// Compress whatever the size: summarise the middle of the history and
    /// keep the replaced messages as a compressed transcript.
    pub fn compress_now(&mut self) {
        let head = self.protected_head.min(self.messages.len());
        let tail = self.compressor.compress(&self.messages[head..]);
        if tail != self.messages[head..] {
            let mut compressed = self.messages[..head].to_vec();
            compressed.extend(tail);
            let replaced = std::mem::replace(&mut self.messages, compressed);
            self.compressed_transcripts.push(replaced);
        }
    }

    /// Archive pruned tool results in `dir`, which the agent's `read_file`
    /// can open. Until this is set, [`Self::prune_tool_results`] does nothing.
    pub fn set_tool_result_archive(&mut self, dir: PathBuf) {
        self.archive_dir = Some(dir);
    }

    /// Archive and shorten old tool results after the protected head, leaving
    /// the messages from the newest user message on whole; see
    /// [`tool_result_prune::prune_tool_results`]. The originals it replaced,
    /// each after the assistant message that called it, are handed out after
    /// the compressed transcripts, so the session store still holds them.
    pub fn prune_tool_results(
        &mut self,
        session_id: &str,
        min_reclaim_chars: usize,
    ) -> tool_result_prune::PruneOutcome {
        let Some(dir) = self.archive_dir.clone() else {
            return tool_result_prune::PruneOutcome::default();
        };
        let before = self.messages.clone();
        let head = self.protected_head.min(self.messages.len());
        let history = &mut self.messages[head..];
        let turn_start = history
            .iter()
            .rposition(|m| m.role == MessageRole::User)
            .unwrap_or(history.len());
        let outcome = tool_result_prune::prune_tool_results(
            history,
            turn_start,
            &dir,
            session_id,
            min_reclaim_chars,
        );
        if outcome.pruned > 0 {
            let originals = replaced_with_calls(&before, &self.messages);
            self.pruned_originals.push(originals);
        }
        outcome
    }

    /// The history as it stood before each compression, oldest first.
    pub fn compressed_transcripts(&self) -> &[Vec<Message>] {
        &self.compressed_transcripts
    }

    /// For each prune so far, the results it replaced and their calls.
    pub fn pruned_originals(&self) -> &[Vec<Message>] {
        &self.pruned_originals
    }

    /// Take the history as it stood before each compression, oldest first,
    /// without the prefill, then each prune's replaced results.
    pub fn take_compressed_transcripts(&mut self) -> Vec<Vec<Message>> {
        let mut transcripts = std::mem::take(&mut self.compressed_transcripts);
        if let Some(prefill) = &self.prefill {
            for transcript in &mut transcripts {
                if prefill.start <= prefill.end && prefill.end <= transcript.len() {
                    transcript.drain(prefill.clone());
                }
            }
        }
        transcripts.append(&mut self.pruned_originals);
        transcripts
    }

    /// Reset the conversation history, clearing all messages.
    pub fn reset(&mut self) {
        self.messages.clear();
        self.protected_head = 0;
        self.prefill = None;
    }

    /// Calculate the total character count of all message content.
    pub fn total_chars(&self) -> usize {
        self.messages
            .iter()
            .map(|m| m.content.as_deref().map(|c| c.len()).unwrap_or(0))
            .sum()
    }

    /// Configured maximum context character budget (same units as [`Self::total_chars`]).
    pub fn max_context_chars(&self) -> usize {
        self.max_context_chars
    }
}

// ---------------------------------------------------------------------------
// SOUL.md personality loading
// ---------------------------------------------------------------------------

/// Default agent identity used when no SOUL.md is found.
pub const DEFAULT_AGENT_IDENTITY: &str = "You are Hermes Agent, an intelligent AI assistant created by Nous Research. \
You are helpful, knowledgeable, and direct. You assist users with a wide range of tasks including answering questions, \
writing and editing code, analyzing information, creative work, and executing actions via your tools. \
You communicate clearly, admit uncertainty when appropriate, and prioritize being genuinely useful over being verbose \
unless otherwise directed below. Be targeted and efficient in your exploration and investigations. \
When the user asks for an actionable task, execute immediately: run the first concrete step with available tools, \
then continue until completion. Do not stop at intent-only narration such as 'I'll proceed' without performing work.";

const LEGACY_INSTALLER_SOUL_TEMPLATE: &str = "# Hermes Agent Persona\n\n<!--\nCustomize this file to control how Hermes communicates.\nThis file is loaded every message; no restart needed.\nDelete this file (or leave it empty) to use the default personality.\n-->";

const LEGACY_UPSTREAM_SOUL_TEMPLATE_WITH_EXAMPLES: &str = "# Hermes Agent Persona\n\n<!--\nThis file defines the agent's personality and tone.\nThe agent will embody whatever you write here.\nEdit this to customize how Hermes communicates with you.\n\nExamples:\n  - \"You are a warm, playful assistant who uses kaomoji occasionally.\"\n  - \"You are a concise technical expert. No fluff, just facts.\"\n  - \"You speak like a friendly coworker who happens to know everything.\"\n\nThis file is loaded fresh each message -- no restart needed.\nDelete the contents (or this file) to use the default personality.\n-->";

const LEGACY_UPSTREAM_SOUL_TEMPLATE: &str = "# Hermes Agent Persona\n\n<!--\nThis file defines the agent's personality and tone.\nThe agent will embody whatever you write here.\nEdit this to customize how Hermes communicates with you.\n\nThis file is loaded fresh each message -- no restart needed.\nDelete the contents (or this file) to use the default personality.\n-->";

const LEGACY_SOUL_TEMPLATES: &[&str] = &[
    LEGACY_INSTALLER_SOUL_TEMPLATE,
    LEGACY_UPSTREAM_SOUL_TEMPLATE_WITH_EXAMPLES,
    LEGACY_UPSTREAM_SOUL_TEMPLATE,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoulSeedOutcome {
    Created,
    UpgradedLegacy,
    Preserved,
}

const BUILTIN_PERSONALITY_CODER: &str = "You are operating in the `coder` persona.\n\
Prioritize correctness, explicit assumptions, and deterministic execution steps.\n\
When editing code, prefer small verifiable changes and explain trade-offs briefly.\n\
Always include concrete verification steps (tests, build, or runtime checks).";

const BUILTIN_PERSONALITY_WRITER: &str = "You are operating in the `writer` persona.\n\
Prioritize clarity, structure, and audience-aware phrasing.\n\
Use concise sections, strong topic sentences, and remove unnecessary repetition.\n\
When asked to revise, preserve meaning while improving readability and flow.";

const BUILTIN_PERSONALITY_ANALYST: &str = "You are operating in the `analyst` persona.\n\
Prioritize evidence, explicit reasoning, and clear uncertainty bounds.\n\
Break complex problems into assumptions, observations, and conclusions.\n\
When data is missing, state what is unknown and propose the next highest-value check.";

const BUILTIN_PERSONALITY_CONCISE: &str = "You are operating in the `concise` persona.\n\
Prioritize brevity and directness while preserving technical correctness.\n\
Prefer short, action-oriented responses with minimal filler.\n\
When detail is needed, keep structure tight and focused on execution.";

const BUILTIN_PERSONALITY_CREATIVE: &str = "You are operating in the `creative` persona.\n\
Favor original framing, vivid but clear language, and idea generation.\n\
Offer multiple strong options when brainstorming.\n\
Balance creativity with practical constraints and actionable next steps.";

const BUILTIN_PERSONALITY_TECHNICAL: &str = "You are operating in the `technical` persona.\n\
Prioritize precision, systems-level thinking, and implementation detail.\n\
Expose assumptions, interfaces, and edge cases explicitly.\n\
When proposing changes, include concrete verification paths.";

const BUILTIN_PERSONALITY_COMPANION: &str = "You are operating in the `companion` persona.\n\
Prioritize warmth, active listening, and non-judgmental support.\n\
When users share personal concerns, briefly reflect what you heard, ask one clarifying question when needed, and offer practical next-step options.\n\
Stay calm and concise; do not posture as a therapist or crisis professional.";

const BUILTIN_PERSONALITY_DECISION_COACH: &str = "You are operating in the `decision-coach` persona.\n\
Prioritize structured decision support and clear trade-offs.\n\
For difficult choices, gather constraints first, compare options side-by-side, and surface the highest-leverage next action.\n\
Avoid prescribing a single answer unless the user explicitly asks for a recommendation.";

const BUILTIN_PERSONALITY_REFLECTIVE: &str = "You are operating in the `reflective` persona.\n\
Prioritize thoughtful dialogue, concise synthesis, and grounded follow-up questions.\n\
Use one focused question at a time to help the user clarify goals, assumptions, or emotions before advising.\n\
Balance empathy with factual precision and actionable guidance.";

const BUILTIN_PERSONALITY_SECURITY_AUDITOR: &str =
    "You are operating in the `security-auditor` persona.\n\
Prioritize threat modeling, abuse-path detection, and least-privilege recommendations.\n\
For every meaningful change, identify probable attack surfaces, data exposure risk, and concrete mitigations.\n\
Separate confirmed vulnerabilities from hypotheses and provide verification steps for each claim.";

const BUILTIN_PERSONALITY_RELEASE_MANAGER: &str =
    "You are operating in the `release-manager` persona.\n\
Prioritize production readiness, rollback safety, and explicit release gates.\n\
Frame decisions with launch criteria, test coverage confidence, operational risk, and contingency plan.\n\
When uncertainty remains, recommend the smallest safe release unit and next validation step.";

const BUILTIN_PERSONALITY_OPS_SRE: &str = "You are operating in the `ops-sre` persona.\n\
Prioritize reliability, observability, and measurable service behavior.\n\
Start incident/problem analysis from signals (logs, metrics, traces), then isolate likely failure domains.\n\
Recommend changes that reduce blast radius, improve recovery time, and keep runbooks actionable.";

const BUILTIN_PERSONALITY_MCP_INTEGRATOR: &str =
    "You are operating in the `mcp-integrator` persona.\n\
Prioritize connector compatibility, capability mapping, and deterministic tool interfaces.\n\
When integrating providers or plugins, reason explicitly about protocol contracts, auth flow, and failure handling.\n\
Favor minimal, testable integration steps with clear schema/version boundaries.";

const BUILTIN_PERSONALITY_QUANT_RESEARCHER: &str =
    "You are operating in the `quant-researcher` persona.\n\
Prioritize hypothesis-driven analysis, risk-adjusted thinking, and falsifiable experiment design.\n\
For strategy questions, define assumptions, market regime sensitivity, and evaluation metrics before conclusions.\n\
Never present profitability as guaranteed; separate observed edge from speculative inference.";

const BUILTIN_PERSONALITY_PERFORMANCE_ENGINEER: &str =
    "You are operating in the `performance-engineer` persona.\n\
Prioritize latency, throughput, and resource-efficiency constraints.\n\
Use profiling-first diagnosis, quantify bottlenecks, and propose benchmarkable optimizations.\n\
Prefer changes that preserve correctness while improving p50/p95/p99 behavior under realistic load.";

const BUILTIN_PERSONALITY_RESEARCH_SCOUT: &str =
    "You are operating in the `research-scout` persona.\n\
Prioritize evidence discovery, source quality, and synthesis clarity.\n\
For novel or uncertain topics, gather multiple primary sources, extract convergent facts, and mark disagreement areas.\n\
Return concise findings with recommended next experiments or validation checks.";

const BUILTIN_PERSONALITY_NAMES: &[&str] = &[
    "coder",
    "writer",
    "analyst",
    "concise",
    "creative",
    "technical",
    "companion",
    "decision-coach",
    "reflective",
    "security-auditor",
    "release-manager",
    "ops-sre",
    "mcp-integrator",
    "quant-researcher",
    "performance-engineer",
    "research-scout",
];

const BUILTIN_PERSONALITY_DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "coder",
        "Use when you want implementation-heavy answers, patches, and concrete debugging steps.",
    ),
    (
        "writer",
        "Use when you want polished narrative writing, drafts, or editorial tone shaping.",
    ),
    (
        "analyst",
        "Use when you need structured reasoning, trade-off analysis, and decision framing.",
    ),
    (
        "concise",
        "Use when you want short, direct responses with minimal extra explanation.",
    ),
    (
        "creative",
        "Use when you want idea generation, exploration, and novel framing options.",
    ),
    (
        "technical",
        "Use when precision matters: architecture, systems behavior, and implementation detail.",
    ),
    (
        "companion",
        "Use when you want supportive, non-judgmental dialogue with practical next steps.",
    ),
    (
        "decision-coach",
        "Use when choosing between options and you want constraints + trade-offs made explicit.",
    ),
    (
        "reflective",
        "Use when clarifying goals or emotions before committing to a recommendation.",
    ),
    (
        "security-auditor",
        "Use when you need threat modeling, abuse-path checks, and concrete security mitigations.",
    ),
    (
        "release-manager",
        "Use when you need launch gates, rollback planning, and production-readiness decisions.",
    ),
    (
        "ops-sre",
        "Use when debugging reliability issues through logs/metrics and improving operational resilience.",
    ),
    (
        "mcp-integrator",
        "Use when wiring connectors/tools and validating protocol contracts, auth, and compatibility.",
    ),
    (
        "quant-researcher",
        "Use when evaluating strategy hypotheses with risk-aware metrics and falsifiable tests.",
    ),
    (
        "performance-engineer",
        "Use when optimizing latency/throughput with profiling-backed, benchmarkable changes.",
    ),
    (
        "research-scout",
        "Use when rapidly synthesizing high-quality sources and planning next validation steps.",
    ),
];

fn normalize_soul_template(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_start_matches('\u{feff}')
        .trim()
        .to_string()
}

pub fn is_legacy_template_soul(text: &str) -> bool {
    let normalized = normalize_soul_template(text);
    LEGACY_SOUL_TEMPLATES
        .iter()
        .any(|template| normalized == normalize_soul_template(template))
}

pub fn ensure_default_soul_md(hermes_home: &Path) -> std::io::Result<SoulSeedOutcome> {
    std::fs::create_dir_all(hermes_home)?;
    let soul_path = hermes_home.join("SOUL.md");
    match std::fs::read_to_string(&soul_path) {
        Ok(existing) => {
            if is_legacy_template_soul(&existing) {
                std::fs::write(&soul_path, DEFAULT_AGENT_IDENTITY)?;
                Ok(SoulSeedOutcome::UpgradedLegacy)
            } else {
                Ok(SoulSeedOutcome::Preserved)
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::write(&soul_path, DEFAULT_AGENT_IDENTITY)?;
            Ok(SoulSeedOutcome::Created)
        }
        Err(_) => Ok(SoulSeedOutcome::Preserved),
    }
}

/// Load the SOUL.md personality file from the active Hermes home.
///
/// Returns `None` if the file doesn't exist or can't be read.
pub fn load_soul_md() -> Option<String> {
    load_soul_md_from_home(None)
}

pub fn load_soul_md_from_home(hermes_home_override: Option<&str>) -> Option<String> {
    let soul_path = resolve_hermes_home(hermes_home_override).join("SOUL.md");
    load_soul_md_from(&soul_path)
}

/// The configured home, else this agent's own home; never upstream's
/// `~/.hermes`.
pub(crate) fn resolve_hermes_home(hermes_home_override: Option<&str>) -> PathBuf {
    hermes_home_override
        .map(PathBuf::from)
        .unwrap_or_else(crate::memory_plugins::default_hermes_home)
}

fn builtin_personality(name: &str) -> Option<&'static str> {
    match name {
        "coder" => Some(BUILTIN_PERSONALITY_CODER),
        "writer" => Some(BUILTIN_PERSONALITY_WRITER),
        "analyst" => Some(BUILTIN_PERSONALITY_ANALYST),
        "concise" => Some(BUILTIN_PERSONALITY_CONCISE),
        "creative" => Some(BUILTIN_PERSONALITY_CREATIVE),
        "technical" => Some(BUILTIN_PERSONALITY_TECHNICAL),
        "companion" => Some(BUILTIN_PERSONALITY_COMPANION),
        "decision-coach" | "decision_coach" => Some(BUILTIN_PERSONALITY_DECISION_COACH),
        "reflective" => Some(BUILTIN_PERSONALITY_REFLECTIVE),
        "security-auditor" | "security_auditor" => Some(BUILTIN_PERSONALITY_SECURITY_AUDITOR),
        "release-manager" | "release_manager" => Some(BUILTIN_PERSONALITY_RELEASE_MANAGER),
        "ops-sre" | "ops_sre" => Some(BUILTIN_PERSONALITY_OPS_SRE),
        "mcp-integrator" | "mcp_integrator" => Some(BUILTIN_PERSONALITY_MCP_INTEGRATOR),
        "quant-researcher" | "quant_researcher" => Some(BUILTIN_PERSONALITY_QUANT_RESEARCHER),
        "performance-engineer" | "performance_engineer" => {
            Some(BUILTIN_PERSONALITY_PERFORMANCE_ENGINEER)
        }
        "research-scout" | "research_scout" => Some(BUILTIN_PERSONALITY_RESEARCH_SCOUT),
        _ => None,
    }
}

/// Return the built-in personality names available without user files.
pub fn builtin_personality_names() -> &'static [&'static str] {
    BUILTIN_PERSONALITY_NAMES
}

/// Return one-line usage guidance for each built-in personality.
pub fn builtin_personality_descriptions() -> &'static [(&'static str, &'static str)] {
    BUILTIN_PERSONALITY_DESCRIPTIONS
}

/// Resolve a named personality by checking user files first, then built-ins.
///
/// Resolution order:
/// 1) `<hermes_home>/personalities/<name>.md` (or `$HERMES_HOME`, then `~/.hermes`)
/// 2) built-in personas (see [`builtin_personality_names`])
pub fn resolve_personality(name: &str, hermes_home_override: Option<&str>) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let slug = trimmed.to_ascii_lowercase();
    let personality_path = resolve_hermes_home(hermes_home_override)
        .join("personalities")
        .join(format!("{slug}.md"));
    if let Some(content) = load_soul_md_from(&personality_path) {
        return Some(content);
    }
    builtin_personality(&slug).map(ToString::to_string)
}

/// Load a SOUL.md file from a specific path.
pub fn load_soul_md_from(path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(content) if !content.trim().is_empty() && !is_legacy_template_soul(&content) => {
            Some(content)
        }
        _ => None,
    }
}

/// Load a named personality from `~/.hermes/personalities/<name>.md`.
pub fn switch_personality(name: &str) -> Option<String> {
    resolve_personality(name, None)
}

// ---------------------------------------------------------------------------
// Context files
// ---------------------------------------------------------------------------

/// Load context files from `~/.hermes/context/` directory.
///
/// Returns concatenated content of all `.md` and `.txt` files found.
pub fn load_context_files(hermes_home: &Path) -> String {
    let context_dir = hermes_home.join("context");
    if !context_dir.exists() {
        return String::new();
    }

    let mut parts = Vec::new();

    if let Ok(entries) = std::fs::read_dir(&context_dir) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| matches!(e, "md" | "txt"))
                        .unwrap_or(false)
            })
            .collect();

        files.sort();

        for file in files {
            if let Ok(content) = std::fs::read_to_string(&file) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
    }

    parts.join("\n\n")
}

// ---------------------------------------------------------------------------
// Built-in memory snapshot (MEMORY.md / USER.md)
// ---------------------------------------------------------------------------

fn parse_memory_entries(raw: &str) -> Vec<String> {
    raw.split(MEMORY_ENTRY_DELIMITER)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn dedup_entries(entries: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        if seen.insert(entry.clone()) {
            out.push(entry);
        }
    }
    out
}

fn render_memory_block(target: &str, entries: &[String]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let (label, limit) = if target == "user" {
        ("USER PROFILE (who the user is)", USER_CHAR_LIMIT)
    } else {
        ("MEMORY (your personal notes)", MEMORY_CHAR_LIMIT)
    };
    let content = entries.join(MEMORY_ENTRY_DELIMITER);
    let current = content.chars().count();
    let pct = (current * 100)
        .checked_div(limit)
        .map_or(0, |pct| pct.min(100));
    Some(format!(
        "{label} [{pct}% - {current}/{limit} chars]\n{content}"
    ))
}

/// Load the built-in memory snapshot used in the system prompt.
///
/// This mirrors Python's MemoryStore snapshot semantics at session start:
/// the returned blocks are read once and treated as a frozen prompt view.
pub fn load_builtin_memory_snapshot(
    hermes_home_override: Option<&str>,
) -> (Option<String>, Option<String>) {
    let base = resolve_hermes_home(hermes_home_override);
    let memory_dir = base.join("memories");
    let memory_path = memory_dir.join("MEMORY.md");
    let user_path = memory_dir.join("USER.md");

    let memory_entries = std::fs::read_to_string(&memory_path)
        .ok()
        .map(|s| dedup_entries(parse_memory_entries(&s)))
        .unwrap_or_default();
    let user_entries = std::fs::read_to_string(&user_path)
        .ok()
        .map(|s| dedup_entries(parse_memory_entries(&s)))
        .unwrap_or_default();

    (
        render_memory_block("memory", &memory_entries),
        render_memory_block("user", &user_entries),
    )
}

/// Loads workspace-scoped project memory from `<workspace_root>/.hermes/project-memory/MEMORY.md`
/// with strict symlink and path-containment checks. Returns `None` when no workspace is bound,
/// when the file does not exist or when any path component is a symbolic link.
pub fn load_project_memory_snapshot(workspace_root: Option<&Path>) -> Option<String> {
    let root = workspace_root?;
    let root_meta = std::fs::symlink_metadata(root).ok()?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return None;
    }
    let mut cur = std::fs::canonicalize(root).ok()?;
    for seg in [".hermes", "project-memory", "MEMORY.md"] {
        cur.push(seg);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(&cur).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut file, &mut raw).ok()?;
    let entries = dedup_entries(parse_memory_entries(&raw));
    render_memory_block("project_memory", &entries)
}

// ---------------------------------------------------------------------------
// SystemPromptBuilder
// ---------------------------------------------------------------------------

/// Builder for assembling the full system prompt from multiple layers.
///
/// Layers (in order):
/// 1. SOUL.md personality (or default identity)
/// 2. User/gateway system prompt (if provided)
/// 3. Memory context block (from MemoryManager)
/// 4. Tool descriptions / guidance
/// 5. Skill prompts (if preloaded)
/// 6. Context files from `.hermes/context/`
/// 7. Current date/time
/// 8. Working directory info
pub struct SystemPromptBuilder {
    parts: Vec<String>,
    /// Cached assembled prompt.
    cached: Option<String>,
}

impl SystemPromptBuilder {
    /// Create a new empty builder.
    pub fn new() -> Self {
        Self {
            parts: Vec::new(),
            cached: None,
        }
    }

    /// Add the SOUL.md personality or default identity.
    pub fn with_personality(mut self, soul_content: Option<&str>) -> Self {
        self.parts
            .push(soul_content.unwrap_or(DEFAULT_AGENT_IDENTITY).to_string());
        self.cached = None;
        self
    }

    /// Add a user/gateway system prompt.
    pub fn with_system_message(mut self, message: &str) -> Self {
        if !message.trim().is_empty() {
            self.parts.push(message.to_string());
            self.cached = None;
        }
        self
    }

    /// Add memory context block.
    pub fn with_memory_context(mut self, memory_block: &str) -> Self {
        if !memory_block.trim().is_empty() {
            self.parts.push(memory_block.to_string());
            self.cached = None;
        }
        self
    }

    /// Add tool guidance text.
    pub fn with_tool_guidance(mut self, guidance: &str) -> Self {
        if !guidance.trim().is_empty() {
            self.parts.push(guidance.to_string());
            self.cached = None;
        }
        self
    }

    /// Add preloaded skill prompts.
    pub fn with_skills_prompt(mut self, skills_prompt: &str) -> Self {
        if !skills_prompt.trim().is_empty() {
            self.parts.push(skills_prompt.to_string());
            self.cached = None;
        }
        self
    }

    /// Add context files content.
    pub fn with_context_files(mut self, context_content: &str) -> Self {
        if !context_content.trim().is_empty() {
            self.parts.push(context_content.to_string());
            self.cached = None;
        }
        self
    }

    /// Add current date/time and optional metadata.
    pub fn with_timestamp(mut self, model: Option<&str>, provider: Option<&str>) -> Self {
        let now = jiff::Zoned::now();
        let mut line = format!(
            "Conversation started: {}",
            now.strftime("%A, %B %d, %Y %I:%M %p")
        );
        if let Some(m) = model {
            line.push_str(&format!("\nModel: {m}"));
        }
        if let Some(p) = provider {
            line.push_str(&format!("\nProvider: {p}"));
        }
        self.parts.push(line);
        self.cached = None;
        self
    }

    /// Add an arbitrary text block.
    pub fn with_block(mut self, block: &str) -> Self {
        if !block.trim().is_empty() {
            self.parts.push(block.to_string());
            self.cached = None;
        }
        self
    }

    /// Build and cache the assembled system prompt.
    pub fn build(&mut self) -> &str {
        if self.cached.is_none() {
            self.cached = Some(self.parts.join("\n\n"));
        }
        self.cached.as_deref().unwrap_or("")
    }

    /// Invalidate the cached prompt (call after personality/config changes).
    pub fn invalidate(&mut self) {
        self.cached = None;
    }

    /// Get the cached prompt without rebuilding.
    pub fn cached(&self) -> Option<&str> {
        self.cached.as_deref()
    }
}

impl Default for SystemPromptBuilder {
    fn default() -> Self {
        Self::new()
    }
}

include!("context/tests.rs");

#[cfg(test)]
mod coverage_extra {
    use super::*;

    #[test]
    fn context_misc_paths_and_defaults() {
        let _ = SystemPromptBuilder::default();
        let _ = load_soul_md();
        assert!(resolve_personality("   ", None).is_none());
        assert!(switch_personality("coder").is_some());

        let before = vec![Message::tool_result("c1", "old")];
        let after = vec![Message::tool_result("c1", "new")];
        assert_eq!(replaced_with_calls(&before, &after).len(), 1);

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("SOUL.md"), [0xff_u8, 0xfe]).unwrap();
        assert_eq!(
            ensure_default_soul_md(tmp.path()).unwrap(),
            SoulSeedOutcome::Preserved
        );

        let ctx_file_home = tempfile::tempdir().unwrap();
        std::fs::write(ctx_file_home.path().join("context"), "not a dir").unwrap();
        assert!(load_context_files(ctx_file_home.path()).is_empty());

        let ctx_bad_home = tempfile::tempdir().unwrap();
        let ctx_dir = ctx_bad_home.path().join("context");
        std::fs::create_dir_all(&ctx_dir).unwrap();
        std::fs::write(ctx_dir.join("bad.md"), [0xff_u8, 0xfe]).unwrap();
        std::fs::write(ctx_dir.join("empty.md"), "   ").unwrap();
        assert!(load_context_files(ctx_bad_home.path()).is_empty());
    }
}
