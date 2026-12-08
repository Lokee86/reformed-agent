//! The simple commands a command runs, one line each, for the hardline and
//! dangerous-command patterns (upstream hermes-agent's wrapper peel, shell
//! `-c` carrier scan and quoted-word pass). It shares the pipe-to-shell
//! lexer, so a word, a quote or a command's end reads the same in both.
//!
//! The patterns still read the raw command; these lines only add matches. A
//! line holds a command's words without its redirections. A quoted word loses
//! its quotes only where the shell passes a command or option word of plain
//! characters (`rm '-rf' /`, `k'ill' -9 '-1'`, `$'\x2drf'` decoded), so data
//! such as `-name 'rm'` or `'-rf /'` keeps them; a program also loses its
//! directory (`/sbin/reboot`). Here-document bodies are not words. Reserved
//! words (`then`, `{`, `!`) and wrappers (`flock x.lock reboot`) before a
//! program give a second line from the program on, for the patterns anchored
//! at a command's start, and a shell's `-c` code (fish's `-C` and
//! `--command` too) is read as a command of its own.
//!
//! Other text the lexer marks opaque keeps its lines, as a misread can only
//! block more; text these lines cannot hold is refused: nesting deeper than
//! the lexer or carrier limits, an opaque reading that may hide a command
//! (a here-document's delimiter or body misplaced, quotes in `"${...}"`),
//! opaque text inside backticks (where bash removes a level of escapes first)
//! and a glob or brace the shell may expand into another program or option
//! (`re{boot,}`, `/sbin/rebo?t`), outside a `case` pattern or an array.
//!
//! Some text is read but its lines may miss a command, so `Lines::ask` names
//! why a person must decide, and the command is not blocked: an expansion in
//! the program, a wrapper's words or a shell's arguments (`"$cmd"`,
//! `$(echo reboot)`, `env -$opts`, `sh -c "$cmd"`), whose text is not known
//! until it runs, and zsh's `-c` code, as its short forms (`for i (1) cmd`,
//! `if [[ c ]] cmd`, `while c { cmd }`) are not modelled. Hardline patterns
//! still match the lines that are read.
//!
//! Out of scope: wrappers outside `WRAPPERS` (`nice`, `timeout`, `xargs`),
//! `su -c` and code a shell reads from a here-document.

mod env_split;
mod wrappers;

use super::lexer::{complete_tokens, Frame, Op, Token, Word};
use super::{CommandName, MAX_CARRIER_DEPTH, PIPE_SHELL_NAMES};
use wrappers::{first_non_reserved, fish_code, program, shell_code};

const TOO_DEEP: &str = "shell code nested too deep to check";
const UNREADABLE: &str = "shell code too nested or ambiguous to check";
const BACKTICKS: &str = "escapes inside backticks too unclear to check";
const EXPANDED: &str = "a glob or brace may expand into another command";
const COMPUTED: &str = "an expansion may name another command";
const ZSH: &str = "zsh code may run commands in forms too unclear to check";

/// The word as the shell passes it when it is a command or option word of
/// plain characters, a command without its directory; else as written.
fn render<'a>(text: &'a str, word: &'a Word, command: bool) -> &'a str {
    let plain = !word.computed
        && !word.value.is_empty()
        && word
            .value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:@%+=,-".contains(c));
    match (plain, command) {
        (true, true) => word
            .value
            .rsplit_once('/')
            .map_or(word.value.as_str(), |(_, name)| name),
        (true, false) if word.value.starts_with('-') => &word.value,
        _ => &text[word.start..word.end],
    }
}

/// One simple command being read in a frame.
#[derive(Default)]
struct Simple<'t> {
    words: Vec<&'t Word>,
    /// The next word is a redirection's target (`Some(true)` for output
    /// redirections whose decoded target is checked), a here-document's
    /// delimiter or a here-string's text (`Some(false)`).
    redirect: Option<bool>,
    /// The frame it is read in; `None` at the top.
    frame: Option<Frame>,
    /// The frame is an array's elements (`a=(*.txt)`), which do not run.
    array: bool,
    /// The frame is true arithmetic (not a subshell fallback), whose words do
    /// not run.
    arith: bool,
    /// The frame is a parenthesised `case` pattern (`case x in (a)`), whose
    /// words do not run.
    case_pattern: bool,
    /// Open `case` constructs in this frame.
    case_depth: usize,
    /// Next `(` in this frame opens a parenthesised `case` pattern (after
    /// `case ... in\n` or `;;` / `;&` / `;;&`).
    expect_case_pat: bool,
}

/// Whether the operator first in `tokens` ends a `case` pattern: a `)`,
/// perhaps after more `|` alternatives.
fn ends_pattern(text: &str, tokens: &[Token]) -> bool {
    tokens
        .chunks(2)
        .find_map(|pair| match pair {
            [Token::Op { op: Op::Pipe, .. }, Token::Word(_)] => None,
            [Token::Op {
                op: Op::Terminator,
                at,
            }, ..] => Some(text[*at..].starts_with(')')),
            _ => Some(false),
        })
        .unwrap_or(false)
}

/// Index of the `Token::Close` matching the `Token::Open` at `open_at`.
fn matching_close(tokens: &[Token], open_at: usize) -> Option<usize> {
    let mut depth = 0usize;
    tokens[open_at..]
        .iter()
        .enumerate()
        .find_map(|(offset, token)| {
            match token {
                Token::Open { .. } => depth += 1,
                Token::Close => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(open_at + offset);
                    }
                }
                _ => {}
            }
            None
        })
}

/// Whether an `Open { arith: true }` at `open_at` stays true arithmetic rather
/// than falling back to subshells (which the lexer marks with `Token::Opaque`
/// immediately after the inner `Token::Close`).
fn is_true_arith(tokens: &[Token], open_at: usize, parent_arith: bool) -> bool {
    let own_ok = |at| {
        matching_close(tokens, at)
            .is_some_and(|close| !matches!(tokens.get(close + 1), Some(Token::Opaque)))
    };
    let is_double = matches!(
        tokens.get(open_at + 1),
        Some(Token::Open {
            frame: Frame::Subshell,
            arith: true,
            ..
        })
    );
    if is_double {
        own_ok(open_at) && own_ok(open_at + 1)
    } else {
        parent_arith && own_ok(open_at)
    }
}

/// Whether the `Op::Redirect` at `at` can write to its target file.
fn is_output_redirect(text: &str, at: usize) -> bool {
    let rest = &text[at..];
    let after_fd = if let Some(after) = rest.strip_prefix('{') {
        after.split_once('}').map_or(rest, |(_, tail)| tail)
    } else {
        rest.trim_start_matches(|c: char| c.is_ascii_digit())
    };
    after_fd.starts_with(['>', '&']) || after_fd.starts_with("<>")
}

/// Whether any word holds an unquoted glob or brace.
fn expands(words: &[&Word]) -> bool {
    words.iter().any(|word| word.pattern)
}

fn starts_keyword(words: &[&Word], keyword: &str) -> bool {
    first_non_reserved(words).is_some_and(|word| !word.quoted && word.value == keyword)
}

/// What `command_lines` read: each simple command, one line each, and the
/// reason a person must decide when the lines may not show every command.
#[derive(Debug, Default)]
pub(in crate::approval) struct Lines {
    pub lines: Vec<String>,
    pub ask: Option<&'static str>,
}

/// Each simple command `command` runs, one line each, or the reason it
/// cannot be read.
pub(in crate::approval) fn command_lines(command: &str) -> Result<Lines, &'static str> {
    let mut out = Lines::default();
    read(command, 0, false, &mut out)?;
    Ok(out)
}

fn read(text: &str, depth: usize, fish: bool, out: &mut Lines) -> Result<(), &'static str> {
    let tokens = complete_tokens(text, fish).ok_or(UNREADABLE)?;
    let mut reader = Reader {
        text,
        tokens: &tokens,
        depth,
        fish,
        out,
    };
    let mut current = Simple::default();
    let mut outer = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Word(word) => reader.handle_word(word, &mut current),
            Token::Op { op, at } => reader.handle_op(index, *op, *at, &mut current)?,
            Token::Open { frame, arith, at } => {
                let open = FrameOpen {
                    frame: *frame,
                    arith: *arith,
                    at: *at,
                };
                let next = reader.open_frame(index, open, &mut current);
                outer.push(std::mem::replace(&mut current, next));
            }
            Token::Close => {
                let inner = std::mem::replace(&mut current, outer.pop().unwrap_or_default());
                reader.close_frame(&mut current, &inner)?;
            }
            Token::Opaque if in_backtick(&current, &outer) => return Err(BACKTICKS),
            Token::Body { .. } | Token::Opaque => {}
        }
    }
    reader.add_command(&current.words, false)
}

fn in_backtick(current: &Simple<'_>, outer: &[Simple<'_>]) -> bool {
    std::iter::once(current)
        .chain(outer)
        .any(|simple| simple.frame == Some(Frame::Backtick))
}

struct FrameOpen {
    frame: Frame,
    arith: bool,
    at: usize,
}

struct Reader<'a> {
    text: &'a str,
    tokens: &'a [Token],
    depth: usize,
    fish: bool,
    out: &'a mut Lines,
}

impl Reader<'_> {
    fn read_carrier(&mut self, code: &str, fish: bool) -> Result<(), &'static str> {
        if self.depth == MAX_CARRIER_DEPTH {
            return Err(TOO_DEEP);
        }
        read(code, self.depth + 1, fish, self.out)
    }

    fn handle_word<'t>(&mut self, word: &'t Word, current: &mut Simple<'t>) {
        match current.redirect.take() {
            Some(true) if word.value.contains(['/', '.']) => {
                self.out.lines.push(format!(">{}", word.value));
            }
            Some(_) => {}
            None => {
                if !word.quoted
                    && word.value == "esac"
                    && current.case_depth > 0
                    && first_non_reserved(&current.words).is_none()
                {
                    current.case_depth -= 1;
                    current.expect_case_pat = false;
                }
                current.words.push(word);
            }
        }
    }

    fn handle_op(
        &mut self,
        index: usize,
        op: Op,
        at: usize,
        current: &mut Simple<'_>,
    ) -> Result<(), &'static str> {
        if !matches!(op, Op::Pipe | Op::Terminator) {
            current.redirect = Some(op == Op::Redirect && is_output_redirect(self.text, at));
            return Ok(());
        }
        current.redirect = None;
        let words = std::mem::take(&mut current.words);
        let pat_end = ends_pattern(self.text, &self.tokens[index..]);
        if !self.fish {
            if starts_keyword(&words, "case") {
                current.case_depth += 1;
                current.expect_case_pat = !pat_end && op == Op::Terminator;
            } else if op == Op::Terminator
                && current.case_depth > 0
                && (self.text[at..].starts_with(";;") || self.text[at..].starts_with(";&"))
            {
                current.expect_case_pat = true;
            } else if !words.is_empty() || pat_end {
                current.expect_case_pat = false;
            }
        }
        let data = current.array || current.arith || current.case_pattern || pat_end;
        self.add_command(&words, data)
    }

    fn open_frame<'t>(
        &self,
        index: usize,
        open: FrameOpen,
        current: &mut Simple<'t>,
    ) -> Simple<'t> {
        let starts_case = !self.fish
            && open.frame == Frame::Subshell
            && !open.arith
            && starts_keyword(&current.words, "case");
        if starts_case {
            current.case_depth += 1;
        }
        let case_pattern = starts_case
            || (!self.fish
                && open.frame == Frame::Subshell
                && !open.arith
                && current.expect_case_pat);
        if case_pattern {
            current.expect_case_pat = false;
        }
        Simple {
            frame: Some(open.frame),
            array: !self.fish
                && open.frame == Frame::Subshell
                && self.text[..open.at].ends_with('='),
            arith: open.arith && is_true_arith(self.tokens, index, current.arith),
            case_pattern,
            ..Simple::default()
        }
    }

    fn close_frame(
        &mut self,
        current: &mut Simple<'_>,
        inner: &Simple<'_>,
    ) -> Result<(), &'static str> {
        if inner.frame == Some(Frame::Subshell)
            && (inner.words.is_empty()
                || inner.case_pattern
                || (!inner.array && starts_keyword(&current.words, "for")))
        {
            // `f()`, `case ... in (pat)` or `for ((...))`: clear the header so
            // the body starts a fresh command.
            current.words.clear();
        }
        self.add_command(
            &inner.words,
            inner.array || inner.arith || inner.case_pattern,
        )
    }

    /// Adds one simple command's lines: its words, then its words from the
    /// program on when reserved words, wrappers or assignments come first. A
    /// shell's `-c` code, `eval`'s joined words and wrapper carriers (`env -S`,
    /// `flock -c`) are read in turn. `data`: the words are a `case` pattern, an
    /// array's elements or arithmetic, which the shell does not run.
    fn add_command(&mut self, words: &[&Word], data: bool) -> Result<(), &'static str> {
        if data || words.is_empty() {
            return Ok(());
        }
        let mut commands = Vec::new();
        let result = program(self.text, words, &mut commands)?;
        let end = result.check_end;
        let first = commands.first().copied().unwrap_or(end);
        if expands(&words[first..end]) {
            return Err(EXPANDED);
        }
        if words[first..end].iter().any(|word| word.computed) {
            self.out.ask.get_or_insert(COMPUTED);
        }
        let line = |from: usize| {
            words[from..]
                .iter()
                .zip(from..)
                .map(|(word, at)| render(self.text, word, commands.contains(&at)))
                .collect::<Vec<_>>()
                .join(" ")
        };
        self.out.lines.push(line(0));
        for code in &result.carrier {
            self.read_carrier(code, false)?;
        }
        let Some(at) = result.start else {
            return Ok(());
        };
        if at > 0 {
            self.out.lines.push(line(at));
        }
        let word = words[at];
        let name = CommandName::new(&self.text[word.start..word.end], &word.value);
        if name.is(&["eval"]) {
            return self.scan_eval(&words[at + 1..]);
        }
        if name.is(PIPE_SHELL_NAMES) {
            return self.scan_shell(&name, &words[at + 1..]);
        }
        Ok(())
    }

    fn scan_eval(&mut self, args: &[&Word]) -> Result<(), &'static str> {
        if expands(args) {
            return Err(EXPANDED);
        }
        if args.iter().any(|word| word.computed) {
            self.out.ask.get_or_insert(COMPUTED);
        }
        let code_words = match args.first() {
            Some(first) if first.value == "--" => &args[1..],
            _ => args,
        };
        let joined = code_words
            .iter()
            .map(|word| word.value.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.is_empty() {
            self.read_carrier(&joined, self.fish)?;
        }
        Ok(())
    }

    fn scan_shell(&mut self, name: &CommandName, args: &[&Word]) -> Result<(), &'static str> {
        let is_fish = name.is(&["fish"]);
        let (codes, check_end) = if is_fish {
            fish_code(args)
        } else {
            let (code, check_end) = shell_code(args);
            (code.into_iter().collect(), check_end)
        };
        if expands(&args[..check_end]) {
            return Err(EXPANDED);
        }
        // An expansion may be the code itself (`sh -c "$cmd"`) or options that
        // carry it (`sh $opts`), whose text is not known until the shell runs. A
        // word that starts with a process substitution names a file instead
        // (`bash <(curl ...)`), which the patterns ask about.
        if args
            .iter()
            .any(|word| word.computed && !self.text[word.start..].starts_with(['<', '>']))
        {
            self.out.ask.get_or_insert(COMPUTED);
        }
        // zsh's short forms (`for i (1) cmd`, `if [[ c ]] cmd`, `while c { cmd }`)
        // run commands that this bash reading does not find.
        if name.is(&["zsh"]) && !codes.is_empty() {
            self.out.ask.get_or_insert(ZSH);
        }
        for code in codes {
            self.read_carrier(code, is_fish)?;
        }
        Ok(())
    }
}
