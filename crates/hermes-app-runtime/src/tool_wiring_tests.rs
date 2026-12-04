use std::sync::Mutex;

use hermes_core::{AgentError, CommandOutput, TerminalBackend, ToolHandler};
use hermes_tools::gateway_approval::{self, GatewayApprovalBinding, Resolution};
use hermes_tools::tools::terminal::TerminalHandler;
use serde_json::json;

use super::*;

/// A terminal backend that records each command it runs.
#[derive(Default)]
struct RecordingTerminal {
    ran: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl TerminalBackend for RecordingTerminal {
    async fn execute_command(
        &self,
        command: &str,
        _timeout: Option<u64>,
        _workdir: Option<&str>,
        _background: bool,
        _pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        self.ran.lock().unwrap().push(command.to_string());
        Ok(CommandOutput {
            exit_code: 0,
            stdout: format!("ran {command}"),
            stderr: String::new(),
        })
    }
    async fn read_file(
        &self,
        _path: &str,
        _offset: Option<u64>,
        _limit: Option<u64>,
    ) -> Result<String, AgentError> {
        unreachable!()
    }
    async fn write_file(&self, _path: &str, _content: &str) -> Result<(), AgentError> {
        unreachable!()
    }
    async fn file_exists(&self, _path: &str) -> Result<bool, AgentError> {
        unreachable!()
    }
}

const CONFIRM: &str = "git reset --hard HEAD~1";

/// A registry holding only the stock terminal, which has no approval binding,
/// and the list of tools a turn offers the model.
fn registry(backend: &Arc<RecordingTerminal>) -> (ToolRegistry, Vec<ToolSchema>) {
    let tools = ToolRegistry::new();
    let terminal = TerminalHandler::new(backend.clone());
    let schema = terminal.schema();
    tools.register(
        "terminal",
        "terminal",
        schema.clone(),
        Arc::new(terminal),
        Arc::new(|| true),
        Vec::new(),
        true,
        "",
        "",
        None,
    );
    (tools, vec![schema])
}

/// A binding for `session_key` whose request always reaches the user.
fn binding(session_key: &str) -> GatewayApprovalBinding {
    GatewayApprovalBinding {
        session_key: session_key.to_string(),
        user_id: "4242".to_string(),
        generation: Default::default(),
        notify: gateway_approval::notify_with(|_text: String| async { true }),
    }
}

/// Runs `command` through the bridged terminal. In the background, so a
/// command that runs writes no verification evidence to the user's home.
fn run(tools: &AgentToolRegistry, command: &str) -> Result<String, String> {
    let output = (tools.get("terminal").expect("terminal offered").handler)(json!({
        "command": command,
        "background": true,
    }))
    .map_err(|e| e.to_string())?;
    match serde_json::from_str::<Value>(&output) {
        Ok(Value::Object(map)) if map.contains_key("error") => Err(output),
        _ => Ok(output),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_command_is_refused_without_an_approval_binding() {
    let backend = Arc::new(RecordingTerminal::default());
    let (tools, offered) = registry(&backend);
    let bridged = bridge_offered_tools_with(&tools, &offered, ToolOverrides::new());

    let err = run(&bridged, CONFIRM).unwrap_err();
    assert!(err.contains("Silence is not consent"), "{err}");
    assert!(backend.ran.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bound_terminal_makes_a_confirm_command_the_pending_request() {
    let session_key = "app-runtime-test:pending";
    let backend = Arc::new(RecordingTerminal::default());
    let (tools, offered) = registry(&backend);
    let mut overrides = ToolOverrides::new();
    bind_terminal_approval(&mut overrides, backend.clone(), binding(session_key));
    let bridged = bridge_offered_tools_with(&tools, &offered, overrides);

    let err = run(&bridged, CONFIRM).unwrap_err();
    assert!(err.contains("can reply /approve or /deny"), "{err}");
    assert!(backend.ran.lock().unwrap().is_empty());
    assert_eq!(
        gateway_approval::approve(session_key, "4242"),
        Resolution::Resolved
    );
    gateway_approval::clear(session_key);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bound_terminal_runs_a_safe_command() {
    let session_key = "app-runtime-test:safe";
    let backend = Arc::new(RecordingTerminal::default());
    let (tools, offered) = registry(&backend);
    let mut overrides = ToolOverrides::new();
    bind_terminal_approval(&mut overrides, backend.clone(), binding(session_key));
    let bridged = bridge_offered_tools_with(&tools, &offered, overrides);

    let output = run(&bridged, "echo hello").unwrap();
    assert!(output.contains("ran echo hello"), "{output}");
    assert_eq!(*backend.ran.lock().unwrap(), ["echo hello"]);
    assert_eq!(
        gateway_approval::approve(session_key, "4242"),
        Resolution::NothingPending
    );
}

#[test]
fn the_bridge_offers_only_the_offered_tools() {
    let backend = Arc::new(RecordingTerminal::default());
    let (tools, _) = registry(&backend);
    let bridged = bridge_offered_tools_with(&tools, &[], ToolOverrides::new());
    assert!(bridged.get("terminal").is_none());
}
