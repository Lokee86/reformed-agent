//! The slash catalogue and its completion: `commands.catalog` and `complete.slash` (upstream
//! tui_gateway/methods_tools.py and methods_complete.py), for the commands this backend serves.
//!
//! Upstream lists the CLI's whole command registry, most of which runs only in the interactive
//! CLI, and `slash.exec` here refuses those. So the catalogue lists exactly what this gateway
//! serves, in the order a name is resolved when it runs: `slash.exec`'s own commands (`/skills`,
//! `/tools`, `/version`), then `command.dispatch`'s quick commands (aliases with a target only),
//! installed skills, `/queue`, `/q` and `/steer`. A name taken earlier hides a later
//! command of that name, as it does when the command runs, and a skill the security check blocks
//! is left out and named in `warning`. The terminal UI's own commands (`/help`, `/details` and the
//! rest) are the client's to list. A client can supply its registry's `local_names` so a
//! command it intercepts is omitted. The terminal handles `/q` as quit. A direct gateway client
//! can use it for queue when the name is free.
//!
//! Every name `command.dispatch` answers is in `canon` (a skill's slug written with underscores
//! excepted), skills included, listed or not: the
//! terminal UI sends a `canon` name as typed and expands a unique prefix of one, so a name left
//! out could be taken for another command (`/ste` for `/steer`). An alias whose chain reaches a
//! client's own command is listed, as dispatch answers it with that command's name. A quick
//! command dispatch refuses (an exec, a missing target) or a blocked skill is in `canon` but not
//! listed, and completes only when typed in full, so Enter keeps it.

use std::collections::{BTreeMap, HashSet};

use hermes_tools::skill_commands::installed_skill_slash_command_snapshot;
use serde_json::{json, Map, Value};

use super::{quick_alias, skill_config, split, string, Chat, RpcError, INVALID_PARAMS};

/// Longer input is not completed: the composer's line is short, and this bounds the work.
const MAX_TEXT: usize = 4096;

/// One command as the catalogue lists it.
struct Command {
    /// The name with its slash, as `canon` and completion give it.
    name: String,
    /// The row `/help` shows: the name and its arguments.
    usage: String,
    about: String,
    /// `None` for a skill, which is counted rather than shown in `/help`.
    category: Option<&'static str>,
    sub: &'static [&'static str],
}

/// `slash.exec`'s own commands.
const BACKEND: &[(&str, &str, &str, &[&str])] = &[
    (
        "/skills",
        "/skills [list]",
        "List the installed skills that slash commands run",
        &["list"],
    ),
    (
        "/tools",
        "/tools [list]",
        "List the tools turns can use (none on this backend)",
        &["list"],
    ),
    ("/version", "/version", "Show the backend's version", &[]),
];

/// `command.dispatch`'s built-ins, after quick commands and skills.
const SESSION: &[(&str, &str, &str)] = &[
    (
        "/queue",
        "/queue <prompt>",
        "Send a prompt that waits behind the running turn",
    ),
    (
        "/q",
        "/q <prompt>",
        "Send a prompt that waits behind the running turn",
    ),
    (
        "/steer",
        "/steer <prompt>",
        "Send text as the next prompt; turns here cannot be steered",
    ),
];

/// Every command this backend serves, in the order a name is resolved; the skills the security
/// check blocks; and every name dispatch answers but the list leaves out, blocked skills included.
type Found = (Vec<Command>, Vec<String>, Vec<String>);

/// What the catalogue holds for this client: see [`Found`].
fn commands(chat: &Chat, params: &Map<String, Value>) -> Result<Found, RpcError> {
    let mut local_names = HashSet::new();
    if let Some(names) = params.get("local_names") {
        let invalid = || {
            (
                INVALID_PARAMS,
                "local_names must be an array of strings".into(),
            )
        };
        for name in names.as_array().ok_or_else(invalid)? {
            local_names.insert(name.as_str().ok_or_else(invalid)?.to_lowercase());
        }
    }
    let is_local = |name: &str| local_names.contains(&name.trim_start_matches('/').to_lowercase());
    let mut list: Vec<Command> = Vec::new();
    let mut claimed = HashSet::new();
    for &(name, usage, about, sub) in BACKEND {
        claimed.insert(name.to_string());
        list.push(Command {
            name: name.into(),
            usage: usage.into(),
            about: about.into(),
            category: Some("Backend"),
            sub,
        });
    }
    let mut aliases = Vec::new();
    let mut keys = Vec::new();
    for (key, quick) in &chat.config.quick_commands {
        // `command.dispatch` looks a quick command up by the typed name in lower case. The
        // terminal sends `/a/b` as a prompt, so a key with a slash anywhere is left out, as is
        // one a terminal could not show or whose name its `\s` split would cut (U+FEFF too).
        let reachable = !key.is_empty()
            && *key == key.to_ascii_lowercase()
            && !key.contains('/')
            && !key.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\u{feff}');
        let name = format!("/{key}");
        if reachable {
            keys.push(name.clone());
        }
        if reachable && claimed.insert(name.clone()) {
            if let Some(target) = quick_alias(quick) {
                aliases.push((name, target));
            }
        }
    }
    let snapshot = installed_skill_slash_command_snapshot(&skill_config(chat));
    for skill in snapshot.available {
        if claimed.insert(skill.command.clone()) {
            list.push(Command {
                usage: skill.command.clone(),
                name: skill.command,
                about: one_line(&skill.description),
                category: None,
                sub: &[],
            });
        }
    }
    let blocked: Vec<_> = snapshot
        .blocked
        .into_iter()
        .map(|skill| skill.command)
        .filter(|name| !is_local(name))
        .collect();
    claimed.extend(blocked.iter().cloned());
    for &(name, usage, about) in SESSION {
        if claimed.insert(name.to_string()) {
            list.push(Command {
                name: name.into(),
                usage: usage.into(),
                about: about.into(),
                category: Some("Session"),
                sub: &[],
            });
        }
    }
    // An alias can chain through other aliases. Offer it only when it reaches a backend
    // command or one the client runs itself.
    let served: HashSet<_> = list.iter().map(|command| command.name.clone()).collect();
    let quick_commands = aliases.into_iter().filter_map(|(name, target)| {
        let mut next = target;
        let mut seen = HashSet::new();
        let mut fixed_args = Vec::new();
        loop {
            let (word, arg) = split(next);
            if is_local(&word) {
                break;
            }
            if !arg.is_empty() {
                fixed_args.push(arg);
            }
            if served.contains(&format!("/{word}")) {
                // Both listings accept only no arguments or a single literal "list".
                let accepts_args = match word.as_str() {
                    "skills" | "tools" => matches!(fixed_args.as_slice(), [] | ["list"]),
                    "version" => fixed_args.is_empty(),
                    _ => true,
                };
                if !accepts_args {
                    return None;
                }
                break;
            }
            if !seen.insert(word.clone()) {
                return None;
            }
            next = quick_alias(chat.config.quick_commands.get(&word)?)?;
        }
        Some(Command {
            usage: name.clone(),
            name,
            about: format!("Alias for /{}", one_line(target)),
            category: Some("Quick commands"),
            sub: &[],
        })
    });
    list.splice(BACKEND.len()..BACKEND.len(), quick_commands);
    list.retain(|command| !is_local(&command.name));
    let listed: HashSet<_> = list.iter().map(|command| command.name.clone()).collect();
    let unlisted = keys
        .into_iter()
        .chain(blocked.iter().cloned())
        .filter(|name| !listed.contains(name) && !is_local(name))
        .collect();
    Ok((list, blocked, unlisted))
}

/// A skill's description or an alias's target as the terminal shows it: the first line, without
/// control characters, at most 200 characters.
fn one_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    line.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// `commands.catalog {}`: `{pairs, categories, canon, sub, skill_count, warning?}`.
pub(super) fn catalog(chat: &Chat, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let (list, blocked, unlisted) = commands(chat, params)?;
    let pair = |command: &Command| json!([command.usage, command.about]);
    let mut categories: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for command in &list {
        if let Some(category) = command.category {
            categories.entry(category).or_default().push(pair(command));
        }
    }
    let categories: Vec<Value> = categories
        .into_iter()
        .map(|(name, pairs)| json!({"name": name, "pairs": pairs}))
        .collect();
    let canon: Map<String, Value> = list
        .iter()
        .map(|command| &command.name)
        .chain(&unlisted)
        .map(|name| (name.clone(), Value::from(name.as_str())))
        .collect();
    let sub: Map<String, Value> = list
        .iter()
        .filter(|command| !command.sub.is_empty())
        .map(|command| (command.name.clone(), json!(command.sub)))
        .collect();
    let skill_count = list.iter().filter(|c| c.category.is_none()).count();
    let mut reply = json!({
        "pairs": list.iter().map(pair).collect::<Vec<_>>(),
        "categories": categories,
        "canon": canon,
        "sub": sub,
        "skill_count": skill_count,
    });
    if !blocked.is_empty() {
        reply["warning"] = format!(
            "The security check blocked these skill commands: {}",
            blocked.join(", ")
        )
        .into();
    }
    Ok(reply)
}

/// `complete.slash {text}`: `{items: [{text, display, meta}], replace_from}`. The first word
/// completes to a served name; the word after a command with subcommands completes to one of
/// them. `replace_from` counts UTF-16 units, as the client slices its input.
pub(super) fn complete(chat: &Chat, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let text = string(params, "text")?;
    let none = json!({"items": [], "replace_from": 1});
    let Some(line) = text.strip_prefix('/') else {
        return Ok(none);
    };
    if text.len() > MAX_TEXT || text.contains(['\n', '\r']) {
        return Ok(none);
    }
    let (list, _, unlisted) = commands(chat, params)?;
    let Some((word, rest)) = line.split_once(char::is_whitespace) else {
        let needle = line.to_ascii_lowercase();
        let mut found: Vec<&Command> = list
            .iter()
            .filter(|command| command.name[1..].starts_with(&needle))
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        let mut items: Vec<Value> = found
            .iter()
            .map(|c| json!({"text": c.name, "display": c.name, "meta": c.about}))
            .collect();
        // A name dispatch answers but the menu leaves out completes only in full, so the row
        // the client puts first, and Enter takes, is the typed name.
        let typed = format!("/{needle}");
        if unlisted.contains(&typed) {
            items.push(json!({"text": typed, "display": typed, "meta": ""}));
        }
        return Ok(json!({"items": items, "replace_from": 1}));
    };
    let arg = rest.trim_start();
    let name = format!("/{}", word.to_ascii_lowercase());
    let Some(command) = list.iter().find(|command| command.name == name) else {
        return Ok(none);
    };
    if arg.contains(char::is_whitespace) {
        return Ok(none);
    }
    let needle = arg.to_ascii_lowercase();
    let items: Vec<Value> = command
        .sub
        .iter()
        .filter(|sub| sub.starts_with(&needle))
        .map(|sub| json!({"text": sub, "display": sub, "meta": ""}))
        .collect();
    let replace_from = text.encode_utf16().count() - arg.encode_utf16().count();
    Ok(json!({"items": items, "replace_from": replace_from}))
}
