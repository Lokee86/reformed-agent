//! Quoting, parameter expansion, ANSI-C decoding and here-document scanning
//! for the shared bash lexer.

use super::{Builder, End, Frame, HereDoc, Lexer, Token, MAX_DEPTH};

impl Lexer<'_> {
    /// `\` outside quotes (or, with `in_double`, inside double quotes).
    pub(super) fn escape(&mut self, word: &mut Builder, in_double: bool) {
        if self.peek_at(1) == Some(b'\n') {
            self.pos += 2;
            return;
        }
        word.quoted = true;
        match self.peek_at(1) {
            Some(next)
                if (self.backticks > 0 && matches!(next, b'`' | b'$' | b'\\'))
                    || (self.double_backticks > 0 && next == b'"') =>
            {
                // bash removes these backslashes before it parses a backtick
                // substitution, so `\$(`, `` \` `` and `\"` inside `"..."` there
                // change how the inner command is parsed.
                self.opaque();
                self.pos += 2;
            }
            Some(next) if !in_double || matches!(next, b'$' | b'`' | b'"' | b'\\') => {
                self.pos += 1;
                let len = self.char_len();
                word.push(&self.bytes[self.pos..self.pos + len]);
                self.pos += len;
            }
            Some(_) => {
                word.push(b"\\");
                self.pos += 1;
            }
            None => self.pos += 1,
        }
    }

    pub(super) fn single_quote(&mut self, word: &mut Builder) {
        word.quoted = true;
        self.pos += 1;
        let mut start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'\'' {
                break;
            }
            if self.fish
                && b == b'\\'
                && self.peek_at(1).is_some_and(|n| matches!(n, b'\'' | b'\\'))
            {
                word.push(&self.bytes[start..self.pos]);
                self.pos += 1;
                start = self.pos;
                self.pos += 1;
                continue;
            }
            if b == b'`' && self.backticks > 0 {
                self.opaque();
            }
            self.pos += 1;
        }
        word.push(&self.bytes[start..self.pos]);
        if self.peek().is_some() {
            self.pos += 1;
        }
    }

    pub(super) fn double_quote(&mut self, word: &mut Builder) {
        word.quoted = true;
        self.pos += 1;
        while !self.stop {
            match self.peek() {
                None => return,
                Some(b'"') => {
                    self.pos += 1;
                    return;
                }
                Some(b'\\') => self.escape(word, true),
                Some(b'$') => self.dollar(word, true),
                Some(b'`') if !self.fish => self.backtick(word, true),
                Some(_) => {
                    let len = self.char_len();
                    word.push(&self.bytes[self.pos..self.pos + len]);
                    self.pos += len;
                }
            }
        }
    }

    /// An opening backtick. Inside another backtick substitution, bash ends
    /// that one here instead, whatever the quoting.
    pub(super) fn backtick(&mut self, word: &mut Builder, in_double: bool) {
        if self.backticks > 0 {
            self.opaque();
        }
        word.computed = true;
        let at = self.pos;
        self.pos += 1;
        self.double_backticks += usize::from(in_double);
        self.frame(Frame::Backtick, false, at, End::Backtick);
        self.double_backticks -= usize::from(in_double);
    }

    /// `$` and what follows it.
    pub(super) fn dollar(&mut self, word: &mut Builder, in_double: bool) {
        let at = self.pos;
        match self.peek_at(1) {
            Some(b'(') => {
                word.computed = true;
                self.pos += 2;
                let arith = self.peek() == Some(b'(');
                self.arith_head = arith;
                self.frame(Frame::Command, arith, at, End::Paren);
            }
            Some(b'{') => {
                word.computed = true;
                self.pos += 2;
                self.parameter(word, in_double);
            }
            Some(b'\'') if !in_double => self.ansi_c(word),
            Some(b'"') if !in_double => {
                self.pos += 1;
                self.double_quote(word);
            }
            Some(b) if b.is_ascii_alphanumeric() || b"_@*#?$!-[".contains(&b) => {
                word.computed = true;
                self.pos += 2;
                if b.is_ascii_alphabetic() || b == b'_' {
                    while self
                        .peek()
                        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        self.pos += 1;
                    }
                }
            }
            _ => {
                word.push(b"$");
                self.pos += 1;
            }
        }
    }

    /// `$'...'`: backslash escapes, including `\'`.
    fn ansi_c(&mut self, word: &mut Builder) {
        word.quoted = true;
        self.pos += 2;
        let start = self.pos;
        while let Some(b) = self.peek() {
            match b {
                b'\'' => break,
                b'\\' => {
                    word.computed |= !self.decode;
                    self.pos += 1;
                    if self.peek().is_some() {
                        self.pos += self.char_len();
                    }
                }
                b'`' if self.backticks > 0 => {
                    self.opaque();
                    self.pos += 1;
                }
                _ => self.pos += 1,
            }
        }
        let body = &self.src[start..self.pos];
        if self.decode {
            word.push(&ansi_c_text(body));
        } else {
            word.push(body.as_bytes());
        }
        if self.peek().is_some() {
            self.pos += 1;
        }
    }

    /// The rest of `${...}` after `${`: up to the first `}` outside quotes.
    fn parameter(&mut self, word: &mut Builder, in_double: bool) {
        // `"${a:-"${b:-...}"}"` nests without frames; bound it the same way.
        if self.depth >= MAX_DEPTH {
            self.opaque();
            self.stop = true;
            return;
        }
        self.depth += 1;
        word.muted += 1;
        while !self.stop {
            match self.peek() {
                None => break,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                Some(b'\\') => self.escape(word, false),
                Some(b'\'') => {
                    let start = self.pos;
                    if in_double {
                        // bash 5.3 reads a quote here; older bash a literal.
                        self.opaque();
                    }
                    self.single_quote(word);
                    // Read as quotes, they may hide an expansion or swallow
                    // the closing `}` / `"` that older bash sees here.
                    let span = &self.src[start..self.pos];
                    let unclosed = span.len() < 2 || !span.ends_with('\'');
                    self.hidden |=
                        in_double && (unclosed || span.contains(['$', '`', '}', '"', '\\']));
                }
                Some(b'"') => self.double_quote(word),
                Some(b'$') => self.dollar(word, in_double),
                Some(b'`') => self.backtick(word, in_double),
                Some(_) => self.pos += self.char_len(),
            }
        }
        word.muted -= 1;
        self.depth -= 1;
    }

    /// Bodies of the here-documents queued on the line just ended.
    pub(super) fn here_documents(&mut self) {
        if self.pending.iter().any(|doc| doc.depth != self.depth) {
            // A newline inside `$(` after `<<` outside it: bash reads the
            // body after the outer line instead.
            self.opaque();
            self.hidden = true;
        }
        for doc in std::mem::take(&mut self.pending) {
            let body = self.pos;
            let (body_end, after) = self.here_doc_end(&doc);
            self.tokens.push(Token::Open {
                frame: Frame::HereDoc,
                arith: false,
                at: body,
            });
            let computed = !doc.literal && {
                let outer_end = std::mem::replace(&mut self.end, body_end);
                self.pos = body;
                let computed = self.here_document_body();
                self.end = outer_end;
                computed
            };
            self.tokens.push(Token::Body {
                start: body,
                end: body_end,
                computed,
                operator: doc.operator,
            });
            self.tokens.push(Token::Close);
            self.pos = after;
        }
    }

    /// Finds `(body_end, after)` for `doc` starting at `self.pos`.
    fn here_doc_end(&mut self, doc: &HereDoc) -> (usize, usize) {
        let mut line = self.pos;
        while line < self.end {
            let (text, line_end) = here_doc_line(self.src, line, self.end, doc.strip_tabs);
            if !doc.literal && text.ends_with('\\') {
                let stripped = text.trim_end_matches('\\');
                let next = (line_end + 1 < self.end)
                    .then(|| here_doc_line(self.src, line_end + 1, self.end, doc.strip_tabs).0);
                if doc.delimiter.starts_with(stripped) || next == Some(doc.delimiter.as_str()) {
                    self.opaque();
                    self.hidden = true;
                }
            }
            if text == doc.delimiter {
                return (line, (line_end + 1).min(self.end));
            }
            line = line_end + 1;
        }
        (self.end, self.end)
    }

    /// An unquoted here-document body: expansions are active, quotes are not.
    /// Returns whether it holds an expansion or a backslash.
    fn here_document_body(&mut self) -> bool {
        let mut word = Builder::default();
        while !self.stop {
            match self.peek() {
                None => break,
                Some(b'\\') => self.escape(&mut word, true),
                Some(b'$') => self.dollar(&mut word, true),
                Some(b'`') => self.backtick(&mut word, false),
                Some(_) => self.pos += 1,
            }
        }
        word.computed || word.quoted
    }
}

/// One line of a here-document body from `at` up to the next newline or `end`.
fn here_doc_line(src: &str, at: usize, end: usize, strip_tabs: bool) -> (&str, usize) {
    let line_end = src.as_bytes()[at..end]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(end, |n| at + n);
    let text = &src[at..line_end];
    let text = if strip_tabs {
        text.trim_start_matches('\t')
    } else {
        text
    };
    (text, line_end)
}

/// Named escapes of `$'...'`.
const ANSI_C_NAMED: [(char, char); 13] = [
    ('a', '\x07'),
    ('b', '\x08'),
    ('e', '\x1b'),
    ('E', '\x1b'),
    ('f', '\x0c'),
    ('n', '\n'),
    ('r', '\r'),
    ('t', '\t'),
    ('v', '\x0b'),
    ('\\', '\\'),
    ('\'', '\''),
    ('"', '"'),
    ('?', '?'),
];

/// The body of a `$'...'` quote as bash reads it, as raw bytes up to a decoded
/// NUL (upstream's `approval/detection/ansi_c.py`).
fn ansi_c_text(body: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find('\\') {
        out.extend_from_slice(&rest.as_bytes()[..at]);
        let (decoded, len) = ansi_c_escape(&rest[at + 1..]);
        match decoded {
            Some(bytes) => out.extend_from_slice(&bytes),
            None => out.extend_from_slice(&rest.as_bytes()[at..at + 1 + len]),
        }
        rest = &rest[at + 1 + len..];
    }
    out.extend_from_slice(rest.as_bytes());
    let nul = out.iter().position(|&b| b == 0).unwrap_or(out.len());
    out.truncate(nul);
    out
}

/// One escape, from the text after its backslash: raw bytes bash writes for it
/// and the source bytes it spans, or `None` when bash keeps the text as written.
fn ansi_c_escape(after: &str) -> (Option<Vec<u8>>, usize) {
    let number = |from: usize, max: usize, radix: u32| {
        let len = after.as_bytes()[from..]
            .iter()
            .take(max)
            .take_while(|b| char::from(**b).is_digit(radix))
            .count();
        (
            u32::from_str_radix(&after[from..from + len], radix).ok(),
            from + len,
        )
    };
    let mut chars = after.chars();
    match chars.next() {
        Some('x') => {
            let (code, len) = number(1, 2, 16);
            (code.map(|b| vec![b as u8]), len)
        }
        Some('0'..='7') => {
            let (code, len) = number(0, 3, 8);
            (code.map(|b| vec![(b & 0xFF) as u8]), len)
        }
        Some('u') => decode_unicode(number(1, 4, 16)),
        Some('U') => decode_unicode(number(1, 8, 16)),
        // bash reads `\c\\` as one escape, both backslashes included; `\c?` is DEL.
        Some('c') if after[1..].starts_with("\\\\") => (Some(vec![0x1C]), 3),
        Some('c') => chars.next().map_or((None, 1), |control| {
            let byte = if control == '?' {
                0x7F
            } else {
                (u32::from(control) & 0x1F) as u8
            };
            (Some(vec![byte]), 1 + control.len_utf8())
        }),
        Some(letter) => (
            ANSI_C_NAMED
                .iter()
                .find(|(name, _)| *name == letter)
                .map(|(_, named)| vec![*named as u8]),
            letter.len_utf8(),
        ),
        None => (None, 0),
    }
}

fn decode_unicode((code, len): (Option<u32>, usize)) -> (Option<Vec<u8>>, usize) {
    let decoded = match code {
        // bash writes nothing for these `\U` codes.
        Some(code) if code >= 0x8000_0000 => Some(Vec::new()),
        // A surrogate or other code past Unicode stays as written.
        code => code
            .and_then(char::from_u32)
            .map(|ch| ch.to_string().into_bytes()),
    };
    (decoded, len)
}
