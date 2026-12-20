//! Splits a server-sent-events byte stream into event blocks.

use hermes_core::AgentError;

/// Default maximum size in bytes for a single buffered SSE event block.
pub(crate) const DEFAULT_MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of bytes read from a non-2xx HTTP error response body.
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

const TRUNCATED_SUFFIX: &str = "...[truncated]";

/// Extracts the field value from an SSE `data:` line per WHATWG SSE,
/// removing at most one optional leading ASCII space after the colon.
#[must_use]
pub(crate) fn extract_sse_data(line: &str) -> Option<&str> {
    let value = line.strip_prefix("data:")?;
    Some(value.strip_prefix(' ').unwrap_or(value))
}

fn event_too_large_error(max_event_bytes: usize) -> AgentError {
    AgentError::LlmApi(format!(
        "SSE event exceeded maximum size of {max_event_bytes} bytes"
    ))
}

async fn read_bounded_error_body(mut response: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let mut truncated = false;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = max_bytes.saturating_sub(buf.len());
                if chunk.len() > remaining {
                    buf.extend_from_slice(&chunk[..remaining]);
                    truncated = true;
                    break;
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) if buf.is_empty() => return "<no body>".to_string(),
            Err(_) => {
                truncated = true;
                break;
            }
        }
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        text.push_str(TRUNCATED_SUFFIX);
    }
    text
}

/// The event blocks of a streaming response, read chunk by chunk.
pub(crate) struct SseEvents {
    response: reqwest::Response,
    buffer: SseBuffer,
}

impl SseEvents {
    /// Starts reading the response's events, or returns its error status
    /// with a bounded snippet of the body text.
    pub(crate) async fn open(response: reqwest::Response) -> Result<Self, AgentError> {
        Self::open_with_limits(response, DEFAULT_MAX_EVENT_BYTES, MAX_ERROR_BODY_BYTES).await
    }

    /// Starts reading events with explicit per-event and error-body byte caps.
    pub(crate) async fn open_with_limits(
        response: reqwest::Response,
        max_event_bytes: usize,
        max_error_body_bytes: usize,
    ) -> Result<Self, AgentError> {
        let status = response.status();
        if !status.is_success() {
            let body_text = read_bounded_error_body(response, max_error_body_bytes).await;
            return Err(AgentError::LlmApi(format!(
                "API error {status}: {body_text}"
            )));
        }
        Ok(Self {
            response,
            buffer: SseBuffer::new(max_event_bytes),
        })
    }

    /// The next complete event block; `None` once the body has ended.
    pub(crate) async fn next(&mut self) -> Option<Result<String, AgentError>> {
        loop {
            if let Some(event) = self.buffer.next_event() {
                return Some(Ok(event));
            }
            match self.response.chunk().await {
                Ok(Some(chunk)) => {
                    if let Err(err) = self.buffer.push(&chunk) {
                        return Some(Err(err));
                    }
                }
                Ok(None) => return None,
                Err(err) => {
                    return Some(Err(AgentError::LlmApi(format!("Stream read error: {err}"))));
                }
            }
        }
    }

    /// What followed the last complete event, for a stream that ended
    /// without a blank line.
    pub(crate) fn rest(&self) -> String {
        self.buffer.rest()
    }
}

/// Collects SSE bytes, normalizes WHATWG SSE line endings (`\r\n`, `\r`, `\n`)
/// to `\n` across chunk boundaries, enforces a per-event byte cap, and hands
/// out each complete event block. Bytes are decoded only once a whole block
/// has arrived, so multi-byte UTF-8 characters split across network chunks
/// stay intact.
#[derive(Debug)]
struct SseBuffer {
    bytes: Vec<u8>,
    /// Start of the bytes not yet handed out.
    start: usize,
    /// How many of those bytes are known to hold no event end.
    searched: usize,
    /// Maximum permitted size in bytes of any single buffered event block.
    max_event_bytes: usize,
    /// Normalized byte length of the current incomplete event block.
    current_event_len: usize,
    /// Whether the most recently buffered byte is `\n` (possible start of `\n\n`).
    prev_was_lf: bool,
    /// Whether the previous chunk ended with `\r` so a leading `\n` completes CRLF.
    skip_next_lf: bool,
}

impl Default for SseBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_EVENT_BYTES)
    }
}

impl SseBuffer {
    fn new(max_event_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            start: 0,
            searched: 0,
            max_event_bytes,
            current_event_len: 0,
            prev_was_lf: false,
            skip_next_lf: false,
        }
    }

    fn strip_pending_lf<'a>(&mut self, chunk: &'a [u8]) -> &'a [u8] {
        if self.skip_next_lf && !chunk.is_empty() {
            self.skip_next_lf = false;
            if let Some(after_lf) = chunk.strip_prefix(b"\n") {
                return after_lf;
            }
        }
        chunk
    }

    fn consume_cr_tail<'a>(&mut self, rest: &'a [u8]) -> &'a [u8] {
        if let Some(after_lf) = rest.strip_prefix(b"\n") {
            after_lf
        } else {
            if rest.is_empty() {
                self.skip_next_lf = true;
            }
            rest
        }
    }

    fn push_non_lf(&mut self, segment: &[u8]) -> Result<(), AgentError> {
        if segment.is_empty() {
            return Ok(());
        }
        let extra = usize::from(self.prev_was_lf);
        let new_len = self
            .current_event_len
            .saturating_add(extra)
            .saturating_add(segment.len());
        if new_len > self.max_event_bytes {
            return Err(event_too_large_error(self.max_event_bytes));
        }
        self.current_event_len = new_len;
        self.prev_was_lf = false;
        self.bytes.extend_from_slice(segment);
        Ok(())
    }

    fn push_lf(&mut self) {
        self.bytes.push(b'\n');
        if self.prev_was_lf {
            self.current_event_len = 0;
            self.prev_was_lf = false;
        } else {
            self.prev_was_lf = true;
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Result<(), AgentError> {
        self.bytes.drain(..self.start);
        self.start = 0;
        let mut rest = self.strip_pending_lf(chunk);
        while let Some(pos) = rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            self.push_non_lf(&rest[..pos])?;
            let sep = rest[pos];
            self.push_lf();
            rest = &rest[pos + 1..];
            if sep == b'\r' {
                rest = self.consume_cr_tail(rest);
            }
        }
        self.push_non_lf(rest)
    }

    /// The next complete event block, without the blank line that ends it.
    fn next_event(&mut self) -> Option<String> {
        let pending = &self.bytes[self.start..];
        // Back up one byte: the first newline of a pair may end the searched part.
        let from = self.searched.saturating_sub(1);
        let Some(end) = pending[from..]
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .map(|offset| from + offset)
        else {
            self.searched = pending.len();
            return None;
        };
        let event = String::from_utf8_lossy(&pending[..end]).into_owned();
        self.start += end + 2;
        self.searched = 0;
        Some(event)
    }

    /// What followed the last complete event, for a stream that ended
    /// without a blank line.
    fn rest(&self) -> String {
        String::from_utf8_lossy(&self.bytes[self.start..]).into_owned()
    }
}

#[cfg(test)]
#[path = "sse_buffer_tests.rs"]
mod tests;
