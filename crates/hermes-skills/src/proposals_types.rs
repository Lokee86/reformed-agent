//! Types, errors, identifier validation and byte-faithful unified diffing for skill proposals.

use std::fmt;
use std::path::PathBuf;

pub(super) use hermes_core::audit_ledger::sha256_hex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::MAX_SKILL_NAME_LENGTH;

const APPROVAL_CONSUMPTION_DOMAIN: &[u8] = b"hermes-proposal-approval-v1\0";

/// Lifecycle state of a staged skill proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Applying,
    Applied,
    /// Interrupted after claiming single-use consumption marker but before recording `applied`.
    /// Live `SKILL.md` may or may not have been published; requires operator inspection.
    Indeterminate,
    Rejected,
}

/// Staged, reviewable proposal targeting a single skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillProposal {
    pub proposal_id: String,
    pub target_skill_id: String,
    #[serde(default)]
    pub original_content: Option<String>,
    pub original_sha256: Option<String>,
    pub proposed_sha256: String,
    pub proposed_content: String,
    pub unified_diff: String,
    pub status: ProposalStatus,
}

/// Single-use operator approval bound to exact target identity and revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalApproval {
    pub proposal_id: String,
    pub target_skill_id: String,
    pub original_sha256: Option<String>,
    pub proposed_sha256: String,
}

/// Outcome of a verified atomic skill promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionResult {
    pub proposal_id: String,
    pub target_skill_id: String,
    pub promoted_path: PathBuf,
    pub promoted_sha256: String,
}

/// Typed fail-closed errors for skill proposal staging and promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalError {
    InvalidIdentifier(String),
    UnsafeStagingRoot(String),
    UnsafeFile(String),
    BudgetExceeded(String),
    AlreadyExists(String),
    NotFound(String),
    NotPending(ProposalStatus),
    ApprovalMismatch(String),
    StaleRevision {
        expected: Option<String>,
        actual: Option<String>,
    },
    GuardRejected(String),
    LockBusy(PathBuf),
    Io(String),
}

impl fmt::Display for ProposalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidIdentifier(m) => write!(f, "invalid proposal identifier: {m}"),
            Self::UnsafeStagingRoot(m) => write!(f, "unsafe proposal staging root: {m}"),
            Self::UnsafeFile(m) => write!(f, "unsafe skill proposal file: {m}"),
            Self::BudgetExceeded(m) => write!(f, "proposal exceeds size budget: {m}"),
            Self::AlreadyExists(id) => write!(f, "proposal '{id}' already exists"),
            Self::NotFound(id) => write!(f, "proposal '{id}' not found"),
            Self::NotPending(s) => write!(f, "proposal is no longer pending (status: {s:?})"),
            Self::ApprovalMismatch(m) => write!(f, "approval binding mismatch: {m}"),
            Self::StaleRevision { expected, actual } => write!(
                f,
                "stale skill revision: expected {expected:?}, found {actual:?}"
            ),
            Self::GuardRejected(m) => write!(f, "skill guard rejected proposed content: {m}"),
            Self::LockBusy(p) => write!(f, "mutation lock busy at {}", p.display()),
            Self::Io(m) => write!(f, "proposal I/O error: {m}"),
        }
    }
}

impl std::error::Error for ProposalError {}

impl From<std::io::Error> for ProposalError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

pub(super) fn approval_consumption_key(
    proposal_id: &str,
    target_skill_id: &str,
    original_sha256: Option<&str>,
    proposed_sha256: &str,
) -> String {
    let mut h = Sha256::new();
    h.update(APPROVAL_CONSUMPTION_DOMAIN);
    for field in [
        proposal_id,
        target_skill_id,
        original_sha256.unwrap_or("none"),
        proposed_sha256,
    ] {
        h.update((field.len() as u64).to_le_bytes());
        h.update(field.as_bytes());
    }
    format!("{:x}", h.finalize())
}

pub(crate) fn validate_id(raw: &str) -> Result<String, ProposalError> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty()
        || norm == "."
        || norm.starts_with('.')
        || norm.starts_with('-')
        || norm.ends_with('.')
        || norm.contains("..")
        || norm.len() > MAX_SKILL_NAME_LENGTH
        || !norm.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
    {
        return Err(ProposalError::InvalidIdentifier(format!(
            "invalid id '{raw}'"
        )));
    }
    Ok(norm)
}

fn is_unsafe_diff_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn escape_diff_body(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '<' => out.push_str("\\<"),
            '\r' => out.push_str("\\r"),
            c if is_unsafe_diff_char(c) => out.push_str(&format!("\\u{{{:04x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn format_diff_lines(prefix: char, text: &str) -> (usize, Vec<String>) {
    if text.is_empty() {
        return (0, Vec::new());
    }
    let mut lines = Vec::new();
    let mut content_count = 0usize;
    for segment in text.split_inclusive('\n') {
        content_count += 1;
        if let Some(body) = segment.strip_suffix("\r\n") {
            let escaped = escape_diff_body(body);
            lines.push(format!("{prefix}{escaped}<CRLF>"));
        } else if let Some(body) = segment.strip_suffix('\n') {
            let escaped = escape_diff_body(body);
            lines.push(format!("{prefix}{escaped}<LF>"));
        } else {
            let escaped = escape_diff_body(segment);
            lines.push(format!("{prefix}{escaped}"));
            lines.push("\\ No newline at end of file".to_owned());
        }
    }
    (content_count, lines)
}

/// Builds a deterministic, byte-faithful unified diff preserving CRLF, bare CR, LF,
/// missing final newlines, accurate content line counts, and revision SHA-256 digests.
#[must_use]
pub fn build_unified_diff(skill_id: &str, original: Option<&str>, proposed: &str) -> String {
    let orig_sha = original
        .map(|s| sha256_hex(s.as_bytes()))
        .unwrap_or_else(|| "none".to_owned());
    let prop_sha = sha256_hex(proposed.as_bytes());
    let (orig_count, orig_lines) = original
        .map(|s| format_diff_lines('-', s))
        .unwrap_or((0, Vec::new()));
    let (prop_count, prop_lines) = format_diff_lines('+', proposed);

    let mut out = Vec::with_capacity(orig_lines.len() + prop_lines.len() + 3);
    out.push(format!("--- a/{skill_id}/SKILL.md (sha256: {orig_sha})"));
    out.push(format!("+++ b/{skill_id}/SKILL.md (sha256: {prop_sha})"));
    out.push(format!("@@ -1,{orig_count} +1,{prop_count} @@"));
    out.extend(orig_lines);
    out.extend(prop_lines);
    out.join("\n")
}
