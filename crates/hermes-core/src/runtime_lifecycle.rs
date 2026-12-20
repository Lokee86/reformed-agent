//! Trusted terminal OSC 7501/7577 formatting, untrusted OSC stripping,
//! cron presentation/thread continuity policies and update `--force` invariants (`V1-3C`).

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::authority::{ExecutionAuthority, ExecutionOrigin};

#[cfg(test)]
#[path = "runtime_lifecycle_tests.rs"]
mod tests;

/// Maximum UTF-8 byte length for a trusted OSC 7501/7577 payload.
pub const MAX_OSC_PAYLOAD_BYTES: usize = 256;
/// Maximum UTF-8 byte length for a single validated OSC metadata label.
pub const MAX_OSC_LABEL_BYTES: usize = 120;

const SECRET_MARKERS_LOWER: [&str; 10] = [
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "bearer ",
    "api_key=",
    "token=",
    "eyj",
    "-----begin",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum TrustedOscKind {
    Status { label: String },
    Progress { percent: u8, label: String },
    SessionTitle { title: String },
}

/// Runtime-validated terminal event permitted to emit OSC 7501/7577.
///
/// Fields are private and `Deserialize` is intentionally omitted so untrusted
/// input cannot directly construct or bypass structured metadata validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedOscEvent {
    kind: TrustedOscKind,
}

impl TrustedOscEvent {
    /// Constructs a validated runtime status event.
    pub fn status(label: &str) -> Result<Self, OscError> {
        let clean = validate_osc_text(label)?;
        Ok(Self {
            kind: TrustedOscKind::Status {
                label: clean.to_owned(),
            },
        })
    }

    /// Constructs a validated runtime progress event (`0..=100`).
    pub fn progress(percent: u8, label: &str) -> Result<Self, OscError> {
        if percent > 100 {
            return Err(OscError::InvalidPercent(percent));
        }
        let clean = validate_osc_text(label)?;
        Ok(Self {
            kind: TrustedOscKind::Progress {
                percent,
                label: clean.to_owned(),
            },
        })
    }

    /// Constructs a validated runtime session title event.
    pub fn session_title(title: &str) -> Result<Self, OscError> {
        let clean = validate_osc_text(title)?;
        Ok(Self {
            kind: TrustedOscKind::SessionTitle {
                title: clean.to_owned(),
            },
        })
    }
}

/// Typed validation errors for trusted OSC emission.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OscError {
    #[error("OSC payload must not be empty")]
    EmptyPayload,
    #[error("OSC payload exceeds {MAX_OSC_LABEL_BYTES}..={MAX_OSC_PAYLOAD_BYTES} bytes ({bytes})")]
    PayloadTooLarge { bytes: usize },
    #[error("OSC payload contains forbidden control character")]
    ControlCharacter,
    #[error("OSC payload contains disallowed metadata character")]
    InvalidMetadataFormat,
    #[error("OSC payload contains potential credential or secret material")]
    SecretMaterial,
    #[error("OSC payload contains local filesystem path material")]
    LocalPathMaterial,
    #[error("OSC progress percent must be 0..=100 (got {0})")]
    InvalidPercent(u8),
}

fn contains_control_char(s: &str) -> bool {
    s.chars().any(|c| {
        let code = c as u32;
        code <= 0x1F || code == 0x7F || (0x80..=0x9F).contains(&code)
    })
}

fn contains_secret_material(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if SECRET_MARKERS_LOWER.iter().any(|m| lower.contains(m)) {
        return true;
    }
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("://") {
        let after = &rest[pos + 3..];
        let authority = after.split(['/', '?', '#']).next().unwrap_or(after);
        if authority.contains('@') || after.contains('?') {
            return true;
        }
        rest = after;
    }
    s.split_whitespace().any(|tok| {
        tok.len() >= 32
            && tok.bytes().any(|b| b.is_ascii_digit())
            && tok.bytes().any(|b| b.is_ascii_alphabetic())
    })
}

fn contains_local_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    let has_drive = bytes.windows(2).enumerate().any(|(i, w)| {
        w[0].is_ascii_alphabetic()
            && w[1] == b':'
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
    });
    has_drive || s.contains("..") || s.contains('\\') || s.contains('/')
}

fn is_allowed_metadata_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.' | ':' | ',' | '(' | ')' | '%')
}

fn validate_osc_text(text: &str) -> Result<&str, OscError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(OscError::EmptyPayload);
    }
    if trimmed.len() > MAX_OSC_LABEL_BYTES {
        return Err(OscError::PayloadTooLarge {
            bytes: trimmed.len(),
        });
    }
    if contains_control_char(trimmed) {
        return Err(OscError::ControlCharacter);
    }
    if contains_secret_material(trimmed) {
        return Err(OscError::SecretMaterial);
    }
    if contains_local_path(trimmed) {
        return Err(OscError::LocalPathMaterial);
    }
    if !trimmed.chars().all(is_allowed_metadata_char) {
        return Err(OscError::InvalidMetadataFormat);
    }
    Ok(trimmed)
}

fn encode_event_payload(event: &TrustedOscEvent) -> String {
    match &event.kind {
        TrustedOscKind::Status { label } => format!("status;{label}"),
        TrustedOscKind::Progress { percent, label } => format!("progress;{percent};{label}"),
        TrustedOscKind::SessionTitle { title } => format!("title;{title}"),
    }
}

/// Formats a trusted runtime-only OSC 7501 sequence terminated by ST (`ESC \`).
#[must_use]
pub fn format_trusted_osc_7501(event: &TrustedOscEvent) -> String {
    let payload = encode_event_payload(event);
    format!("\x1b]7501;{payload}\x1b\\")
}

/// Formats a trusted runtime-only OSC 7577 sequence terminated by ST (`ESC \`).
#[must_use]
pub fn format_trusted_osc_7577(event: &TrustedOscEvent) -> String {
    let payload = encode_event_payload(event);
    format!("\x1b]7577;{payload}\x1b\\")
}

fn osc_introducer_len(rest: &str) -> Option<usize> {
    for prefix in ["\x1b]7501;", "\x1b]7577;", "\u{009d}7501;", "\u{009d}7577;"] {
        if rest.starts_with(prefix) {
            return Some(prefix.len());
        }
    }
    None
}

fn strip_osc_once(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let rest = &raw[i..];
        if let Some(intro_len) = osc_introducer_len(rest) {
            i += intro_len;
            while i < raw.len() {
                let tail = &raw[i..];
                if tail.starts_with('\x07') {
                    i += 1;
                    break;
                }
                if tail.starts_with("\x1b\\") {
                    i += 2;
                    break;
                }
                if tail.starts_with('\u{009c}') {
                    i += '\u{009c}'.len_utf8();
                    break;
                }
                let ch = tail.chars().next().expect("non-empty");
                i += ch.len_utf8();
            }
            continue;
        }
        let ch = rest.chars().next().expect("non-empty");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

const MAX_OSC_STRIP_PASSES: usize = 8;

fn strip_osc_fallback(raw: &str) -> String {
    let no_ctrl: String = raw
        .chars()
        .filter(|&c| c != '\x07' && c != '\x1b' && !('\u{0080}'..='\u{009f}').contains(&c))
        .collect();
    let cut = [no_ctrl.find("7501;"), no_ctrl.find("7577;")]
        .into_iter()
        .flatten()
        .min();
    match cut {
        Some(pos) => no_ctrl[..pos].to_owned(),
        None => no_ctrl,
    }
}

/// Strips untrusted OSC 7501/7577 sequences (7-bit `ESC ]` and C1 `U+009D` introducers;
/// BEL, 7-bit ST `ESC \`, C1 ST `U+009C`, or unterminated trailing sequences) in a
/// bounded linear-time loop. Adversarial deeply nested payloads that still reconstruct
/// sequences after `MAX_OSC_STRIP_PASSES` fail closed by removing residual `7501;`/`7577;`
/// payloads and all BEL, ESC and C1 control characters.
#[must_use]
pub fn strip_untrusted_osc_sequences(raw: &str) -> String {
    let mut cur = strip_osc_once(raw);
    for _ in 0..MAX_OSC_STRIP_PASSES {
        let next = strip_osc_once(&cur);
        if next == cur {
            return cur;
        }
        cur = next;
    }
    strip_osc_fallback(&cur)
}

/// Cron presentation and session-continuity options (`--no-wrap-response`, `cron_fresh_thread_per_run`).
/// Neither flag may ever alter execution authority, profile, principal or unattended restrictions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronRunPolicy {
    pub no_wrap_response: bool,
    pub fresh_thread_per_run: bool,
}

/// Resolved execution plan for a single cron invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronRunPlan {
    pub session_id: String,
    pub wrap_response: bool,
    pub authority: ExecutionAuthority,
}

impl CronRunPolicy {
    /// Plans a cron execution whilst preserving exact originating cron authority.
    /// Fresh runs use a dedicated `cron-fresh:` namespace with a unique UUIDv4 nonce
    /// so runs cannot collide across restarts or with ordinary session identifiers.
    pub fn plan_run(
        &self,
        base_session_id: &str,
        run_seq: u64,
        authority: &ExecutionAuthority,
    ) -> Result<CronRunPlan, String> {
        if base_session_id.trim().is_empty() {
            return Err("cron base_session_id must not be empty".into());
        }
        if authority.origin() != ExecutionOrigin::Cron || !authority.is_unattended() {
            return Err(
                "cron runs require ExecutionOrigin::Cron with ExecutionAttendance::Unattended"
                    .into(),
            );
        }
        let session_id = if self.fresh_thread_per_run {
            format!(
                "cron-fresh:{}:{}:{run_seq}",
                base_session_id.trim(),
                Uuid::new_v4()
            )
        } else {
            base_session_id.trim().to_owned()
        };
        Ok(CronRunPlan {
            session_id,
            wrap_response: !self.no_wrap_response,
            authority: authority.clone(),
        })
    }
}

/// Update shutdown/drain policy for `hermes update [--force]`.
///
/// Only active-session draining depends on `--force`. Mandatory integrity,
/// ownership/symlink, state-database and rollback safeguards are unconditional
/// type-level invariants and cannot be disabled or deserialized into an invalid state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct UpdateDrainPolicy {
    force_shutdown: bool,
}

impl UpdateDrainPolicy {
    /// Builds the canonical update policy for normal or `--force` mode.
    #[must_use]
    pub const fn from_force_flag(force: bool) -> Self {
        Self {
            force_shutdown: force,
        }
    }

    #[must_use]
    pub const fn force_shutdown(&self) -> bool {
        self.force_shutdown
    }

    #[must_use]
    pub const fn drain_active_sessions(&self) -> bool {
        !self.force_shutdown
    }

    #[must_use]
    pub const fn grace_period_secs(&self) -> u64 {
        if self.force_shutdown {
            0
        } else {
            30
        }
    }

    #[must_use]
    pub const fn require_signature_verification(&self) -> bool {
        true
    }

    #[must_use]
    pub const fn require_ownership_and_symlink_guards(&self) -> bool {
        true
    }

    #[must_use]
    pub const fn preserve_state_database(&self) -> bool {
        true
    }

    #[must_use]
    pub const fn require_rollback_snapshot(&self) -> bool {
        true
    }
}
