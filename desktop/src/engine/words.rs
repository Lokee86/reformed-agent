//! Parsing child engine output and redacting token-shaped material from captured logs.

use std::time::Duration;

use super::token::Token;

const REMOVED: &str = "[removed]";
/// A contiguous run of this many word characters looks like a secret or session token.
const KEY_SHAPED: usize = 32;

/// Returns whether a child gateway log line reports falling back to a non-durable memory queue.
#[must_use]
pub fn is_volatile_admissions_warning(line: &str) -> bool {
    line.contains("prompts are kept in memory only")
}

/// Parses the port from `HERMES_BACKEND_READY port=<n>`, rejecting port 0 and non-digit tokens.
#[must_use]
pub fn parse_ready(line: &str) -> Option<u16> {
    let digits = line.strip_prefix("HERMES_BACKEND_READY port=")?;
    let all_digits = digits.bytes().all(|byte| byte.is_ascii_digit());
    all_digits
        .then(|| digits.parse().ok())
        .flatten()
        .filter(|port| *port != 0)
}

/// Formats a duration for user-facing banner messages (`1 second`, `10 seconds`, `0.3 seconds`).
#[must_use]
pub fn span(time: Duration) -> String {
    let seconds = time.as_secs_f64();
    match (seconds.fract() == 0.0, seconds == 1.0) {
        (true, true) => "1 second".to_owned(),
        (true, false) => format!("{seconds} seconds"),
        _ => format!("{seconds:.1} seconds"),
    }
}

/// Strips the active session token and any run of 32 or more word characters from `line`.
#[must_use]
pub fn redact(line: &str, token: &Token) -> String {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let without_token = line.replace(token.expose(), REMOVED);
    let mut output = String::with_capacity(without_token.len());
    for piece in without_token.split_inclusive(|c: char| !is_word(c)) {
        let (run, end) = match piece.char_indices().last() {
            Some((at, last)) if !is_word(last) => (&piece[..at], &piece[at..]),
            _ => (piece, ""),
        };
        if run.len() >= KEY_SHAPED {
            output.push_str(REMOVED);
        } else {
            output.push_str(run);
        }
        output.push_str(end);
    }
    output
}

/// Verifies that the engine's `--version` first line ends with `own`.
pub fn judge_version(output: &str, own: &str) -> Result<(), String> {
    let reported = output
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().last());
    let Some(reported) = reported else {
        return Err("The engine did not report its version.".to_owned());
    };
    if reported == own {
        return Ok(());
    }
    match (triple(reported), triple(own)) {
        (Some(engine), Some(app)) if engine < app => Err(format!(
            "The engine is version {reported}, older than Reformed Agent Desktop {own}. Update the engine to {own}."
        )),
        (Some(engine), Some(app)) if engine > app => Err(format!(
            "The engine is version {reported}, newer than Reformed Agent Desktop {own}. Update Reformed Agent Desktop to match."
        )),
        _ => Err(format!(
            "The engine reports version '{reported}', which this app cannot compare with its own ({own}). Update both to the same release."
        )),
    }
}

fn triple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(|part| part.parse().ok());
    let found = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(found)
}
