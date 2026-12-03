const PEM_BEGIN: &[u8] = b"-----BEGIN";
const PEM_END: &[u8] = b"-----END";

const SECRET_KEY_WORDS: &[&[u8]] = &[
    b"api_key",
    b"apikey",
    b"api-key",
    b"token",
    b"secret",
    b"password",
    b"passwd",
    b"pwd",
    b"credential",
    b"auth",
    b"bearer",
    b"key_material",
];

/// End of the first `-----END[A-Z ]*PRIVATE KEY-----` line, the only close
/// `redact_sensitive_text` accepts for a private key.
fn private_key_close_end(buf: &[u8]) -> Option<usize> {
    let mut pos = 0;
    while let Some(rel) = buf[pos..].windows(PEM_END.len()).position(|w| w == PEM_END) {
        let label = pos + rel + PEM_END.len();
        let close = label_end(buf, label);
        if buf[label..close].ends_with(b"PRIVATE KEY") && buf[close..].starts_with(b"-----") {
            return Some(close + 5);
        }
        pos = label;
    }
    None
}

/// End of the `[A-Z ]*` label that starts at `from`.
fn label_end(buf: &[u8], from: usize) -> usize {
    from + buf[from..]
        .iter()
        .take_while(|b| b.is_ascii_uppercase() || **b == b' ')
        .count()
}

/// Private-key PEM blocks as `(start, end)`; an unclosed block runs to the end of `buf` and is
/// the last one.
pub(super) fn private_key_blocks(buf: &[u8]) -> Vec<(usize, Option<usize>)> {
    let mut blocks = Vec::new();
    let mut pos = 0;
    while let Some(rel) = buf[pos..]
        .windows(PEM_BEGIN.len())
        .position(|w| w == PEM_BEGIN)
    {
        let start = pos + rel;
        let head = label_end(buf, start + PEM_BEGIN.len());
        // A BEGIN straight before another would take that header's dashes and close on its label.
        if buf[head..].starts_with(PEM_BEGIN) || !is_private_key_pem(&buf[start..]) {
            pos = start + PEM_BEGIN.len();
            continue;
        }
        // The END search starts after the header's own dashes, as `redact_sensitive_text` does.
        let body = head
            + if buf[head..].starts_with(b"-----") {
                5
            } else {
                0
            };
        let end = private_key_close_end(&buf[body..]).map(|n| body + n);
        blocks.push((start, end));
        let Some(end) = end else { break };
        pos = end;
    }
    blocks
}

fn is_private_key_pem(buf: &[u8]) -> bool {
    let head = &buf[..buf.len().min(128)];
    let after = &head[PEM_BEGIN.len().min(head.len())..];
    let line_end = after
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(after.len());
    let line = &after[..line_end];
    !line.windows(5).any(|w| w == b"-----") || line.windows(11).any(|w| w == b"PRIVATE KEY")
}

fn is_secret_key(slice: &[u8]) -> bool {
    SECRET_KEY_WORDS.iter().any(|kw| {
        slice.len() >= kw.len() && slice.windows(kw.len()).any(|w| w.eq_ignore_ascii_case(kw))
    })
}

fn secret_assign_before(buf: &[u8], quote_pos: usize) -> Option<usize> {
    // An escaped quote, as Debug or JSON-embedded output gives, opens a value too.
    let left = &buf[..quote_pos];
    let left = left.strip_suffix(b"\\").unwrap_or(left).trim_ascii_end();
    let (&delim, before_delim) = left.split_last()?;
    if !matches!(delim, b'=' | b':') {
        return None;
    }
    let key_part = before_delim.trim_ascii_end();
    if let Some((&q @ (b'"' | b'\''), inner)) = key_part.split_last() {
        let open = inner.iter().rposition(|&b| b == q)?;
        return (!inner[open + 1..].contains(&b'\n') && is_secret_key(&inner[open + 1..]))
            .then_some(open);
    }
    let start = key_part
        .iter()
        .rposition(|&b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        .map_or(0, |p| p + 1);
    (start < key_part.len() && is_secret_key(&key_part[start..])).then_some(start)
}

/// A quoted secret value being scanned.
struct OpenValue {
    key_start: usize,
    open_quote: usize,
    quote: u8,
    /// A secret value in the other quote type opened inside this one and is still open.
    inner: bool,
    escaped: bool,
}

impl OpenValue {
    /// Takes the byte at `idx`; true when it closes the value.
    fn closes_at(&mut self, buf: &[u8], idx: usize) -> bool {
        let b = buf[idx];
        if std::mem::take(&mut self.escaped) {
            return false;
        }
        if b == b'\\' {
            self.escaped = true;
            return false;
        }
        if !matches!(b, b'"' | b'\'') {
            return false;
        }
        // A quote that opens a secret value closes nothing, as the text redactor reads that value
        // from it.
        let opens = secret_assign_before(buf, idx).is_some();
        if b != self.quote {
            self.inner = opens;
            return false;
        }
        if self.inner {
            // The value opened inside runs past this quote, as the text redactor reads it, so
            // this one runs on to that value's close.
            self.quote = if b == b'"' { b'\'' } else { b'"' };
            self.inner = opens;
            return false;
        }
        !opens
    }
}

/// Closed quoted secret values as `(key start, open quote, close quote)`, and the open quote of
/// an unclosed one.
pub(super) fn scan_quoted_secrets(buf: &[u8]) -> (Vec<(usize, usize, usize)>, Option<usize>) {
    let mut completed = Vec::new();
    let mut open: Option<OpenValue> = None;
    for (idx, &b) in buf.iter().enumerate() {
        match open.as_mut() {
            Some(value) => {
                if value.closes_at(buf, idx) {
                    completed.push((value.key_start, value.open_quote, idx));
                    open = None;
                }
            }
            None if matches!(b, b'"' | b'\'') => {
                open = secret_assign_before(buf, idx).map(|key_start| OpenValue {
                    key_start,
                    open_quote: idx,
                    quote: b,
                    inner: false,
                    escaped: false,
                });
            }
            None => {}
        }
    }
    (completed, open.map(|value| value.open_quote))
}

/// Closed quoted secret values and private keys as `(start, end, holds_key)`, merged where they
/// overlap or touch, so a quoted value overlapping a key is inside that key's span.
pub(super) fn closed_spans(
    values: &[(usize, usize, usize)],
    blocks: &[(usize, Option<usize>)],
) -> Vec<(usize, usize, bool)> {
    let mut raw: Vec<(usize, usize, bool)> = values
        .iter()
        .map(|&(ks, _, cq)| (ks, cq + 1, false))
        .chain(blocks.iter().filter_map(|&(s, e)| e.map(|e| (s, e, true))))
        .collect();
    raw.sort_unstable();
    let mut merged: Vec<(usize, usize, bool)> = Vec::with_capacity(raw.len());
    for (s, e, key) in raw {
        match merged.last_mut().filter(|last| last.1 >= s) {
            Some(last) => {
                last.1 = last.1.max(e);
                last.2 |= key;
            }
            None => merged.push((s, e, key)),
        }
    }
    merged
}

/// Start of the span that strictly contains `cut`, otherwise `cut`.
pub(super) fn clamp_to_span(spans: &[(usize, usize, bool)], cut: usize) -> usize {
    let before = &spans[..spans.partition_point(|span| span.0 < cut)];
    before
        .last()
        .filter(|span| cut < span.1)
        .map_or(cut, |span| span.0)
}
