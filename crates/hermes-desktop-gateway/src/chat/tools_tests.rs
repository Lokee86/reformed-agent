//! Tools in desktop turns: a turn runs a safe command and reports it with `tool.start` and
//! `tool.complete`, and keeps the tools' data in the gateway's home; a stop keeps what the turn's
//! tools already did, ends a running command, or closes a call that has not finished. Command
//! approval is in `tools_approval_tests.rs` and which tools a turn is offered in
//! `tools_offered_tests.rs`; both share this scripted model.
// Elsewhere the scripted model's command helpers go unused.
#![cfg_attr(not(unix), allow(dead_code))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Mutex;

use hermes_core::ToolHandler;
use tokio::sync::mpsc::UnboundedReceiver;

#[cfg(unix)]
use super::admissions_tests::next_event;
use super::admissions_tests::{canonical, create, gateway, submit, CLOSED};
use super::*;

/// One scripted model reply.
#[derive(Clone)]
pub(super) enum Reply {
    /// A call to `tool` with these JSON arguments.
    Tool(&'static str, String),
    /// One reply that calls each of these tools, with these JSON arguments.
    Batch(Vec<(String, String)>),
    Text(&'static str),
    /// Streams the text, then waits.
    Stall(&'static str),
}

/// A scripted OpenAI-compatible model: connection `n` gets `script[n]` (text `done` after the
/// script ends); every request body is kept.
pub(super) struct Model {
    pub(super) api: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    /// The messages of request `n`.
    fn messages(&self, n: usize) -> Vec<Value> {
        let requests = self.requests.lock().unwrap();
        requests[n]["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The text of every `tool` message in request `n`.
    pub(super) fn tool_results(&self, n: usize) -> Vec<String> {
        self.messages(n)
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].to_string())
            .collect()
    }

    /// The tool names request `n` offered.
    pub(super) fn offered(&self, n: usize) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests[n]["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    let chunk = json!({"id": "c", "object": "chat.completion.chunk", "model": "m",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    format!("data: {chunk}\n\n")
}

/// A streamed reply that calls each of `calls`, as name and JSON arguments.
fn tool_calls(calls: &[(String, String)]) -> String {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(n, (name, arguments))| {
            json!({"index": n, "id": format!("call_{}", n + 1), "type": "function",
                "function": {"name": name, "arguments": arguments}})
        })
        .collect();
    let call = json!({ "tool_calls": calls });
    chunk(call, None) + &chunk(json!({}), Some("tool_calls")) + "data: [DONE]\n\n"
}

fn answer(mut stream: TcpStream, reply: Reply, requests: Arc<Mutex<Vec<Value>>>) {
    let mut reader = BufReader::new(&stream);
    let (mut line, mut length) = (String::new(), 0);
    while reader.read_line(&mut line).unwrap() > 2 {
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        line.clear();
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    requests
        .lock()
        .unwrap()
        .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let body = match &reply {
        Reply::Tool(name, arguments) => tool_calls(&[(name.to_string(), arguments.clone())]),
        Reply::Batch(calls) => tool_calls(calls),
        Reply::Text(text) => {
            chunk(json!({"content": text}), None)
                + &chunk(json!({}), Some("stop"))
                + "data: [DONE]\n\n"
        }
        Reply::Stall(text) => chunk(json!({"content": text}), None),
    };
    let _ = stream.write_all(format!("{head}{body}").as_bytes());
    if matches!(reply, Reply::Stall(_)) {
        std::thread::sleep(Duration::from_secs(120));
    }
}

pub(super) fn model(script: Vec<Reply>) -> Model {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&requests);
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().flatten().enumerate() {
            let reply = script.get(n).cloned().unwrap_or(Reply::Text("done"));
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || answer(stream, reply, kept));
        }
    });
    Model { api, requests }
}

pub(super) fn terminal(command: &str) -> Reply {
    Reply::Tool("terminal", json!({ "command": command }).to_string())
}

/// The last `tool` message the model was sent in request `n`.
pub(super) fn last_tool_result(model: &Model, n: usize) -> String {
    model.tool_results(n).pop().unwrap_or_default()
}

/// The events up to the turn's `message.complete`, that one included.
pub(super) async fn turn_events(events: &mut UnboundedReceiver<Outgoing>) -> Vec<Value> {
    let mut seen = Vec::new();
    while seen
        .last()
        .is_none_or(|e: &Value| e["type"] != "message.complete")
    {
        let frame = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("an event within 10 s")
            .expect("the session streams");
        seen.push(serde_json::from_str::<Value>(&frame.text).unwrap()["params"].clone());
    }
    seen
}

#[cfg(unix)]
/// Waits until `done` holds, for up to 10 seconds.
pub(super) async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what} within 10 s");
}

#[cfg(unix)]
/// The rows saved for `session`, tool results included.
fn saved(home: &std::path::Path, session: &str) -> Vec<Message> {
    SessionPersistence::new(home).load_session(session).unwrap()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_safe_command_runs_and_is_reported_by_tool_start_and_tool_complete() {
    let home = tempfile::tempdir().unwrap();
    let model = model(vec![terminal("echo g4b-ran"), Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();

    let seen = turn_events(&mut events).await;
    let of = |kind: &str| {
        seen.iter()
            .filter(|e| e["type"] == kind)
            .collect::<Vec<_>>()
    };
    let (starts, completes) = (of("tool.start"), of("tool.complete"));
    assert_eq!((starts.len(), completes.len()), (1, 1), "{seen:?}");
    let (start, complete) = (starts[0], completes[0]);
    assert_eq!(start["payload"]["name"], "terminal", "{start}");
    assert_eq!(start["payload"]["context"], "echo g4b-ran", "{start}");
    let id = start["payload"]["tool_id"].as_str().unwrap().to_string();
    assert_eq!(complete["payload"]["tool_id"], id.as_str(), "{complete}");
    assert_eq!(complete["payload"]["name"], "terminal", "{complete}");
    assert!(complete["payload"].get("error").is_none(), "{complete}");
    let summary = complete["payload"]["summary"].as_str().unwrap();
    assert!(summary.contains("g4b-ran"), "{complete}");
    let end = seen.last().unwrap();
    assert_eq!(end["payload"]["status"], "complete", "{end}");
    assert_eq!(end["payload"]["text"], "done", "{end}");

    // The model was offered the terminal, and saw the command's output.
    assert!(model.offered(0).contains(&"terminal".to_string()));
    assert!(model.tool_results(1).iter().any(|r| r.contains("g4b-ran")));
}

/// The tools' own data (here the todo list) lands in the gateway's home.
#[tokio::test(flavor = "multi_thread")]
async fn the_tools_keep_their_data_in_the_gateways_home() {
    let home = tempfile::tempdir().unwrap();
    let todo = json!({"action": "create", "title": "g4b-todo"}).to_string();
    let model = model(vec![Reply::Tool("todo", todo), Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    turn_events(&mut events).await;

    let kept = std::fs::read_to_string(home.path().join("todos.json")).unwrap_or_default();
    assert!(
        kept.contains("g4b-todo"),
        "{kept:?}; {:?}",
        model.tool_results(1)
    );
}

/// Starting a session opens no sessions database: building the tools would otherwise create its
/// tables and index on the request's worker, waiting up to 30 s on another writer's lock.
#[tokio::test]
async fn a_session_starts_without_opening_the_sessions_database() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), CLOSED);
    let (conn, _events) = canonical(1);
    create(&chat, &conn).await;

    assert!(!home.path().join("sessions.db").exists());
}

/// A stop between the model's chunks lets the agent end where it can keep what it did: the
/// command's call and output are saved with the prompt.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_after_a_command_ran_keeps_the_command_in_the_session() {
    let home = tempfile::tempdir().unwrap();
    let model = model(vec![terminal("echo g4b-kept"), Reply::Stall("par")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    next_event(&mut events, "tool.complete").await;
    next_event(&mut events, "message.delta").await;

    chat.call(&conn, "session.interrupt", json!({"session_id": session}))
        .await
        .unwrap();
    let end = next_event(&mut events, "message.complete").await;
    assert_eq!(end["payload"]["status"], "interrupted", "{end}");
    let history = saved(home.path(), &session);
    let kept = |m: &Message| {
        m.content
            .as_deref()
            .unwrap_or_default()
            .contains("g4b-kept")
    };
    assert!(
        history
            .iter()
            .any(|m| m.role == MessageRole::Tool && kept(m)),
        "{history:?}"
    );
}

/// A stop whilst a command runs ends the turn within about a second, and the command with it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_whilst_a_command_runs_ends_the_command_with_the_turn() {
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("finished");
    let command = format!("sleep 3 && touch {}", marker.display());
    let model = model(vec![terminal(&command), Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    next_event(&mut events, "tool.start").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = Instant::now();
    chat.call(&conn, "session.interrupt", json!({"session_id": session}))
        .await
        .unwrap();
    let end = next_event(&mut events, "message.complete").await;
    assert_eq!(end["payload"]["status"], "interrupted", "{end}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!marker.exists(), "the stopped command ran on");
    // The call is kept, with a result that says it was stopped.
    let history = saved(home.path(), &session);
    let stopped = |m: &Message| m.content.as_deref() == Some(super::tools::STOPPED_COMMAND);
    assert!(
        history
            .iter()
            .any(|m| m.role == MessageRole::Tool && stopped(m)),
        "{history:?}"
    );
}

/// The terminal is offered without `background`, and a background command the model asks for
/// anyway is refused before it runs: nothing in the desktop could list or end it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_background_command_is_refused_and_not_offered() {
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("background-ran");
    let command = format!("sleep 2; touch {}", marker.display());
    let call = json!({"command": command, "background": true}).to_string();
    let model = model(vec![Reply::Tool("terminal", call), Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    turn_events(&mut events).await;

    let result = last_tool_result(&model, 1);
    assert!(result.contains(super::tools::NO_BACKGROUND), "{result}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!marker.exists(), "the background command ran");
    let requests = model.requests.lock().unwrap();
    let tools = requests[0]["tools"].as_array().unwrap();
    let terminal = tools
        .iter()
        .find(|t| t["function"]["name"] == "terminal")
        .unwrap();
    let parameters = &terminal["function"]["parameters"]["properties"];
    assert!(parameters.get("command").is_some(), "{terminal}");
    assert!(parameters.get("background").is_none(), "{terminal}");
}

/// A tool that takes 3 seconds and cannot be stopped, offered in place of `todo`.
struct Slow;

#[async_trait::async_trait]
impl ToolHandler for Slow {
    async fn execute(&self, _: Value) -> Result<String, hermes_core::ToolError> {
        tokio::time::sleep(Duration::from_secs(3)).await;
        Ok("late".to_string())
    }

    fn schema(&self) -> hermes_core::ToolSchema {
        let parameters = hermes_core::JsonSchema::object(Default::default(), Vec::new());
        hermes_core::ToolSchema::new("todo", "takes 3 seconds", parameters)
    }
}

/// A stop whilst a tool that cannot be stopped runs ends the turn after the grace, and that
/// call gets a closing `tool.complete` with an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_closes_a_call_that_has_not_finished() {
    let home = tempfile::tempdir().unwrap();
    let model = model(vec![
        Reply::Tool("todo", "{}".to_string()),
        Reply::Text("done"),
    ]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    let registry = &chat.gateway_tools().registry;
    let toolset = registry.get_tool("todo").unwrap().toolset;
    registry.register(
        "todo",
        toolset,
        Slow.schema(),
        Arc::new(Slow),
        Arc::new(|| true),
        Vec::new(),
        false,
        "takes 3 seconds",
        "",
        None,
    );
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let start = super::admissions_tests::next_event(&mut events, "tool.start").await;

    chat.call(&conn, "session.interrupt", json!({"session_id": session}))
        .await
        .unwrap();
    let seen = turn_events(&mut events).await;
    let closed = seen
        .iter()
        .find(|e| e["type"] == "tool.complete")
        .expect("a closing tool.complete");
    assert_eq!(closed["payload"]["tool_id"], start["payload"]["tool_id"]);
    assert_eq!(closed["payload"]["error"], "stopped before it finished");
    let end = seen.last().unwrap();
    assert_eq!(end["payload"]["status"], "interrupted", "{end}");
}

/// The stoppable terminal offers the schema of the terminal it wraps.
#[test]
fn a_stoppable_tool_offers_its_inner_schema() {
    let stoppable = super::tools::Stoppable {
        inner: Arc::new(Slow),
        stop: InterruptController::new(),
    };
    assert_eq!(stoppable.schema().name, Slow.schema().name);
    assert_eq!(stoppable.schema().description, "takes 3 seconds");
}
