//! The POSIX `shlex` reading: physical and logical lines, tokens (quotes, escapes, `#`
//! comments, control operators as their own tokens) and command segments.

const CONTROL_CHARS: &str = ";&|()";
const SHELL_WHITESPACE: &str = " \t\r\n";

/// Lines as Python's `str.splitlines` cuts them (CR, LF, CRLF and the other Unicode breaks).
pub(in crate::lifecycle_guard) fn physical_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if !matches!(
            ch,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            continue;
        }
        lines.push(&text[start..at]);
        start = at + ch.len_utf8();
        if ch == '\r' && chars.peek().is_some_and(|&(_, next)| next == '\n') {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Split on newlines outside quotes (a quoted newline is data, not a separator); honours escapes.
fn split_logical_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let (mut in_single, mut in_double, mut escape) = (false, false, false);
    for ch in text.chars() {
        if escape {
            escape = false;
        } else if ch == '\\' {
            escape = true;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\n' && !in_single && !in_double {
            lines.push(std::mem::take(&mut current));
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

#[derive(Clone, Copy, PartialEq)]
enum Lex {
    Space,
    Word,
    Punct,
    Quote(char),
    Escape(Option<char>),
}

/// POSIX-tokenize one shell line as Python's `shlex` does with control operators as punctuation,
/// `whitespace_split` and `#` comments. `Err` on an unbalanced quote or a trailing escape.
pub(in crate::lifecycle_guard) fn shlex_tokens(line: &str) -> Result<Vec<String>, ()> {
    let mut chars = line.chars();
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    let mut state = Lex::Space;
    let emit = |token: &mut String, quoted: &mut bool, tokens: &mut Vec<String>| {
        if !token.is_empty() || *quoted {
            tokens.push(std::mem::take(token));
        }
        *quoted = false;
    };
    loop {
        let Some(ch) = chars.next() else {
            if matches!(state, Lex::Quote(_) | Lex::Escape(_)) {
                return Err(());
            }
            emit(&mut token, &mut quoted, &mut tokens);
            return Ok(tokens);
        };
        // An operator run ends at the first other character, which then starts afresh.
        if state == Lex::Punct && !CONTROL_CHARS.contains(ch) {
            emit(&mut token, &mut quoted, &mut tokens);
            state = Lex::Space;
        }
        match state {
            Lex::Quote(quote) => {
                quoted = true;
                if ch == quote {
                    state = Lex::Word;
                } else if quote == '"' && ch == '\\' {
                    state = Lex::Escape(Some(quote));
                } else {
                    token.push(ch);
                }
            }
            Lex::Escape(inside) => {
                if inside.is_some_and(|quote| ch != '\\' && ch != quote) {
                    token.push('\\');
                }
                token.push(ch);
                state = inside.map_or(Lex::Word, Lex::Quote);
            }
            _ if SHELL_WHITESPACE.contains(ch) => {
                emit(&mut token, &mut quoted, &mut tokens);
                state = Lex::Space;
            }
            _ if ch == '#' => {
                emit(&mut token, &mut quoted, &mut tokens);
                chars.find(|&c| c == '\n');
                state = Lex::Space;
            }
            Lex::Punct => token.push(ch),
            _ if ch == '\'' || ch == '"' => state = Lex::Quote(ch),
            _ if ch == '\\' => state = Lex::Escape(None),
            _ if CONTROL_CHARS.contains(ch) => {
                emit(&mut token, &mut quoted, &mut tokens);
                token.push(ch);
                state = Lex::Punct;
            }
            _ => {
                token.push(ch);
                state = Lex::Word;
            }
        }
    }
}

/// Non-empty runs of `tokens` between control operators; with `keep_controls` each operator is
/// also its own segment, so the line can be rebuilt in order.
pub(in crate::lifecycle_guard) fn split_segments(
    tokens: Vec<String>,
    keep_controls: bool,
) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    let mut segment = Vec::new();
    for token in tokens {
        if !token.is_empty() && token.chars().all(|ch| CONTROL_CHARS.contains(ch)) {
            if !segment.is_empty() {
                segments.push(std::mem::take(&mut segment));
            }
            if keep_controls {
                segments.push(vec![token]);
            }
            continue;
        }
        segment.push(token);
    }
    if !segment.is_empty() {
        segments.push(segment);
    }
    segments
}

/// Shell-tokenized command segments per logical line; a line the tokenizer rejects falls back to
/// per-physical-line tokenizing.
pub(in crate::lifecycle_guard) fn command_segments(command: &str) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    for line in split_logical_lines(&command.replace("\\\n", "")) {
        match shlex_tokens(&line) {
            Ok(tokens) => segments.extend(split_segments(tokens, false)),
            Err(()) => {
                for physical in physical_lines(&line) {
                    if let Ok(tokens) = shlex_tokens(physical) {
                        segments.extend(split_segments(tokens, false));
                    }
                }
            }
        }
    }
    segments
}
