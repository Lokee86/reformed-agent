//! Process killers aimed at the gateway's own image (`pkill reformed`, `killall -9 hermes`,
//! `taskkill /F /IM reformed.exe`, `Stop-Process -Name reformed`): they carry no `gateway` token yet
//! stop the gateway. Upstream's interpreter-kill branch, with the gateway binaries as the images.
//! Token-aware: option values are never read as targets (`pkill -u reformed chrome`), and other
//! images stay available.

use std::sync::LazyLock;

use regex::Regex;

use super::shell::{
    command_segments, executable_name, executed_command_index, shlex_tokens, SUBSTITUTION,
};
use super::ARGV_LIST_PUNCTUATION;

/// The gateway's binary names, compared without a `.exe` suffix.
const GATEWAY_IMAGES: [&str; 3] = ["reformed", "hermes", "hermes-agent-ultra"];
const NAME_KILLERS: [&str; 4] = ["pkill", "killall", "taskkill", "stop-process"];
/// Name-to-PID tools, a kill only when a kill verb is also present (`kill $(pidof reformed)`).
const NAME_ENUMERATORS: [&str; 3] = ["pgrep", "pidof", "get-process"];

/// Options that consume the next token, so the value is never read as the pattern.
const PKILL_VALUE_OPTIONS: &[&str] = &[
    "-g",
    "--pgroup",
    "-G",
    "--group",
    "-P",
    "--parent",
    "-s",
    "--session",
    "-t",
    "--terminal",
    "-u",
    "--euid",
    "-U",
    "--uid",
    "-F",
    "--pidfile",
    "--ns",
    "--nslist",
    "-d",
    "--delimiter",
    "--signal",
    "-O",
    "--older",
    "-r",
    "--runstates",
    "--cgroup",
    "-A",
    "--ignore-ancestors",
];
const KILLALL_VALUE_OPTIONS: &[&str] = &[
    "-s",
    "--signal",
    "-u",
    "--user",
    "-o",
    "--older-than",
    "-y",
    "--younger-than",
    "-n",
    "--ns",
    "-Z",
    "--context",
];
const PIDOF_VALUE_OPTIONS: &[&str] = &["-o", "--omit-pid", "-S", "--separator"];

/// Regex metacharacters a pkill/pgrep ERE may carry around the image name (`reformed.*`).
static ERE_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.*+?\\\[\](){}|].*$").expect("valid regex"));
static ERE_WILDCARD_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[.*+?$\s]*$").expect("valid regex"));
static KILL_VERB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:kill|taskkill|stop-process)\b").expect("valid regex"));
static TASKKILL_IMAGE_FILTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)^\s*['"]?imagename\s+eq\s+(\S+)"#).expect("valid regex"));
/// A `-f` pattern not led by the image reaches the gateway command line only through its tokens.
static GATEWAY_CMDLINE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:hermes|reformed)\b[^\n]*\bgateway\b|\bgateway\b[^\n]*\b(?:hermes|reformed)\b",
    )
    .expect("valid regex")
});

/// Whether `value` (an image name, `*` wildcard allowed) names the gateway. `substring`: pkill and
/// pgrep match anywhere in the name, so a prefix such as `ref` reaches `reformed` too.
fn is_gateway_image(value: &str, substring: bool) -> bool {
    let name = value.trim().trim_matches(['"', '\'']).to_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    if name.ends_with('*') {
        let prefix = name.trim_end_matches('*');
        return GATEWAY_IMAGES.iter().any(|image| image.starts_with(prefix));
    }
    !name.is_empty()
        && (GATEWAY_IMAGES.contains(&name)
            || (substring && name.len() >= 2 && GATEWAY_IMAGES.iter().any(|i| i.starts_with(name))))
}

/// pkill/pgrep/killall operand semantics: an ERE against the process name (with `-f`, the whole
/// command line). A `-f` pattern led by the image reaches the gateway only when nothing but
/// wildcards or a `gateway` token follows (`reformed .*`), not a specific script (`reformed cron`).
fn pattern_reaches_gateway(pattern: &str, full_cmdline: bool, exact: bool) -> bool {
    let core = pattern
        .trim()
        .trim_matches(['"', '\''])
        .trim_start_matches('^');
    let core = core.strip_suffix('$').unwrap_or(core);
    let (mut head, mut rest) = match core.split_once(' ') {
        Some(parts) if full_cmdline => parts,
        _ => (core, ""),
    };
    let tail;
    if let Some(found) = ERE_TAIL
        .find(head)
        .filter(|_| !is_gateway_image(head, !exact))
    {
        tail = format!("{} {rest}", &head[found.start()..]);
        (head, rest) = (&head[..found.start()], tail.as_str());
    }
    if !is_gateway_image(head, !exact) {
        return full_cmdline && GATEWAY_CMDLINE_TOKEN.is_match(core);
    }
    ERE_WILDCARD_ONLY.is_match(rest) || rest.to_lowercase().contains("gateway")
}

/// Whether killer or enumerator `name` with arguments `args` would select the gateway.
fn targets_gateway(name: &str, args: &[String]) -> bool {
    let value_options = match name {
        "pkill" | "pgrep" => PKILL_VALUE_OPTIONS,
        "killall" => KILLALL_VALUE_OPTIONS,
        "pidof" => PIDOF_VALUE_OPTIONS,
        "taskkill" => return taskkill_targets_gateway(args),
        _ => return powershell_targets_gateway(name, args),
    };
    let flag = |options: &[&str]| args.iter().any(|arg| options.contains(&arg.as_str()));
    // pkill/pgrep: an ERE anywhere unless -x; killall: exact unless -r; pidof: exact.
    let exact =
        name == "pidof" || ((name == "killall") != flag(&["-r", "--regexp", "-x", "--exact"]));
    let full_cmdline = matches!(name, "pkill" | "pgrep") && flag(&["-f", "--full"]);
    let mut operands = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            operands.extend(rest);
            break;
        }
        if value_options.contains(&arg.as_str()) {
            rest.next();
        } else if !arg.starts_with('-') {
            operands.push(arg);
        }
    }
    operands
        .iter()
        .any(|operand| pattern_reaches_gateway(operand, full_cmdline, exact))
}

/// `taskkill /IM <image>` or `/FI "IMAGENAME eq <image>"`.
fn taskkill_targets_gateway(args: &[String]) -> bool {
    args.windows(2).any(|pair| {
        let option = pair[0].to_lowercase();
        match option.trim_start_matches(['/', '-']) {
            "im" => is_gateway_image(&pair[1], false),
            "fi" => TASKKILL_IMAGE_FILTER
                .captures(&pair[1])
                .is_some_and(|found| is_gateway_image(&found[1], false)),
            _ => false,
        }
    })
}

/// `Stop-Process`/`Get-Process`: `-Name`/`-ProcessName` (also `-Name:value`), comma lists, and
/// positional names for `Get-Process`.
fn powershell_targets_gateway(name: &str, args: &[String]) -> bool {
    let mut values = Vec::new();
    for (at, arg) in args.iter().enumerate() {
        let (option, inline) = arg.split_once(':').unwrap_or((arg.as_str(), ""));
        if matches!(
            option.to_lowercase().as_str(),
            "-name" | "-processname" | "-n"
        ) {
            values.push(match inline {
                "" => args.get(at + 1).map_or("", String::as_str),
                inline => inline,
            });
        } else if name == "get-process"
            && !arg.starts_with('-')
            && (at == 0 || !args[at - 1].starts_with('-'))
        {
            values.push(arg);
        }
    }
    values
        .iter()
        .flat_map(|value| value.split(','))
        .any(|part| is_gateway_image(part, false))
}

/// Whether `tokens` run one of `tools` against the gateway, read at every position naming one
/// (wrappers, `xargs kill`, Python argv lists).
fn segment_targets_gateway(tokens: &[String], tools: &[&str]) -> bool {
    tokens.iter().enumerate().any(|(at, token)| {
        let name = executable_name(token).to_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        tools.contains(&name) && targets_gateway(name, &tokens[at + 1..])
    })
}

/// A name-derived PID list substituted into a kill command (`kill "$(pgrep reformed)"`). Other
/// substitution bodies are left to the walk, which scans each as a command.
fn substitution_feeds_kill(text: &str) -> bool {
    SUBSTITUTION.captures_iter(text).any(|found| {
        let start = found.get(0).map_or(0, |whole| whole.start());
        let command = text[..start].rsplit(['\n', ';', '|', '&']).next();
        let tokens = shlex_tokens(command.unwrap_or_default().trim_end_matches(['"', ' ']));
        let kills = tokens.is_ok_and(|tokens| {
            executed_command_index(&tokens).is_some_and(|at| KILL_VERB.is_match(&tokens[at]))
        });
        let body = found
            .get(1)
            .or(found.get(2))
            .map_or("", |body| body.as_str());
        kills
            && command_segments(body)
                .iter()
                .any(|segment| segment_targets_gateway(segment, &NAME_ENUMERATORS))
    })
}

/// A process killer aimed at the gateway's image, or a name-derived PID feed into one
/// (`pgrep reformed | xargs kill`, `` kill `pgrep reformed` ``, `Get-Process reformed | Stop-Process`).
/// `text` has its line continuations collapsed.
pub(super) fn contains_gateway_image_kill(text: &str) -> bool {
    let kill_verb = KILL_VERB.is_match(text);
    substitution_feeds_kill(text)
        || command_segments(text).into_iter().any(|segment| {
            let joined = segment.join(" ");
            let stripped = ARGV_LIST_PUNCTUATION.replace_all(&joined, " ");
            // Re-split only when list punctuation was present, so a quoted `-f 'reformed cron'`
            // stays one operand.
            let resplit = (stripped != joined)
                .then(|| stripped.split_whitespace().map(String::from).collect());
            std::iter::once(segment)
                .chain(resplit)
                .any(|tokens: Vec<String>| {
                    segment_targets_gateway(&tokens, &NAME_KILLERS)
                        || (kill_verb && segment_targets_gateway(&tokens, &NAME_ENUMERATORS))
                })
        })
}

#[cfg(test)]
#[path = "kill_tests.rs"]
mod tests;
