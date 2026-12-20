use super::*;

fn write_file(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write temp file");
    path
}

#[test]
fn tail_file_lines_reads_last_lines_and_reports_missing_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_file(dir.path(), "job.log", "a\nb\nc\nd\n");
    let tail = tail_file_lines(&path, 2).expect("tail ok");
    assert_eq!(tail, "c\nd");

    let missing = dir.path().join("missing.log");
    let err = tail_file_lines(&missing, 5).unwrap_err();
    assert!(matches!(err, AgentError::Io(ref m) if m.contains("Failed to read background log")));
}

#[test]
fn inspect_snapshot_integrity_covers_all_outcomes() {
    let dir = tempfile::tempdir().expect("tempdir");

    let missing = inspect_snapshot_integrity(&dir.path().join("nope.json"));
    assert!(!missing.valid);
    assert!(missing
        .reason
        .as_deref()
        .unwrap_or_default()
        .starts_with("read_failed"));
    assert_eq!(missing.message_count, 0);
    assert!(missing.session_id.is_none());

    let bad = write_file(dir.path(), "bad.json", "{not json");
    let bad_i = inspect_snapshot_integrity(&bad);
    assert!(!bad_i.valid);
    assert!(bad_i
        .reason
        .as_deref()
        .unwrap_or_default()
        .starts_with("json_invalid"));

    let no_msgs = write_file(
        dir.path(),
        "nomsgs.json",
        r#"{"session_info":{"session_id":"sid-1"}}"#,
    );
    let no_msgs_i = inspect_snapshot_integrity(&no_msgs);
    assert!(!no_msgs_i.valid);
    assert_eq!(no_msgs_i.reason.as_deref(), Some("missing_messages_array"));
    assert_eq!(no_msgs_i.session_id.as_deref(), Some("sid-1"));

    let good = write_file(
        dir.path(),
        "good.json",
        r#"{"session_info":{"session_id":"sid-2"},"messages":[{"role":"User","content":"hi"},{"role":"Assistant","content":"yo"}]}"#,
    );
    let good_i = inspect_snapshot_integrity(&good);
    assert!(good_i.valid);
    assert!(good_i.reason.is_none());
    assert_eq!(good_i.session_id.as_deref(), Some("sid-2"));
    assert_eq!(good_i.message_count, 2);
}

#[test]
fn canonical_snapshot_name_requires_session_id() {
    let without = SnapshotIntegrity {
        valid: true,
        reason: None,
        session_id: None,
        message_count: 1,
    };
    assert!(!is_canonical_snapshot_name("abc", &without));

    let blank = SnapshotIntegrity {
        valid: true,
        reason: None,
        session_id: Some("   ".to_string()),
        message_count: 1,
    };
    assert!(!is_canonical_snapshot_name("abc", &blank));

    let with = SnapshotIntegrity {
        valid: true,
        reason: None,
        session_id: Some("ABC".to_string()),
        message_count: 1,
    };
    assert!(is_canonical_snapshot_name(" abc ", &with));
    assert!(!is_canonical_snapshot_name("other", &with));
}

#[test]
fn resolve_saved_session_entry_exact_prefix_missing_ambiguous() {
    let now = std::time::SystemTime::UNIX_EPOCH;
    let entries = vec![
        (
            "alpha".to_string(),
            std::path::PathBuf::from("alpha.json"),
            now,
        ),
        (
            "alpine".to_string(),
            std::path::PathBuf::from("alpine.json"),
            now,
        ),
        (
            "beta".to_string(),
            std::path::PathBuf::from("beta.json"),
            now,
        ),
    ];

    let exact = resolve_saved_session_entry(&entries, "BETA").expect("exact match");
    assert_eq!(exact.0, "beta");

    let prefix = resolve_saved_session_entry(&entries, "be").expect("prefix match");
    assert_eq!(prefix.0, "beta");

    let missing = resolve_saved_session_entry(&entries, "zzz").unwrap_err();
    assert_eq!(missing, "not_found: zzz");

    let ambiguous = resolve_saved_session_entry(&entries, "alp").unwrap_err();
    assert!(ambiguous.starts_with("ambiguous: "));
    assert!(ambiguous.contains("`alpha`"));
    assert!(ambiguous.contains("`alpine`"));
}

#[test]
fn load_messages_from_snapshot_parses_roles_and_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let good = write_file(
        dir.path(),
        "s.json",
        r#"{"messages":[
            {"role":"User","content":"u"},
            {"role":"Assistant","content":"a"},
            {"role":"System","content":"s"},
            {"role":"Tool","content":"t"},
            {"content":"default"}
        ]}"#,
    );
    let msgs = load_messages_from_snapshot(&good).expect("load ok");
    assert_eq!(msgs.len(), 5);
    assert!(msgs[0].role == hermes_core::MessageRole::User);
    assert!(msgs[1].role == hermes_core::MessageRole::Assistant);
    assert!(msgs[2].role == hermes_core::MessageRole::System);
    assert!(msgs[3].role == hermes_core::MessageRole::Assistant);
    assert!(msgs[4].role == hermes_core::MessageRole::User);
    assert_eq!(msgs[3].content.as_deref(), Some("t"));
    assert_eq!(msgs[4].content.as_deref(), Some("default"));

    let err = load_messages_from_snapshot(&dir.path().join("missing.json")).unwrap_err();
    assert!(matches!(err, AgentError::Io(ref m) if m.contains("Failed to read session")));

    let bad = write_file(dir.path(), "bad.json", "nope");
    let err = load_messages_from_snapshot(&bad).unwrap_err();
    assert!(matches!(err, AgentError::Config(ref m) if m.contains("Failed to parse session")));

    let no_msgs = write_file(dir.path(), "nomsgs.json", r#"{"x":1}"#);
    let err = load_messages_from_snapshot(&no_msgs).unwrap_err();
    assert!(matches!(err, AgentError::Config(ref m) if m.contains("no messages array")));
}

#[test]
fn message_signature_covers_every_role() {
    assert_eq!(
        message_signature(&hermes_core::Message::system("s")),
        "system|s"
    );
    assert_eq!(
        message_signature(&hermes_core::Message::user("u")),
        "user|u"
    );
    assert_eq!(
        message_signature(&hermes_core::Message::assistant("a")),
        "assistant|a"
    );
    let mut tool = hermes_core::Message::user("x");
    tool.role = hermes_core::MessageRole::Tool;
    tool.content = None;
    assert_eq!(message_signature(&tool), "tool|");
}

#[test]
fn summarize_branch_diff_reports_counts_and_last_assistant() {
    let left = vec![
        hermes_core::Message::user("hi"),
        hermes_core::Message::assistant("A1"),
    ];
    let right = vec![
        hermes_core::Message::user("hi"),
        hermes_core::Message::assistant("B1"),
        hermes_core::Message::user("extra"),
    ];
    let out = summarize_branch_diff(" left ", &left, "right", &right);
    assert!(out.contains("Branch diff: `left` vs `right`"));
    assert!(out.contains("messages: 2 vs 3"));
    assert!(out.contains("unique_to_left: 1"));
    assert!(out.contains("unique_to_right: 2"));
    assert!(out.contains("last_assistant_left: A1"));
    assert!(out.contains("last_assistant_right: B1"));
    assert!(!out.ends_with('\n'));

    let empty = summarize_branch_diff("a", &[], "b", &[]);
    assert!(empty.contains("messages: 0 vs 0"));
    assert!(empty.contains("last_assistant_a: "));
}

#[test]
fn enumerate_saved_sessions_skips_non_json_and_blank_stems() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "one.json", "{}");
    write_file(dir.path(), "notes.txt", "x");
    write_file(dir.path(), " .json", "{}");
    let entries = enumerate_saved_sessions(dir.path());
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "one");
}

#[test]
fn chrome_candidates_darwin_and_windows() {
    let darwin = chrome_debug_candidates_with("Darwin", |_| None, |_| None, |_| true);
    let expected: Vec<String> = DARWIN_BROWSER_APPS.iter().map(|s| s.to_string()).collect();
    assert_eq!(darwin, expected);

    let darwin_none = chrome_debug_candidates_with("Darwin", |_| None, |_| None, |_| false);
    assert!(darwin_none.is_empty());

    let windows = chrome_debug_candidates_with(
        "Windows",
        |key| {
            if key == "ProgramFiles" {
                Some("C:\\Program Files\\".to_string())
            } else {
                None
            }
        },
        |name| {
            if name == "chrome.exe" {
                Some("C:\\bin\\chrome.exe".to_string())
            } else {
                None
            }
        },
        |_| true,
    );
    assert_eq!(windows[0], "C:\\bin\\chrome.exe");
    assert!(
        windows.contains(&"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe".to_string())
    );
    assert!(windows
        .contains(&"C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe".to_string()));
}

#[test]
fn which_on_path_finds_absolute_file_and_misses_unknown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_file(dir.path(), "fakebrowser", "#!/bin/sh\n");
    let abs = path.display().to_string();
    assert_eq!(which_on_path(&abs), Some(abs.clone()));
    assert_eq!(
        which_on_path("definitely-not-a-real-binary-hermes-cov-xyz-123"),
        None
    );
}

#[test]
fn get_chrome_debug_candidates_only_returns_existing_darwin_apps() {
    let found = get_chrome_debug_candidates("Darwin");
    #[cfg(target_os = "macos")]
    assert!(found.iter().all(|c| {
        DARWIN_BROWSER_APPS.contains(&c.as_str()) && std::path::Path::new(c).is_file()
    }));
    #[cfg(not(target_os = "macos"))]
    assert!(found.is_empty());
}

#[test]
fn manual_chrome_command_fallbacks() {
    let darwin =
        manual_chrome_debug_command_with_candidates(9333, "Darwin", &[]).expect("darwin fallback");
    assert!(darwin.starts_with("open -a \"Google Chrome\""));
    assert!(darwin.contains("--remote-debugging-port=9333"));

    assert!(manual_chrome_debug_command_with_candidates(9333, "Linux", &[]).is_none());

    let via_lookup = manual_chrome_debug_command(9444, "Darwin").expect("darwin always some");
    assert!(via_lookup.contains("--remote-debugging-port=9444"));
}

#[test]
fn browser_http_probe_base_passthrough_for_http() {
    assert_eq!(
        browser_http_probe_base("  http://127.0.0.1:9222  "),
        "http://127.0.0.1:9222"
    );
    assert_eq!(browser_http_probe_base("ws://h:1"), "http://h:1");
    assert_eq!(browser_http_probe_base("wss://h:1"), "https://h:1");
}

#[tokio::test]
async fn browser_probe_success_and_failures() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let ok_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/json/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "Browser": "Chrome/123",
            "webSocketDebuggerUrl": "ws://127.0.0.1/devtools/browser/abc"
        })))
        .mount(&ok_server)
        .await;
    let endpoint = format!("{}/", ok_server.uri());
    let summary = browser_probe(&endpoint)
        .await
        .expect("probe should succeed");
    assert!(summary.contains("Browser: Chrome/123"));
    assert!(summary.contains("WebSocket target: ws://127.0.0.1/devtools/browser/abc"));
    assert!(summary.contains(&format!("Connected CDP endpoint: {}", endpoint)));

    let bad_status = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/json/version"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&bad_status)
        .await;
    let err = browser_probe(&bad_status.uri()).await.unwrap_err();
    assert!(matches!(err, AgentError::Io(ref m) if m.contains("with status")));

    let bad_json = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/json/version"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&bad_json)
        .await;
    let err = browser_probe(&bad_json.uri()).await.unwrap_err();
    assert!(matches!(err, AgentError::Config(ref m) if m.contains("Browser probe parse failed")));

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let err = browser_probe(&format!("http://127.0.0.1:{port}"))
        .await
        .unwrap_err();
    assert!(matches!(err, AgentError::Io(ref m) if m.contains("Browser probe failed at")));
}

#[tokio::test]
async fn background_mission_sessions_and_browser_launch_cover_edges() {
    const ENV: &str = "HERMES_BG_BROWSER_EDGES_SANDBOX";
    let Ok(sandbox) = std::env::var(ENV) else {
        let dir = tempfile::tempdir().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let test_name =
            format!("{module}::background_mission_sessions_and_browser_launch_cover_edges");
        let output = std::process::Command::new(std::env::current_exe().unwrap()) // nosemgrep: rust.lang.security.current-exe.current-exe
            .args(["--exact", &test_name, "--test-threads=1"])
            .env(ENV, dir.path())
            .env("HERMES_HOME", dir.path())
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated bg/browser edge test failed:\n{stdout}\n{stderr}"
        );
        return;
    };

    let home = std::path::PathBuf::from(sandbox);
    let cli = <crate::cli::Cli as clap::Parser>::try_parse_from(["hermes"]).unwrap();
    let mut app = App::new(cli).await.unwrap();

    // resolve_background_job blank input + /mission unknown + /mission trading refresh
    assert!(resolve_background_job("   ").is_none());
    assert!(handle_mission_command(&mut app, &["unknown"]).await.is_ok());
    assert!(handle_mission_command(&mut app, &["trading", "refresh"])
        .await
        .is_ok());

    // /load, /resume, /sessions doctor when sessions dir does not exist
    let sessions_dir = home.join("sessions");
    let _ = std::fs::remove_dir_all(&sessions_dir);
    assert!(handle_load_command(&mut app, &[]).is_ok());
    assert!(handle_resume_command(&mut app, &[]).is_ok());
    assert!(handle_sessions_command(&mut app, &["doctor"]).is_ok());

    // Valid unique session with a different model covers load_session_from_path model switch,
    // /sessions doctor with 0 invalid & 0 split, and /sessions <name> fallback to resume.
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let snap = write_file(
        &sessions_dir,
        "clean-session.json",
        r#"{"session_info":{"session_id":"clean-session","model":"openai:gpt-4o-mini"},"messages":[{"role":"User","content":"hi"}]}"#,
    );
    app.current_model = "ollama:llama3".to_string();
    assert!(load_session_from_path(&mut app, "clean-session", &snap, false).is_ok());
    assert!(handle_sessions_command(&mut app, &["doctor"]).is_ok());
    assert!(handle_sessions_command(&mut app, &["clean-session"]).is_ok());

    // try_launch_chrome_debug_with_candidates false + /browser launch both launched and fallback paths
    assert!(!try_launch_chrome_debug_with_candidates(9229, &[]));
    assert!(!try_launch_chrome_debug_with_candidates(
        9229,
        &["/nonexistent-hermes-browser-binary".to_string()],
    ));
    assert!(handle_browser_launch_with(
        &mut app,
        &["launch", "9229"],
        "Linux",
        |_, _| true,
        |_, _| None,
    )
    .is_ok());
    assert!(handle_browser_launch_with(
        &mut app,
        &["launch", "9229"],
        "Linux",
        |_, _| false,
        |_, _| Some("chrome --remote-debugging-port=9229".to_string()),
    )
    .is_ok());
    assert!(handle_browser_launch_with(
        &mut app,
        &["launch", "9229"],
        "Windows",
        |_, _| false,
        |_, _| None,
    )
    .is_ok());
    assert!(handle_browser_command_with(
        &mut app,
        &["launch", "9229"],
        "Linux",
        |_, _| false,
        |_, _| None,
    )
    .await
    .is_ok());
    assert!(handle_browser_command(&mut app, &["help"]).await.is_ok());
}
