//! Slash commands and pasted text as the terminal UI and Hermes Desktop send them:
//! `slash.exec` first, `command.dispatch` when it refuses, and `paste.collapse`.

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

const TOKEN: &str = "0123456789abcdef0123456789abcdef-test-token";

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const CONFIG: &str = "quick_commands:\n  rn:\n    type: alias\n    target: /review-notes\n  \
                      up:\n    type: exec\n    command: uptime\n  nt:\n    type: alias\n  \
                      bg:\n    type: bogus\n    target: /review-notes\n";

/// A gateway whose home has one installed skill, `review-notes`, and the quick commands above.
async fn start() -> (Socket, tempfile::TempDir) {
    start_config(CONFIG).await
}

async fn start_config(yaml: &str) -> (Socket, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), yaml).unwrap();
    let skill = home.path().join("skills").join("review-notes");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: review-notes\ndescription: Review the notes\n---\nList the open points in the notes.\n",
    )
    .unwrap();
    let config = hermes_config::load_config(home.path().to_str()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(hermes_desktop_gateway::serve(
        listener,
        TOKEN.to_string(),
        hermes_desktop_gateway::Chat::new(config),
    ));
    let request = format!("ws://{addr}/api/ws?token={TOKEN}")
        .into_client_request()
        .unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(next(&mut socket).await["params"]["type"], "gateway.ready");
    (socket, home)
}

async fn next(socket: &mut Socket) -> Value {
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(20), socket.next())
            .await
            .expect("no frame within 20 seconds")
            .expect("socket closed")
            .unwrap();
        if let Message::Text(text) = frame {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

async fn call(socket: &mut Socket, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
    socket
        .send(Message::text(request.to_string()))
        .await
        .unwrap();
    loop {
        let frame = next(socket).await;
        if frame["id"] == 7 {
            return frame;
        }
    }
}

async fn session(socket: &mut Socket) -> String {
    let reply = call(socket, "session.create", json!({"cols": 80})).await;
    reply["result"]["session_id"].as_str().unwrap().to_string()
}

fn error(reply: &Value) -> (i64, &str) {
    let error = &reply["error"];
    (
        error["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("no error in {reply}")),
        error["message"].as_str().unwrap(),
    )
}

#[tokio::test]
async fn slash_exec_refuses_an_unknown_session_and_an_empty_or_malformed_command() {
    let (mut socket, _home) = start().await;
    let reply = call(
        &mut socket,
        "slash.exec",
        json!({"command": "version", "session_id": "nope"}),
    )
    .await;
    assert_eq!(error(&reply), (4001, "session not found"));
    let id = session(&mut socket).await;
    let reply = call(
        &mut socket,
        "slash.exec",
        json!({"command": "  / ", "session_id": id}),
    )
    .await;
    assert_eq!(error(&reply), (4004, "empty command"));
    let reply = call(
        &mut socket,
        "slash.exec",
        json!({"command": 3, "session_id": id}),
    )
    .await;
    assert_eq!(error(&reply), (4000, "command must be a string"));
}

#[tokio::test]
async fn slash_exec_answers_the_commands_this_backend_serves() {
    let (mut socket, _home) = start().await;
    let id = session(&mut socket).await;
    let version = call(
        &mut socket,
        "slash.exec",
        json!({"command": "/version", "session_id": id}),
    )
    .await;
    assert_eq!(
        version["result"]["output"],
        hermes_core::version::version_label()
    );
    let tools = call(
        &mut socket,
        "slash.exec",
        json!({"command": "tools", "session_id": id}),
    )
    .await;
    // The tools this backend's turns are offered, by toolset: the default desktop toolsets
    // include the terminal.
    let listing = tools["result"]["output"].as_str().unwrap();
    assert!(
        listing.starts_with("Tools offered to this backend's turns ("),
        "{tools}"
    );
    assert!(
        listing.contains(": ") && listing.contains("terminal"),
        "{tools}"
    );
    let skills = call(
        &mut socket,
        "slash.exec",
        json!({"command": "skills list", "session_id": id}),
    )
    .await;
    let listing = skills["result"]["output"].as_str().unwrap();
    assert!(listing.contains("available=1 blocked=0"), "{listing}");
}

#[tokio::test]
async fn slash_exec_sends_what_command_dispatch_serves_there_and_names_the_rest() {
    let (mut socket, _home) = start().await;
    let id = session(&mut socket).await;
    for (command, name) in [
        ("queue later", "queue"),
        ("Review-Notes now", "review-notes"),
        ("rn", "rn"),
    ] {
        let reply = call(
            &mut socket,
            "slash.exec",
            json!({"command": command, "session_id": id}),
        )
        .await;
        assert_eq!(
            error(&reply),
            (4018, format!("use command.dispatch for /{name}").as_str())
        );
    }
    // An exec quick command is one command.dispatch refuses, so it is named, not sent there.
    for (command, name) in [("frobnicate x", "frobnicate"), ("up", "up")] {
        let reply = call(
            &mut socket,
            "slash.exec",
            json!({"command": command, "session_id": id}),
        )
        .await;
        assert_eq!(
            error(&reply),
            (
                4018,
                format!("/{name} is not available on this backend").as_str()
            )
        );
    }
}

#[tokio::test]
async fn command_dispatch_serves_aliases_skills_queue_and_steer() {
    let (mut socket, _home) = start().await;
    let alias = call(
        &mut socket,
        "command.dispatch",
        json!({"name": "rn", "arg": ""}),
    )
    .await;
    assert_eq!(
        alias["result"],
        json!({"type": "alias", "target": "review-notes"})
    );
    let skill = call(
        &mut socket,
        "command.dispatch",
        json!({"name": "/review-notes", "arg": "for Friday"}),
    )
    .await;
    let result = &skill["result"];
    assert_eq!(
        (&result["type"], &result["name"]),
        (&json!("skill"), &json!("review-notes"))
    );
    let message = result["message"].as_str().unwrap();
    assert!(
        message.contains("List the open points in the notes."),
        "{message}"
    );
    assert!(message.contains("for Friday"), "{message}");
    let queued = call(
        &mut socket,
        "command.dispatch",
        json!({"name": "q", "arg": "then this"}),
    )
    .await;
    assert_eq!(
        queued["result"],
        json!({"type": "send", "message": "then this"})
    );
    let steer = call(
        &mut socket,
        "command.dispatch",
        json!({"name": "steer", "arg": "shorter"}),
    )
    .await;
    assert_eq!(
        steer["result"],
        json!({"type": "send", "message": "shorter"})
    );
    let empty = call(&mut socket, "command.dispatch", json!({"name": "queue"})).await;
    assert_eq!(error(&empty), (4004, "usage: /queue <prompt>"));
}

#[tokio::test]
async fn command_dispatch_runs_no_exec_quick_command_and_names_an_unknown_one() {
    let (mut socket, _home) = start().await;
    let exec = call(&mut socket, "command.dispatch", json!({"name": "up"})).await;
    assert_eq!(
        error(&exec),
        (
            4018,
            "quick command /up runs a shell command, which this backend does not run"
        )
    );
    let unknown = call(&mut socket, "command.dispatch", json!({"name": "nope"})).await;
    assert_eq!(
        error(&unknown),
        (4018, "not a quick/plugin/bundle/skill command: nope")
    );
    let malformed = call(&mut socket, "command.dispatch", json!({"name": ["x"]})).await;
    assert_eq!(error(&malformed), (4000, "name must be a string"));
}

#[tokio::test]
async fn command_dispatch_names_a_quick_command_with_no_target_or_an_unknown_type() {
    let (mut socket, _home) = start().await;
    let no_target = call(&mut socket, "command.dispatch", json!({"name": "nt"})).await;
    assert_eq!(error(&no_target), (4018, "quick command /nt has no target"));
    let bogus = call(&mut socket, "command.dispatch", json!({"name": "bg"})).await;
    assert_eq!(
        error(&bogus),
        (4018, "quick command /bg has unsupported type bogus")
    );
}

/// The number in `[Pasted text #<n>: ...` and the `HHMMSS` second of day in its file name.
fn paste_number_and_second(reply: &Value) -> (u64, u64) {
    let placeholder = reply["result"]["placeholder"].as_str().unwrap();
    let number = placeholder["[Pasted text #".len()..]
        .split(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let path = std::path::Path::new(reply["result"]["path"].as_str().unwrap());
    let clock = path
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('_')
        .next()
        .unwrap();
    let field = |at: usize| clock[at..at + 2].parse::<u64>().unwrap();
    (number, field(0) * 3600 + field(2) * 60 + field(4))
}

#[tokio::test]
async fn paste_collapse_takes_the_next_number_when_a_file_already_has_it() {
    let (mut socket, home) = start().await;
    let first = call(&mut socket, "paste.collapse", json!({"text": "first"})).await;
    let (number, second) = paste_number_and_second(&first);
    // Files an earlier run left for the next 20 numbers, at this second and the 30 after it
    // (a loaded host can stall the second paste for some seconds); file names use UTC.
    let pastes = home.path().join("pastes");
    let mut left = Vec::new();
    for taken in number + 1..=number + 20 {
        for later in second..=second + 30 {
            let s = later % 86_400;
            let name = format!(
                "paste_{taken}_{:02}{:02}{:02}.txt",
                s / 3600,
                s / 60 % 60,
                s % 60
            );
            std::fs::write(pastes.join(&name), "earlier").unwrap();
            left.push(pastes.join(name));
        }
    }
    let next = call(&mut socket, "paste.collapse", json!({"text": "next"})).await;
    let (next_number, _) = paste_number_and_second(&next);
    assert!(
        next_number > number + 20,
        "took #{next_number}, a number left on disk"
    );
    let path = std::path::PathBuf::from(next["result"]["path"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "next");
    for file in left {
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "earlier",
            "{}",
            file.display()
        );
    }
}

#[tokio::test]
async fn paste_collapse_saves_each_paste_to_its_own_owner_only_file() {
    let (mut socket, home) = start().await;
    let reply = call(
        &mut socket,
        "paste.collapse",
        json!({"text": "one\ntwo\nthree"}),
    )
    .await;
    let result = &reply["result"];
    assert_eq!(result["lines"], 3);
    let path = std::path::PathBuf::from(result["path"].as_str().unwrap());
    assert_eq!(path.parent().unwrap(), home.path().join("pastes"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\nthree");
    let placeholder = result["placeholder"].as_str().unwrap();
    assert!(placeholder.starts_with("[Pasted text #"), "{placeholder}");
    assert!(
        placeholder.ends_with(&format!(": 3 lines \u{2192} {}]", path.display())),
        "{placeholder}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let again = call(&mut socket, "paste.collapse", json!({"text": "four"})).await;
    assert_ne!(again["result"]["path"], result["path"]);
    let empty = call(&mut socket, "paste.collapse", json!({"text": ""})).await;
    assert_eq!(error(&empty), (4004, "empty paste"));
}

/// Upstream's paste file takes the folder's access list; here it is owner-only even in a folder
/// everyone may read.
#[cfg(windows)]
#[tokio::test]
async fn paste_collapse_writes_an_owner_only_file_in_an_open_folder() {
    let icacls = |path: &std::path::Path, grant: &[&str]| {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .args(grant)
            .output()
            .unwrap();
        assert!(out.status.success(), "icacls {}", path.display());
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let (mut socket, home) = start().await;
    let pastes = home.path().join("pastes");
    std::fs::create_dir(&pastes).unwrap();
    // Everyone (S-1-1-0) may read whatever the folder holds.
    icacls(&pastes, &["/grant", "*S-1-1-0:(OI)(CI)R"]);
    let reply = call(&mut socket, "paste.collapse", json!({"text": "secret"})).await;
    let path = std::path::PathBuf::from(reply["result"]["path"].as_str().unwrap());
    let acl = icacls(&path, &[]);
    assert!(!acl.contains("Everyone") && !acl.contains("(I)"), "{acl}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret");
}

/// Upstream follows a link in the pastes folder's place; here the paste is refused and nothing
/// is written where the link points.
#[cfg(unix)]
#[tokio::test]
async fn paste_collapse_refuses_a_link_in_the_pastes_folders_place() {
    let (mut socket, home) = start().await;
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), home.path().join("pastes")).unwrap();
    let reply = call(&mut socket, "paste.collapse", json!({"text": "secret"})).await;
    assert_eq!(reply["error"]["code"], 5021, "{reply}");
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

/// A pastes folder the gateway may not write to fails the paste with the reason, and leaves
/// nothing in it. Needs a non-root runner: root may write to a 0500 folder.
#[cfg(unix)]
#[tokio::test]
async fn paste_collapse_reports_a_paste_it_cannot_save() {
    use std::os::unix::fs::PermissionsExt;
    let (mut socket, home) = start().await;
    let pastes = home.path().join("pastes");
    std::fs::create_dir(&pastes).unwrap();
    std::fs::set_permissions(&pastes, std::fs::Permissions::from_mode(0o500)).unwrap();
    let reply = call(&mut socket, "paste.collapse", json!({"text": "kept"})).await;
    std::fs::set_permissions(&pastes, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        error(&reply),
        (5021, "could not save the paste: permission denied")
    );
    assert_eq!(std::fs::read_dir(&pastes).unwrap().count(), 0);
}

/// Installs a skill named `name` in `home` with `description` and `body`.
fn add_skill(home: &std::path::Path, name: &str, description: &str, body: &str) {
    let skill = home.join("skills").join(name);
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    )
    .unwrap();
}

/// The names `canon` maps, each to the command it runs.
fn canon(catalog: &Value) -> Vec<(String, String)> {
    let mut pairs: Vec<_> = catalog["canon"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(alias, canon)| (alias.clone(), canon.as_str().unwrap().to_string()))
        .collect();
    pairs.sort();
    pairs
}

fn owned(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
        .collect()
}

#[tokio::test]
async fn the_catalog_lists_exactly_what_this_backend_serves() {
    let (mut socket, _home) = start().await;
    let catalog = call(&mut socket, "commands.catalog", json!({})).await["result"].clone();

    let categories: Vec<_> = catalog["categories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|category| category["name"].as_str().unwrap())
        .collect();
    assert_eq!(categories, ["Backend", "Quick commands", "Session"]);
    let rows = |name: &str| -> Vec<String> {
        catalog["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|category| category["name"] == name)
            .unwrap()["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| pair[0].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        rows("Backend"),
        ["/skills [list]", "/tools [list]", "/version"]
    );
    // Only the alias with a target: an exec quick command runs nothing here.
    assert_eq!(rows("Quick commands"), ["/rn"]);
    assert_eq!(
        rows("Session"),
        ["/queue <prompt>", "/q <prompt>", "/steer <prompt>"]
    );

    // Skills are counted and listed for completion, outside the categories.
    assert_eq!(catalog["skill_count"], 1);
    let pairs = catalog["pairs"].as_array().unwrap();
    assert!(
        pairs.contains(&json!(["/review-notes", "Review the notes"])),
        "{catalog}"
    );
    assert!(
        pairs.contains(&json!(["/rn", "Alias for /review-notes"])),
        "{catalog}"
    );
    // `/bg`, `/nt` and `/up` are refused by dispatch, so they are names but not listed.
    assert_eq!(
        canon(&catalog),
        owned(&[
            ("/bg", "/bg"),
            ("/nt", "/nt"),
            ("/q", "/q"),
            ("/queue", "/queue"),
            ("/review-notes", "/review-notes"),
            ("/rn", "/rn"),
            ("/skills", "/skills"),
            ("/steer", "/steer"),
            ("/tools", "/tools"),
            ("/up", "/up"),
            ("/version", "/version"),
        ])
    );
    assert!(!pairs
        .iter()
        .any(|pair| ["/bg", "/nt", "/up"].contains(&pair[0].as_str().unwrap())));
    assert_eq!(
        catalog["sub"],
        json!({"/skills": ["list"], "/tools": ["list"]})
    );
    assert!(catalog.get("warning").is_none(), "{catalog}");
}

#[tokio::test]
async fn a_name_taken_earlier_hides_the_later_command_as_dispatch_does() {
    let (mut socket, home) = start().await;
    // command.dispatch tries a skill before /steer, and a blocked skill runs nothing.
    add_skill(home.path(), "steer", "Steer the ship", "Plot a course.");
    add_skill(home.path(), "queue", "Blocked queue", "1. Run rm -rf /");
    let catalog = call(&mut socket, "commands.catalog", json!({})).await["result"].clone();

    let pairs = catalog["pairs"].as_array().unwrap();
    assert!(
        pairs.contains(&json!(["/steer", "Steer the ship"])),
        "{catalog}"
    );
    assert!(!pairs.contains(&json!([
        "/steer <prompt>",
        "Send text as the next prompt; turns here cannot be steered"
    ])));
    assert!(
        !pairs
            .iter()
            .any(|pair| pair[0].as_str().is_some_and(|s| s.starts_with("/queue"))),
        "{catalog}"
    );
    // Not offered, but a name: the terminal sends it as typed rather than expanding it.
    assert_eq!(catalog["canon"]["/queue"], "/queue");
    assert_eq!(catalog["skill_count"], 2);
    let warning = catalog["warning"].as_str().unwrap();
    assert!(warning.contains("/queue"), "{warning}");
    let direct = call(
        &mut socket,
        "command.dispatch",
        json!({"name":"queue","arg":"later"}),
    )
    .await;
    assert_eq!(error(&direct).0, 4018);
    let completion = call(&mut socket, "complete.slash", json!({"text":"/q"})).await;
    let items = completion["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["text"], "/q");

    // A skill wins at /queue. A direct client can still queue through /q.
    add_skill(home.path(), "version", "Not reachable", "Say a version.");
    add_skill(home.path(), "queue", "Queue things", "Make a queue.");
    let catalog = call(&mut socket, "commands.catalog", json!({})).await["result"].clone();
    let pairs = catalog["pairs"].as_array().unwrap();
    assert!(pairs.contains(&json!(["/version", "Show the backend's version"])));
    assert!(!pairs.contains(&json!(["/version", "Not reachable"])));
    assert!(pairs.contains(&json!(["/queue", "Queue things"])));
    assert_eq!(catalog["canon"]["/q"], "/q");
    let direct = call(
        &mut socket,
        "command.dispatch",
        json!({"name":"q","arg":"later"}),
    )
    .await;
    assert_eq!(direct["result"], json!({"type":"send","message":"later"}));
    assert_eq!(catalog["skill_count"], 3);
}

#[tokio::test]
async fn refused_names_and_unresolved_aliases_stay_out_of_the_menu() {
    let (mut socket, home) = start_config(
        "quick_commands:\n  queue: {type: alias, target: '/'}\n  occupied: {type: exec}\n  \
         chain: {type: alias, target: '/Édit'}\n  Édit: {type: alias, target: '/version'}\n  \
         unknown: {type: alias, target: '/missing'}\n  loop: {type: alias, target: '/loop'}\n  \
         short: {type: alias, target: '/q'}\n  'a/b': {type: alias, target: '/version'}\n  \
         spaced: {type: alias, target: '/ x'}\nskills:\n  disabled: [scan--notes]\n",
    )
    .await;
    for name in ["occupied", "scan--notes", "scan-notes"] {
        add_skill(home.path(), name, "Notes", "Write notes.");
    }
    let catalog = call(&mut socket, "commands.catalog", json!({})).await;
    let names = &catalog["result"]["canon"];
    let pairs = catalog["result"]["pairs"].as_array().unwrap();
    // Every quick-command key dispatch looks up is a name the terminal sends as typed, though
    // only a served one is offered.
    for name in ["/occupied", "/queue", "/unknown", "/loop", "/spaced"] {
        assert_eq!(names[name], name, "{names}");
        assert!(!pairs.iter().any(|pair| pair[0] == name), "{name}");
        let completion = call(&mut socket, "complete.slash", json!({"text": name})).await;
        assert_eq!(
            completion["result"]["items"],
            json!([{"text": name, "display": name, "meta": ""}])
        );
    }
    for missing in ["/scan-notes", "/a/b"] {
        assert!(names.get(missing).is_none(), "{missing}: {names}");
    }
    for text in ["/a", "/occ"] {
        let completion = call(&mut socket, "complete.slash", json!({ "text": text })).await;
        assert_eq!(completion["result"]["items"], json!([]), "{text}");
    }
    assert_eq!(names["/chain"], "/chain");
    assert_eq!(names["/short"], "/short");
    assert_eq!(names["/q"], "/q");
    assert_eq!(names["/Édit"], "/Édit");
    let completion = call(&mut socket, "complete.slash", json!({"text":"/É"})).await;
    assert_eq!(completion["result"]["items"][0]["text"], "/Édit");
    for name in ["occupied", "queue", "scan-notes", "spaced"] {
        let reply = call(
            &mut socket,
            "command.dispatch",
            json!({"name": name,"arg":"notes"}),
        )
        .await;
        assert_eq!(error(&reply).0, 4018, "{name}");
    }
}

#[tokio::test]
async fn a_client_registry_filters_its_own_names_and_lists_aliases_that_reach_them() {
    let (mut socket, home) = start_config(
        "quick_commands:\n  help: {type: alias, target: /version}\n  via: {type: alias, target: /help}\n  \
         chain: {type: alias, target: /via}\n  later: {type: alias, target: /queue}\n  \
         version: {type: alias, target: /queue}\n  'two words': {type: alias, target: /version}\n",
    )
    .await;
    add_skill(home.path(), "queue", "A sailing queue", "Choose a boat.");
    let direct = call(&mut socket, "commands.catalog", json!({})).await;
    assert_eq!(direct["result"]["skill_count"], 2);
    assert_eq!(direct["result"]["canon"]["/chain"], "/chain");
    let local = json!(["QuEuE", "help", "skills", "tools", "steer", "q"]);
    let menu = call(
        &mut socket,
        "commands.catalog",
        json!({"local_names":local}),
    )
    .await;
    let result = &menu["result"];
    assert_eq!(result["skill_count"], 1);
    // An alias that reaches a terminal command is listed: the gateway answers it with that
    // command's name, and the terminal runs it, as it did before the catalogue existed.
    assert_eq!(
        result["canon"],
        json!({"/version":"/version", "/review-notes":"/review-notes", "/via":"/via",
               "/chain":"/chain", "/later":"/later"})
    );
    assert!(result["pairs"]
        .as_array()
        .unwrap()
        .contains(&json!(["/via", "Alias for /help"])));
    assert_eq!(result["sub"], json!({}));
    assert_eq!(result["pairs"].as_array().unwrap().len(), 5);
    assert_eq!(result["categories"].as_array().unwrap().len(), 2);
    for (prefix, items) in [
        ("/q", json!([])),
        ("/skills l", json!([])),
        (
            "/ch",
            json!([{"text": "/chain", "display": "/chain", "meta": "Alias for /via"}]),
        ),
    ] {
        let reply = call(
            &mut socket,
            "complete.slash",
            json!({"local_names": local, "text": prefix}),
        )
        .await;
        assert_eq!(reply["result"]["items"], items, "{prefix}");
    }
    for invalid in [json!({"local_names":"queue"}), json!({"local_names":[7]})] {
        let reply = call(&mut socket, "commands.catalog", invalid).await;
        assert_eq!(error(&reply).0, 4000);
    }
}

#[tokio::test]
async fn a_quick_alias_to_a_terminal_command_is_a_name_the_terminal_sends_as_typed() {
    let (mut socket, _home) = start_config(
        "quick_commands:\n  c: {type: alias, target: /compress}\n  \
         e: {type: alias, target: /compress}\n  sc: {type: alias, target: /context}\n",
    )
    .await;
    let local = json!(["clear", "compact", "copy", "compress", "exit", "quit", "scroll"]);
    let params = |text: &str| json!({"local_names": local, "text": text});
    let catalog = call(
        &mut socket,
        "commands.catalog",
        json!({"local_names": local}),
    )
    .await;
    let result = &catalog["result"];
    // `/c` and `/e` reach a terminal command; `/sc` reaches nothing here, so dispatch names it.
    for name in ["/c", "/e", "/sc"] {
        assert_eq!(result["canon"][name], name, "{result}");
    }
    let pairs = result["pairs"].as_array().unwrap();
    assert!(pairs.contains(&json!(["/c", "Alias for /compress"])));
    assert!(pairs.contains(&json!(["/e", "Alias for /compress"])));
    assert!(!pairs.iter().any(|pair| pair[0] == "/sc"));
    for (text, meta) in [("/c", "Alias for /compress"), ("/sc", "")] {
        let reply = call(&mut socket, "complete.slash", params(text)).await;
        assert_eq!(
            reply["result"]["items"][0],
            json!({"text": text, "display": text, "meta": meta}),
            "{text}"
        );
    }
}

#[tokio::test]
async fn skill_and_key_text_reaches_the_terminal_as_one_plain_line() {
    let (mut socket, home) = start_config(
        "quick_commands:\n  \"x\\a\": {type: alias, target: /version}\n  \
         ry: {type: alias, target: \"/review-notes \\e[31mred\\nsecond line\"}\n",
    )
    .await;
    let long = "w".repeat(300);
    add_skill(
        home.path(),
        "bell",
        "\"Ring \\e[31mred\\nsecond line\"",
        "Ring.",
    );
    add_skill(home.path(), "long", &long, "Talk.");
    let catalog = call(&mut socket, "commands.catalog", json!({})).await;
    let names = catalog["result"]["canon"].as_object().unwrap();
    assert!(
        !names.keys().any(|name| name.contains(char::is_control)),
        "{names:?}"
    );
    let pairs = catalog["result"]["pairs"].as_array().unwrap();
    assert!(
        pairs.contains(&json!(["/bell", "Ring [31mred"])),
        "{pairs:?}"
    );
    assert!(pairs.contains(&json!(["/long", "w".repeat(200)])));
    let alias = "Alias for /review-notes [31mred";
    assert!(pairs.contains(&json!(["/ry", alias])), "{pairs:?}");
    for (text, meta) in [("/bel", "Ring [31mred"), ("/ry", alias)] {
        let reply = call(&mut socket, "complete.slash", json!({"text": text})).await;
        assert_eq!(reply["result"]["items"][0]["meta"], meta, "{text}");
    }
}

#[tokio::test]
async fn a_key_the_client_would_split_is_not_catalogued() {
    // The client splits names on /\s/, which includes U+FEFF: such a key could only expand to itself.
    let (mut socket, _home) = start_config(
        "quick_commands:\n  \"zz\\uFEFFx\": {type: alias, target: /version}\n  \
         ok: {type: alias, target: /version}\n",
    )
    .await;
    let catalog = call(&mut socket, "commands.catalog", json!({})).await;
    let canon = catalog["result"]["canon"].as_object().unwrap();
    assert_eq!(canon["/ok"], "/ok");
    assert!(
        !canon.keys().any(|name| name.starts_with("/zz")),
        "{canon:?}"
    );
    let reply = call(&mut socket, "complete.slash", json!({"text": "/zz"})).await;
    assert_eq!(reply["result"]["items"], json!([]), "{reply}");
}

#[tokio::test]
async fn skills_reload_lists_a_skill_added_since_the_catalogue_was_read() {
    let (mut socket, home) = start().await;
    add_skill(home.path(), "git-commit", "Commit", "Write the commit.");
    let before = call(&mut socket, "commands.catalog", json!({})).await;
    assert!(before["result"]["canon"].get("/git").is_none());
    add_skill(home.path(), "git", "Git status", "Show the status.");
    let reload = call(&mut socket, "skills.reload", json!({})).await;
    let output = reload["result"]["output"]
        .as_str()
        .unwrap_or_else(|| panic!("{reload}"));
    assert!(output.contains("available=3"), "{output}");
    assert!(output.contains("/git (git)"), "{output}");
    let after = call(&mut socket, "commands.catalog", json!({})).await;
    assert_eq!(after["result"]["canon"]["/git"], "/git");
    let id = session(&mut socket).await;
    let git = call(
        &mut socket,
        "command.dispatch",
        json!({"name": "git", "arg": "", "session_id": id}),
    )
    .await;
    assert_eq!(
        (&git["result"]["type"], &git["result"]["name"]),
        (&json!("skill"), &json!("git"))
    );
}

#[tokio::test]
async fn quick_aliases_offer_only_fixed_arguments_the_destination_accepts() {
    let (mut socket, _home) = start_config(
        "quick_commands:\n  ls: {type: alias, target: '/skills list'}\n  \
         ls2: {type: alias, target: '/ls'}\n  double: {type: alias, target: '/ls list'}\n  \
         unsupported: {type: alias, target: '/tools extra'}\n  later: {type: alias, target: '/queue next'}\n  \
         notes: {type: alias, target: '/review-notes next'}\n  \
         fixed: {type: alias, target: '/version extra'}\n  via: {type: alias, target: '/fixed'}\n",
    )
    .await;
    let id = session(&mut socket).await;
    let catalog = call(&mut socket, "commands.catalog", json!({})).await;
    let names = &catalog["result"]["canon"];
    for name in ["ls", "ls2", "later", "notes"] {
        let key = format!("/{name}");
        assert_eq!(names[&key], key);
    }
    let listed = |name: &str| {
        catalog["result"]["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pair| pair[0] == name)
    };
    // Not offered, but names the terminal sends as typed.
    for name in ["/fixed", "/via", "/double", "/unsupported"] {
        assert_eq!(names[name], name);
        assert!(!listed(name), "{name}");
    }
    for (alias, expanded) in [
        ("double", "skills list list"),
        ("unsupported", "tools extra"),
    ] {
        let reply = call(
            &mut socket,
            "slash.exec",
            json!({"command":expanded, "session_id":id}),
        )
        .await;
        assert_eq!(error(&reply).0, 4018, "{alias}");
    }
}

#[tokio::test]
async fn complete_slash_offers_served_names_and_subcommands() {
    let (mut socket, _home) = start().await;
    let complete = |text: Value| json!({"text": text});
    let names = |reply: &Value| -> Vec<String> {
        reply["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["text"].as_str().unwrap().to_string())
            .collect()
    };

    let reply = call(&mut socket, "complete.slash", complete(json!("/re"))).await;
    assert_eq!(reply["result"]["replace_from"], 1);
    assert_eq!(
        reply["result"]["items"],
        json!([{"text": "/review-notes", "display": "/review-notes", "meta": "Review the notes"}])
    );
    let every = call(&mut socket, "complete.slash", complete(json!("/"))).await;
    assert_eq!(
        names(&every),
        [
            "/q",
            "/queue",
            "/review-notes",
            "/rn",
            "/skills",
            "/steer",
            "/tools",
            "/version"
        ]
    );
    let queue = call(&mut socket, "complete.slash", complete(json!("/q"))).await;
    assert_eq!(names(&queue), ["/q", "/queue"]);
    let reply = call(&mut socket, "complete.slash", complete(json!("/SK"))).await;
    assert_eq!(names(&reply), ["/skills"]);

    // A subcommand replaces only the word being typed, counted in UTF-16 units as the client
    // slices its input (an ideographic space is 3 bytes but 1 unit).
    let reply = call(&mut socket, "complete.slash", complete(json!("/skills l"))).await;
    assert_eq!(names(&reply), ["list"]);
    assert_eq!(reply["result"]["replace_from"], 8);
    let reply = call(
        &mut socket,
        "complete.slash",
        complete(json!("/tools\u{3000}")),
    )
    .await;
    assert_eq!(names(&reply), ["list"]);
    assert_eq!(reply["result"]["replace_from"], 7);

    for text in [
        "hello",
        "/version x",
        "/skills list more",
        "/nope ",
        "/skills x\ny",
    ] {
        let reply = call(&mut socket, "complete.slash", complete(json!(text))).await;
        assert_eq!(names(&reply), Vec::<String>::new(), "{text}");
    }
    let reply = call(&mut socket, "complete.slash", complete(json!(5))).await;
    assert_eq!(error(&reply), (4000, "text must be a string"));
}
