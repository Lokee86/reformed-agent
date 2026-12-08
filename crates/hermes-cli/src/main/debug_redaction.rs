//! Strict redaction for `hermes debug share`. The report leaves the machine for a
//! public paste, so on top of the shared redaction it scrubs shapes ordinary tool
//! output leaves alone: secret URL parameters in any spelling or encoding, URL
//! userinfo, auth headers, secret CLI flags and secret-named config keys.

use hermes_cli::mcp_config::is_secret_url_param;
use regex::Regex;
use std::sync::LazyLock;

#[path = "debug_redaction/url_shield.rs"]
mod url_shield;
use url_shield::{restore_shielded, shield_encoded_secret_param_names};

const REDACTED: &str = "[REDACTED]";

const SECRET_HEADERS: &str = "authorization|proxy-authorization|cookie|set-cookie|x-hermes-session-token|x-api-key|x-goog-api-key|api-key|apikey|x-api-token|x-auth-token|x-access-token";
// Any words may lead the credential word (`--github-token`, `--client-secret`),
// and a plural counts too.
const SECRET_FLAG: &str = r"--(?:[A-Za-z0-9]+[-_])*(?:(?:api|access|account|private|secret)?key|password|passwd|passphrase|pass|pat|cookie|authorization|credential|token|secret|bearer)s?";
// A quote around a key, escaped at any depth or not.
const QUOTE: &str = r#"(?:\\*['"])"#;
// The shared redactor can mask part of a value (`[REDACTED_PHONE]abcdef`), which
// is still all one value.
const MASKED: &str = r"\[REDACTED(?:_[A-Z]+)?\]";
// `***` is a scheme the shared redactor masked.
const SCHEME: &str = r"(?:(?:Bearer|Basic|Digest)[ \t]+|\*\*\*[ \t]+)?";

// RFC 6750 challenges carry auth-params after `Bearer`, not a token.
const AUTH_PARAMS: &[&str] = &[
    "realm=",
    "scope=",
    "error=",
    "error_description=",
    "error_uri=",
];

static URL_USERINFO_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"//[^/\s?#"]+@"#).unwrap());
static FREE_BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(Bearer|Basic)([ \t]+)(?:(?P<q>\\*['"])|([^\s"',}\]]+))"#).unwrap()
});
static WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[A-Z]?[a-z]{1,19}|[A-Z]{1,19})$").unwrap());

// Each keeps capture group 1 and redacts the rest of the match.
static PREFIX_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let (h, f, q) = (SECRET_HEADERS, SECRET_FLAG, QUOTE);
    [
        format!(r#"(?i)({q}?(?:{h}){q}?[ \t]*[:=][ \t]*)(?P<q>\\*['"])"#),
        // Cookie headers may hold spaces around `=` or commas in `Expires=`.
        format!(
            r#"(?i)(\b(?:set-)?cookie\b[ \t]*[:=][ \t]*)(?:(?P<masked>\*\*\*(?:[&#; \t]|$))|(?:{MASKED}|[^\r\n}}\]])+)"#
        ),
        // Any scheme word may lead an authorization credential (`Token`, `Bot`,
        // `SSWS`, `Key <id>:<secret>`).
        format!(
            r#"(?i)(\b(?:proxy-)?authorization\b[ \t]*[:=][ \t]*)[A-Za-z][\w.+-]*[ \t]+(?:{MASKED}|[^\s,}}\]])+"#
        ),
        format!(
            r#"(?i)(\b(?:{h})\b[ \t]*[:=][ \t]*)(?:(?P<masked>(?:\*\*\*|{MASKED})[&#;])|['"]{MASKED}['"]|{SCHEME}(?:;[ \t]+|{MASKED}|[^\s,}}\]])+)"#
        ),
        format!(
            r#"(?i)(['"]--header['"]\s*,\s*['"](?:{h})['"]\s*,\s*(?:['"](?:Bearer|Basic|Digest)['"]\s*,\s*)?)(?P<q>\\*['"])"#
        ),
        format!(r#"(?i)(['"]{f}['"]\s*,\s*)(?P<q>\\*['"])"#),
        // A quote left open masks to the end of its line.
        format!(
            r#"(?i)({f}(?:[ \t]*=[ \t]*|[ \t]+))(?:(?P<q>\\*['"])|(?:{MASKED}|[^\s,}}\]'"])+)"#
        ),
        format!(
            r#"(?i)(--header[ \t]+(?:{h})[ \t]+)(?:(?P<q>\\*['"])|{SCHEME}(?:{MASKED}|[^\s,}}\]])+)"#
        ),
        // A URL parameter the URL pass already masked ends at its separator, so the
        // parameters after it (`&page=2`) stay and are still scanned.
        format!(
            r#"(?i)(\b(?:[A-Za-z0-9_.-]*(?:(?:api|access|account|private|secret)[_-]?key|[_-]key|token|secret|password|passwd|passphrase|credentials?|secret[_-]?(?:value|input)|key[_-]?material|cookie|authorization|bearer)|(?:[A-Za-z0-9_.-]*[_.-])?(?:pass|pat)){q}?[ \t]*[:=][ \t]*)(?:(?P<q>\\*['"])|(?P<masked>(?:\*\*\*|{MASKED})[&#;])|(?:{MASKED}|[^\s,}}\]'"])+)"#
        ),
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).unwrap())
    .collect()
});

/// Redact a debug report for saving, printing or upload. When unsure, it redacts.
pub(crate) fn redact_debug_report(report: &str) -> String {
    // Shield percent-encoded secret URL parameter headers (`%25...74icket=`,
    // `%74icket%3D`, `%25...3Fticket=`) while the shared redactor runs so
    // phone/CC/email patterns cannot mangle them before `redact_url_params`.
    let (shielded, tag, originals) = shield_encoded_secret_param_names(report);
    // systemd template units (`hermes-gateway@user.service`) are masked as
    // addresses too: putting them back let keys shaped like one through.
    let mut text = hermes_intelligence::redact_sensitive_text(&shielded);
    text = restore_shielded(&text, &tag, &originals);
    text = URL_USERINFO_RE
        .replace_all(&text, "//***:***@")
        .into_owned();
    text = redact_url_params(&text);
    for re in PREFIX_PATTERNS.iter() {
        text = apply_prefix_pattern(&text, re);
    }
    redact_free_bearer(&text)
}

/// Scans a quoted value opened at `open_start..open_end` (`\\*"` or `\\*'`) at
/// arbitrary JSON escape depth `k = open.len() - 1`. A closing quote has
/// `n >= k` contiguous backslashes with `(n - k) % (2 * (k + 1)) == 0`.
/// Returns `(end_byte, closed)`; unclosed quotes stop at the line end.
fn scan_quoted_value(text: &str, open_start: usize, open_end: usize) -> (usize, bool) {
    let open = &text.as_bytes()[open_start..open_end];
    let delim = open[open.len() - 1];
    let k = open.len() - 1;
    let period = 2 * (k + 1);
    let rest = &text.as_bytes()[open_end..];
    let mut slashes = 0usize;
    for (idx, &b) in rest.iter().enumerate() {
        if b == b'\n' {
            return (open_end + idx, false);
        }
        if b == b'\\' {
            slashes += 1;
            continue;
        }
        if b == delim && slashes >= k && (slashes - k).is_multiple_of(period) {
            return (open_end + idx + 1, true);
        }
        slashes = 0;
    }
    (text.len(), false)
}

fn apply_prefix_pattern(text: &str, re: &Regex) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(c) = re.captures_at(text, pos) {
        let whole = c.get(0).unwrap();
        if c.name("masked").is_some() {
            out.push_str(&text[pos..whole.end()]);
            pos = whole.end();
            continue;
        }
        let prefix = c.get(1).unwrap();
        out.push_str(&text[pos..prefix.end()]);
        if let Some(open) = c.name("q") {
            let (end, closed) = scan_quoted_value(text, open.start(), open.end());
            let q = if closed { open.as_str() } else { "" };
            out.push_str(q);
            out.push_str(REDACTED);
            out.push_str(q);
            pos = end;
        } else {
            out.push_str(REDACTED);
            pos = whole.end();
        }
    }
    out.push_str(&text[pos..]);
    out
}

struct DecodedByte {
    byte: u8,
    start: usize,
    end: usize,
    depth: usize,
}

fn is_url_sep(byte: u8) -> bool {
    matches!(byte, b'?' | b'#' | b'&' | b';')
}

fn is_url_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"_.~+%[]-".contains(&byte)
}

/// Decodes percent-encoding in `slice` to a fixed point in O(n) time, tracking
/// each decoded byte's source byte span and nesting depth.
fn decode_percent_spans(slice: &str) -> Vec<DecodedByte> {
    let mut out = Vec::with_capacity(slice.len());
    for (i, &b) in slice.as_bytes().iter().enumerate() {
        out.push(DecodedByte {
            byte: b,
            start: i,
            end: i + 1,
            depth: 0,
        });
        while out.len() >= 3 && out[out.len() - 3].byte == b'%' {
            let n = out.len();
            let (Some(hi), Some(lo)) = (
                (out[n - 2].byte as char).to_digit(16),
                (out[n - 1].byte as char).to_digit(16),
            ) else {
                break;
            };
            let start = out[n - 3].start;
            let end = out[n - 1].end;
            let depth = out[n - 3]
                .depth
                .max(out[n - 2].depth)
                .max(out[n - 1].depth)
                + 1;
            out.truncate(n - 3);
            out.push(DecodedByte {
                byte: ((hi << 4) | lo) as u8,
                start,
                end,
                depth,
            });
        }
    }
    out
}

/// `%3D` masks as `%2A`, `%253D` as `%252A`, and raw or split-encoded `=` as `*`.
fn eq_mask_unit(raw_eq: &str) -> String {
    let bytes = raw_eq.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'%'
        && bytes[bytes.len() - 2..].eq_ignore_ascii_case(b"3d")
        && {
            let (chunks, rem) = bytes[1..bytes.len() - 2].as_chunks::<2>();
            rem.is_empty() && chunks.iter().all(|chunk| chunk == b"25")
        }
    {
        format!("{}2A", &raw_eq[..raw_eq.len() - 2])
    } else {
        "*".to_string()
    }
}

struct ParamMatch {
    span_start: usize,
    val_start: usize,
    val_end: usize,
    star: String,
}

struct UrlMatchCtx<'a> {
    slice: &'a str,
    last_bad: Vec<usize>,
    key_budget: usize,
    matches: Vec<ParamMatch>,
    open: std::collections::BinaryHeap<(usize, usize)>,
}

impl<'a> UrlMatchCtx<'a> {
    fn new(slice: &'a str) -> Self {
        let mut last_bad = vec![0usize; slice.len() + 1];
        for (i, &b) in slice.as_bytes().iter().enumerate() {
            last_bad[i + 1] = if is_url_key_byte(b) {
                last_bad[i]
            } else {
                i + 1
            };
        }
        Self {
            slice,
            last_bad,
            key_budget: slice.len().saturating_mul(4),
            matches: Vec::new(),
            open: std::collections::BinaryHeap::new(),
        }
    }

    fn push(&mut self, sep: &DecodedByte, eq: &DecodedByte) {
        if sep.end >= eq.start || self.last_bad[eq.start] > sep.end {
            return;
        }
        let raw_key = &self.slice[sep.end..eq.start];
        let secret = if raw_key.len() <= self.key_budget {
            self.key_budget -= raw_key.len();
            is_secret_url_param(raw_key)
        } else {
            true
        };
        if secret {
            let idx = self.matches.len();
            self.matches.push(ParamMatch {
                span_start: sep.start,
                val_start: eq.end,
                val_end: self.slice.len(),
                star: eq_mask_unit(&self.slice[eq.start..eq.end]),
            });
            self.open.push((sep.depth.max(eq.depth), idx));
        }
    }
}

/// Collects all secret URL parameter matches in `slice` in O(n log n) time using
/// a monotonic stack of active separators ordered by encoding depth.
fn collect_url_matches(decoded: &[DecodedByte], slice: &str) -> Vec<ParamMatch> {
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut ctx = UrlMatchCtx::new(slice);
    for (j, item) in decoded.iter().enumerate() {
        if is_url_sep(item.byte) {
            while ctx.open.peek().is_some_and(|&(md, _)| md >= item.depth) {
                let (_, idx) = ctx.open.pop().unwrap();
                ctx.matches[idx].val_end = item.start;
            }
            while stack
                .last()
                .is_some_and(|&(si, _)| decoded[si].depth >= item.depth)
            {
                stack.pop();
            }
            if let Some(top) = stack.last_mut() {
                top.1 = top.1.min(item.depth);
            }
            stack.push((j, usize::MAX));
        } else if item.byte == b'=' {
            while stack
                .last()
                .is_some_and(|&(si, _)| decoded[si].depth >= item.depth)
            {
                let (si, min_depth) = stack.pop().unwrap();
                if item.depth < min_depth {
                    ctx.push(&decoded[si], item);
                }
            }
            if let Some(top) = stack.last_mut() {
                if item.depth < top.1 {
                    top.1 = item.depth;
                    ctx.push(&decoded[top.0], item);
                }
            }
        }
    }
    ctx.matches
}

fn redact_url_slice(slice: &str) -> String {
    let decoded = decode_percent_spans(slice);
    let mut spans: Vec<(usize, usize, String)> = collect_url_matches(&decoded, slice)
        .into_iter()
        .map(|m| (m.val_start, m.val_end, m.star))
        .collect();
    if spans.is_empty() {
        return slice.to_string();
    }
    spans.sort_unstable_by_key(|span| (span.0, span.1));
    let mut merged: Vec<(usize, usize, String)> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last_mut().filter(|last| span.0 <= last.1) {
            last.1 = last.1.max(span.1);
        } else {
            merged.push(span);
        }
    }
    let mut out = String::with_capacity(slice.len());
    let mut copied = 0;
    for (start, end, star) in merged {
        out.push_str(&slice[copied..start]);
        out.push_str(&star.repeat(3));
        copied = end;
    }
    out.push_str(&slice[copied..]);
    out
}

/// Raw and percent-encoded URL parameters (`?token=…`, `?token%3D…`, `%3Fticket%3D…`,
/// split-encoded `%25%33%44`), each running to the next separator at the same or
/// shallower encoding depth, whitespace, quote or angle bracket.
fn redact_url_params(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        let span = rest
            .find(|c: char| c.is_whitespace() || "\"'<>".contains(c))
            .unwrap_or(rest.len());
        let slice = &rest[..span];
        if slice.bytes().any(|b| is_url_sep(b) || b == b'%') {
            out.push_str(&redact_url_slice(slice));
        } else {
            out.push_str(slice);
        }
        pos += span;
        if let Some(ch) = text[pos..].chars().next() {
            out.push(ch);
            pos += ch.len_utf8();
        }
    }
    out
}

/// `Bearer`/`Basic` credentials in free text. A short run, a challenge's auth-params
/// and `Basic <word>` prose stay when closed; unclosed quoted tails fail closed.
fn redact_free_bearer(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(c) = FREE_BEARER_RE.captures_at(text, pos) {
        let whole = c.get(0).unwrap();
        let (end, closed, quote, token) = match c.name("q") {
            Some(open) => {
                let (end, closed) = scan_quoted_value(text, open.start(), open.end());
                let (inner_end, q) = if closed {
                    (end - open.as_str().len(), open.as_str())
                } else {
                    (end, "")
                };
                (end, closed, q, &text[open.end()..inner_end])
            }
            None => (whole.end(), true, "", &c[4]),
        };
        let lower = token.to_ascii_lowercase();
        let keep = token.chars().count() < 8
            || (closed
                && (token.starts_with("[REDACTED")
                    || AUTH_PARAMS.iter().any(|param| lower.starts_with(param))
                    || (c[1].eq_ignore_ascii_case("basic")
                        && WORD_RE.is_match(token.trim_end_matches('.')))));
        out.push_str(&text[pos..whole.start()]);
        if keep {
            out.push_str(&text[whole.start()..end]);
        } else {
            out.push_str(&c[1]);
            out.push_str(&c[2]);
            out.push_str(quote);
            out.push_str(REDACTED);
            out.push_str(quote);
        }
        pos = end;
    }
    out.push_str(&text[pos..]);
    out
}

#[cfg(test)]
#[path = "debug_redaction/edge_tests.rs"]
mod edge_tests;
#[cfg(test)]
#[path = "debug_redaction/tests.rs"]
mod tests;
