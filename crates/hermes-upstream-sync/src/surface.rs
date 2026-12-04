//! The CLI-surface comparison the worker runs after a sync (`rust_fn_block`
//! to `compute_cli_surface_drift` in the script): the top-level commands
//! and per-command actions read from `hermes-cli`'s Rust source, and which
//! of upstream's this fork lacks.
//!
//! The patterns are the script's. `S` stands for Python's `\s`, which also
//! matches the separators U+001C to U+001F, and `W` for Python's `\w`.
//!
//! Where the port differs from the script:
//!
//! - A `fn_name` so long that its pattern exceeds the `regex` crate's size
//!   limit (about 300,000 bytes) has no block here (`None`); the script
//!   still finds one. The worker's names are 9 short constants.
//! - `camel_to_kebab` handles ASCII names only, which is all its one caller
//!   passes (`[A-Z][A-Za-z0-9_]*`); the script's `lower()` also folds other
//!   scripts.
//! - Unicode classes (`\s`, `\p{L}`, `\p{N}`) follow the `regex` crate's
//!   Unicode version, which can differ from the running Python's for
//!   recently assigned code points.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use hermes_py::Py;
use regex::Regex;

const S: &str = r"[\s\x1C-\x1F]";
/// Python's `\w` for `str` patterns: letters, numbers and `_`.
const W: &str = r"\p{L}\p{N}_";

static PY_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^[{W}]$")).unwrap());

static NEXT_FN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?m)^(?:pub{S}+)?(?:async{S}+)?fn{S}+[A-Za-z0-9_]+"
    ))
    .unwrap()
});
static UNWRAP_OR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"unwrap_or\("([A-Za-z0-9_-]+)"\)"#).unwrap());
static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([A-Za-z0-9_-]+)""#).unwrap());
static VARIANT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?m)^{S}{{4}}([A-Z][A-Za-z0-9_]*){S}*(?:\{{|,)")).unwrap()
});

/// What `collect_cli_surface` gathers from one Git ref.
#[derive(Debug)]
pub struct CliSurface {
    pub top_level: Vec<String>,
    pub actions: BTreeMap<String, Vec<String>>,
}

impl CliSurface {
    /// The dict `collect_cli_surface` returns for `git_ref`.
    pub fn to_py(&self, git_ref: &str) -> Py {
        let actions = self.actions.iter().map(|(k, v)| (k.as_str(), Py::strs(v)));
        Py::dict([
            ("ref", Py::from(git_ref)),
            ("top_level", Py::strs(&self.top_level)),
            ("actions", Py::dict(actions)),
        ])
    }
}

/// The source from the line declaring `fn <fn_name>` (optionally `pub`
/// and `async`, unindented) to the next such declaration or the end.
pub fn rust_fn_block<'a>(source: &'a str, fn_name: &str) -> Option<&'a str> {
    let name = regex::escape(fn_name);
    // Python's `\b` after the name: a boundary against the name's last
    // character (the regex crate's `\b` uses a wider `\w`).
    let mut buf = [0u8; 4];
    let word_last = fn_name
        .chars()
        .next_back()
        .is_some_and(|c| PY_WORD.is_match(c.encode_utf8(&mut buf)));
    let after = if word_last {
        format!(r"(?:[^{W}]|\z)")
    } else {
        format!("[{W}]")
    };
    let start = Regex::new(&format!(
        r"(?m)^((?:pub{S}+)?(?:async{S}+)?fn{S}+{name}){after}"
    ))
    .ok()?
    .captures(source)?
    .get(1)?;
    let end = NEXT_FN
        .find_at(source, start.end())
        .map_or(source.len(), |m| m.start());
    Some(&source[start.start()..end])
}

/// The action names a command handler matches on: `unwrap_or("<name>")`
/// anywhere in it, and each quoted name on a match-arm line starting
/// `Some(`, `None` or `"`. Sorted, without duplicates.
pub fn extract_actions_from_rust_fn(source: &str, fn_name: &str) -> Vec<String> {
    let Some(block) = rust_fn_block(source, fn_name) else {
        return Vec::new();
    };
    let mut actions: BTreeSet<&str> = UNWRAP_OR
        .captures_iter(block)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    for line in splitlines(block).map(hermes_py::strip) {
        if line.contains("=>")
            && (line.starts_with("Some(") || line.starts_with("None") || line.starts_with('"'))
        {
            actions.extend(
                QUOTED
                    .captures_iter(line)
                    .map(|c| c.get(1).unwrap().as_str()),
            );
        }
    }
    actions.into_iter().map(str::to_string).collect()
}

/// The pieces of `text` between Python's `splitlines()` boundaries, plus
/// an empty piece inside each `\r\n` and after a final boundary, which no
/// caller keeps.
pub fn splitlines(text: &str) -> std::str::Split<'_, [char; 10]> {
    text.split([
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ])
}

/// The kebab-case names of the variants of the `Commands` enum in
/// `cli.rs`: each line indented by 4 spaces whose name is followed by `{`
/// or `,`. Sorted, without duplicates.
pub fn extract_top_level_cli_commands(cli_source: &str) -> Vec<String> {
    let names: BTreeSet<String> = VARIANT
        .captures_iter(cli_source)
        .map(|c| camel_to_kebab(c.get(1).unwrap().as_str()))
        .collect();
    names.into_iter().collect()
}

/// `HTTPServer` to `h-t-t-p-server`: a hyphen before each capital but the
/// first. The names reaching it are ASCII.
fn camel_to_kebab(name: &str) -> String {
    let mut out = String::new();
    for (idx, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() && idx > 0 {
            out.push('-');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

/// What upstream has that `local` lacks (and the reverse, for the record),
/// as the dict the script writes into its artefact. Drift is a missing
/// top-level command or a missing action; extra local ones are not.
pub fn compute_cli_surface_drift(local: &CliSurface, upstream: &CliSurface) -> Py {
    fn diff<'a>(a: &BTreeSet<&'a str>, b: &BTreeSet<&'a str>) -> Vec<&'a str> {
        a.difference(b).copied().collect()
    }
    fn set(items: Option<&Vec<String>>) -> BTreeSet<&str> {
        items.into_iter().flatten().map(String::as_str).collect()
    }
    let local_top = set(Some(&local.top_level));
    let upstream_top = set(Some(&upstream.top_level));
    let top_missing = diff(&upstream_top, &local_top);
    let commands: BTreeSet<&String> = local
        .actions
        .keys()
        .chain(upstream.actions.keys())
        .collect();
    let mut per_command = Vec::new();
    let mut missing_total = 0;
    for command in commands {
        let local_actions = set(local.actions.get(command));
        let upstream_actions = set(upstream.actions.get(command));
        let missing = diff(&upstream_actions, &local_actions);
        let extra = diff(&local_actions, &upstream_actions);
        if !missing.is_empty() || !extra.is_empty() {
            missing_total += missing.len();
            per_command.push((
                command.clone(),
                Py::dict([
                    ("missing_in_local", Py::strs(missing)),
                    ("extra_in_local", Py::strs(extra)),
                ]),
            ));
        }
    }
    Py::dict([
        (
            "has_drift",
            Py::Bool(!top_missing.is_empty() || missing_total > 0),
        ),
        (
            "top_level",
            Py::dict([
                ("missing_in_local", Py::strs(top_missing)),
                ("extra_in_local", Py::strs(diff(&local_top, &upstream_top))),
            ]),
        ),
        ("actions", Py::Dict(per_command)),
        ("missing_action_count", Py::from(missing_total)),
    ])
}
