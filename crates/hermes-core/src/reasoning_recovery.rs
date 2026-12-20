//! Bounded reasoning-effort rejection parsing and per-turn recovery budget.
//!
//! Handles provider 400 errors that reject a requested reasoning effort (e.g.
//! vLLM `"supported": ["none", "low", ...]` or llama-server `supported levels:
//! low, high, xhigh`) or reject an explicit reasoning disable. Intersects
//! advertised levels with wire-permitted efforts, retries at most once at the
//! nearest changed level, then omits reasoning at most once when optional,
//! guaranteeing at most 3 sends per turn across all routes and 0 retries on
//! malformed, unchanged, or unrelated errors.

use serde::{Deserialize, Serialize};

/// Canonical reasoning effort ladder ordered from lowest to highest.
pub const EFFORT_LADDER: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Hard upper bound on sends for one turn across initial + clamp + omit + fallbacks.
pub const MAX_REASONING_RECOVERY_SENDS: u8 = 3;

/// Classification of a provider error for bounded reasoning recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningRejectionKind {
    /// Provider rejected an enabled reasoning effort level.
    Effort,
    /// Provider rejected an explicit reasoning disable (`none`).
    Disable,
    /// Error is unrelated to reasoning effort or disable settings.
    Unrelated,
}

/// Next action decided by [`ReasoningRejectionBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningRecoveryAction {
    /// Retry the request using a clamped, wire-permitted effort level.
    RetryEffort(&'static str),
    /// Retry once with reasoning fields omitted (route default) when optional.
    OmitReasoning,
    /// Retry once with explicit reasoning-disable fields omitted.
    OmitDisable,
    /// Stop retrying and surface the error to the caller.
    GiveUp,
}

fn ladder_index(token: &str) -> Option<(usize, &'static str)> {
    EFFORT_LADDER
        .iter()
        .enumerate()
        .find(|(_, &level)| level.eq_ignore_ascii_case(token))
        .map(|(idx, &level)| (idx, level))
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_word_boundary_before(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || !is_token_char(bytes[pos - 1])
}

fn is_subject_boundary(bytes: &[u8], start: usize, end: usize) -> bool {
    let before_ok = start == 0
        || (!is_token_char(bytes[start - 1])
            && !(bytes[start - 1] == b'.' && start >= 2 && is_token_char(bytes[start - 2])));
    let after_ok = end == bytes.len()
        || (!is_token_char(bytes[end])
            && !(bytes[end] == b'.' && end + 1 < bytes.len() && is_token_char(bytes[end + 1])));
    before_ok && after_ok
}

fn ends_with_phrase(s: &str, phrase: &str) -> bool {
    let Some(prefix) = s.strip_suffix(phrase) else {
        return false;
    };
    prefix.as_bytes().last().is_none_or(|&b| !is_token_char(b))
}

fn starts_with_phrase(s: &str, phrase: &str) -> bool {
    let Some(rest) = s.strip_prefix(phrase) else {
        return false;
    };
    rest.as_bytes().first().is_none_or(|&b| !is_token_char(b))
}

fn push_unique_ladder(out: &mut Vec<&'static str>, candidate: &str) {
    if let Some((_, canonical)) = ladder_index(candidate) {
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
}

fn parse_comma_separated_efforts(segment: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    for part in segment.split(',') {
        push_unique_ladder(&mut out, part.trim());
    }
    out
}

fn scan_escaped_double_quoted(body: &str) -> Option<(&str, &str)> {
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut backslashes = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => backslashes += 1,
            b'"' => match backslashes % 4 {
                1 => return Some((&body[..i - 1], &body[i + 1..])),
                3 => backslashes = 0,
                _ => return None,
            },
            _ => backslashes = 0,
        }
        i += 1;
    }
    None
}

fn next_quoted_element(rest: &str) -> Option<(&str, &str)> {
    let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
    if let Some(body) = trimmed.strip_prefix(r#"\""#) {
        return scan_escaped_double_quoted(body);
    }
    let quote = *trimmed.as_bytes().first()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some((&trimmed[1..i], &trimmed[i + 1..]));
        }
        i += 1;
    }
    None
}

fn parse_quoted_array_efforts(after_bracket: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut rest = after_bracket.trim_start_matches([' ', '\t', '\r', '\n']);
    if rest.starts_with(']') {
        return out;
    }
    loop {
        let Some((elem, after)) = next_quoted_element(rest) else {
            return Vec::new();
        };
        push_unique_ladder(&mut out, elem.trim());
        let trailing = after.trim_start_matches([' ', '\t', '\r', '\n']);
        if trailing.starts_with(']') {
            return out;
        }
        let Some(next) = trailing.strip_prefix(',') else {
            return Vec::new();
        };
        rest = next;
    }
}

/// Extract the value list following `supported level(s):` (never `unsupported`).
fn find_supported_levels_list(lower: &str) -> Option<&str> {
    let bytes = lower.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("supported level") {
        let pos = search_from + rel;
        search_from = pos + "supported level".len();
        if !is_word_boundary_before(bytes, pos) {
            continue;
        }
        let mut rest = &lower[search_from..];
        if let Some(after_s) = rest.strip_prefix('s') {
            rest = after_s;
        }
        let rest = rest.trim_start_matches([' ', '\t']);
        let Some(after_colon) = rest.strip_prefix(':') else {
            continue;
        };
        let end = after_colon
            .bytes()
            .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b' ' | b',' | b'-' | b'_')))
            .unwrap_or(after_colon.len());
        return Some(&after_colon[..end]);
    }
    None
}

/// Extract the bracketed array following a quoted JSON key `"supported": [...]`
/// or `'supported': [...]` (including backslash-escaped quotes when nested in a
/// JSON error message string). Rejects unquoted prose like `not supported: [...]`
/// and fails fast in linear time when no closing `]` remains.
fn find_quoted_supported_array(lower: &str) -> Option<&str> {
    let bytes = lower.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("supported") {
        let pos = search_from + rel;
        search_from = pos + "supported".len();
        if pos == 0 {
            continue;
        }
        let open_quote = bytes[pos - 1];
        if open_quote != b'"' && open_quote != b'\'' {
            continue;
        }
        let after_word = &lower[search_from..];
        let after_esc = after_word.strip_prefix('\\').unwrap_or(after_word);
        let Some(after_close) = after_esc.strip_prefix(open_quote as char) else {
            continue;
        };
        let after_ws = after_close.trim_start_matches([' ', '\t', '\r', '\n']);
        let Some(after_colon) = after_ws.strip_prefix(':') else {
            continue;
        };
        let after_colon_ws = after_colon.trim_start_matches([' ', '\t', '\r', '\n']);
        let Some(after_bracket) = after_colon_ws.strip_prefix('[') else {
            continue;
        };
        if !after_bracket.contains(']') {
            return None;
        }
        return Some(after_bracket);
    }
    None
}

/// Parse ladder effort levels explicitly advertised as accepted in a provider
/// rejection error body, matching complete comma-delimited entries or complete
/// quoted array elements only, preserving message order and deduplicating.
#[must_use]
pub fn parse_rejection_supported_efforts(error_msg: &str) -> Vec<&'static str> {
    let lower = error_msg.to_ascii_lowercase();
    if let Some(seg) = find_supported_levels_list(&lower) {
        return parse_comma_separated_efforts(seg);
    }
    if let Some(seg) = find_quoted_supported_array(&lower) {
        return parse_quoted_array_efforts(seg);
    }
    Vec::new()
}

const REASONING_SUBJECTS: &[&str] = &[
    "reasoning_effort",
    "reasoning.effort",
    "reasoning effort",
    "reasoning",
    "thinking",
];

const PREFIX_REJECTIONS: &[&str] = &[
    "invalid ",
    "unsupported ",
    "unknown ",
    "invalid value for ",
    "unsupported value for ",
    "cannot disable ",
];

const VERB_SUFFIX_REJECTIONS: &[&str] = &[
    "is not supported",
    "is unsupported",
    "is invalid",
    "cannot be disabled",
    "is mandatory",
    "is required",
];

const SAME_LINE_SUFFIX_REJECTIONS: &[&str] = &[
    "not supported",
    "unsupported",
    "does not support",
    "not allowed",
];

fn starts_with_field_assignment(s: &str) -> bool {
    let after_ws = s.trim_start_matches([' ', '\t']);
    let key_start = after_ws.trim_start_matches(['"', '\'', '`', '\\']);
    let key_len = key_start
        .bytes()
        .take_while(|&b| is_token_char(b) || b == b'.')
        .count();
    if key_len == 0 {
        return false;
    }
    let after_key = key_start[key_len..].trim_start_matches(['"', '\'', '`', '\\']);
    after_key.trim_start_matches([' ', '\t']).starts_with('=')
}

fn matches_same_line_suffix(candidate: &str, phrase: &str) -> bool {
    let Some(rest) = candidate.strip_prefix(phrase) else {
        return false;
    };
    rest.as_bytes().first().is_none_or(|&b| !is_token_char(b))
        && !starts_with_field_assignment(rest)
}

fn is_cross_line_does_not_support_effort(candidate: &str, requested_lower: &str) -> bool {
    let Some(rest) = candidate.strip_prefix("does not support") else {
        return false;
    };
    let after_ws = rest.trim_start_matches([' ', '\t', ':', '"', '\'', '`', '\\']);
    // Keep dotted field names intact, but allow sentence-ending punctuation.
    let tok_len = after_ws
        .bytes()
        .take_while(|&b| is_token_char(b) || b == b'.')
        .count();
    let tok = after_ws[..tok_len].trim_end_matches('.');
    rest.as_bytes().first().is_none_or(|&b| !is_token_char(b))
        && (tok == requested_lower
            || ladder_index(tok).is_some()
            || matches!(
                tok,
                "disable" | "disabled" | "off" | "reasoning" | "reasoning.effort" | "thinking"
            ))
}

fn matches_suffix(sep: &str, candidate: &str, requested_lower: &str) -> bool {
    let crossed_newline = sep.bytes().any(|b| b == b'\n' || b == b'\r');
    VERB_SUFFIX_REJECTIONS
        .iter()
        .any(|s| starts_with_phrase(candidate, s))
        || (!crossed_newline
            && SAME_LINE_SUFFIX_REJECTIONS
                .iter()
                .any(|s| matches_same_line_suffix(candidate, s)))
        || (crossed_newline && is_cross_line_does_not_support_effort(candidate, requested_lower))
}

fn split_optional_value(s: &str) -> Option<(&str, &str)> {
    let after_ws = s.trim_start_matches([' ', '\t']);
    let (explicit_delim, rest) = if let Some(after_d) = after_ws.strip_prefix([':', '=']) {
        (true, after_d.trim_start_matches([' ', '\t']))
    } else {
        (false, after_ws)
    };
    let quoted = rest.starts_with(['"', '\'', '`', '\\']);
    let val_start = rest.trim_start_matches(['"', '\'', '`', '\\']);
    let val_len = val_start.bytes().take_while(|&b| is_token_char(b)).count();
    if val_len == 0 {
        return None;
    }
    let token = &val_start[..val_len];
    if !explicit_delim && !quoted && ladder_index(token).is_none() {
        return None;
    }
    let after_val = val_start[val_len..].trim_start_matches(['"', '\'', '`', '\\']);
    let trimmed = after_val.trim_start();
    let sep = &after_val[..after_val.len() - trimmed.len()];
    Some((sep, trimmed))
}

fn has_reasoning_rejection_evidence(lower: &str, requested_lower: &str) -> bool {
    let bytes = lower.as_bytes();
    REASONING_SUBJECTS.iter().any(|subject| {
        let mut from = 0;
        while let Some(rel) = lower[from..].find(subject) {
            let pos = from + rel;
            from = pos + subject.len();
            if !is_subject_boundary(bytes, pos, from) {
                continue;
            }
            let before = lower[..pos].trim_end_matches(['"', '\'', '`', '\\']);
            if PREFIX_REJECTIONS
                .iter()
                .any(|p| ends_with_phrase(before, p))
            {
                return true;
            }
            let after = lower[from..].trim_start_matches(['"', '\'', '`', '\\']);
            let trimmed_after = after.trim_start_matches(|c: char| c.is_whitespace() || c == ':');
            let direct_sep = &after[..after.len() - trimmed_after.len()];
            if matches_suffix(direct_sep, trimmed_after, requested_lower)
                || split_optional_value(after)
                    .is_some_and(|(sep, cand)| matches_suffix(sep, cand, requested_lower))
            {
                return true;
            }
        }
        false
    })
}

/// Classify a provider error message given `requested_effort`.
///
/// Requires explicit reasoning-specific rejection evidence so incidental
/// mentions of `reasoning_effort` or unrelated `supported` parameter lists
/// never trigger recovery.
#[must_use]
pub fn classify_reasoning_rejection(
    requested_effort: Option<&str>,
    error_msg: &str,
) -> ReasoningRejectionKind {
    let Some(effort) = requested_effort.map(str::trim).filter(|s| !s.is_empty()) else {
        return ReasoningRejectionKind::Unrelated;
    };
    let lower = error_msg.to_ascii_lowercase();
    let requested_lower = effort.to_ascii_lowercase();
    if !has_reasoning_rejection_evidence(&lower, &requested_lower) {
        return ReasoningRejectionKind::Unrelated;
    }
    if effort.eq_ignore_ascii_case("none") {
        ReasoningRejectionKind::Disable
    } else {
        ReasoningRejectionKind::Effort
    }
}

/// Clamp `requested` to the nearest ladder level present in the intersection of
/// `supported` (from the server error) and `wire_permitted` (accepted by the
/// wire protocol/route). Ties break toward the lower effort for safety.
///
/// Returns `None` when `requested` is unknown, the intersection is empty, or
/// the clamped level equals `requested` (unchanged -> do not retry).
#[must_use]
pub fn clamp_effort_to_supported(
    requested: &str,
    supported: &[&str],
    wire_permitted: &[&str],
) -> Option<&'static str> {
    let (req_idx, req_canonical) = ladder_index(requested.trim())?;
    let mut best: Option<(usize, usize, &'static str)> = None;
    for &cand in supported {
        let Some((cand_idx, cand_canonical)) = ladder_index(cand) else {
            continue;
        };
        if !wire_permitted
            .iter()
            .any(|p| p.eq_ignore_ascii_case(cand_canonical))
        {
            continue;
        }
        let dist = req_idx.abs_diff(cand_idx);
        let replace = match best {
            None => true,
            Some((best_dist, best_idx, _)) => {
                dist < best_dist || (dist == best_dist && cand_idx < best_idx)
            }
        };
        if replace {
            best = Some((dist, cand_idx, cand_canonical));
        }
    }
    let (_, _, chosen) = best?;
    if chosen == req_canonical {
        return None;
    }
    Some(chosen)
}

/// Per-turn, non-resettable budget for reasoning-rejection recovery shared across
/// all routes and retries in a turn (`MAX_REASONING_RECOVERY_SENDS == 3`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningRejectionBudget {
    sends: u8,
    clamped_used: bool,
    omitted_used: bool,
    disable_omitted_used: bool,
}

impl Default for ReasoningRejectionBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl ReasoningRejectionBudget {
    /// Start a new turn budget with 0 sends used; every route send must pass
    /// [`Self::try_begin_send`] before invoking transport.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sends: 0,
            clamped_used: false,
            omitted_used: false,
            disable_omitted_used: false,
        }
    }

    /// Total sends authorised so far in this turn (always `<= 3`).
    #[must_use]
    pub fn sends(&self) -> u8 {
        self.sends
    }

    /// Charge one outgoing send against the shared turn budget.
    /// Returns `false` once [`MAX_REASONING_RECOVERY_SENDS`] has been reached.
    pub fn try_begin_send(&mut self) -> bool {
        if self.sends >= MAX_REASONING_RECOVERY_SENDS {
            return false;
        }
        self.sends += 1;
        true
    }

    /// Decide recovery after a provider rejects an enabled reasoning effort.
    pub fn on_effort_rejected(
        &mut self,
        requested: &str,
        error_msg: &str,
        wire_permitted: &[&str],
        reasoning_optional: bool,
    ) -> ReasoningRecoveryAction {
        if self.sends >= MAX_REASONING_RECOVERY_SENDS {
            return ReasoningRecoveryAction::GiveUp;
        }
        if !self.clamped_used {
            let advertised = parse_rejection_supported_efforts(error_msg);
            if let Some(clamped) = clamp_effort_to_supported(requested, &advertised, wire_permitted)
            {
                self.clamped_used = true;
                return ReasoningRecoveryAction::RetryEffort(clamped);
            }
            return ReasoningRecoveryAction::GiveUp;
        }
        if reasoning_optional && !self.omitted_used {
            self.omitted_used = true;
            return ReasoningRecoveryAction::OmitReasoning;
        }
        ReasoningRecoveryAction::GiveUp
    }

    /// Decide recovery after a reasoning-mandatory route rejects an explicit
    /// disable (`reasoning: {enabled: false}` or `reasoning_effort: none`).
    pub fn on_disable_rejected(&mut self) -> ReasoningRecoveryAction {
        if self.disable_omitted_used || self.sends >= MAX_REASONING_RECOVERY_SENDS {
            return ReasoningRecoveryAction::GiveUp;
        }
        self.disable_omitted_used = true;
        ReasoningRecoveryAction::OmitDisable
    }
}

#[cfg(test)]
#[path = "reasoning_recovery_tests.rs"]
mod tests;
