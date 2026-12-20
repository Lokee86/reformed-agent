use super::*;
use serde_json::json;

#[test]
fn flatten_parts_keeps_nonempty_text_and_image_urls_in_order() {
    let parts = [
        json!(42),
        json!({"type": "text", "text": "first"}),
        json!({"type": "text", "text": ""}),
        json!({"type": "text", "text": 42}),
        json!({"type": "custom", "text": "second"}),
        json!({"type": "custom", "text": ""}),
        json!({"type": "custom"}),
        json!({"type": "image_url", "image_url": {"url": "  data:image/png;base64,AA==  "}}),
        json!({"type": "input_image", "url": "  "}),
        json!({"text": "last"}),
    ];

    assert_eq!(
        flatten_openai_parts_to_text(&parts),
        "first\nsecond\n[Attached image]\nURL: data:image/png;base64,AA==\nlast"
    );
}

fn tool_call_json(id: &str, name: &str, arguments: &str) -> serde_json::Value {
    // The core ToolCall representation flattens the function fields.
    json!({
        "id": id,
        "type": "function",
        "name": name,
        "arguments": arguments,
    })
}

#[test]
fn history_preserves_tool_turns_and_appends_the_missing_user_turn() {
    let call = tool_call_json("lookup-1", "lookup", r#"{"query":"books"}"#);
    let history = [
        json!({"role": "system", "text": "Instructions"}),
        json!({"role": "user", "content": {"text": "Find books"}}),
        json!({"role": "assistant", "tool_calls": [call.clone()]}),
        json!({"role": "tool", "tool_call_id": "lookup-1", "content": "Three books"}),
        json!({"role": "assistant", "content": "Looking again", "tool_calls": [call]}),
        json!({"role": "tool", "content": {"text": "No more results"}}),
        json!({"role": "assistant", "content": "Done", "tool_calls": {"invalid": true}}),
        json!({"role": "unknown", "content": "ignore this"}),
        json!({"role": "user", "content": {"text": 12}}),
        json!({"role": "user", "content": ["not an OpenAI part"]}),
    ];

    let messages = acp_history_to_messages(&history, "  What did you find?  ");
    let contents: Vec<_> = messages.iter().map(|m| m.content.as_deref()).collect();
    assert_eq!(
        contents,
        [
            Some("Instructions"),
            Some("Find books"),
            None,
            Some("Three books"),
            Some("Looking again"),
            Some("No more results"),
            Some("Done"),
            Some("  What did you find?  "),
        ]
    );
    assert!(matches!(messages[0].role, hermes_core::MessageRole::System));
    assert!(matches!(messages[1].role, hermes_core::MessageRole::User));
    for index in [2, 4] {
        assert!(matches!(
            messages[index].role,
            hermes_core::MessageRole::Assistant
        ));
        let calls = messages[index].tool_calls.as_deref().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "lookup-1");
        assert_eq!(calls[0].function.name, "lookup");
        assert_eq!(calls[0].function.arguments, r#"{"query":"books"}"#);
    }
    assert!(matches!(messages[3].role, hermes_core::MessageRole::Tool));
    assert_eq!(messages[3].tool_call_id.as_deref(), Some("lookup-1"));
    assert!(matches!(messages[5].role, hermes_core::MessageRole::Tool));
    assert_eq!(messages[5].tool_call_id.as_deref(), Some("tool_call"));
    assert!(matches!(
        messages[6].role,
        hermes_core::MessageRole::Assistant
    ));
    assert!(messages[6].tool_calls.is_none());
    assert!(matches!(messages[7].role, hermes_core::MessageRole::User));
}

#[test]
fn history_does_not_append_a_duplicate_or_blank_user_turn() {
    let history = [json!({
        "role": "user",
        "content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]
    })];
    let messages = acp_history_to_messages(&history, "duplicate");
    assert_eq!(messages.len(), 1);
    assert!(matches!(messages[0].role, hermes_core::MessageRole::User));
    assert_eq!(messages[0].content.as_deref(), Some("one\ntwo"));
    assert!(acp_history_to_messages(&[], " \t\n ").is_empty());
}

#[test]
fn tool_arguments_distinguish_absent_json_and_raw_text() {
    assert_eq!(acp_tool_arguments(" \t\n "), None);
    assert_eq!(
        acp_tool_arguments(" {\"limit\":2} \n"),
        Some(json!({"limit": 2}))
    );
    assert_eq!(acp_tool_arguments("null"), Some(serde_json::Value::Null));
    assert_eq!(
        acp_tool_arguments("  raw arguments  "),
        Some(json!("  raw arguments  "))
    );
}

#[test]
fn tool_events_generate_sequential_ids_and_ignore_unassociated_results() {
    let calls = serde_json::from_value::<Vec<hermes_core::ToolCall>>(json!([
        tool_call_json(" ", "lookup", " "),
        tool_call_json("explicit-id", "read", "{}"),
        tool_call_json("", "list", "{}"),
    ]))
    .unwrap();
    let mut orphan_result = hermes_core::Message::tool_result("orphan", "ignored result");
    orphan_result.tool_call_id = None;
    let messages = [
        hermes_core::Message::user("Find books"),
        hermes_core::Message::assistant_with_tool_calls(None, calls),
        orphan_result,
        hermes_core::Message::tool_result("tc-00000001", "result from lookup"),
    ];

    let events = acp_events_from_agent_messages("test-session", &messages);
    assert_eq!(events.len(), 4);
    for (event, (id, name)) in events.iter().zip([
        ("tc-00000001", "lookup"),
        ("explicit-id", "read"),
        ("tc-00000002", "list"),
        ("tc-00000001", "lookup"),
    ]) {
        let description = format!("{event:?}");
        for expected in ["test-session", id, name] {
            assert!(description.contains(expected), "{description}");
        }
    }
}

#[test]
fn secret_file_detection_checks_exact_names_and_sensitive_extensions() {
    for name in [
        ".env",
        "auth.json",
        "state.db",
        "local.env",
        "app.conf",
        "data.json",
    ] {
        assert!(backup_secret_like_file(Path::new(name)), "{name}");
    }
    for name in [".", "", "README", "notes.txt", "other.db", "auth.json.bak"] {
        assert!(!backup_secret_like_file(Path::new(name)), "{name}");
    }
}

#[test]
fn archive_paths_are_normalized_and_routed_to_the_correct_root() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("home");
    let hermes = home.join(".hermes");

    assert_eq!(
        safe_relative_archive_path(Path::new("./hermes/settings.toml")),
        Some(PathBuf::from("hermes/settings.toml"))
    );
    for rejected in [
        "",
        ".",
        "hermes/../settings.toml",
        "../settings.toml",
        "/settings.toml",
    ] {
        assert_eq!(safe_relative_archive_path(Path::new(rejected)), None);
        assert_eq!(
            restore_archive_entry_target(Path::new(rejected), &hermes, &home),
            None
        );
    }
    for prefix_only in ["hermes", "external", "legacy"] {
        assert_eq!(
            restore_archive_entry_target(Path::new(prefix_only), &hermes, &home),
            None
        );
    }
    for (member, target) in [
        ("./hermes/config.toml", hermes.join("config.toml")),
        (
            "external/provider/data.json",
            home.join("provider/data.json"),
        ),
        ("legacy/notes.txt", hermes.join("legacy/notes.txt")),
    ] {
        assert_eq!(
            restore_archive_entry_target(Path::new(member), &hermes, &home),
            Some(target)
        );
    }
}

/// A backup holds the desktop gateway's waiting prompts as the gateway left them; an import
/// does not put them back, or a restore would run them again.
#[test]
fn an_import_leaves_the_desktop_prompt_store_out() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("home");
    let hermes = home.join(".hermes");

    for member in [
        "hermes/desktop_admissions.db",
        "./hermes/desktop_admissions.db-journal",
        "hermes/desktop_admissions.lock",
        "desktop_admissions.db",
    ] {
        assert_eq!(
            restore_archive_entry_target(Path::new(member), &hermes, &home),
            None,
            "{member}"
        );
    }
    for (member, target) in [
        (
            "hermes/notes/desktop_admissions.db",
            hermes.join("notes/desktop_admissions.db"),
        ),
        (
            "hermes/desktop_admissions.db.bak",
            hermes.join("desktop_admissions.db.bak"),
        ),
    ] {
        assert_eq!(
            restore_archive_entry_target(Path::new(member), &hermes, &home),
            Some(target)
        );
    }
}

#[test]
fn regular_file_collection_handles_missing_files_and_nested_directories() {
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    let direct = root.join("top.txt");
    let nested = root.join("one/two/nested.txt");
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    std::fs::write(&direct, b"top").unwrap();
    std::fs::write(&nested, b"nested").unwrap();

    assert!(backup_collect_regular_files(&root.join("missing")).is_empty());
    assert_eq!(backup_collect_regular_files(&direct), vec![direct.clone()]);
    let mut collected = backup_collect_regular_files(root);
    collected.sort();
    assert_eq!(collected, vec![nested, direct]);
}

#[cfg(unix)]
#[test]
fn regular_file_collection_does_not_follow_symlinks() {
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path().join("root");
    let outside = sandbox.path().join("outside");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let kept = root.join("kept.txt");
    let outside_file = outside.join("outside.txt");
    std::fs::write(&kept, b"keep").unwrap();
    std::fs::write(&outside_file, b"do not collect").unwrap();

    let directory_link = root.join("linked-directory");
    let file_link = root.join("linked-file");
    std::os::unix::fs::symlink(&outside, &directory_link).unwrap();
    std::os::unix::fs::symlink(&outside_file, &file_link).unwrap();

    assert!(backup_collect_regular_files(&directory_link).is_empty());
    assert!(backup_collect_regular_files(&file_link).is_empty());
    assert_eq!(backup_collect_regular_files(&root), vec![kept]);
}

#[cfg(target_os = "linux")]
#[test]
fn regular_file_collection_excludes_pipes_without_opening_them() {
    use std::os::unix::ffi::OsStrExt;

    let sandbox = tempfile::tempdir().unwrap();
    let pipe = sandbox.path().join("pipe");
    let path = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is a live, NUL-terminated path in the temporary directory.
    let status = unsafe { libc::mkfifo(path.as_ptr(), 0o600) }; // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let os_err = std::io::Error::last_os_error();
    assert_eq!(status, 0, "could not create test FIFO: {os_err}");
    assert!(backup_collect_regular_files(&pipe).is_empty());
    assert!(backup_collect_regular_files(sandbox.path()).is_empty());
}

#[test]
fn missing_home_prevents_external_backup_discovery() {
    let sandbox = tempfile::tempdir().unwrap();
    assert!(collect_memory_provider_external_backup_files(
        &sandbox.path().join("hermes"),
        &sandbox.path().join("missing-home"),
    )
    .is_empty());

    let home = sandbox.path().join("home");
    let hermes = home.join(".hermes");
    let external = home.join("ext");
    let outside = sandbox.path().join("outside");
    std::fs::create_dir_all(&hermes).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(hermes.join("inside.txt"), "inside").unwrap();
    std::fs::write(external.join("keep.txt"), "keep").unwrap();
    std::fs::write(outside.join("out.txt"), "out").unwrap();

    let collected = collect_external_backup_files_from_paths(
        [
            home.join("missing"),
            outside.clone(),
            hermes.clone(),
            external.clone(),
            external.clone(),
        ],
        &hermes,
        &home,
    );
    assert_eq!(collected.len(), 1);
    assert_eq!(
        collected[0].1,
        PathBuf::from(CLI_BACKUP_EXTERNAL_PREFIX).join("ext/keep.txt")
    );

    let home_resolved = home.canonicalize().unwrap();
    let mut seen = HashSet::new();
    assert!(
        resolve_external_backup_entry(&home.join("missing"), &home_resolved, &mut seen).is_none()
    );
    let keep = external.join("keep.txt");
    let first = resolve_external_backup_entry(&keep, &home_resolved, &mut seen)
        .expect("regular file inside home resolves");
    assert_eq!(first.0, keep.canonicalize().unwrap());
    assert_eq!(
        first.1,
        PathBuf::from(CLI_BACKUP_EXTERNAL_PREFIX).join("ext/keep.txt")
    );
    assert!(resolve_external_backup_entry(&keep, &home_resolved, &mut seen).is_none());
    assert!(
        resolve_external_backup_entry(&outside.join("out.txt"), &home_resolved, &mut seen)
            .is_none()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link_outside_file = home.join("escape-file");
        symlink(outside.join("out.txt"), &link_outside_file).unwrap();
        let link_outside_dir = home.join("escape-dir");
        symlink(&outside, &link_outside_dir).unwrap();
        let link_alias_keep = home.join("keep-alias");
        symlink(&keep, &link_alias_keep).unwrap();

        assert!(collect_external_backup_files_from_paths(
            [link_outside_file.clone(), link_outside_dir.clone()],
            &hermes,
            &home,
        )
        .is_empty());
        assert!(resolve_external_backup_entry(
            &link_outside_file,
            &home_resolved,
            &mut std::collections::HashSet::new(),
        )
        .is_none());
        assert!(resolve_external_backup_entry(
            &link_outside_dir.join("out.txt"),
            &home_resolved,
            &mut std::collections::HashSet::new(),
        )
        .is_none());
        let swapped_dir = home.join("swapped-dir");
        std::fs::create_dir_all(&swapped_dir).unwrap();
        let enumerated = swapped_dir.join("out.txt");
        std::fs::write(&enumerated, "inside").unwrap();
        std::fs::remove_dir_all(&swapped_dir).unwrap();
        symlink(&outside, &swapped_dir).unwrap();
        assert!(resolve_external_backup_entry(
            &enumerated,
            &home_resolved,
            &mut std::collections::HashSet::new(),
        )
        .is_none());
        assert!(
            resolve_external_backup_entry(&link_alias_keep, &home_resolved, &mut seen).is_none()
        );
    }
}

#[cfg(unix)]
#[test]
fn backup_collect_regular_files_handles_unreadable_directory() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = tempfile::tempdir().unwrap();
    let blocked = sandbox.path().join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let files = backup_collect_regular_files(&blocked);
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(files.is_empty());
}

#[tokio::test]
async fn cli_acp_prompt_executor_handles_steer_cancel_and_local_sse_execution() {
    use hermes_acp::AcpPromptExecutor;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let sse = "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello from mock\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let mut config = hermes_config::GatewayConfig {
        model: Some("openai:gpt-4o-mini".into()),
        ..Default::default()
    };
    config.llm_providers.insert(
        "openai".into(),
        hermes_config::LlmProviderConfig {
            api_key: Some("test-key".into()),
            base_url: Some(format!("http://{addr}/v1")),
            ..Default::default()
        },
    );
    let tool_registry = Arc::new(hermes_tools::ToolRegistry::new());
    let terminal_backend = crate::terminal_backend::build_terminal_backend(&config);
    let interrupts = Arc::new(Mutex::new(HashMap::new()));
    let event_sink = Arc::new(hermes_acp::EventSink::default());
    let session_manager = Arc::new(hermes_acp::SessionManager::new());

    let executor = CliAcpPromptExecutor {
        config: Arc::new(config),
        tool_registry: tool_registry.clone(),
        terminal_backend: terminal_backend.clone(),
        interrupts: interrupts.clone(),
        event_sink: event_sink.clone(),
        session_manager: session_manager.clone(),
    };

    let session = session_manager.create_session(std::env::temp_dir().to_string_lossy().as_ref());
    // Not active yet: steer returns Ok(false), cancel is a no-op.
    assert!(!executor.steer_prompt(&session, "guidance").unwrap());
    executor.cancel_prompt(&session);

    // Active controller: cancel interrupts it.
    let controller = hermes_agent::InterruptController::new();
    interrupts
        .lock()
        .unwrap()
        .insert(session.session_id.clone(), controller.clone());
    executor.cancel_prompt(&session);
    assert!(controller.is_interrupted());
    interrupts.lock().unwrap().remove(&session.session_id);

    // Execute prompt against local mock SSE server (session.model = None uses config.model).
    let output = executor
        .execute_prompt(&session, "hi", &[])
        .await
        .expect("local mock SSE execution should succeed");
    server.join().unwrap();
    assert_eq!(output.response_text, "hello from mock");

    // Fallback to "dynamic" when both session.model and config.model are None -> error path.
    let mut empty_cfg = hermes_config::GatewayConfig {
        model: None,
        ..Default::default()
    };
    empty_cfg
        .llm_providers
        .insert("moa".into(), hermes_config::LlmProviderConfig::default());
    let err_executor = CliAcpPromptExecutor {
        config: Arc::new(empty_cfg),
        tool_registry,
        terminal_backend,
        interrupts,
        event_sink,
        session_manager,
    };
    let err = err_executor
        .execute_prompt(&session, "hi", &[])
        .await
        .expect_err("execute_prompt without a runnable backend must fail");
    assert!(
        err.contains("NoBackendProvider: no LLM backend configured for streaming."),
        "unexpected error: {err}"
    );
}

fn fixture_archive(
    path: &Path,
    members: &[(&str, tar::EntryType, &[u8])],
) -> tar::Archive<flate2::read::GzDecoder<std::fs::File>> {
    let file = std::fs::File::create(path).unwrap();
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for &(name, entry_type, body) in members {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_mode(0o644);
        header.set_size(u64::try_from(body.len()).unwrap());
        if entry_type == tar::EntryType::Symlink {
            header.set_link_name("config.toml").unwrap();
        }
        builder.append_data(&mut header, name, body).unwrap();
    }
    drop(builder.into_inner().unwrap().finish().unwrap());
    tar::Archive::new(flate2::read::GzDecoder::new(
        std::fs::File::open(path).unwrap(),
    ))
}

include!("acp_backup_part2_coverage_gen.rs");
