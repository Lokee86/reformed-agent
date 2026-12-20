use super::*;

struct HermesHomeGuard {
    previous: Option<std::ffi::OsString>,
}

impl HermesHomeGuard {
    fn set(path: &std::path::Path) -> Self {
        let previous = std::env::var_os("HERMES_HOME");
        std::env::set_var("HERMES_HOME", path);
        Self { previous }
    }
}

impl Drop for HermesHomeGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("HERMES_HOME", value),
            None => std::env::remove_var("HERMES_HOME"),
        }
    }
}

async fn make_app() -> App {
    let cli = <crate::cli::Cli as clap::Parser>::try_parse_from(["hermes"])
        .expect("default cli args should parse");
    App::new(cli).await.expect("app should construct")
}

#[tokio::test]
async fn pending_agent_interrupt_preserves_the_prompt_and_notifies_the_tui() {
    if !crate::isolated_test_profile::enter(
        "app::coverage_gen_app_app_impl_interaction::pending_agent_interrupt_preserves_the_prompt_and_notifies_the_tui",
    ) {
        return;
    }

    std::env::set_var("HERMES_CONTEXTLATTICE_UI_STATUS", "0");
    std::fs::write(
        hermes_home_dir().join("config.yaml"),
        r#"model: ollama-local:fixture-model
llm_providers:
  ollama-local:
    base_url: http://127.0.0.1:9/v1
streaming:
  enabled: true
"#,
    )
    .unwrap();
    let mut app = make_app().await;
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(StreamHandle::from(events_tx)));
    app.agent.interrupt.interrupt(None);

    let prompt = "Summarise the field notes.";
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        app.submit_user_message(prompt),
    )
    .await
    .expect("the interrupted turn must finish")
    .unwrap();
    assert!(std::iter::from_fn(|| events.try_recv().ok())
        .any(|event| matches!(event, crate::tui::Event::AgentDone)));
    let notice = "[Agent execution interrupted]";
    assert_eq!(
        app.ui_messages.last().unwrap().message.content.as_deref(),
        Some(notice)
    );
    let saved = SessionPersistence::new(&app.state_root)
        .load_session(&app.session_id)
        .unwrap();
    assert!(saved.iter().any(|message| {
        message.role == hermes_core::MessageRole::User && message.content.as_deref() == Some(prompt)
    }));
    assert!(saved
        .iter()
        .all(|message| message.content.as_deref() != Some(notice)));
}

#[tokio::test]
async fn startup_prunes_expired_sessions_and_keeps_recent_messages() {
    use hermes_core::Message;

    if !crate::isolated_test_profile::enter(
        "app::coverage_gen_app_app_impl_interaction::startup_prunes_expired_sessions_and_keeps_recent_messages",
    ) {
        return;
    }

    let home = hermes_home_dir();
    std::fs::write(
        home.join("config.yaml"),
        r#"model: ollama-local:fixture-model
llm_providers:
  ollama-local:
    base_url: http://127.0.0.1:9/v1
sessions:
  auto_prune: true
  retention_days: 30
  vacuum_after_prune: true
"#,
    )
    .unwrap();
    let store = SessionPersistence::new(&home);
    let expired = [Message::user("Expired fixture message")];
    let recent = [
        Message::user("Recent fixture question"),
        Message::assistant("Recent fixture answer"),
    ];
    store
        .persist_session("expired", &expired, None, None, None, None)
        .unwrap();
    store
        .persist_session("recent", &recent, None, None, None, None)
        .unwrap();
    let connection = rusqlite::Connection::open(store.db_path()).unwrap();
    assert_eq!(
        connection
            .execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                ["2000-01-01T00:00:00Z", "expired"],
            )
            .unwrap(),
        1
    );
    drop(connection);

    let app = make_app().await;
    assert_eq!(app.current_model, "ollama-local:fixture-model");
    let expired_exists: bool = rusqlite::Connection::open(store.db_path())
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            ["expired"],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!expired_exists);
    assert!(store.load_session("expired").unwrap().is_empty());
    assert_eq!(store.load_session("recent").unwrap(), recent);
}

#[tokio::test]
async fn interaction_surface_behaviour() {
    if run_isolated("interaction_surface_behaviour") {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let _guard = HermesHomeGuard::set(tmp.path());

    let mut app = make_app().await;

    // run_interactive returns immediately when not running.
    app.running = false;
    assert!(app.run_interactive().await.is_ok());
    assert!(!app.running);

    // Empty input is a no-op and is not stored in history.
    let history_before = app.input_history.len();
    assert!(app.handle_input("   ").await.is_ok());
    assert_eq!(app.input_history.len(), history_before);

    // Empty command is a no-op.
    assert!(app.handle_command("   ").await.is_ok());
    assert_eq!(app.input_history.len(), history_before);

    // Undo with no user messages yields nothing.
    app.messages.clear();
    assert!(app.undo_last().is_none());
    assert!(app.messages.is_empty());

    // Retry with no user messages is a no-op.
    assert!(app.retry_last().await.is_ok());
    assert!(app.messages.is_empty());

    // Finalizing an empty interrupted session is a no-op.
    app.session_objective = None;
    assert!(app
        .finalize_interrupted_tui_session(None, "test-exit")
        .is_ok());
    assert!(app.messages.is_empty());

    // Empty model names are rejected.
    let err = app
        .try_switch_model("   ")
        .expect_err("empty model must fail");
    assert!(matches!(err, AgentError::Config(_)));
    assert!(err.to_string().contains("model cannot be empty"));

    // A failed model switch keeps the previous model.
    let previous_model = app.current_model.clone();
    app.force_model_rebuild_failure_for_test("openai:coverage-fail-model");
    app.switch_model("openai:coverage-fail-model");
    assert_eq!(app.current_model, previous_model);

    // Personality switch updates state.
    app.switch_personality("pirate");
    assert_eq!(app.current_personality.as_deref(), Some("pirate"));

    // Passive auth verification reports a structured summary.
    let report = app
        .verify_runtime_auth(false)
        .await
        .expect("verify auth should succeed");
    assert!(report.starts_with("Auth verify\nprovider: "));
    assert!(report.contains("mode: passive"));
    assert!(report.contains("credential: "));
    assert!(report.contains(&format!("model: {}", app.current_model)));

    // Slash quit via handle_command stops the app.
    app.running = true;
    assert!(app.handle_command("/quit").await.is_ok());
    assert!(!app.running);

    // Command without leading slash is routed through handle_input.
    app.running = true;
    let before = app.input_history.len();
    assert!(app.handle_command("quit").await.is_ok());
    assert!(!app.running);
    assert_eq!(app.input_history.len(), before + 1);
    assert_eq!(app.input_history.last().map(String::as_str), Some("/quit"));
}

/// Re-runs one test of this module alone in a child test process with the isolation marker set,
/// because these tests change process-wide state. Returns true in the parent (which then returns)
/// once the child passed, and false inside the child, which runs the test body.
fn run_isolated(test: &str) -> bool {
    if std::env::var_os("HERMES_COVERAGE_GEN_ISOLATED").is_some() {
        return false;
    }
    let path = format!("{}::{test}", module_path!());
    let name = path
        .split_once("::")
        .map_or(path.as_str(), |(_, rest)| rest);
    let out = std::process::Command::new(std::env::current_exe().expect("test binary")) // nosemgrep: rust.lang.security.current-exe.current-exe
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env("HERMES_COVERAGE_GEN_ISOLATED", "1")
        .output()
        .expect("run the isolated test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "isolated test {name} failed:\n{stdout}\n{stderr}"
    );
    true
}

#[test]
fn hermes_home_guard_restores_previous_value() {
    if run_isolated("hermes_home_guard_restores_previous_value") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let _outer = HermesHomeGuard::set(dir.path());
    {
        let _inner = HermesHomeGuard::set(&dir.path().join("inner"));
    }
    assert_eq!(
        std::env::var_os("HERMES_HOME"),
        Some(dir.path().as_os_str().to_os_string())
    );
}

#[tokio::test]
async fn app_construction_raw_mode_run_loop_pending_notes_and_process_poll() {
    if run_isolated("app_construction_raw_mode_run_loop_pending_notes_and_process_poll") {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let _home = HermesHomeGuard::set(dir.path());
    std::env::set_var("HERMES_RTK_RAW", "1");

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    std::fs::write(
        dir.path().join("config.yaml"),
        format!(
            "model: openai:gpt-5.5\nllm_providers:\n  openai:\n    base_url: http://127.0.0.1:{closed_port}\n    api_key: fixture-key\n"
        ),
    )
    .unwrap();

    let mut app = make_app().await;

    // `App::run` sleeps while `self.running` is true (app_impl_interaction.rs:11).
    app.running = true;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(120), app.run_interactive(),)
            .await
            .is_err()
    );
    app.running = false;

    // `submit_user_message` drains `pending_system_notes` before running agent (ui_state.rs:52-53).
    app.queue_next_turn_system_note("coverage-system-note".to_string());
    let _ = app.submit_user_message("hello").await;
    assert!(app.pending_system_notes.is_empty());
    assert!(app.messages.iter().any(|m| {
        m.role == hermes_core::MessageRole::System
            && m.content.as_deref() == Some("coverage-system-note")
    }));

    // Non-JSON response from empty tool registry returns false (objective_runtime.rs:233).
    app.tool_registry = Arc::new(ToolRegistry::new());
    assert!(!app.process_session_is_running("missing-session").await);

    // Poisoned plugin_manager and memory_manager mutexes hit early-return guards (167, 184, 199, 254).
    let pm = Arc::new(std::sync::Mutex::new(hermes_agent::PluginManager::new()));
    let mm = Arc::new(std::sync::Mutex::new(
        hermes_agent::memory_manager::MemoryManager::new(),
    ));
    let pm_poison = Arc::clone(&pm);
    let mm_poison = Arc::clone(&mm);
    let _ = std::thread::spawn(move || {
        let _p = pm_poison.lock().unwrap();
        let _m = mm_poison.lock().unwrap();
        panic!("poison plugin and memory managers");
    })
    .join();
    let mut owned_agent = app
        .agent
        .clone_with_tool_registry(Arc::new(AgentToolRegistry::new()));
    owned_agent.plugin_manager = Some(pm);
    owned_agent.memory_manager = Some(mm);
    app.agent = Arc::new(owned_agent);
    app.invoke_session_lifecycle_hook(HookType::OnSessionReset, "s1");
    app.notify_memory_session_end(&[]);
    app.invoke_interrupted_session_end_hook("quit");
    app.notify_memory_session_switch("s2", "s1", true);
}

#[tokio::test]
async fn interaction_preflight_seed_autosave_warn_and_quorum_fanout_paths() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    if !crate::isolated_test_profile::enter(
        "app::coverage_gen_app_app_impl_interaction::interaction_preflight_seed_autosave_warn_and_quorum_fanout_paths",
    ) {
        return;
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "cmpl-ok",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "quorum synthesis answer"},
                "finish_reason": "stop"
            }]
        })))
        .mount(&server)
        .await;

    let _tracing = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .finish(),
    );

    let home = hermes_home_dir();
    std::env::set_var("HERMES_CONTEXTLATTICE_UI_STATUS", "0");
    std::env::set_var("HERMES_FORCE_RUNTIME_AUTH_REFRESH", "1");
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "model: ollama-local:synth-model\nstreaming:\n  enabled: false\nllm_providers:\n  ollama-local:\n    base_url: {}/v1\n    discover_models: false\n    models: [synth-model, 'qwen3:14b', 'llama3.1:8b']\n",
            server.uri()
        ),
    )
    .unwrap();

    let mut app = make_app().await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_stream_handle(Some(StreamHandle::from(tx)));

    // Block session persistence so apply_agent_result_and_persist logs warning (826 & quorum_fanout:323).
    // A live SQLite connection keeps the existing file open on Windows.
    app.state_root = app.state_root.join("blocked-autosave");
    std::fs::create_dir_all(app.state_root.join("sessions.db")).unwrap();
    std::fs::write(app.state_root.join("sessions"), b"not-a-directory").unwrap();

    // Pending agent seed dispatched after slash command (59 & 97) + forced preflight auth refresh + autosave warn (826).
    app.queue_pending_agent_seed("seeded turn");
    app.handle_input("/help").await.unwrap();
    app.queue_pending_agent_seed("seeded command turn");
    app.handle_command("/help").await.unwrap();

    // Quorum armed with only 1 distinct model falls back (738).
    let _ = crate::alpha_runtime::set_quorum_policy(
        true,
        Some(2),
        Some(vec!["ollama-local:synth-model".to_string()]),
    )
    .unwrap();
    app.quorum_armed_once = true;
    app.submit_user_message("single voter fallback")
        .await
        .unwrap();

    // Select two distinct catalogue entries so the resolver keeps both voters.
    let _ = crate::alpha_runtime::set_quorum_policy(
        true,
        Some(2),
        Some(vec![
            "ollama-local:qwen3:14b".to_string(),
            "ollama-local:llama3.1:8b".to_string(),
        ]),
    )
    .unwrap();
    let assert_voters = |requests: &[wiremock::Request]| {
        for model in ["qwen3:14b", "llama3.1:8b"] {
            assert!(
                requests
                    .iter()
                    .filter(|request| request.url.path() == "/v1/chat/completions")
                    .any(
                        |request| request.body_json::<serde_json::Value>().unwrap()["model"]
                            == model
                    ),
                "missing quorum request for {model}"
            );
        }
    };
    let previous = server.received_requests().await.unwrap().len();
    app.quorum_armed_once = true;
    app.submit_user_message("two voter quorum").await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_voters(&requests[previous..]);

    // Force synthesis model rebuild failure so self.current_model != synthesis_model hits quorum_fanout.rs:281.
    app.force_model_rebuild_failure_for_test("ollama-local:synth-model");
    app.quorum_armed_once = true;
    let synth_switch_err = app
        .submit_user_message("quorum synthesis switch failure")
        .await
        .unwrap_err()
        .to_string();
    assert!(synth_switch_err.contains("test forced rebuild failure for ollama-local:synth-model"));
    assert_voters(&server.received_requests().await.unwrap()[requests.len()..]);
    app.fail_model_rebuild_for = None;
    app.try_switch_model("ollama-local:synth-model").unwrap();

    // Empty assistant output from voter hits quorum_fanout.rs:214-215.
    let empty_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "cmpl-empty",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": ""},
                "finish_reason": "stop"
            }]
        })))
        .mount(&empty_server)
        .await;
    std::sync::Arc::make_mut(&mut app.config)
        .llm_providers
        .entry("ollama-local".to_string())
        .or_default()
        .base_url = Some(format!("{}/v1", empty_server.uri()));
    app.try_switch_model("ollama-local:synth-model").unwrap();
    app.messages.clear();
    app.quorum_armed_once = true;
    let empty_err = app
        .submit_user_message("empty voter quorum")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        empty_err.contains("did not meet success threshold"),
        "{empty_err}"
    );

    // HTTP 401 auth error without refreshable OAuth hits app_impl_interaction.rs:887, 933 and quorum_fanout.rs:167-172.
    let auth_err_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": {"message": "unauthorized fixture"}
        })))
        .mount(&auth_err_server)
        .await;
    std::sync::Arc::make_mut(&mut app.config)
        .llm_providers
        .entry("ollama-local".to_string())
        .or_default()
        .base_url = Some(format!("{}/v1", auth_err_server.uri()));
    app.try_switch_model("ollama-local:synth-model").unwrap();
    app.quorum_armed_once = false;
    let single_err = app
        .submit_user_message("auth error turn")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        single_err.contains("401") || single_err.to_lowercase().contains("unauthorized"),
        "{single_err}"
    );
    let single_reqs = auth_err_server.received_requests().await.unwrap().len();
    assert_eq!(single_reqs, 1);
    app.quorum_armed_once = true;
    let quorum_err = app
        .submit_user_message("quorum auth error turn")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        quorum_err.contains("401") || quorum_err.to_lowercase().contains("unauthorized"),
        "{quorum_err}"
    );
    assert!(auth_err_server.received_requests().await.unwrap().len() > single_reqs);

    // Two consecutive 404 model-not-found errors trigger auto-remediation once, then skip
    // remediation on the second attempt (app_impl_interaction.rs:938).
    let not_found_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "error": {"message": "The model `nonexistent-remediation-model` does not exist"}
        })))
        .mount(&not_found_server)
        .await;
    std::sync::Arc::make_mut(&mut app.config)
        .llm_providers
        .insert(
            "openai".to_string(),
            hermes_config::LlmProviderConfig {
                base_url: Some(format!("{}/v1", not_found_server.uri())),
                api_key: Some("sk-test-remediation".to_string()),
                request_timeout_seconds: Some(5.0),
                ..Default::default()
            },
        );
    app.try_switch_model("openai:nonexistent-remediation-model")
        .unwrap();
    app.quorum_armed_once = false;
    let remediation_err = app
        .submit_user_message("trigger double remediation failure")
        .await
        .unwrap_err()
        .to_string();
    assert!(remediation_err.contains("does not exist") || remediation_err.contains("404"));
    // The provider may retry HTTP requests for one model before the CLI chooses its replacement.
    let mut attempted_models: Vec<_> = not_found_server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method.as_str() == "POST")
        .map(|request| {
            let body = request.body_json::<serde_json::Value>().unwrap();
            body["model"].as_str().unwrap().to_owned()
        })
        .collect();
    attempted_models.dedup();
    let replacement = app.current_model.strip_prefix("openai:").unwrap();
    assert_ne!(replacement, "nonexistent-remediation-model");
    assert_eq!(
        attempted_models,
        ["nonexistent-remediation-model", replacement]
    );
}

#[tokio::test]
async fn rebuild_panic_recovery_and_autosave_skip_paths() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _lock = crate::test_env_lock::lock_async().await;
    let tmp = tempfile::tempdir().unwrap();
    let _env = crate::test_env_lock::EnvGuard::capture(&[
        "HERMES_HOME",
        "NO_PROXY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
    ]);
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        std::env::remove_var(key);
    }
    std::env::set_var("HERMES_HOME", tmp.path());
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");

    // 1. finish_model_switch_rebuild formats panic errors.
    let panic_err =
        App::finish_model_switch_rebuild(Err(Box::new("simulated panic")), "custom:test-model")
            .err()
            .unwrap();
    assert!(
        matches!(&panic_err, AgentError::Config(msg) if msg.contains("model switch rebuild panicked for custom:test-model")),
        "{panic_err:?}"
    );

    // 2. apply_narrowed_agent_rebuild clears tool_schemas on panic.
    let mut app = make_app().await;
    app.state_root = tmp.path().to_path_buf();
    app.tool_schemas.push(hermes_core::ToolSchema::new(
        "dummy_tool",
        "dummy",
        hermes_core::JsonSchema::new("object"),
    ));
    app.apply_narrowed_agent_rebuild(Err(Box::new("simulated narrow panic")));
    assert!(app.tool_schemas.is_empty());

    // 3. Cover all branches of `autosave_compressed_continuation_snapshot`:
    // empty slice, blocked `sessions` file (`Err` + warn), and writable snapshot (`Ok`).
    app.autosave_compressed_continuation_snapshot(&[]);
    let blocked_snapshots = tempfile::tempdir().unwrap();
    std::fs::write(blocked_snapshots.path().join("sessions"), b"not-a-dir").unwrap();
    app.state_root = blocked_snapshots.path().to_path_buf();
    let compressed = [vec![hermes_core::Message::user("compressed turn")]];
    assert!(app
        .persist_compressed_session_snapshot(&compressed)
        .is_err());
    let warn_subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::io::sink)
        .finish();
    tracing::subscriber::with_default(warn_subscriber, || {
        app.autosave_compressed_continuation_snapshot(&compressed);
    });
    app.state_root = tmp.path().to_path_buf();
    app.autosave_compressed_continuation_snapshot(&compressed);

    // Also block sessions.db with a directory so run_agent skips DB autosave and continues.
    // A live SQLite connection keeps the existing file open on Windows.
    app.state_root = tmp.path().join("blocked-autosave");
    let db_dir = app.state_root.join("sessions.db");
    tokio::fs::create_dir_all(db_dir).await.unwrap();

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "cmpl-autosave-skip",
            "object": "chat.completion",
            "created": 0,
            "model": "autosave-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Done without autosave."},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 4, "completion_tokens": 4, "total_tokens": 8}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let config = Arc::make_mut(&mut app.config);
    config.streaming.enabled = false;
    config.llm_providers.insert(
        "custom".to_string(),
        hermes_config::LlmProviderConfig {
            base_url: Some(server.uri()),
            api_key: Some("fixture-key".to_string()),
            request_timeout_seconds: Some(5.0),
            ..Default::default()
        },
    );
    app.try_switch_model("custom:autosave-model").unwrap();
    app.quorum_armed_once = false;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        app.submit_user_message("run with blocked sessions db"),
    )
    .await
    .expect("submit_user_message timed out")
    .expect("run_agent should succeed even when autosave is skipped");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
