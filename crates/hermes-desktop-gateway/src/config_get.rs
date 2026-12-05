//! `config.get {key}`: read-only settings for Hermes Desktop and the terminal UI, as upstream's
//! tui_gateway/methods_config.py answers them. Values come from the served home's
//! `config.yaml` (with any managed overlay) at each call, so an edit shows without a restart;
//! nothing is written.
//!
//! Served keys: `project` (the working folder a new chat would use and its git branch), `full`,
//! `mtime`, `busy`, `reasoning`, `daybreak`, `prompt`, `skin`, `details_mode`, `thinking_mode`,
//! `density`, `theme`, `indicator`, `statusbar` and `mouse`. Other keys are refused as unknown, the approval
//! mode among them: the approval policy that backs it is not served here yet.
//!
//! Two answers can name host data, so each is bounded here:
//! - `full` is an allow list of presentation settings ([`client_config`]), never the file: the
//!   file holds provider keys, platform tokens and MCP headers. It names each sub-field of the
//!   sections it serves, and a value that is not a plain one is left out.
//! - `project` reads a folder the client names only for a local connection with the host-read
//!   capability, and only when it is a plain absolute path ([`absolute_folder`]); any other
//!   connection is answered for the chat's own folder.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Map, Value};

use crate::chat::{Handler, Origin, Request, RpcError};
use crate::webapp::routes::startup::{branch_of, default_cwd_for, expand_home};

pub(crate) const METHODS: &[(&str, Handler)] = &[("config.get", |r| Box::pin(get(r)))];

// Upstream's codes: 4000 a parameter of the wrong type, 4002 a key it does not serve, 5000 a
// read that stopped unexpectedly.
const INVALID_PARAMS: i64 = 4000;
const UNKNOWN_KEY: i64 = 4002;
const READ_FAILED: i64 = 5000;

async fn get(req: Request) -> Result<Value, RpcError> {
    // A request answered busy is dropped after this first poll, and a task spawned before it
    // would outlive it (`Handler`): start nothing until the handler has yielded.
    tokio::task::yield_now().await;
    let Request { chat, conn, params } = req;
    let key = string(&params, "key")?.to_owned();
    let cwd = string(&params, "cwd")?;
    // A client-named folder is read only for a local client that may name host paths, as
    // `image.attach` requires; any other is answered for the chat's own folder.
    let cwd = if conn.host_read && conn.origin == Origin::Local {
        cwd.to_owned()
    } else {
        String::new()
    };
    tokio::task::spawn_blocking(move || value(chat.home(), &key, &cwd))
        .await
        .unwrap_or_else(|_| Err((READ_FAILED, "config.get stopped unexpectedly".into())))
}

/// One key's value; `project` and `mtime` need no parse of the config.
fn value(home: &Path, key: &str, cwd: &str) -> Result<Value, RpcError> {
    let path = home.join("config.yaml");
    match key {
        "project" => return Ok(project(home, cwd)),
        "mtime" => return Ok(json!({ "mtime": mtime(&path), "mcp_rev": "" })),
        _ => {}
    }
    // The terminal keeps the settings it last applied through a failed full read, so a file
    // that does not parse is reported, never answered as a home with nothing set.
    let config = if key == "full" {
        hermes_config::try_load_effective_config_yaml_value(&path).map_err(|err| {
            tracing::warn!("config.get full: {err}");
            (READ_FAILED, "config.yaml could not be read".to_owned())
        })?
    } else {
        hermes_config::loader::load_effective_config_yaml_value(&path)
    };
    let config = config.filter(Value::is_object).unwrap_or_else(|| json!({}));
    let (display, agent) = (&section(&config, "display"), &section(&config, "agent"));
    Ok(match key {
        "full" => json!({ "config": client_config(&config) }),
        "busy" => json!({ "value": word(display, "busy_input_mode", "interrupt", BUSY) }),
        "reasoning" => {
            let shown = display.get("show_reasoning").is_none_or(truthy);
            let shown = if shown { "show" } else { "hide" };
            json!({ "value": effort(agent.get("reasoning_effort")), "display": shown })
        }
        "daybreak" => json!({ "value": agent.get("daybreak") == Some(&Value::Bool(true)) }),
        "prompt" => json!({ "prompt": config.get("custom_prompt").unwrap_or(&json!("")) }),
        "skin" => {
            json!({ "value": display.get("skin").filter(|v| v.is_string()).unwrap_or(&json!("default")) })
        }
        "details_mode" => json!({ "value": details_mode(display) }),
        "thinking_mode" => json!({ "value": thinking_mode(display) }),
        "density" => {
            let compact = display.get("tui_compact").is_some_and(truthy);
            json!({ "value": if compact { "on" } else { "off" } })
        }
        "theme" => json!({ "value": word(display, "tui_theme", "auto", THEMES) }),
        "indicator" => {
            json!({ "value": word(display, "tui_status_indicator", "kaomoji", INDICATORS) })
        }
        "statusbar" => json!({ "value": statusbar(display.get("tui_statusbar")) }),
        "mouse" => json!({ "value": mouse(config.get("display")) }),
        _ => return Err((UNKNOWN_KEY, format!("unknown config key: {key}"))),
    })
}

const BUSY: &[&str] = &["queue", "steer", "interrupt"];
const DETAILS: &[&str] = &["hidden", "collapsed", "expanded"];
const THINKING: &[&str] = &["collapsed", "truncated", "full"];
const THEMES: &[&str] = &["auto", "light", "dark"];
const INDICATORS: &[&str] = &["ascii", "emoji", "kaomoji", "unicode"];
const STATUSBAR: &[&str] = &["off", "top", "bottom"];

fn string<'a>(params: &'a Map<String, Value>, key: &str) -> Result<&'a str, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err((INVALID_PARAMS, format!("{key} must be a string"))),
    }
}

/// A top-level section; one that is absent or not a mapping reads as empty.
fn section(config: &Value, name: &str) -> Map<String, Value> {
    config
        .get(name)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Python's truth test, which upstream applies to these settings.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `display.<key>` trimmed and lower-cased when it is one of `allowed`, else `default`.
fn word(
    display: &Map<String, Value>,
    key: &str,
    default: &'static str,
    allowed: &[&'static str],
) -> &'static str {
    let raw = display
        .get(key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_lowercase());
    match raw {
        Some(raw) => allowed
            .iter()
            .find(|w| **w == raw)
            .copied()
            .unwrap_or(default),
        None => default,
    }
}

fn details_mode(display: &Map<String, Value>) -> &'static str {
    word(display, "details_mode", "collapsed", DETAILS)
}

/// `display.thinking_mode`, else from the older `details_mode`: expanded shows it in full.
fn thinking_mode(display: &Map<String, Value>) -> &'static str {
    match word(display, "thinking_mode", "", THINKING) {
        "" if details_mode(display) == "expanded" => "full",
        "" => "collapsed",
        mode => mode,
    }
}

/// `agent.reasoning_effort` as a tier: false (or a mapping with `enabled: false`) is "none",
/// unset or empty is "medium".
fn effort(raw: Option<&Value>) -> String {
    let raw = match raw {
        Some(Value::Object(form)) if form.get("enabled") == Some(&Value::Bool(false)) => {
            return "none".into()
        }
        Some(Value::Object(form)) => form.get("effort").map(|e| match e {
            Value::String(s) => Value::String(s.trim().to_owned()),
            other => other.clone(),
        }),
        Some(Value::Bool(false)) => return "none".into(),
        other => other.cloned(),
    };
    match raw {
        Some(Value::String(s)) if !s.is_empty() => s,
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
        _ => "medium".into(),
    }
}

/// `display.tui_statusbar`: false is "off"; anything not a known position is "top".
fn statusbar(raw: Option<&Value>) -> &'static str {
    match raw {
        Some(Value::Bool(false)) => "off",
        Some(Value::String(s)) => {
            let s = s.trim().to_lowercase();
            STATUSBAR
                .iter()
                .find(|w| **w == s)
                .copied()
                .unwrap_or("top")
        }
        _ => "top",
    }
}

/// `display.mouse_tracking` (else the older `display.tui_mouse`) as off, wheel, buttons or all.
fn mouse(display: Option<&Value>) -> &'static str {
    let Some(display) = display.and_then(Value::as_object) else {
        return "all";
    };
    let raw = display
        .get("mouse_tracking")
        .or_else(|| display.get("tui_mouse"));
    match raw {
        Some(Value::String(s)) => match s.trim().to_lowercase().as_str() {
            "0" | "false" | "no" | "off" => "off",
            "button" | "buttons" | "click" => "buttons",
            "scroll" | "wheel" => "wheel",
            _ => "all",
        },
        Some(Value::Bool(false)) => "off",
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => "off",
        _ => "all",
    }
}

/// The folder a chat in `cwd` would use and its branch: `cwd` when it names a folder, else the
/// folder a new chat starts in.
fn project(home: &Path, cwd: &str) -> Value {
    let named = absolute_folder(cwd).filter(|path| path.is_dir());
    let cwd = named.unwrap_or_else(|| plain(default_cwd_for(home)));
    json!({ "cwd": cwd.to_string_lossy(), "branch": branch_of(&cwd) })
}

/// A folder a client names, as a plain absolute path or none, decided from its spelling alone:
/// nothing here touches the filesystem. Relative paths (they would resolve against the
/// gateway's own folder), `~user`, drive-relative paths, and device and UNC paths (which make
/// the host reach for a network share) are refused.
fn absolute_folder(raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let path = expand_home(raw);
    // Two leading separators of either kind open a UNC, device or verbatim path on Windows;
    // judged by the text so that the same code runs on every platform.
    let network_or_device = matches!(
        path.to_string_lossy().as_bytes(),
        [b'/' | b'\\', b'/' | b'\\', ..]
    );
    // Rebuilt from its parts, which drops a trailing separator.
    (path.is_absolute() && !network_or_device).then(|| path.components().collect())
}

/// `path` without the `\\?\` prefix Windows' `canonicalize` adds before a drive letter, which
/// `cmd.exe` and many tools refuse; upstream answers the plain spelling.
fn plain(path: PathBuf) -> PathBuf {
    let stripped = {
        let text = path.to_string_lossy();
        text.strip_prefix("\\\\?\\")
            .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
            .map(PathBuf::from)
    };
    stripped.unwrap_or(path)
}

/// The `display` settings `full` shows: the ones the terminal UI reads (`ConfigDisplayConfig`
/// in `ui-tui/src/gatewayTypes.ts`), the ones `hermes_config::DisplayConfig` defines and the
/// 2 read here (`skin`, `tui_theme`).
const SHOWN_DISPLAY: &[&str] = &[
    "bell_on_complete",
    "busy_ack_enabled",
    "busy_input_mode",
    "details_mode",
    "friendly_tool_labels",
    "inline_diffs",
    "memory_notifications",
    "mouse_tracking",
    "show_cost",
    "show_reasoning",
    "skin",
    "streaming",
    "thinking_mode",
    "tool_progress",
    "tool_progress_command",
    "tui_auto_resume_recent",
    "tui_compact",
    "tui_mouse",
    "tui_status_indicator",
    "tui_statusbar",
    "tui_theme",
];
/// The `display.sections` entries the terminal UI reads (`SECTION_NAMES` in `ui-tui`).
const SHOWN_SECTIONS: &[&str] = &["thinking", "tools", "subagents", "activity"];
/// The `approvals` settings `full` shows: the plain ones of `hermes_config::ApprovalConfig`, the
/// mode and the MCP reload confirmation the terminal UI reads.
const SHOWN_APPROVALS: &[&str] = &["enabled", "require_approval", "mode", "mcp_reload_confirm"];
/// The `voice` settings `full` shows: a keybinding and a mode, never the voice provider's key.
const SHOWN_VOICE: &[&str] = &["record_key", "submit_mode"];
/// The top-level settings `full` shows, numbers only.
const SHOWN_NUMBERS: &[&str] = &["paste_collapse_threshold", "paste_collapse_char_threshold"];

/// What `full` answers: the settings a client shows, each named in the lists above and each
/// present only when it is a plain value (`plain_value`). Nothing else leaves, at any depth: a
/// field added to the config later stays out of the answer until it is listed.
fn client_config(config: &Value) -> Value {
    let mut shown = Map::new();
    if let Some(from) = config.get("display").and_then(Value::as_object) {
        let mut fields = picked(from, SHOWN_DISPLAY);
        let entries = from.get("sections").and_then(Value::as_object);
        let entries = entries.map(|entries| picked(entries, SHOWN_SECTIONS));
        if let Some(entries) = entries.filter(|entries| !entries.is_empty()) {
            fields.insert("sections".into(), Value::Object(entries));
        }
        shown.insert("display".into(), Value::Object(fields));
    }
    if let Some(from) = config.get("approvals").and_then(Value::as_object) {
        shown.insert(
            "approvals".into(),
            Value::Object(picked(from, SHOWN_APPROVALS)),
        );
    }
    for name in SHOWN_NUMBERS {
        if let Some(number) = config.get(*name).filter(|value| value.is_number()) {
            shown.insert((*name).to_owned(), number.clone());
        }
    }
    shown.insert(
        "voice".into(),
        Value::Object(picked(&section(config, "voice"), SHOWN_VOICE)),
    );
    Value::Object(shown)
}

/// Each of `names` that `from` holds as a plain value.
fn picked(from: &Map<String, Value>, names: &[&str]) -> Map<String, Value> {
    names
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), plain_value(from.get(*name)?)?)))
        .collect()
}

/// `value` when it is a string, number or boolean. No setting served here is a URL, so a string
/// that holds one (`//` anywhere, which covers a scheme-relative one too) is left out whole.
fn plain_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) if text.contains("//") => None,
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Some(value.clone()),
        _ => None,
    }
}

/// Seconds since the epoch at which `config.yaml` last changed, or 0 when it is missing.
fn mtime(path: &Path) -> Value {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(json!(0), |since| json!(since.as_secs_f64()))
}

#[cfg(test)]
#[path = "config_get_tests.rs"]
mod tests;
