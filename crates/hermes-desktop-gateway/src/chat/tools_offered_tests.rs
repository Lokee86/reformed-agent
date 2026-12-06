//! Which tools a desktop turn is offered: only the allowlisted tools and the terminal, which is
//! bound to the session's approvals and to the stop. Every other registered tool is withheld, and
//! a call the model makes to one anyway is refused before anything runs. A turn starts no review
//! agent once it ends.
#![cfg_attr(not(unix), allow(unused_imports))]

use super::admissions_tests::{canonical, create, gateway, submit};
#[cfg(unix)]
use super::tools_approval_tests::Guarded;
use super::tools_tests::{model, turn_events, Reply};
use super::*;

/// What a desktop turn is offered: read-only tools, a to-do list and the terminal.
const OFFERED: &[&str] = &[
    "read_file",
    "skill_view",
    "skills_list",
    "terminal",
    "todo",
    "web_search",
];

/// Every other tool the gateway registers. Each can run a process, write or delete files, send
/// messages, make requests with side effects or to an address the model chooses, start agents or
/// schedule work; or needs an answer or a browser the desktop does not provide yet; or has not
/// been shown to be read-only.
const WITHHELD: &[&str] = &[
    "auth_snapshot",
    "browser_back",
    "browser_click",
    "browser_console",
    "browser_get_images",
    "browser_navigate",
    "browser_press",
    "browser_scroll",
    "browser_snapshot",
    "browser_type",
    "browser_vision",
    "clarify",
    "computer_use",
    "credential_files",
    "cronjob",
    "dashboard_control",
    "delegate_task",
    "disk_cleanup",
    "execute_code",
    "ha_call_service",
    "ha_get_state",
    "ha_list_entities",
    "ha_list_services",
    "harness_cockpit",
    "image_generate",
    "integrations_snapshot",
    "memory",
    "mission_snapshot",
    "mixture_of_agents",
    "objective_snapshot",
    "ops_snapshot",
    "osv_check",
    "patch",
    "process",
    "process_registry",
    "project_facts",
    "project_tree",
    "raw_trace_control",
    "replay_trace_control",
    "runbook_control",
    "search_files",
    "send_message",
    "skill_manage",
    "spotify_albums",
    "spotify_devices",
    "spotify_library",
    "spotify_playback",
    "spotify_playlists",
    "spotify_queue",
    "spotify_search",
    "telemetry_snapshot",
    "text_to_speech",
    "tool_policy_simulate",
    "tool_result_storage",
    "transcription",
    "tts_premium",
    "ultra-feature-1",
    "ultra-feature-2",
    "ultra-feature-3",
    "ultra-feature-4",
    "ultra-feature-5",
    "ultra-feature-6",
    "ultra-feature-7",
    "ultra-feature-8",
    "ultra-feature-9",
    "ultra-feature-10",
    "ultra-feature-11",
    "ultra-feature-12",
    "ultra-feature-13",
    "ultra-feature-14",
    "ultra-feature-15",
    "ultra-feature-16",
    "ultra_autonomy",
    "url_safety",
    "video_analyze",
    "video_generate",
    "vision_analyze",
    "voice_mode",
    "web_crawl",
    "web_extract",
    "write_file",
    "x_search",
];

fn sorted(names: impl IntoIterator<Item = impl ToString>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().map(|n| n.to_string()).collect();
    names.sort();
    names
}

/// A tool the gateway registers that is in neither list fails here until it is classified.
#[tokio::test(flavor = "multi_thread")]
async fn each_registered_tool_is_offered_or_withheld_by_name() {
    let home = tempfile::tempdir().unwrap();
    let chat = gateway(home.path(), "http://127.0.0.1:9/v1");
    let registered = chat.gateway_tools().registry.list_tools();
    let unclassified: Vec<_> = registered
        .iter()
        .map(|tool| tool.name.as_str())
        .filter(|name| !OFFERED.contains(name) && !WITHHELD.contains(name))
        .collect();
    assert!(
        unclassified.is_empty(),
        "classify these tools: {unclassified:?}"
    );
    assert!(OFFERED.iter().all(|name| !WITHHELD.contains(name)));
    assert_eq!(sorted(super::tools::OFFERED), sorted(OFFERED));
}

/// The model is offered exactly the allowlisted tools, with the default toolsets.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_is_offered_exactly_the_allowlist() {
    let home = tempfile::tempdir().unwrap();
    let model = model(vec![Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    turn_events(&mut events).await;

    assert_eq!(sorted(model.offered(0)), sorted(OFFERED));
}

/// A call to each withheld tool, made by name although it was not offered, is refused and runs
/// nothing: the `chmod 777` the terminal would hold for approval does not run as code.
#[tokio::test(flavor = "multi_thread")]
async fn a_withheld_tool_the_model_names_is_refused_and_runs_nothing() {
    let home = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let guarded = Guarded::new(home.path());
    #[cfg(unix)]
    let code = json!({"language": "bash", "code": guarded.command()}).to_string();
    #[cfg(not(unix))]
    let code = json!({"language": "python", "code": "print(1)"}).to_string();
    let calls = WITHHELD
        .iter()
        .map(|name| match *name {
            "execute_code" => (name.to_string(), code.clone()),
            _ => (name.to_string(), "{}".to_string()),
        })
        .collect();
    let model = model(vec![Reply::Batch(calls), Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let seen = turn_events(&mut events).await;

    #[cfg(unix)]
    assert!(guarded.untouched(), "execute_code ran the command");
    let results = model.tool_results(1);
    assert_eq!(results.len(), WITHHELD.len(), "{results:?}");
    for result in &results {
        assert!(result.contains("does not exist"), "{result}");
    }
    assert!(seen.iter().all(|e| e["type"] != "tool.start"), "{seen:?}");
}

/// A turn of 10 tool rounds, which by default would start a review agent with the turn's tools
/// once it ended, sends the model nothing further: a second turn's request is the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_turn_starts_no_review_agent_after_it_ends() {
    let home = tempfile::tempdir().unwrap();
    let list = json!({"action": "list"}).to_string();
    let mut script = vec![Reply::Tool("todo", list); 10];
    script.extend([Reply::Text("done"), Reply::Text("again")]);
    let model = model(script);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let first = turn_events(&mut events).await;
    assert_eq!(
        first.last().unwrap()["payload"]["text"],
        "done",
        "{first:?}"
    );
    submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    let second = turn_events(&mut events).await;

    assert_eq!(
        second.last().unwrap()["payload"]["text"],
        "again",
        "{second:?}"
    );
    assert_eq!(model.count(), 12, "a request the turns did not make");
}

/// File search (without `read_file`'s file protections) and session search (which can send
/// session text to a summariser) are not offered, and a call the model makes to either anyway is
/// refused before anything runs.
#[tokio::test(flavor = "multi_thread")]
async fn file_and_session_search_are_not_offered_and_a_call_to_either_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let searches = ["search_files", "session_search"];
    let arguments = json!({"pattern": "x", "query": "x"}).to_string();
    let calls = searches
        .iter()
        .map(|name| (name.to_string(), arguments.clone()))
        .collect();
    let model = model(vec![Reply::Batch(calls), Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    let seen = turn_events(&mut events).await;

    let offered = model.offered(0);
    assert!(
        offered
            .iter()
            .all(|name| !searches.contains(&name.as_str())),
        "{offered:?}"
    );
    let results = model.tool_results(1);
    assert_eq!(results.len(), 2, "{results:?}");
    for result in &results {
        assert!(result.contains("does not exist"), "{result}");
    }
    assert!(seen.iter().all(|e| e["type"] != "tool.start"), "{seen:?}");
}
