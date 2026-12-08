use super::super::lexer::Word;
use super::super::{is_assignment, CommandName};
use super::env_split::format_env_carrier;

/// Unquoted words that may come before a command's program: bash's reserved
/// words, fish's `and`, `or`, `not` and `begin`, and zsh's precommand
/// modifiers.
const RESERVED: &[&str] = &[
    "{",
    "if",
    "while",
    "until",
    "then",
    "do",
    "else",
    "elif",
    "!",
    "coproc",
    "function",
    "and",
    "or",
    "not",
    "begin",
    "noglob",
    "nocorrect",
    "-",
];

/// A wrapper that runs its trailing words as a command.
pub(super) struct Wrapper {
    pub(super) name: &'static str,
    /// Short and long options that take the next word as their value.
    short: &'static str,
    long: &'static [&'static str],
    /// Options after which no program runs: a lookup (`sudo -l`) or a reattach
    /// (`screen -r name`).
    query_short: &'static str,
    query_long: &'static [&'static str],
    /// Options whose value is a command string (`env -S`, `flock -c`).
    code_short: &'static str,
    code_long: &'static [&'static str],
    /// Words read before the program: flock's lock file.
    positionals: usize,
}

// A macro, not a `const fn`: only the compiler evaluates it, so it leaves no
// runtime code that coverage would count as never run.
macro_rules! bare {
    ($name:literal) => {
        Wrapper {
            name: $name,
            short: "",
            long: &[],
            query_short: "",
            query_long: &[],
            code_short: "",
            code_long: &[],
            positionals: 0,
        }
    };
}

const WRAPPERS: &[Wrapper] = &[
    Wrapper {
        short: "ughpUDRTacrtC",
        long: &[
            "user",
            "group",
            "host",
            "prompt",
            "chdir",
            "auth-type",
            "login-class",
            "role",
            "type",
            "chroot",
            "command-timeout",
            "other-user",
            "close-from",
        ],
        query_short: "lvK",
        query_long: &["list", "validate", "remove-timestamp"],
        ..bare!("sudo")
    },
    Wrapper {
        short: "uCa",
        long: &["unset", "chdir", "argv0"],
        code_short: "S",
        code_long: &["split-string"],
        ..bare!("env")
    },
    Wrapper {
        short: "a",
        ..bare!("exec")
    },
    Wrapper {
        short: "auC",
        ..bare!("doas")
    },
    Wrapper {
        query_short: "vV",
        ..bare!("command")
    },
    bare!("builtin"),
    bare!("nohup"),
    bare!("setsid"),
    bare!("unbuffer"),
    // bash's `time` keyword (`time -p`) and GNU time (`/usr/bin/time -o f`).
    Wrapper {
        short: "fo",
        long: &["format", "output"],
        ..bare!("time")
    },
    Wrapper {
        short: "po",
        long: &["pid", "output"],
        ..bare!("prlimit")
    },
    Wrapper {
        short: "wE",
        long: &["wait", "timeout", "conflict-exit-code"],
        code_short: "c",
        code_long: &["command"],
        positionals: 1,
        ..bare!("flock")
    },
    // zsh's `repeat N cmd`.
    Wrapper {
        positionals: 1,
        ..bare!("repeat")
    },
    Wrapper {
        short: "ScehpstT",
        query_short: "rx",
        ..bare!("screen")
    },
];

/// Outcome of scanning a wrapper's options and positionals.
pub(super) struct ProgramResult {
    /// Index of the program word, or `None` when a wrapper stopped or emitted
    /// carrier code instead.
    pub(super) start: Option<usize>,
    /// Exclusive upper bound of words to check for globs/braces and expansions
    /// on this simple command.
    pub(super) check_end: usize,
    /// Carrier command strings produced by `env -S` or `flock -c`.
    pub(super) carrier: Vec<String>,
}

fn long_prefix(list: &[&str], name: &str) -> bool {
    !name.is_empty() && list.iter().any(|opt| opt.starts_with(name))
}

impl Wrapper {
    /// Scans this wrapper's options and positionals from `at`.
    fn scan(
        &self,
        text: &str,
        words: &[&Word],
        mut at: usize,
        carrier: &mut Vec<String>,
    ) -> Result<Result<usize, usize>, &'static str> {
        let mut positionals = self.positionals;
        let mut end_options = false;
        while let Some(word) = words.get(at) {
            if !end_options {
                let flag = word.value.strip_prefix('-');
                match flag.filter(|flag| !flag.is_empty() || self.name == "env") {
                    Some("-") => {
                        end_options = true;
                        at += 1;
                        continue;
                    }
                    Some(flag) => {
                        let Some((skip, code)) = self.option(flag, words.get(at + 1).copied())
                        else {
                            return Ok(Err(words.len()));
                        };
                        if let Some(code) = code {
                            let code_end = at + 1 + skip;
                            carrier.push(self.carrier_code(text, code, &words[code_end..])?);
                            return Ok(Err(code_end));
                        }
                        at += 1 + skip;
                        continue;
                    }
                    None => {}
                }
            }
            if positionals > 0 {
                positionals -= 1;
                at += 1;
            } else if self.name == "env" && word.value.contains('=') {
                at += 1;
            } else {
                break;
            }
        }
        Ok(Ok(at))
    }

    /// Formats carrier code: `env -S <code> <rest...>` splits `<code>` per GNU
    /// `env -S` rules and prepends it before trailing operands under `env`,
    /// while `flock -c <code>` runs `<code>` directly.
    fn carrier_code(&self, text: &str, code: &str, rest: &[&Word]) -> Result<String, &'static str> {
        if self.name != "env" {
            return Ok(code.to_string());
        }
        format_env_carrier(code, rest.iter().map(|word| &text[word.start..word.end]))
    }

    /// How many words option `-<flag>` takes after it and any carrier code it
    /// carries; `None` when it makes the wrapper run nothing.
    fn option<'w>(
        &self,
        flag: &'w str,
        next: Option<&'w Word>,
    ) -> Option<(usize, Option<&'w str>)> {
        if let Some(long) = flag.strip_prefix('-') {
            return self.long_option(long, next);
        }
        if self.name == "screen" && screen_lists(flag, self.short) {
            return None;
        }
        for (at, letter) in flag.char_indices() {
            if self.query_short.contains(letter) {
                return None;
            }
            if self.code_short.contains(letter) {
                let rest = &flag[at + letter.len_utf8()..];
                let code = if rest.is_empty() {
                    next.map(|word| word.value.as_str())?
                } else {
                    rest
                };
                return Some((usize::from(rest.is_empty()), Some(code)));
            }
            if self.short.contains(letter) {
                return Some((usize::from(at + letter.len_utf8() == flag.len()), None));
            }
        }
        Some((0, None))
    }

    fn long_option<'w>(
        &self,
        long: &'w str,
        next: Option<&'w Word>,
    ) -> Option<(usize, Option<&'w str>)> {
        let (name, attached) = long
            .split_once('=')
            .map_or((long, None), |(name, val)| (name, Some(val)));
        if long_prefix(self.query_long, name) {
            return None;
        }
        if long_prefix(self.code_long, name) {
            let code = attached.or_else(|| next.map(|word| word.value.as_str()))?;
            return Some((usize::from(attached.is_none()), Some(code)));
        }
        let valued = attached.is_none() && long_prefix(self.long, name);
        Some((usize::from(valued), None))
    }
}

/// screen's list modes (`-ls`, `-list`, `-dls`, `-wipe`) read the next word as
/// a session filter: an `l` then `s` or `i`, before any valued letter.
fn screen_lists(flag: &str, valued: &str) -> bool {
    let end = flag
        .find(|letter: char| valued.contains(letter))
        .unwrap_or(flag.len());
    flag == "wipe"
        || (flag.chars().all(|letter| letter.is_ascii_alphabetic())
            && flag
                .match_indices('l')
                .any(|(at, _)| at < end && flag[at + 1..].starts_with(['s', 'i'])))
}

/// The code word of a shell's `-c` and how many leading words of `args` are
/// shell options or the first operand (script or `-c` code), not arguments
/// passed to the script.
pub(super) fn shell_code<'w>(args: &[&'w Word]) -> (Option<&'w str>, usize) {
    let (mut at, mut code, mut stdin) = (0, false, false);
    while let Some(value) = args.get(at).map(|word| word.value.as_str()) {
        let Some(letters) = value.strip_prefix(['-', '+']) else {
            break;
        };
        at += 1;
        if value == "--" {
            break;
        }
        if letters.starts_with('-') {
            at += usize::from(matches!(value, "--rcfile" | "--init-file"));
        } else {
            code |= letters.contains('c');
            if letters.contains('s') {
                stdin = value.starts_with('-');
            }
            at += letters.matches(['o', 'O']).count();
        }
    }
    let check_end = if code || !stdin {
        (at + 1).min(args.len())
    } else {
        at.min(args.len())
    };
    let script = args
        .get(at)
        .copied()
        .filter(|_| code)
        .map(|word| word.value.as_str());
    (script, check_end)
}

const FISH_VALUED_SHORT: &str = "pdof";
const FISH_VALUED_LONG: &[&str] = &[
    "profile",
    "profile-startup",
    "debug",
    "debug-output",
    "features",
];
const FISH_CODE_LONG: &[&str] = &["command", "init-command"];

/// fish's code and how many leading words of `args` are options or the script
/// operand: the value of each short bundle holding `c` or `C` (the rest of the
/// word, else the next word) and of each `--command` or `--init-command`,
/// abbreviated as getopt allows (after `=`, else the next word).
pub(super) fn fish_code<'w>(args: &[&'w Word]) -> (Vec<&'w str>, usize) {
    let mut codes = Vec::new();
    let mut at = 0;
    while let Some(word) = args.get(at) {
        if word.value == "--" {
            let extra = if codes.is_empty() { 2 } else { 1 };
            at = (at + extra).min(args.len());
            break;
        }
        let next = args.get(at + 1).copied().map(|next| next.value.as_str());
        if let Some(long) = word.value.strip_prefix("--") {
            at += fish_long_opt(long, next, &mut codes);
        } else if let Some(letters) = word.value.strip_prefix('-') {
            at += fish_short_opt(letters, next, &mut codes);
        } else {
            at += usize::from(codes.is_empty());
            break;
        }
    }
    (codes, at.min(args.len()))
}

fn fish_long_opt<'w>(long: &'w str, next: Option<&'w str>, codes: &mut Vec<&'w str>) -> usize {
    let (name, attached) = long
        .split_once('=')
        .map_or((long, None), |(name, code)| (name, Some(code)));
    if long_prefix(FISH_CODE_LONG, name) {
        if let Some(code) = attached.or(next) {
            codes.push(code);
        }
        return 1 + usize::from(attached.is_none());
    }
    1 + usize::from(attached.is_none() && long_prefix(FISH_VALUED_LONG, name))
}

fn fish_short_opt<'w>(letters: &'w str, next: Option<&'w str>, codes: &mut Vec<&'w str>) -> usize {
    for (pos, letter) in letters.char_indices() {
        let rest = &letters[pos + letter.len_utf8()..];
        if matches!(letter, 'c' | 'C') {
            if let Some(code) = Some(rest).filter(|rest| !rest.is_empty()).or(next) {
                codes.push(code);
            }
            return 1 + usize::from(rest.is_empty());
        }
        if FISH_VALUED_SHORT.contains(letter) {
            return 1 + usize::from(rest.is_empty());
        }
    }
    1
}

pub(super) fn reserved(word: &Word) -> bool {
    !word.quoted && RESERVED.contains(&word.value.as_str())
}

pub(super) fn first_non_reserved<'a>(words: &[&'a Word]) -> Option<&'a Word> {
    words.iter().copied().find(|word| !reserved(word))
}

/// Scans `words` past assignments, reserved words and wrappers, recording each
/// wrapper's and the program's index in `commands`.
pub(super) fn program(
    text: &str,
    words: &[&Word],
    commands: &mut Vec<usize>,
) -> Result<ProgramResult, &'static str> {
    let mut at = 0;
    let mut carrier = Vec::new();
    loop {
        let Some(word) = words.get(at) else {
            return Ok(ProgramResult {
                start: None,
                check_end: words.len(),
                carrier,
            });
        };
        let raw = &text[word.start..word.end];
        if is_assignment(raw) || reserved(word) {
            let compound = words.get(at + 2).copied().is_some_and(reserved);
            let named = word.value == "function" || (word.value == "coproc" && compound);
            at += 1 + usize::from(named);
            continue;
        }
        commands.push(at);
        let name = CommandName::new(raw, &word.value);
        match WRAPPERS.iter().find(|wrapper| name.is(&[wrapper.name])) {
            Some(wrapper) => match wrapper.scan(text, words, at + 1, &mut carrier)? {
                Ok(next) => at = next,
                Err(check_end) => {
                    return Ok(ProgramResult {
                        start: None,
                        check_end,
                        carrier,
                    });
                }
            },
            None => {
                return Ok(ProgramResult {
                    start: Some(at),
                    check_end: at + 1,
                    carrier,
                });
            }
        }
    }
}
