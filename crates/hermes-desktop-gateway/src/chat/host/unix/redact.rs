use std::collections::hash_map::{Entry, HashMap};

use hermes_intelligence::redact::redact_sensitive_text;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

mod spans;

use spans::{clamp_to_span, closed_spans, private_key_blocks, scan_quoted_secrets};

/// Bytes read from each of a child's streams; the rest is drained and dropped.
const READ_CAP: usize = 1 << 20;

const KEY_MARKER: &[u8] = b"[REDACTED PRIVATE KEY]";

/// Distinct lines the per-line pass checks; each call costs tens of microseconds.
const PER_LINE_BUDGET: usize = 16_384;

const UNCHECKED_REST: &str = "[REDACTED: rest not checked]";

/// True when `line` ends where a card or phone number split at a line break may run on: in a
/// digit (of any script, as the patterns' `\d` takes) or a phone number's `)`.
fn may_run_on(line: &[u8]) -> bool {
    String::from_utf8_lossy(&line[line.len().saturating_sub(4)..])
        .chars()
        .next_back()
        .is_some_and(|c| c.is_numeric() || c == ')')
}

/// Where to cut `raw` at a truncation: before its partial last line and before the whole run of
/// lines above it that a card or phone number may run on from, since such a match cut part-way,
/// or just after its end, masks none of its digits.
fn cut_before_run_on(raw: &[u8]) -> usize {
    let line_start = |end: usize| {
        raw[..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1)
    };
    let mut cut = line_start(raw.len());
    while cut > 0 && may_run_on(&raw[..cut - 1]) {
        cut = line_start(cut - 1);
    }
    cut
}

/// `bytes` with each closed private key and quoted secret value replaced by a marker, and an
/// unclosed one replaced from its start, or the start of a closed span around it, to the end.
fn mask_spans(bytes: &[u8]) -> String {
    let (values, open_value) = scan_quoted_secrets(bytes);
    let blocks = private_key_blocks(bytes);
    let spans = closed_spans(&values, &blocks);
    let key = blocks
        .last()
        .and_then(|&(s, e)| e.is_none().then_some(s))
        .unwrap_or(bytes.len());
    let quoted = open_value.filter(|&oq| oq < key);
    let cut = clamp_to_span(&spans, quoted.unwrap_or(key));
    let mut out = Vec::with_capacity(bytes.len());
    let mut cursor = 0;
    let mut values = values.iter().peekable();
    for &(start, end, holds_key) in spans.iter().take_while(|span| span.0 < cut) {
        if holds_key {
            out.extend_from_slice(&bytes[cursor..start]);
            out.extend_from_slice(KEY_MARKER);
            cursor = end;
        }
        // Each value lies in the span holding its open quote; one in a key's span goes with it.
        while let Some(&(_, oq, cq)) = values.next_if(|v| v.1 < end) {
            if !holds_key {
                let q = bytes[oq] as char;
                out.extend_from_slice(&bytes[cursor..oq]);
                out.extend_from_slice(format!("{q}[REDACTED]{q}").as_bytes());
                cursor = cq + 1;
            }
        }
    }
    out.extend_from_slice(&bytes[cursor..cut]);
    match quoted {
        Some(oq) => out.extend_from_slice(format!("{}[REDACTED]", bytes[oq] as char).as_bytes()),
        None if key < bytes.len() => out.extend_from_slice(KEY_MARKER),
        None => {}
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Masks quoted secret values and private keys, which the text patterns can miss or split, then
/// redacts each line, since some rules apply only to a single line or to text without an `&`,
/// and then the whole text, so every pattern sees full context. Lines go first so that an empty
/// assignment cannot take the next line's credential as its value. Each single-line rule needs
/// an `=` or `:`, so other lines skip that pass.
pub(super) fn redact_text(bytes: &[u8]) -> String {
    redact_text_with_budget(bytes, PER_LINE_BUDGET)
}

/// [`redact_text`] with the per-line pass run once per distinct line, for at most `budget`
/// distinct lines. The first line past that and all after it are withheld, since a line's
/// credential can sit on the lines after its key, which a marker in its place would hide.
pub(super) fn redact_text_with_budget(bytes: &[u8], budget: usize) -> String {
    let masked = mask_spans(bytes);
    let mut checked: HashMap<&str, String> = HashMap::new();
    let mut lines = Vec::new();
    for line in masked.split('\n') {
        if !line.contains(['=', ':']) {
            lines.push(line.to_owned());
            continue;
        }
        let room = checked.len() < budget;
        match checked.entry(line) {
            Entry::Occupied(done) => lines.push(done.get().clone()),
            Entry::Vacant(new) if room => {
                lines.push(new.insert(redact_sensitive_text(line)).clone())
            }
            Entry::Vacant(_) => {
                // A card or phone number running on into the withheld line is withheld with it.
                while lines.last().is_some_and(|line| may_run_on(line.as_bytes())) {
                    lines.pop();
                }
                lines.push(UNCHECKED_REST.to_owned());
                break;
            }
        }
    }
    redact_sensitive_text(lines.join("\n"))
}

/// Up to its cap of a child's output, redacted once in [`Self::finish`] so that no pattern
/// depends on how the stream was chunked.
pub(super) struct RedactedCapture {
    raw: Vec<u8>,
    cap: usize,
}

impl RedactedCapture {
    pub(super) fn new() -> Self {
        Self::with_cap(READ_CAP)
    }

    pub(super) fn with_cap(cap: usize) -> Self {
        Self {
            raw: Vec::new(),
            cap,
        }
    }

    /// Keeps `bytes` up to the cap; true when some were dropped.
    pub(super) fn push(&mut self, bytes: &[u8]) -> bool {
        let room = (self.cap - self.raw.len()).min(bytes.len());
        self.raw.extend_from_slice(&bytes[..room]);
        room < bytes.len()
    }

    pub(super) fn finish(mut self, truncated: bool) -> String {
        if truncated {
            // A credential cut off part-way may match no pattern, even one split at whitespace
            // such as a card number, so the partial last line goes, with any it may run on from.
            self.raw.truncate(cut_before_run_on(&self.raw));
        }
        let mut out = redact_text(&self.raw);
        if truncated {
            out.push_str("\n[output truncated]");
        }
        out
    }
}

/// Up to [`READ_CAP`] bytes of `stream`, kept by [`RedactedCapture`] until EOF or
/// `stop`'s sender is dropped.
pub(super) async fn read_capped(
    stream: Option<impl AsyncRead + Unpin>,
    mut stop: watch::Receiver<()>,
    slot: impl Send + 'static,
) -> String {
    let Some(mut stream) = stream else {
        return String::new();
    };
    let mut capture = RedactedCapture::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => {
                truncated = true;
                break;
            }
            read = stream.read(&mut buf) => match read {
                Ok(0) => break,
                Err(_) => {
                    truncated = true;
                    break;
                }
                Ok(read) => {
                    if capture.push(&buf[..read]) {
                        truncated = true;
                    }
                }
            },
        }
    }
    // Redaction runs a pattern set per line, so it stays off the async workers. It holds `slot`,
    // so a reader aborted whilst it runs keeps the run's place until it ends. If it fails,
    // nothing of the capture is emitted.
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        #[cfg(test)]
        before_finish(&capture.raw);
        capture.finish(truncated)
    })
    .await
    .unwrap_or_else(|_| "\n[output truncated]".to_owned())
}

/// Test seam: a capture that starts with [`HOLD_FINISH`] waits in its blocking finish whilst a
/// test holds [`FINISH_HELD`]'s write lock, and one that starts with [`PANIC_IN_FINISH`] panics.
#[cfg(test)]
pub(super) const HOLD_FINISH: &str = "hold finish\n";
#[cfg(test)]
pub(super) const PANIC_IN_FINISH: &str = "panic in finish\n";
#[cfg(test)]
pub(super) static FINISH_HELD: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

#[cfg(test)]
fn before_finish(raw: &[u8]) {
    if raw.starts_with(HOLD_FINISH.as_bytes()) {
        drop(FINISH_HELD.blocking_read());
    }
    assert!(
        !raw.starts_with(PANIC_IN_FINISH.as_bytes()),
        "finish failed"
    );
}
