//! GNU Coreutils `env -S` / `--split-string` tokenizer.

const UNCLOSED_QUOTE: &str = "unclosed env -S quote";
const INVALID_ESCAPE: &str = "invalid escape in env -S";

/// Splits a GNU `env -S` string into shell-quoted tokens prefixed with `env`
/// and followed by the verbatim trailing operands from `rest_raw`.
pub(super) fn format_env_carrier<'a>(
    code: &str,
    rest_raw: impl Iterator<Item = &'a str>,
) -> Result<String, &'static str> {
    let mut tokens = split_env_string(code)?;
    let mut combined = String::from("env");
    for token in tokens.drain(..) {
        combined.push(' ');
        combined.push_str(&token);
    }
    for raw in rest_raw {
        combined.push(' ');
        combined.push_str(raw);
    }
    Ok(combined)
}

#[derive(Default)]
struct SplitToken {
    out: String,
    literal: String,
    active: bool,
}

impl SplitToken {
    fn push_char(&mut self, ch: char) {
        self.active = true;
        self.literal.push(ch);
    }

    fn flush_literal(&mut self) {
        if self.literal.is_empty() {
            return;
        }
        self.out.push('\'');
        for ch in self.literal.drain(..) {
            if ch == '\'' {
                self.out.push_str("'\\''");
            } else {
                self.out.push(ch);
            }
        }
        self.out.push('\'');
    }

    fn push_dynamic(&mut self, expr: &str) {
        self.active = true;
        self.flush_literal();
        self.out.push_str(expr);
    }

    fn finish(&mut self, tokens: &mut Vec<String>) {
        if !self.active {
            return;
        }
        self.flush_literal();
        if self.out.is_empty() {
            self.out.push_str("''");
        }
        tokens.push(std::mem::take(&mut self.out));
        self.active = false;
    }
}

fn split_env_string(code: &str) -> Result<Vec<String>, &'static str> {
    let bytes = code.as_bytes();
    let mut pos = 0;
    let mut tokens = Vec::new();
    let mut tok = SplitToken::default();
    while pos < bytes.len() {
        let b = bytes[pos];
        if b.is_ascii_whitespace() {
            tok.finish(&mut tokens);
            pos += 1;
        } else if b == b'#' && !tok.active {
            break;
        } else if b == b'\'' {
            pos = read_single(code, pos + 1, &mut tok)?;
        } else if b == b'"' {
            pos = read_double(code, pos + 1, &mut tok)?;
        } else if b == b'\\' {
            match read_escape(code, pos + 1, false, &mut tok, &mut tokens)? {
                Some(next) => pos = next,
                None => break,
            }
        } else if b == b'$' && bytes.get(pos + 1) == Some(&b'{') {
            pos = read_var(code, pos, &mut tok);
        } else {
            let ch = code[pos..].chars().next().unwrap();
            tok.push_char(ch);
            pos += ch.len_utf8();
        }
    }
    tok.finish(&mut tokens);
    Ok(tokens)
}

fn read_single(code: &str, mut pos: usize, tok: &mut SplitToken) -> Result<usize, &'static str> {
    let bytes = code.as_bytes();
    tok.active = true;
    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'\'' {
            return Ok(pos + 1);
        }
        if b == b'\\' && matches!(bytes.get(pos + 1), Some(b'\'' | b'\\')) {
            tok.push_char(char::from(bytes[pos + 1]));
            pos += 2;
        } else {
            let ch = code[pos..].chars().next().unwrap();
            tok.push_char(ch);
            pos += ch.len_utf8();
        }
    }
    Err(UNCLOSED_QUOTE)
}

fn read_double(code: &str, mut pos: usize, tok: &mut SplitToken) -> Result<usize, &'static str> {
    let bytes = code.as_bytes();
    tok.active = true;
    let mut unused = Vec::new();
    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'"' {
            return Ok(pos + 1);
        }
        if b == b'\\' {
            // `\c` is rejected inside double quotes, so `Ok(Some(next))` is guaranteed.
            pos = read_escape(code, pos + 1, true, tok, &mut unused)?.unwrap_or(bytes.len());
        } else if b == b'$' && bytes.get(pos + 1) == Some(&b'{') {
            pos = read_var(code, pos, tok);
        } else {
            let ch = code[pos..].chars().next().unwrap();
            tok.push_char(ch);
            pos += ch.len_utf8();
        }
    }
    Err(UNCLOSED_QUOTE)
}

/// Processes a backslash escape after `\` at `pos`; returns `Ok(None)` on
/// unquoted `\c`, and `Err` on unknown escapes, `\c` in double quotes, or a
/// lone trailing `\`.
fn read_escape(
    code: &str,
    pos: usize,
    in_double: bool,
    tok: &mut SplitToken,
    tokens: &mut Vec<String>,
) -> Result<Option<usize>, &'static str> {
    let Some(ch) = code[pos..].chars().next() else {
        return Err(INVALID_ESCAPE);
    };
    let next = pos + ch.len_utf8();
    match ch {
        'c' if !in_double => return Ok(None),
        '_' if !in_double => tok.finish(tokens),
        '_' => tok.push_char(' '),
        '\'' | '"' | '\\' | '$' | '#' => tok.push_char(ch),
        't' => tok.push_char('\t'),
        'n' => tok.push_char('\n'),
        'r' => tok.push_char('\r'),
        'f' => tok.push_char('\x0c'),
        'v' => tok.push_char('\x0b'),
        _ => return Err(INVALID_ESCAPE),
    }
    Ok(Some(next))
}

fn read_var(code: &str, start: usize, tok: &mut SplitToken) -> usize {
    let end = code[start + 2..]
        .find('}')
        .map_or(code.len(), |n| start + 2 + n + 1);
    tok.push_dynamic(&code[start..end]);
    end
}
