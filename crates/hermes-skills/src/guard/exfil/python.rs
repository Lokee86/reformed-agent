//! Python-specific lookaround helpers for exfiltration rules (`py_read_secrets_file` and
//! `python_os_environ`).

use std::sync::LazyLock;

use regex::{Match, Regex};

use super::compile_ci;
use crate::guard::compile_static;

static ENVIRON_GET: LazyLock<Regex> = LazyLock::new(|| compile_ci(r"^\s*\.get\s*\("));
static WRITE_ONLY_MODE_LITERAL: LazyLock<Regex> =
    LazyLock::new(|| compile_ci(r#"^(?:"(?:[wax][bt]?|[bt][wax])"|'(?:[wax][bt]?|[bt][wax])')$"#));
static LAMBDA_KW: LazyLock<Regex> = LazyLock::new(|| compile_static(r"\blambda\b"));
static PATH_READ: LazyLock<Regex> = LazyLock::new(|| {
    compile_ci(
        r"^\s*\)(?:\.expanduser\s*\(\s*\))?\.(?:read_text|read_bytes|readlines|readline)\s*\(",
    )
});

/// Forces every compiled pattern here, so a bad one panics.
#[cfg(test)]
pub(super) fn force_patterns() {
    for helper in [
        &ENVIRON_GET,
        &WRITE_ONLY_MODE_LITERAL,
        &LAMBDA_KW,
        &PATH_READ,
    ] {
        LazyLock::force(helper);
    }
}

/// Tracks an active Python string literal (`'`, `"`, `'''`, or `"""`) and escape state.
#[derive(Default)]
struct PythonQuote {
    delim: Option<(u8, usize)>,
    escaped: bool,
}

impl PythonQuote {
    fn from_open(delim: Option<(u8, usize)>) -> Self {
        Self {
            delim,
            escaped: false,
        }
    }

    /// Consumes quote bytes at `bytes[i]`; returns `Some(advance)` if `bytes[i]` is inside or
    /// opens a string literal, or `None` if `bytes[i]` is ordinary code outside quotes.
    fn step(&mut self, bytes: &[u8], i: usize) -> Option<usize> {
        let b = bytes[i];
        if let Some((q, len)) = self.delim {
            if self.escaped {
                self.escaped = false;
                return Some(1);
            }
            if b == b'\\' {
                self.escaped = true;
                return Some(1);
            }
            if b == q && (len == 1 || bytes.get(i..i + 3) == Some(&[q, q, q])) {
                self.delim = None;
                return Some(len);
            }
            return Some(1);
        }
        if matches!(b, b'\'' | b'"') {
            let len = if bytes.get(i..i + 3) == Some(&[b, b, b]) {
                3
            } else {
                1
            };
            self.delim = Some((b, len));
            return Some(len);
        }
        None
    }

    fn ending_state(&self) -> Option<(u8, usize)> {
        self.delim.filter(|&(_, len)| len == 3 || self.escaped)
    }
}

/// Extracts top-level comma-separated arguments remaining inside `open(...)`, or `None` if unclosed.
fn split_open_args(rest: &str) -> Option<Vec<&str>> {
    let after_comma = rest.trim_start().strip_prefix(',')?;
    let bytes = after_comma.as_bytes();
    let (mut args, mut start, mut i) = (Vec::new(), 0, 0);
    let (mut stack, mut quote) = (Vec::<u8>::new(), PythonQuote::default());
    while i < bytes.len() {
        if let Some(advance) = quote.step(bytes, i) {
            i += advance;
            continue;
        }
        match bytes[i] {
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b')' if stack.is_empty() => {
                args.push(after_comma[start..i].trim());
                return Some(args);
            }
            b @ (b')' | b']' | b'}') if stack.pop() != Some(b) => return None,
            b',' if stack.is_empty() => {
                args.push(after_comma[start..i].trim());
                start = i + 1;
            }
            b'#' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Returns true when `open(...)` passes a single plain unescaped write-only mode as arg #2 or
/// `mode=`, with no top-level `lambda` expressions or conflicting mode arguments.
fn python_open_write_only(rest: &str) -> bool {
    let Some(args) = split_open_args(rest) else {
        return false;
    };
    if args.iter().any(|arg| LAMBDA_KW.is_match(arg)) {
        return false;
    }
    let (mut mode_count, mut write_only) = (0usize, false);
    for (idx, arg) in args.iter().enumerate() {
        if let Some((key, val)) = arg.split_once('=') {
            if key.trim() == "mode" {
                mode_count += 1;
                write_only = WRITE_ONLY_MODE_LITERAL.is_match(val.trim());
            }
        } else if idx == 0 {
            mode_count += 1;
            write_only = WRITE_ONLY_MODE_LITERAL.is_match(arg);
        }
    }
    mode_count == 1 && write_only
}

/// `Path(...)` must chain a read; `open(...)` must not pass a write, append or exclusive mode.
pub(super) fn python_reads_secret(
    line: &str,
    m: Match<'_>,
    _open_quote: Option<(u8, usize)>,
) -> bool {
    let mut rest = &line[m.end()..];
    let prefix = m.as_str().split(['\'', '"']).next().unwrap_or("");
    if prefix.matches('(').count() > 1 {
        rest = rest.trim_start().strip_prefix(')').unwrap_or(rest);
    }
    if m.as_str().starts_with(['o', 'O']) {
        !python_open_write_only(rest)
    } else {
        PATH_READ.is_match(rest)
    }
}

/// Scans `s` for Python quotes and `#` comments starting from `open_quote`.
/// Returns `(saw_unquoted_hash, ending_open_quote)`, stopping at the first unquoted `#`.
pub(super) fn scan_python_quotes(
    s: &str,
    open_quote: Option<(u8, usize)>,
) -> (bool, Option<(u8, usize)>) {
    let bytes = s.as_bytes();
    let (mut i, mut quote) = (0, PythonQuote::from_open(open_quote));
    while i < bytes.len() {
        if let Some(advance) = quote.step(bytes, i) {
            i += advance;
        } else if bytes[i] == b'#' {
            return (true, None);
        } else {
            i += 1;
        }
    }
    (false, quote.ending_state())
}

/// Upstream `^[^#\n]*os\.environ\b(?!\s*\.get\s*\()`.
pub(super) fn environ_dump(line: &str, m: Match<'_>, open_quote: Option<(u8, usize)>) -> bool {
    !scan_python_quotes(&line[..m.start()], open_quote).0 && !ENVIRON_GET.is_match(&line[m.end()..])
}
