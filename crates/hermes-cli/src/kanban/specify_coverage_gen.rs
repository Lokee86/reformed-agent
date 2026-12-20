// Unit tests for the Kanban specify module. Coverage targets: argument
// parsing, config validation, specifier client construction, reply size
// limits, worker error mapping and the empty-board path.

use super::*;

fn settings(base_url: &str, api_key: &str) -> AuxiliaryTaskConfig {
    AuxiliaryTaskConfig {
        model: "test-model".to_string(),
        base_url: base_url.to_string(),
        api_key: api_key.to_string(),
        ..AuxiliaryTaskConfig::default()
    }
}

fn assert_client_config_error(settings: &AuxiliaryTaskConfig, needle: &str) {
    assert!(
        matches!(specifier_client(settings), Err(AgentError::Config(ref m)) if m.contains(needle)),
        "expected specifier_client config error containing {needle:?}"
    );
}

#[test]
fn selection_parse_handles_all_and_task_ids() {
    assert!(matches!(
        Selection::parse(&["--all"]),
        Some(Selection::All(None))
    ));
    assert!(matches!(
        Selection::parse(&["abc"]),
        Some(Selection::Task(ref id)) if id == "abc"
    ));
    assert!(matches!(
        Selection::parse(&[" task-7 "]),
        Some(Selection::Task(ref id)) if id == "task-7"
    ));
    assert!(Selection::parse(&["-x"]).is_none());
    assert!(Selection::parse(&["   "]).is_none());
    assert!(Selection::parse(&[]).is_none());
}

#[test]
fn specifier_client_rejects_urls_with_credentials_query_or_fragment() {
    for url in [
        "https://user@example.com/v1",
        "https://:secret@example.com/v1",
        "https://example.com/v1?a=1",
        "https://example.com/v1#frag",
        "http://example.com/v1",
    ] {
        assert_client_config_error(&settings(url, "sk-test"), "HTTPS endpoint");
    }
}

#[test]
fn specifier_client_accepts_https_and_loopback_endpoints() {
    assert!(specifier_client(&settings("https://api.example.com/v1", "sk-test")).is_ok());
    assert!(specifier_client(&settings("http://127.0.0.1:9/v1", "sk-test")).is_ok());
    assert!(specifier_client(&settings("http://localhost:9/v1", "sk-test")).is_ok());
}

#[test]
fn specifier_client_without_configured_key_still_builds() {
    // An empty configured key falls back to the environment or a placeholder.
    assert!(specifier_client(&settings("https://api.example.com/v1", "")).is_ok());
}

#[test]
fn specifier_client_rejects_invalid_api_keys() {
    let long_key = "a".repeat(5000);
    assert_client_config_error(
        &settings("https://api.example.com/v1", &long_key),
        "Invalid Kanban specifier API key.",
    );
    assert_client_config_error(
        &settings("https://api.example.com/v1", "bad\u{7}key"),
        "Invalid Kanban specifier API key.",
    );
}

#[test]
fn parse_reply_rejects_oversized_text() {
    let mut text = String::from("{\"title\":\"");
    text.push_str(&"a".repeat(MAX_RESPONSE_BYTES + 10));
    text.push_str("\"}");
    assert!(parse_reply(&text).is_none());
}

#[tokio::test]
async fn store_worker_error_maps_join_error_to_io() {
    let handle = tokio::spawn(std::future::pending::<()>());
    handle.abort();
    let join_error = handle.await.unwrap_err();
    assert!(matches!(
        store_worker_error(join_error),
        AgentError::Io(ref message) if message == "Kanban store worker failed"
    ));
}

#[tokio::test]
async fn specify_kanban_returns_usage_for_bad_arguments() {
    let config = GatewayConfig::default();
    match specify_kanban(&[], &config).await {
        Ok(text) => assert_eq!(text, USAGE),
        Err(error) => panic!("unexpected error: {error:?}"),
    }
    match specify_kanban(&["--bogus"], &config).await {
        Ok(text) => assert_eq!(text, USAGE),
        Err(error) => panic!("unexpected error: {error:?}"),
    }
}

#[tokio::test]
async fn specify_kanban_requires_specifier_config() {
    let config = GatewayConfig::default();
    match specify_kanban(&["--all"], &config).await {
        Err(AgentError::Config(message)) => {
            assert!(message.contains("auxiliary.triage_specifier"))
        }
        other => panic!("unexpected result: {other:?}"),
    }
}

#[tokio::test]
async fn specify_kanban_rejects_insecure_endpoint() {
    let mut config = GatewayConfig::default();
    config.auxiliary.insert(
        TASK.to_string(),
        settings("http://example.com/v1", "sk-test"),
    );
    match specify_kanban(&["task-1"], &config).await {
        Err(AgentError::Config(message)) => assert!(message.contains("HTTPS endpoint")),
        other => panic!("unexpected result: {other:?}"),
    }
}

#[tokio::test]
async fn specify_board_reports_no_matching_tasks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("kanban.json");
    let client =
        specifier_client(&settings("https://api.example.com/v1", "sk-test")).expect("client");
    let result = specify_board(
        path,
        Selection::Task("does-not-exist".to_string()),
        &client,
        None,
    )
    .await
    .unwrap();
    assert_eq!(result, "No matching triage tasks on this board.");
}

#[tokio::test]
async fn specify_kanban_and_promote_cover_remaining_branches() {
    // 1. specify_kanban reaches specify_board with valid config (isolated HERMES_HOME).
    const CHILD: &str = "HERMES_TEST_KANBAN_SPECIFY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut config = GatewayConfig::default();
        config.auxiliary.insert(
            TASK.to_string(),
            settings("http://127.0.0.1:9/v1", "sk-test"),
        );
        let msg = specify_kanban(&["missing-id"], &config).await.unwrap();
        assert_eq!(msg, "No matching triage tasks on this board.");
        return;
    }
    let sandbox = tempfile::tempdir().unwrap();
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::specify_kanban_and_promote_cover_remaining_branches");
    let out = std::process::Command::new(std::env::current_exe().unwrap()) // nosemgrep: rust.lang.security.current-exe.current-exe
        .args(["--exact", &test])
        .env(CHILD, "1")
        .env("HERMES_HOME", sandbox.path().join(".hermes"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed; 0 failed"),
        "isolated test {test} failed ({}):\n{stdout}\n{stderr}",
        out.status
    );

    // 2. promote returns Ok(false) for missing board and missing task.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kanban.json");
    let mut store = crate::kanban::KanbanStore::default();
    let board_id = store.boards[0].id.clone();
    let task = crate::kanban::add_task(
        &mut store.boards[0],
        crate::kanban::NewKanbanTaskInput {
            title: "triage item".to_string(),
            lane: KanbanLane::Triage,
            priority: 3,
            assignee: None,
            tenant: None,
            description: None,
            depends_on: vec![],
            goal_mode: false,
            goal_max_turns: None,
        },
    );
    crate::kanban::store::save_store_to_path(&store, &path).unwrap();
    let dummy_spec = Specification {
        title: Some("Updated".to_string()),
        body: None,
    };
    assert!(!promote(&path, "no-such-board", &task, dummy_spec).unwrap());
    let mut missing_task = task.clone();
    missing_task.id = "K-9999".to_string();
    assert!(!promote(
        &path,
        &board_id,
        &missing_task,
        Specification {
            title: Some("Updated".to_string()),
            body: None,
        },
    )
    .unwrap());

    // 3. specify_board handles auxiliary request failure against a closed local port.
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let fail_client = specifier_client(&settings(
        &format!("http://127.0.0.1:{closed_port}/v1"),
        "sk-test",
    ))
    .unwrap();
    let fail_out = specify_board(
        path.clone(),
        Selection::Task(task.id.clone()),
        &fail_client,
        None,
    )
    .await
    .unwrap();
    assert!(fail_out.contains("auxiliary request failed"), "{fail_out}");

    // 4. specify_board reports "task changed during specification" when store mutates mid-call.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server_stop = std::sync::Arc::clone(&stop);
    let mutate_path = path.clone();
    let (server_done_tx, server_done_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !server_stop.load(std::sync::atomic::Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let lock = KanbanStoreLock::open(mutate_path).unwrap();
                let mut s = lock.load().unwrap();
                s.boards[0].tasks[0].title = "mutated mid-flight".to_string();
                lock.save(&s).unwrap();
                let body = r#"{"choices":[{"message":{"content":"{\"title\":\"Spec\",\"body\":\"Body\"}"}}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = server_done_tx.send(());
    });
    let race_client = specifier_client(&settings(&format!("http://{addr}/v1"), "sk-test")).unwrap();
    let race_result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        specify_board(path, Selection::Task(task.id), &race_client, None),
    )
    .await;
    stop.store(true, std::sync::atomic::Ordering::Release);
    assert!(
        server_done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok(),
        "specify mock server thread did not exit within 2s"
    );
    let _ = server.join();
    let race_out = race_result.expect("specify_board timed out").unwrap();
    assert!(
        race_out.contains("task changed during specification"),
        "{race_out}"
    );
}
