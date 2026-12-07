//! Reading what the engine prints, and keeping secrets out of what is logged.

use super::Token;

const REMOVED: &str = "[removed]";
/// A run of this many letters, digits, `_` and `-` looks like a key or token.
const KEY_SHAPED: usize = 32;

/// The port in the engine's address line, `HERMES_BACKEND_READY port=<n>`.
pub fn parse_ready(line: &str) -> Option<u16> {
    let digits = line.strip_prefix("HERMES_BACKEND_READY port=")?;
    let all_digits = digits.bytes().all(|byte| byte.is_ascii_digit());
    all_digits
        .then(|| digits.parse().ok())
        .flatten()
        .filter(|port| *port != 0)
}

/// A length of time for a banner: `10 seconds`, `1 second`, `0.3 seconds`.
pub fn span(time: std::time::Duration) -> String {
    let seconds = time.as_secs_f64();
    match (seconds.fract() == 0.0, seconds == 1.0) {
        (true, true) => "1 second".to_owned(),
        (true, false) => format!("{seconds} seconds"),
        _ => format!("{seconds:.1} seconds"),
    }
}

/// `line` with the token, and anything else shaped like one, taken out.
pub fn redact(line: &str, token: &Token) -> String {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    line.replace(token.expose(), REMOVED)
        .split_inclusive(|c: char| !word(c))
        .map(|piece| match piece.char_indices().last() {
            Some((at, last)) if !word(last) => (&piece[..at], &piece[at..]),
            _ => (piece, ""),
        })
        .map(|(run, end)| {
            let run = if run.len() >= KEY_SHAPED {
                REMOVED
            } else {
                run
            };
            format!("{run}{end}")
        })
        .collect()
}

/// Ok when the engine's `--version` output (its first line, last word) is `own`; otherwise a
/// plain message saying which side to update.
pub fn judge_version(output: &str, own: &str) -> Result<(), String> {
    let reported = output
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().last());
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
        (Some(_), Some(_)) => Err(format!(
            "The engine is version {reported}, newer than Reformed Agent Desktop {own}. Update Reformed Agent Desktop to match."
        )),
        _ => Err(format!(
            "The engine reports version '{reported}', which this app cannot compare with its own ({own}). Update both to the same release."
        )),
    }
}

/// `major.minor.patch`, all numbers.
fn triple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(|part| part.parse().ok());
    let found = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(found)
}
