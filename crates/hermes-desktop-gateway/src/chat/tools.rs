//! Tools in desktop turns: each turn is offered the gateway's built-in tools for the `desktop`
//! platform's toolsets that are in [`OFFERED`], with a terminal bound to this session's command
//! approvals, and reports each call with `tool.start` and `tool.complete`.
//!
//! The model chooses these calls, so this module holds these properties, each tested in
//! `tools_tests.rs`, `tools_approval_tests.rs`, `tools_offered_tests.rs` or below:
//!
//! - Only the tools in [`OFFERED`] (read-only tools, a to-do list and the bound terminal) are
//!   offered; any other tool, including one added later or from MCP or a plugin, is withheld, and
//!   a call to it is refused as unknown before anything runs. The turn's agent starts no review
//!   agent once it ends.
//! - Confirmation is selective, as in the CLI: only a command matching the approval patterns
//!   needs one, and any other command runs at once. One that needs it never runs without a grant:
//!   the terminal is bound to the session's approvals, refuses such a command and makes it the
//!   session's pending request. The answer (`approval.respond`) and the retry turn are not built
//!   yet. A command that runs without a prompt is not behind `read_file`'s guards: it can read
//!   any file the account can read, credential files included.
//! - With no connection to receive `approval.request`, the command is refused outright and
//!   nothing is pending.
//! - A grant is one-use and bound to the exact parameters (`hermes_tools::gateway_approval`).
//! - A grant made before a turn began lapses when that turn ends (`Turn::run`).
//! - A session's approvals are its own: they are kept under a key made for its [`LiveSession`],
//!   whose drop retires its scope and clears them.
//! - `tool.start`'s `context` and `tool.complete`'s `summary` are one line without control,
//!   zero-width, filler, variation selector, tag or direction characters (the ranges in
//!   [`shown`]), at most 200 and 400 characters; known secret values are masked in both, after
//!   those characters are dropped, as the registry masks tool output. `approval.request` carries
//!   only what `gateway_approval` shows, which is printable ASCII.
//! - The tools keep their own data in the gateway's home, not the process's.
//!
//! A stop ends a running command: the terminal gives up on it once the turn's agent is
//! interrupted, which ends the command's process tree, and returns [`STOPPED_COMMAND`], so the
//! agent can end with the call and that result kept. Other tools run until they return. The
//! terminal is offered without `background`, and a background command is refused
//! ([`NO_BACKGROUND`]): a stop could not end it, and nothing in the desktop can list or end it.
//! The refusal covers the `background` parameter and the terminal's own checks cover a trailing
//! `&`, `nohup`, `setsid` and `disown`; a foreground command that starts a process inside itself
//! (`sleep 600 >/dev/null 2>&1 & echo started`) passes both, and a stop does not end that process.
//!
//! The agent reports a call by name and arguments only, starting each batch's calls before they
//! run and finishing them afterwards in call order; a call's `tool_id` pairs its 2 events by name
//! in that order. No `duration_s` is sent: a finish is reported only when the whole batch ends.
//! A call the turn started and never finished (stopped before it ran, or dropped whilst it ran)
//! gets a `tool.complete` with an `error` when the turn ends ([`Unfinished`]).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hermes_agent::agent_loop::ToolRegistry as AgentTools;
use hermes_agent::{AgentCallbacks, InterruptController};
use hermes_config::GatewayConfig;
use hermes_core::secret_values::mask;
use hermes_core::{TerminalBackend, ToolError, ToolHandler, ToolSchema};
use hermes_tools::gateway_approval::{notify_with, GatewayApprovalBinding};
use hermes_tools::{ToolOverrides, ToolRegistry};
use serde_json::{json, Value};

use super::{Chat, LiveSession, Turn};

/// The platform whose toolsets a desktop turn is offered.
const PLATFORM: &str = "desktop";
/// The gateway's one user: every connection holds its one credential.
const USER: &str = "desktop";
/// The longest `context` a `tool.start` carries, in characters.
const CONTEXT_CHARS: usize = 200;
/// The longest `summary` a `tool.complete` carries, in characters.
const SUMMARY_CHARS: usize = 400;
/// The result of a command a stop ended.
pub(super) const STOPPED_COMMAND: &str = "[stopped by the user before it finished]";
/// The error a background command gets: nothing in the desktop could list or end it.
pub(super) const NO_BACKGROUND: &str = "background commands are not available in the desktop \
    yet; run only commands that finish in the foreground";
/// The `error` of a call a turn ended without finishing.
const UNFINISHED: &str = "stopped before it finished";

/// The gateway's tool registry and terminal, built when first needed.
pub(super) struct GatewayTools {
    pub(super) registry: Arc<ToolRegistry>,
    terminal: Arc<dyn TerminalBackend>,
}

impl GatewayTools {
    pub(super) fn new(chat: &Chat) -> Self {
        let terminal = hermes_environments::BackendManager::new(chat.config.terminal.clone())
            .terminal_backend();
        let store = Arc::new(hermes_skills::FileSkillStore::new(chat.skills_root()));
        let skills: Arc<dyn hermes_core::SkillProvider> =
            Arc::new(hermes_skills::SkillManager::new(store));
        let registry = Arc::new(ToolRegistry::new());
        hermes_tools::register_builtin_tools_with_data_dir(
            &registry,
            Arc::clone(&terminal),
            skills,
            chat.home.clone(),
            hermes_tools::unbound_browser(),
            false,
        );
        Self { registry, terminal }
    }
}

/// The only tools a desktop turn may be offered: each is read-only, keeps only its own list in the
/// gateway's home (`todo`), or (the terminal) is bound to the session's approvals and to the stop.
/// Any other tool, including one added later or from MCP or a plugin, is withheld: the desktop
/// cannot yet ask about it or stop it. Read-only is not enough:
/// `search_files` is withheld until it applies `read_file`'s credential and file protections, and
/// `session_search` until sending session text to a summariser needs explicit consent (the
/// registry is built without it, so starting a session opens no sessions database).
pub(super) const OFFERED: &[&str] = &[
    "read_file",
    "skill_view",
    "skills_list",
    "terminal",
    "todo",
    "web_search",
];

/// The schemas a turn under `config` is offered: the platform's toolsets, kept to [`OFFERED`].
fn offered(tools: &GatewayTools, config: &GatewayConfig) -> Vec<ToolSchema> {
    let mut offered =
        hermes_tool_planning::resolve_platform_tool_schemas(config, PLATFORM, &tools.registry);
    offered.retain(|schema| OFFERED.contains(&schema.name.as_str()));
    for schema in offered
        .iter_mut()
        .filter(|schema| schema.name == "terminal")
    {
        if let Some(properties) = schema.parameters.properties.as_mut() {
            properties.shift_remove("background");
        }
    }
    offered
}

/// The names of the tools a turn under `config` is offered, sorted, by toolset.
pub(super) fn offered_by_toolset(
    tools: &GatewayTools,
    config: &GatewayConfig,
) -> BTreeMap<String, Vec<String>> {
    let offered = offered(tools, config);
    let mut by_toolset: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for schema in offered {
        let toolset = tools
            .registry
            .get_tool(&schema.name)
            .map(|tool| tool.toolset);
        by_toolset
            .entry(toolset.unwrap_or_default())
            .or_default()
            .push(schema.name);
    }
    by_toolset
}

/// `/tools`'s listing of `offered` ([`offered_by_toolset`]).
pub(super) fn listing(offered: &BTreeMap<String, Vec<String>>) -> String {
    let count: usize = offered.values().map(Vec::len).sum();
    if count == 0 {
        return "No tools are offered to this backend's turns.".to_string();
    }
    let mut text = format!("Tools offered to this backend's turns ({count}):");
    for (toolset, names) in offered {
        text.push_str(&format!("\n  {toolset}: {}", names.join(", ")));
    }
    text
}

/// What one turn's agent gets: its tools, the schemas the model is offered, and the callbacks
/// that report each call; and the calls they started and have not finished.
pub(super) struct TurnTools {
    pub(super) agent: AgentTools,
    pub(super) offered: Vec<ToolSchema>,
    pub(super) callbacks: AgentCallbacks,
    pub(super) unfinished: Unfinished,
}

/// A turn's calls reported started and not yet finished, oldest first, as `tool_id` and name.
#[derive(Clone, Default)]
pub(super) struct Unfinished(Arc<Mutex<VecDeque<(String, String)>>>);

impl Unfinished {
    /// Ends each call still open with `emit`, given its `tool.complete` payload.
    pub(super) fn close(&self, mut emit: impl FnMut(Value)) {
        let open: Vec<_> = lock(&self.0).drain(..).collect();
        for (id, name) in open {
            emit(json!({"tool_id": id, "name": name, "error": UNFINISHED}));
        }
    }
}

/// The tools of `turn` in `session`, under `config` (the turn's configuration), for an agent
/// interrupted through `stop`.
pub(super) fn for_turn(
    tools: &GatewayTools,
    config: &GatewayConfig,
    turn: &Turn,
    session: &Arc<LiveSession>,
    stop: &InterruptController,
) -> TurnTools {
    let offered = offered(tools, config);
    let (shown_turn, shown_session) = (unslotted(turn), Arc::clone(session));
    let notify = notify_with(move |prompt: String| {
        let listening = shown_turn.emit(
            &shown_session,
            "approval.request",
            approval_request(&prompt),
            None,
        ) > 0;
        async move { listening }
    });
    let mut overrides = ToolOverrides::new();
    hermes_app_runtime::bind_terminal_approval(
        &mut overrides,
        Arc::clone(&tools.terminal),
        GatewayApprovalBinding {
            session_key: session.approval_key().to_string(),
            user_id: USER.to_string(),
            generation: session.approvals().clone(),
            notify,
        },
    );
    if let Some(terminal) = overrides.remove("terminal") {
        let stoppable = Stoppable {
            inner: terminal,
            stop: stop.clone(),
        };
        overrides.insert("terminal".to_string(), Arc::new(stoppable));
    }
    let agent = hermes_app_runtime::bridge_offered_tools_with(&tools.registry, &offered, overrides);
    let unfinished = Unfinished::default();
    TurnTools {
        agent,
        offered,
        callbacks: callbacks(turn, session, &unfinished),
        unfinished,
    }
}

/// A tool that gives up when its turn's agent is interrupted: dropping the call ends what it
/// started (the terminal's process tree).
pub(super) struct Stoppable {
    pub(super) inner: Arc<dyn ToolHandler>,
    pub(super) stop: InterruptController,
}

#[async_trait::async_trait]
impl ToolHandler for Stoppable {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        if params.get("background").and_then(Value::as_bool) == Some(true) {
            return Err(ToolError::ExecutionFailed(NO_BACKGROUND.to_string()));
        }
        tokio::select! {
            biased;
            () = self.stop.interrupted() => Ok(STOPPED_COMMAND.to_string()),
            done = self.inner.execute(params) => done,
        }
    }

    fn schema(&self) -> ToolSchema {
        self.inner.schema()
    }
}

/// `tool.start` before each call and `tool.complete` after it, paired by `tool_id`.
fn callbacks(turn: &Turn, session: &Arc<LiveSession>, unfinished: &Unfinished) -> AgentCallbacks {
    let running = Arc::clone(&unfinished.0);
    let calls = Arc::new(AtomicU64::new(0));
    let new_id = {
        let (calls, turn_id) = (calls, turn.turn_id.clone());
        move || format!("{turn_id}-{}", calls.fetch_add(1, Ordering::Relaxed) + 1)
    };
    let (start_turn, start_session) = (unslotted(turn), Arc::clone(session));
    let (started, start_id) = (Arc::clone(&running), new_id.clone());
    let (end_turn, end_session) = (unslotted(turn), Arc::clone(session));
    AgentCallbacks {
        on_tool_start: Some(Box::new(move |name: &str, arguments: &Value| {
            let id = start_id();
            lock(&started).push_back((id.clone(), name.to_string()));
            let payload = json!({"tool_id": id, "name": name, "context": context(arguments)});
            start_turn.emit(&start_session, "tool.start", payload, None);
        })),
        on_tool_complete: Some(Box::new(move |name: &str, result: &str| {
            let id = {
                let mut running = lock(&running);
                running
                    .iter()
                    .position(|(_, started)| started == name)
                    .and_then(|at| running.remove(at))
                    .map_or_else(&new_id, |(id, _)| id)
            };
            let payload =
                json!({"tool_id": id, "name": name, "summary": shown(result, SUMMARY_CHARS)});
            end_turn.emit(&end_session, "tool.complete", payload, None);
        })),
        ..AgentCallbacks::default()
    }
}

/// `turn` for sending its tools' events: without its slot, which only its last event releases,
/// so a tool still running after the turn cannot hold it.
fn unslotted(turn: &Turn) -> Turn {
    Turn {
        slot: None,
        ..turn.clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A call's one-line preview: the command, path, address or query it names, else its arguments.
fn context(arguments: &Value) -> String {
    let named = ["command", "path", "file_path", "url", "query", "pattern"]
        .iter()
        .find_map(|key| arguments.get(*key).and_then(Value::as_str));
    match (named, arguments) {
        (Some(text), _) => shown(text, CONTEXT_CHARS),
        (None, Value::Null) => String::new(),
        (None, other) => shown(&other.to_string(), CONTEXT_CHARS),
    }
}

/// `text` on one line for a terminal, at most `limit` characters: control, zero-width, filler,
/// variation selector, tag and direction characters dropped, then known secret values masked
/// and white space collapsed, so a call cannot redraw the screen, hide text, reorder what is
/// shown or split a secret to keep it unmasked.
fn shown(text: &str, limit: usize) -> String {
    let hidden = |c: &char| {
        (c.is_control() && !c.is_whitespace())
            || matches!(c, '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}' | '\u{1160}'
                | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}' | '\u{e0100}'..='\u{e01ef}')
    };
    let kept: String = text.chars().filter(|c| !hidden(c)).collect();
    let line = mask(&kept).split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    line.chars().take(limit - 3).chain("...".chars()).collect()
}

/// The `approval.request` payload for the prompt `gateway_approval` sends: the command from its
/// first code block, and the other parameters the grant is bound to. Neither holds a backtick,
/// which the prompt refuses, so its fences are unambiguous.
fn approval_request(prompt: &str) -> Value {
    let block = |label: &str| {
        prompt
            .split_once(&format!("{label}:\n```\n"))
            .and_then(|(_, rest)| rest.split_once("\n```"))
            .map(|(block, _)| block.to_string())
    };
    let command = block("Command").unwrap_or_else(|| prompt.to_string());
    let others = block("Other parameters").unwrap_or_else(|| "none".to_string());
    json!({
        "command": command,
        "description": format!("needs approval to run once; other parameters: {others}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_is_one_short_line_without_hidden_characters() {
        assert_eq!(
            context(&json!({"command": "ls\u{1b}[2J -la\n\u{202e}x"})),
            "ls[2J -la x"
        );
        assert_eq!(context(&json!({"path": "/tmp/a"})), "/tmp/a");
        assert_eq!(context(&json!({"todos": [1]})), r#"{"todos":[1]}"#);
        assert_eq!(context(&Value::Null), "");
        let long = shown(&"x".repeat(500), 10);
        assert_eq!(long, "xxxxxxx...");
        // Zero-width, soft hyphen, isolate and direction marks all go.
        let hidden = "a\u{200b}\u{00ad}\u{061c}\u{2066}\u{2060}\u{feff}\u{7}b\u{2069}";
        assert_eq!(shown(hidden, CONTEXT_CHARS), "ab");
        assert_eq!(shown(&"y".repeat(1000), SUMMARY_CHARS).chars().count(), 400);
        assert_eq!(
            context(&json!({"command": "z".repeat(300)}))
                .chars()
                .count(),
            200
        );
    }

    #[test]
    fn a_preview_drops_fillers_variation_selectors_and_tags() {
        let hidden = "a\u{034f}\u{115f}\u{1160}\u{3164}\u{fe00}\u{fe0f}\u{fff9}\u{fffb}\u{e0001}\
                      \u{e0041}\u{e007f}\u{e0100}\u{e01ef}\u{180b}\u{180d}\u{180f}\u{ffa0}\
                      \u{17b4}\u{17b5}b";
        assert_eq!(shown(hidden, CONTEXT_CHARS), "ab");
    }

    #[test]
    fn a_preview_masks_a_secret_split_by_a_hidden_character() {
        let value = uuid::Uuid::new_v4().simple().to_string();
        hermes_core::secret_values::register("DESKTOP_SPLIT_PREVIEW_API_KEY", &value);
        let split = format!("{}\u{200b}{}", &value[..8], &value[8..]);
        let preview = context(&json!({"command": format!("echo {split}")}));
        assert!(!preview.contains(&value), "{preview}");
    }

    #[test]
    fn a_preview_masks_known_secret_values() {
        // Made at run time: a random value the registry takes as a secret.
        let value = uuid::Uuid::new_v4().simple().to_string();
        hermes_core::secret_values::register("DESKTOP_PREVIEW_API_KEY", &value);
        let preview = context(&json!({"command": format!("curl -H 'Bearer {value}' x")}));
        assert!(!preview.contains(&value), "{preview}");
        let bare = context(&json!({"token": value}));
        assert!(!bare.contains(&value), "{bare}");
    }

    #[test]
    fn the_listing_names_each_toolsets_tools() {
        let offered = BTreeMap::from([
            (
                "file".to_string(),
                vec!["read_file".to_string(), "write_file".to_string()],
            ),
            ("terminal".to_string(), vec!["terminal".to_string()]),
        ]);
        assert_eq!(
            listing(&offered),
            "Tools offered to this backend's turns (3):\n  file: read_file, write_file\n  terminal: terminal"
        );
        assert_eq!(
            listing(&BTreeMap::new()),
            "No tools are offered to this backend's turns."
        );
    }

    #[test]
    fn closing_ends_each_open_call_once() {
        let unfinished = Unfinished::default();
        lock(&unfinished.0).extend([
            ("t-1".into(), "terminal".into()),
            ("t-2".into(), "read_file".into()),
        ]);
        let mut sent = Vec::new();
        unfinished.close(|payload| sent.push(payload));
        assert_eq!(
            sent,
            [
                json!({"tool_id": "t-1", "name": "terminal", "error": UNFINISHED}),
                json!({"tool_id": "t-2", "name": "read_file", "error": UNFINISHED}),
            ]
        );
        unfinished.close(|payload| panic!("closed twice: {payload}"));
    }

    #[test]
    fn an_approval_request_names_the_command_and_its_other_parameters() {
        let prompt = "Approval needed to run this command once.\nCommand:\n```\nrm -r /tmp/a\n```\n\
                      Other parameters:\n```\n{\"timeout\":5}\n```\nReply /approve to run it once, or /deny.";
        let request = approval_request(prompt);
        assert_eq!(request["command"], "rm -r /tmp/a");
        assert_eq!(
            request["description"],
            "needs approval to run once; other parameters: {\"timeout\":5}"
        );
        let bare = "Approval needed to run this command once.\nCommand:\n```\nsudo ls\n```\n\
                    Other parameters: none\nReply /approve to run it once, or /deny.";
        assert_eq!(
            approval_request(bare)["description"],
            "needs approval to run once; other parameters: none"
        );
        assert_eq!(approval_request("odd")["command"], "odd");
    }
}
