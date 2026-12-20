//! Shell tokenizing for the lifecycle guard: a POSIX `shlex` reading (quotes, escapes, `#`
//! comments, control operators as their own tokens), command segments, wrapper peeling and the
//! scripts or `sh -c` payloads a segment runs.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

mod lex;

pub(super) use lex::{command_segments, physical_lines, shlex_tokens, split_segments};

const SHELL_EXECUTABLES: [&str; 5] = ["sh", "bash", "dash", "ksh", "zsh"];
const SHELL_OPTIONS_WITH_VALUES: [&str; 4] = ["-O", "+O", "-o", "+o"];

/// `-c`, `--command`, or a short-option cluster carrying `c` (`-lc`, `-ec`).
fn is_shell_command_flag(argument: &str) -> bool {
    argument == "--command"
        || argument.strip_prefix('-').is_some_and(|cluster| {
            cluster.contains('c') && cluster.chars().all(|ch| ch.is_ascii_alphabetic())
        })
}

/// Command-substitution bodies (backtick and innermost `$(…)`), on raw text as upstream reads them.
pub(super) static SUBSTITUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`([^`]*)`|\$\(([^()]*)\)").expect("valid regex"));

pub(super) fn substitution_bodies(text: &str) -> impl Iterator<Item = &str> {
    SUBSTITUTION
        .captures_iter(text)
        .filter_map(|found| found.get(1).or(found.get(2)).map(|body| body.as_str()))
}

/// Wrappers and shell reserved words that hand execution to their argument tail, so the real
/// command sits further right.
const TRANSPARENT_COMMAND_PREFIXES: [&str; 29] = [
    "then",
    "do",
    "else",
    "{",
    "!",
    "time",
    "if",
    "while",
    "until",
    "sudo",
    "doas",
    "env",
    "nohup",
    "setsid",
    "nice",
    "ionice",
    "stdbuf",
    "timeout",
    "exec",
    "command",
    "builtin",
    "eatmydata",
    "pkexec",
    "su",
    "runuser",
    "setpriv",
    "systemd-run",
    "nsenter",
    "unshare",
];

/// Wrapper options that consume the next token, so a value is never mistaken for the command.
const PREFIX_VALUE_OPTIONS: [(&str, &[&str]); 14] = [
    (
        "sudo",
        &[
            "-u", "-g", "-U", "-C", "-p", "-r", "-t", "-T", "--user", "--group", "--prompt",
        ],
    ),
    ("doas", &["-u", "-C"]),
    (
        "env",
        &["-u", "--unset", "-S", "--split-string", "-C", "--chdir"],
    ),
    ("nice", &["-n", "--adjustment"]),
    ("ionice", &["-c", "-n", "-p", "--class", "--classdata"]),
    (
        "stdbuf",
        &["-i", "-o", "-e", "--input", "--output", "--error"],
    ),
    ("timeout", &["-s", "-k", "--signal", "--kill-after"]),
    ("pkexec", &["--user"]),
    (
        "su",
        &["-s", "--shell", "-g", "--group", "-G", "--supp-group"],
    ),
    (
        "runuser",
        &[
            "-u",
            "--user",
            "-s",
            "--shell",
            "-g",
            "--group",
            "-G",
            "--supp-group",
        ],
    ),
    (
        "setpriv",
        &[
            "--reuid",
            "--regid",
            "--groups",
            "--inh-caps",
            "--ambient-caps",
            "--bounding-set",
            "--selinux-label",
            "--apparmor-profile",
        ],
    ),
    (
        "systemd-run",
        &[
            "-u",
            "--unit",
            "-p",
            "--property",
            "-E",
            "--setenv",
            "--slice",
            "--description",
            "--uid",
            "--gid",
            "--on-calendar",
            "--service-type",
        ],
    ),
    (
        "nsenter",
        &[
            "-t", "--target", "-S", "--setuid", "-G", "--setgid", "-r", "--root", "-w", "--wd",
        ],
    ),
    (
        "unshare",
        &[
            "--map-user",
            "--map-group",
            "--setgroups",
            "-R",
            "--root",
            "-w",
            "--wd",
        ],
    ),
];

fn prefix_value_options(name: &str) -> &'static [&'static str] {
    PREFIX_VALUE_OPTIONS
        .iter()
        .find(|(wrapper, _)| *wrapper == name)
        .map_or(&[], |&(_, options)| options)
}

/// Wrapper options carrying a command string, re-scanned like `sh -c`.
fn string_command_options(name: &str) -> &'static [&'static str] {
    match name {
        "env" => &["-S", "--split-string"],
        "su" | "runuser" => &["-c", "--command"],
        _ => &[],
    }
}

/// Bound the wrapper walk: a pathological token run must not spin here.
const MAX_PREFIX_PEELS: usize = 8;

static ENV_ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").expect("valid regex"));

pub(super) fn is_env_assignment(token: &str) -> bool {
    ENV_ASSIGNMENT.is_match(token)
}

/// Command name of an executable token; `.`, `..` and `/` keep the raw token, so `. ./x.sh` is
/// still a dot-source.
pub(super) fn executable_name(token: &str) -> &str {
    Path::new(token)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(token)
}

/// Index of the command a wrapper chain runs; `segment.len()` when a wrapper has no operand.
fn peel_transparent_prefixes(segment: &[String], index: usize) -> usize {
    let mut rest = segment.get(index..).unwrap_or_default();
    for _ in 0..MAX_PREFIX_PEELS {
        let Some((token, mut tail)) = rest.split_first() else {
            break;
        };
        let name = executable_name(token);
        if !TRANSPARENT_COMMAND_PREFIXES.contains(&name) {
            break;
        }
        let value_options = prefix_value_options(name);
        while let Some((token, after)) = tail.split_first() {
            if token == "--" {
                tail = after;
                break;
            }
            if value_options.contains(&token.as_str()) {
                tail = after.get(1..).unwrap_or_default();
            } else if token.starts_with('-') || is_env_assignment(token) {
                tail = after;
            } else {
                break;
            }
        }
        // `timeout 60 bash x.sh`: the duration is a value, not the command.
        if name == "timeout" && tail.first().is_some_and(|t| !t.starts_with('-')) {
            tail = &tail[1..];
        }
        rest = tail;
    }
    segment.len() - rest.len()
}

/// The executable token index after simple env assignments.
pub(super) fn command_token_index(segment: &[String]) -> Option<usize> {
    segment.iter().position(|token| !is_env_assignment(token))
}

/// Index of the command a segment runs (env assignments and wrappers peeled).
pub(super) fn executed_command_index(segment: &[String]) -> Option<usize> {
    let index = peel_transparent_prefixes(segment, command_token_index(segment)?);
    (index < segment.len()).then_some(index)
}

/// An executed `launchctl submit`/`bootstrap`: label-independent, since a new job's label is
/// chosen by whoever writes the command.
pub(super) fn contains_launchctl_submit_command(command: &str) -> bool {
    command_segments(command).iter().any(|segment| {
        executed_command_index(segment).is_some_and(|index| {
            executable_name(&segment[index]) == "launchctl"
                && segment.get(index + 1).is_some_and(|verb| {
                    matches!(verb.to_lowercase().as_str(), "submit" | "bootstrap")
                })
        })
    })
}

/// `candidate` as a path anchored on `cwd` (or the process directory); `None` when it cannot be a
/// real path.
pub(super) fn resolved_or_nothing(candidate: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = expand_candidate_path(candidate)?;
    if path.is_absolute() {
        return Some(path);
    }
    match cwd {
        Some(cwd) => Some(cwd.join(path)),
        None => std::env::current_dir().ok().map(|cwd| cwd.join(path)),
    }
}

/// Sanitize a tokenized path candidate once, before any filesystem call: empty or NUL-bearing
/// tokens are not paths; `~` expands to the user's home. On Windows, the runner's Git Bash `sh`
/// reads `/c/Users/x` as `C:/Users/x` and `/tmp` as the user's temporary directory, so the guard
/// does too.
pub(super) fn expand_candidate_path(candidate: &str) -> Option<PathBuf> {
    if candidate.is_empty() || candidate.contains('\0') {
        return None;
    }
    #[cfg(windows)]
    if let Some(path) = git_bash_path(candidate) {
        return Some(path);
    }
    Some(match candidate.strip_prefix('~') {
        Some("") => hermes_config::user_home_dir(),
        Some(rest) if rest.starts_with('/') => {
            hermes_config::user_home_dir().join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(candidate),
    })
}

/// Git Bash's reading of an MSYS path (`/tmp/x`, `/c/x`), or `None` for any other path. Built on
/// every platform so its tests run everywhere; only Windows uses it.
#[cfg_attr(not(windows), allow(dead_code))]
fn git_bash_path(candidate: &str) -> Option<PathBuf> {
    if let Some(rest) = candidate
        .strip_prefix("/tmp")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
    {
        return Some(std::env::temp_dir().join(rest.trim_start_matches('/')));
    }
    let (drive, rest) = candidate
        .strip_prefix('/')
        .and_then(|path| path.split_at_checked(1))
        .filter(|(drive, rest)| {
            drive.as_bytes()[0].is_ascii_alphabetic() && (rest.is_empty() || rest.starts_with('/'))
        })?;
    Some(PathBuf::from(format!(
        "{}:/{}",
        drive.to_ascii_uppercase(),
        rest.trim_start_matches('/')
    )))
}

/// `(script, by_shell)` for the script the token at `index` runs, if any. `by_shell` is true when
/// a shell (`bash X`, `source X`) runs the file, which ignores its shebang.
fn references_at(segment: &[String], index: usize, cwd: Option<&Path>) -> Option<(PathBuf, bool)> {
    let executable = segment.get(index)?;
    let name = executable_name(executable);
    let arguments = &segment[index + 1..];
    if name == "." || name == "source" {
        return Some((resolved_or_nothing(arguments.first()?, cwd)?, true));
    }
    if SHELL_EXECUTABLES.contains(&name) {
        let mut rest = arguments;
        while let Some((argument, after)) = rest.split_first() {
            if argument == "--" {
                rest = after;
                break;
            }
            if is_shell_command_flag(argument) {
                break;
            }
            if SHELL_OPTIONS_WITH_VALUES.contains(&argument.as_str()) {
                rest = after.get(1..).unwrap_or_default();
            } else if argument.starts_with('-') {
                rest = after;
            } else {
                break;
            }
        }
        let script = rest
            .first()
            .filter(|argument| !is_shell_command_flag(argument))?;
        return Some((resolved_or_nothing(script, cwd)?, true));
    }
    // A bare "/" is a division operator in Python sources, not an executable.
    let looks_run = executable.contains('/')
        || [".sh", ".bash", ".zsh"]
            .iter()
            .any(|suffix| executable.ends_with(suffix));
    if executable.trim_matches('/').is_empty() || !looks_run {
        return None;
    }
    Some((resolved_or_nothing(executable, cwd)?, false))
}

/// Scripts each segment runs, read at the original token and at the peeled wrapper target:
/// peeling never removes a reference (a local `./timeout` is a script, not the wrapper).
pub(super) fn referenced_scripts(command: &str, cwd: Option<&Path>) -> Vec<(PathBuf, bool)> {
    let mut references = Vec::new();
    for segment in command_segments(command) {
        let Some(index) = command_token_index(&segment) else {
            continue;
        };
        references.extend(references_at(&segment, index, cwd));
        let peeled = peel_transparent_prefixes(&segment, index);
        if peeled != index {
            references.extend(references_at(&segment, peeled, cwd));
        }
    }
    references
}

/// Code passed through `sh|bash|… -c` (and `su -c` / `env -S`, `eval`, `powershell`, `cmd /c`),
/// for a recursive scan.
pub(super) fn shell_command_payloads(command: &str) -> Vec<String> {
    let mut payloads = Vec::new();
    for segment in command_segments(command) {
        let Some((executable, options)) =
            command_token_index(&segment).and_then(|index| segment[index..].split_first())
        else {
            continue;
        };
        // Read at the original token: peeling past `su`/`env` would discard the command option.
        for option in string_command_options(executable_name(executable)) {
            let inline = format!("{option}=");
            for (at, token) in options.iter().enumerate() {
                if token == option {
                    payloads.extend(options.get(at + 1).cloned());
                } else if let Some(value) = token.strip_prefix(&inline) {
                    payloads.push(value.to_string());
                }
            }
        }
        let Some(index) = executed_command_index(&segment) else {
            continue;
        };
        let arguments = &segment[index + 1..];
        let name = executable_name(&segment[index]).to_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        // `sh -c [--] CMD` runs one argument; string runners run the rest of the line, and
        // PowerShell's command may follow `-Command` or stand alone.
        match name {
            "powershell" | "pwsh" | "eval" => payloads.push(arguments.join(" ")),
            "cmd" => payloads.extend(
                arguments
                    .iter()
                    .position(|a| matches!(a.to_lowercase().as_str(), "/c" | "/k"))
                    .map(|at| arguments[at + 1..].join(" ")),
            ),
            _ if SHELL_EXECUTABLES.contains(&name) => payloads.extend(
                arguments
                    .iter()
                    .position(|a| is_shell_command_flag(a))
                    .and_then(|at| arguments[at + 1..].iter().find(|a| *a != "--"))
                    .cloned(),
            ),
            _ => {}
        }
    }
    payloads
}

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;
