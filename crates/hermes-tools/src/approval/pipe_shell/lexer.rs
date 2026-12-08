//! A bash lexer for the pipe-to-shell check: one left-to-right pass that
//! turns a command into words, operators and nested frames (`$(...)`,
//! backticks, `<(...)`, `>(...)`, subshells and here-document bodies), so
//! every rule reads a word, a quote or a command's end the same way.
//!
//! A frame's inner tokens come before the word that holds it. Constructs
//! whose reading differs between bash versions, or that the lexer does not
//! model, emit [`Token::Opaque`]; nesting past [`MAX_DEPTH`] stops the scan.

mod quotes;

/// Frames nested deeper than this stop the scan with [`Token::Opaque`].
pub(super) const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Frame {
    /// `$(...)`; with `arith`, the outer frame of `$((...))`.
    Command,
    Backtick,
    /// `<(...)`.
    ProcessIn,
    /// `>(...)`.
    ProcessOut,
    /// `(...)`; with `arith`, a frame of `((...))` or `$((...))`.
    Subshell,
    /// A here-document body, in the order of the `<<` operators. A literal
    /// body (quoted delimiter) holds only its [`Token::Body`].
    HereDoc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    /// `|` or `|&`.
    Pipe,
    /// `;`, `&`, `&&`, `||`, a newline, `;;`, `;&`, `;;&` or a `)` that
    /// closes nothing.
    Terminator,
    /// A redirection other than a here-document or here-string; the next
    /// word is its target.
    Redirect,
    /// `<<` or `<<-`; the next word is the delimiter.
    HereDoc,
    /// `<<<`; the next word is the text given as stdin.
    HereString,
}

#[derive(Debug)]
pub(super) struct Word {
    pub start: usize,
    pub end: usize,
    /// The word with one level of quoting removed. Text of expansions is
    /// left out, so the value is exact only when `computed` is false.
    pub value: String,
    /// Holds an expansion: `$name`, `${...}`, `$(...)`, backticks, a process
    /// substitution, or `$'...'` with a backslash (unless decoded).
    pub computed: bool,
    /// Holds a quote or a backslash, so it cannot be a reserved word.
    pub quoted: bool,
    /// Holds an unquoted `*`, `?`, `[` or `{`, which the shell may expand into
    /// other words (`re{boot,}`, `rebo?t`); `[`, `[[` and `{` alone are words
    /// of their own.
    pub pattern: bool,
}

#[derive(Debug)]
pub(super) enum Token {
    Word(Word),
    Op {
        op: Op,
        at: usize,
    },
    Open {
        frame: Frame,
        arith: bool,
        at: usize,
    },
    /// The text of a here-document body, last in its frame. `computed`:
    /// the body is unquoted and holds an expansion or a backslash, so the
    /// text a command reads differs from `start..end`. `operator`: where
    /// its `<<` is.
    Body {
        start: usize,
        end: usize,
        computed: bool,
        operator: usize,
    },
    Close,
    Opaque,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Input,
    Paren,
    Backtick,
}

struct HereDoc {
    delimiter: String,
    literal: bool,
    strip_tabs: bool,
    /// Where its `<<` is.
    operator: usize,
    /// Frame depth of its `<<`.
    depth: usize,
}

pub(super) fn tokens(src: &str) -> Vec<Token> {
    lex(src, false, false).tokens
}

/// The tokens with `$'...'` quotes decoded (not `computed`), or `None` when
/// nesting past [`MAX_DEPTH`] stopped the scan or an opaque reading may hide
/// a command. `fish` enables fish's `\'` and `\\` escapes inside single quotes.
pub(super) fn complete_tokens(src: &str, fish: bool) -> Option<Vec<Token>> {
    let lexer = lex(src, true, fish);
    (!lexer.stop && !lexer.hidden).then_some(lexer.tokens)
}

fn lex(src: &str, decode: bool, fish: bool) -> Lexer<'_> {
    let mut lexer = Lexer {
        src,
        bytes: src.as_bytes(),
        pos: 0,
        end: src.len(),
        depth: 0,
        backticks: 0,
        double_backticks: 0,
        tokens: Vec::new(),
        pending: Vec::new(),
        delimiter: None,
        stop: false,
        hidden: false,
        decode,
        fish,
        after_pipe: false,
        arith_head: false,
    };
    lexer.list(End::Input, false);
    lexer
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    /// Where the current text ends: the input, or a here-document body.
    end: usize,
    depth: usize,
    /// Backtick frames open around the current position.
    backticks: usize,
    /// Backtick frames opened inside double quotes around the current position.
    double_backticks: usize,
    tokens: Vec<Token>,
    pending: Vec<HereDoc>,
    /// After `<<` (`true` for `<<-`) at the given offset: the next word is
    /// a delimiter.
    delimiter: Option<(bool, usize)>,
    stop: bool,
    /// An opaque reading may hide a command from the tokens.
    hidden: bool,
    /// Decode `$'...'` quotes into the word's value.
    decode: bool,
    /// Fish single-quote escapes (`\'`, `\\`).
    fish: bool,
    /// The last operator was a pipe: a newline after it continues the
    /// pipeline (`curl x |` newline `bash`).
    after_pipe: bool,
    /// The next `(` is the inner one of `((` or `$((`.
    arith_head: bool,
}

/// A word being built.
#[derive(Default)]
struct Builder {
    value: Vec<u8>,
    computed: bool,
    quoted: bool,
    pattern: bool,
    /// Inside `${...}`, whose text is not part of the value.
    muted: usize,
}

impl Builder {
    fn push(&mut self, bytes: &[u8]) {
        if self.muted == 0 {
            self.value.extend_from_slice(bytes);
        }
    }
}

impl Lexer<'_> {
    fn peek(&self) -> Option<u8> {
        self.peek_at(0)
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes[..self.end].get(self.pos + offset).copied()
    }

    fn starts_with(&self, text: &str) -> bool {
        self.bytes[self.pos..self.end].starts_with(text.as_bytes())
    }

    /// The byte length of the character at `pos`.
    fn char_len(&self) -> usize {
        self.src[self.pos..]
            .chars()
            .next()
            .map_or(1, char::len_utf8)
    }

    fn opaque(&mut self) {
        self.tokens.push(Token::Opaque);
    }

    fn op(&mut self, op: Op, at: usize, len: usize) {
        self.pos = at + len;
        self.after_pipe = op == Op::Pipe;
        self.tokens.push(Token::Op { op, at });
    }

    /// A command list up to `end`: the input, a `)` or a backtick.
    fn list(&mut self, end: End, arith: bool) {
        while !self.stop {
            self.skip_spaces();
            let at = self.pos;
            let Some(b) = self.peek() else { return };
            if (b == b')' && end == End::Paren) || (b == b'`' && end == End::Backtick) {
                self.pos += 1;
                return;
            }
            self.list_item(b, at, end, arith);
        }
    }

    fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) || self.starts_with("\\\n") {
            self.pos += if self.peek() == Some(b'\\') { 2 } else { 1 };
        }
    }

    fn list_item(&mut self, b: u8, at: usize, end: End, arith: bool) {
        match b {
            b'\n' => self.list_newline(at),
            b'#' if !arith => {
                while self.peek().is_some_and(|b| b != b'\n') {
                    self.pos += 1;
                }
            }
            b')' | b';' | b'&' | b'|' => self.list_operator(b, at, arith),
            b'(' => self.list_subshell(at, arith),
            b'<' | b'>' if !arith && self.peek_at(1) != Some(b'(') => self.redirect(at),
            _ if !arith && self.descriptor_len() > 0 => {
                self.pos += self.descriptor_len();
                self.redirect(at);
            }
            _ => self.word(end, arith),
        }
    }

    fn list_newline(&mut self, at: usize) {
        if self.after_pipe {
            self.pos += 1;
        } else {
            self.op(Op::Terminator, at, 1);
        }
        self.here_documents();
    }

    fn list_operator(&mut self, b: u8, at: usize, arith: bool) {
        match b {
            b')' => self.op(Op::Terminator, at, 1),
            b';' => {
                let len = [";;&", ";;", ";&"]
                    .iter()
                    .find(|s| self.starts_with(s))
                    .map_or(1, |s| s.len());
                self.op(Op::Terminator, at, len);
            }
            b'&' if self.starts_with("&&") => self.op(Op::Terminator, at, 2),
            b'&' if self.peek_at(1) == Some(b'>') && !arith => {
                let len = if self.starts_with("&>>") { 3 } else { 2 };
                self.op(Op::Redirect, at, len);
            }
            b'&' => self.op(Op::Terminator, at, 1),
            b'|' if self.starts_with("||") => self.op(Op::Terminator, at, 2),
            _ => {
                let len = if self.starts_with("|&") { 2 } else { 1 };
                self.op(Op::Pipe, at, len);
            }
        }
    }

    fn list_subshell(&mut self, at: usize, arith: bool) {
        self.pos += 1;
        let head = std::mem::take(&mut self.arith_head);
        let double = self.peek() == Some(b'(');
        self.arith_head = double;
        self.frame(Frame::Subshell, arith || double, at, End::Paren);
        if head && self.peek() != Some(b')') {
            // Not `))`: bash reads the text as a subshell after all, where
            // `$SHELL` and `>` mean what they say.
            self.opaque();
        }
    }

    /// The length of a redirection's descriptor at `pos` (`2` in `2>`,
    /// `{fd}` in `{fd}>`), or 0.
    fn descriptor_len(&self) -> usize {
        let rest = &self.bytes[self.pos..self.end];
        let len = if rest.first() == Some(&b'{') {
            let name = rest[1..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count();
            if name > 0 && rest.get(1 + name) == Some(&b'}') {
                name + 2
            } else {
                0
            }
        } else {
            rest.iter().take_while(|b| b.is_ascii_digit()).count()
        };
        let op = rest.get(len);
        if len > 0 && matches!(op, Some(b'<' | b'>')) && rest.get(len + 1) != Some(&b'(') {
            len
        } else {
            0
        }
    }

    /// A redirection operator at `pos` (after any descriptor).
    fn redirect(&mut self, at: usize) {
        const OPS: [(&str, Op); 8] = [
            ("<<<", Op::HereString),
            ("<<-", Op::HereDoc),
            ("<<", Op::HereDoc),
            ("<>", Op::Redirect),
            ("<&", Op::Redirect),
            (">>", Op::Redirect),
            (">|", Op::Redirect),
            (">&", Op::Redirect),
        ];
        let (len, op) = OPS
            .iter()
            .find(|(text, _)| self.starts_with(text))
            .map_or((1, Op::Redirect), |(text, op)| (text.len(), *op));
        if op == Op::HereDoc {
            self.delimiter = Some((len == 3, at));
        }
        self.pos += len;
        self.after_pipe = false;
        self.tokens.push(Token::Op { op, at });
    }

    fn frame(&mut self, frame: Frame, arith: bool, at: usize, end: End) {
        if self.depth >= MAX_DEPTH {
            self.opaque();
            self.stop = true;
            return;
        }
        self.depth += 1;
        self.after_pipe = false;
        self.tokens.push(Token::Open { frame, arith, at });
        if end == End::Backtick {
            self.backticks += 1;
            self.list(end, arith);
            self.backticks -= 1;
        } else {
            self.list(end, arith);
        }
        self.tokens.push(Token::Close);
        self.depth -= 1;
    }

    /// One word, which may hold quotes and nested frames.
    fn word(&mut self, end: End, arith: bool) {
        let start = self.pos;
        let mut word = Builder::default();
        while !self.stop && self.word_step(&mut word, end, arith) {}
        if self.pos == start {
            // Nothing a word can hold: skip the byte so the scan advances.
            self.pos += self.char_len();
            return;
        }
        let value = String::from_utf8_lossy(&word.value).into_owned();
        if let Some((strip_tabs, operator)) = self.delimiter.take() {
            self.record_delimiter(start, &value, word.quoted, strip_tabs, operator);
        }
        self.after_pipe = false;
        self.tokens.push(Token::Word(Word {
            start,
            end: self.pos,
            value,
            computed: word.computed,
            quoted: word.quoted,
            pattern: word.pattern && !matches!(&self.src[start..self.pos], "[" | "[[" | "{"),
        }));
    }

    /// Consumes one piece of a word; returns `false` at a word boundary.
    fn word_step(&mut self, word: &mut Builder, end: End, arith: bool) -> bool {
        let Some(b) = self.peek() else { return false };
        match b {
            b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' => return false,
            b'`' if end == End::Backtick => return false,
            b'<' | b'>' if self.peek_at(1) == Some(b'(') => self.process_sub(b, word),
            b'<' | b'>' if !arith => return false,
            b'\\' => self.escape(word, false),
            b'\'' => self.single_quote(word),
            b'"' => self.double_quote(word),
            b'$' => self.dollar(word, false),
            b'`' if !self.fish => self.backtick(word, false),
            _ => {
                let len = self.char_len();
                word.pattern |= matches!(b, b'*' | b'?' | b'[' | b'{');
                word.push(&self.bytes[self.pos..self.pos + len]);
                self.pos += len;
            }
        }
        true
    }

    fn process_sub(&mut self, b: u8, word: &mut Builder) {
        let frame = if b == b'<' {
            Frame::ProcessIn
        } else {
            Frame::ProcessOut
        };
        let at = self.pos;
        self.pos += 2;
        word.computed = true;
        self.frame(frame, false, at, End::Paren);
    }

    fn record_delimiter(
        &mut self,
        start: usize,
        value: &str,
        quoted: bool,
        strip_tabs: bool,
        operator: usize,
    ) {
        if self.src[start..self.pos].contains(['$', '`']) {
            // bash ends the body at the delimiter's text unexpanded, which
            // `value` does not hold.
            self.opaque();
            self.hidden = true;
        }
        self.pending.push(HereDoc {
            delimiter: value.to_string(),
            literal: quoted,
            strip_tabs,
            operator,
            depth: self.depth,
        });
    }
}
