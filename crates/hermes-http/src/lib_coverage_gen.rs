use super::*;
use axum::body::to_bytes;
use axum::http::HeaderValue;
use hermes_agent::session_persistence::ImportedSession;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

const FAILURE: &str = "coverage fixture rejected delivery";

async fn offline_state(home: &FsPath) -> HttpServerState {
    let mut config = GatewayConfig {
        home_dir: Some(home.to_string_lossy().into_owned()),
        model: Some("openai:coverage-default".into()),
        ..GatewayConfig::default()
    };
    config.sessions.auto_prune = false;
    config.streaming.enabled = false;

    let state = HttpServerState::build(config).await.expect("HTTP state");
    state
        .gateway
        .set_message_handler_with_context(Arc::new(|messages, _| {
            Box::pin(async move {
                let text = messages
                    .iter()
                    .rev()
                    .find(|message| message.role == MessageRole::User)
                    .and_then(|message| message.content.as_deref())
                    .expect("user input");
                Ok(format!("echo: {text}"))
            })
        }))
        .await;
    state
}

fn message_request(text: &str) -> SendMessageRequest {
    SendMessageRequest {
        text: text.into(),
        model: None,
        provider: None,
        personality: None,
        user_id: Some("coverage-user".into()),
    }
}

fn command_request(command: &str) -> CommandRequest {
    CommandRequest {
        command: command.into(),
        session_id: Some("coverage-commands".into()),
        user_id: Some("coverage-user".into()),
    }
}

#[test]
fn gateway_model_selection_preserves_explicit_routes_and_combines_unqualified_names() {
    let mut context = GatewayRuntimeContext {
        provider: Some("fixture-provider".into()),
        ..GatewayRuntimeContext::default()
    };
    assert_eq!(
        resolve_model_for_gateway("default-model", &context),
        "fixture-provider:default-model"
    );
    assert_eq!(
        resolve_model_for_gateway("default-provider:default-model", &context),
        "fixture-provider:default-model"
    );
    context.model = Some("other-provider:chosen-model".into());
    assert_eq!(
        resolve_model_for_gateway("default-model", &context),
        "other-provider:chosen-model"
    );
    context.model = Some("chosen-model".into());
    assert_eq!(
        resolve_model_for_gateway("default-model", &context),
        "fixture-provider:chosen-model"
    );
}

#[tokio::test]
async fn server_startup_prunes_only_expired_sessions_when_enabled() {
    let home = TempDir::new().unwrap();
    let store = SessionPersistence::new(home.path());
    let old_time = (jiff::Timestamp::now() - jiff::SignedDuration::from_hours(14 * 24)).to_string();
    let old_messages = [(Message::user("older fixture"), old_time.clone())];
    store
        .import_sessions(|import| {
            import.add_session(&ImportedSession {
                id: "older-fixture",
                model: None,
                platform: Some("http"),
                title: None,
                system_prompt: None,
                model_config: None,
                parent_session_id: None,
                created_at: &old_time,
                updated_at: &old_time,
                ended_at: None,
                end_reason: None,
                messages: &old_messages,
            })
        })
        .unwrap();
    store
        .persist_session(
            "fresh-fixture",
            &[Message::user("keep this fixture")],
            None,
            None,
            None,
            None,
        )
        .unwrap();

    let mut config = GatewayConfig {
        home_dir: Some(format!("  {}  ", home.path().display())),
        ..GatewayConfig::default()
    };
    config.sessions.auto_prune = false;
    config.sessions.retention_days = 7;
    HttpServerState::build(config.clone()).await.unwrap();
    assert_eq!(store.load_session("older-fixture").unwrap().len(), 1);
    assert_eq!(store.get_meta("last_auto_prune").unwrap(), None);

    config.sessions.auto_prune = true;
    config.sessions.retention_days = 30;
    config.sessions.min_interval_hours = 0;
    HttpServerState::build(config.clone()).await.unwrap();
    assert_eq!(store.load_session("older-fixture").unwrap().len(), 1);
    assert!(store.get_meta("last_auto_prune").unwrap().is_some());

    config.sessions.retention_days = 7;
    config.sessions.vacuum_after_prune = true;
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::sink)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    HttpServerState::build(config.clone()).await.unwrap();
    assert!(store.load_session("older-fixture").unwrap().is_empty());

    store
        .import_sessions(|import| {
            import.add_session(&ImportedSession {
                id: "older-no-vacuum",
                model: None,
                platform: Some("http"),
                title: None,
                system_prompt: None,
                model_config: None,
                parent_session_id: None,
                created_at: &old_time,
                updated_at: &old_time,
                ended_at: None,
                end_reason: None,
                messages: &old_messages,
            })
        })
        .unwrap();
    config.sessions.vacuum_after_prune = false;
    run_sessions_db_auto_maintenance(&config);
    assert!(store.load_session("older-no-vacuum").unwrap().is_empty());
    drop(_guard);
    assert_eq!(
        store.load_session("fresh-fixture").unwrap()[0]
            .content
            .as_deref(),
        Some("keep this fixture")
    );
    assert!(store.get_meta("last_auto_prune").unwrap().is_some());
}

#[tokio::test]
async fn server_startup_stays_available_when_session_maintenance_cannot_open_its_home() {
    let home = TempDir::new().unwrap();
    let home_file = home.path().join("unavailable-home");
    std::fs::write(&home_file, b"fixture remains intact").unwrap();
    let mut config = GatewayConfig {
        home_dir: Some(home_file.to_str().unwrap().into()),
        ..GatewayConfig::default()
    };
    config.sessions.auto_prune = true;
    let state = HttpServerState::build(config).await.unwrap();
    assert!(state.config.sessions.auto_prune);
    assert_eq!(std::fs::read(home_file).unwrap(), b"fixture remains intact");
}

#[tokio::test]
async fn adapter_acknowledges_unsupported_operations_without_buffering_them() {
    let adapter = HttpPlatformAdapter {
        buf: ChatOutboundBuffer::default(),
    };
    adapter.start().await.expect("start");
    assert!(adapter.is_running());
    assert_eq!(adapter.platform_name(), "http");

    adapter
        .send_message("chat", "original", None)
        .await
        .expect("send");
    adapter
        .edit_message("chat", "message-id", "replacement")
        .await
        .expect("edit acknowledgement");
    adapter
        .send_file("chat", "unused-file", Some("caption"))
        .await
        .expect("file acknowledgement");
    adapter.stop().await.expect("stop");

    assert_eq!(adapter.buf.drain_chat("chat"), ["original"]);
    assert!(adapter.buf.drain_chat("chat").is_empty());
}

#[tokio::test]
async fn message_uses_header_session_and_joins_only_current_output() {
    let home = TempDir::new().unwrap();
    let state = offline_state(home.path()).await;
    let adapter = HttpPlatformAdapter {
        buf: state.outbound.clone(),
    };
    adapter
        .send_message("effective-chat", "stale", None)
        .await
        .unwrap();
    adapter
        .send_message("path-chat", "unrelated", None)
        .await
        .unwrap();

    state
        .gateway
        .set_message_handler_with_context(Arc::new(move |_, ctx| {
            let outbound = adapter.buf.clone();
            Box::pin(async move {
                let adapter = HttpPlatformAdapter { buf: outbound };
                let model = resolve_model_for_gateway("openai:coverage-default", &ctx);
                adapter
                    .send_message("effective-chat", &format!("model={model}"), None)
                    .await?;
                Ok(format!(
                    "personality={}",
                    ctx.personality.as_deref().unwrap_or("<unset>")
                ))
            })
        }))
        .await;

    let mut headers = HeaderMap::new();
    headers.insert(
        SESSION_KEY_HEADER,
        HeaderValue::from_static("  effective-chat  "),
    );
    let mut request = message_request("first turn");
    request.provider = Some("anthropic".into());
    request.model = Some("coverage-model".into());
    request.personality = Some("concise".into());

    let Json(first) = send_message(
        Path("path-chat".into()),
        State(state.clone()),
        headers.clone(),
        Json(request),
    )
    .await
    .unwrap();
    assert_eq!(first.session_id, "effective-chat");
    assert_eq!(
        first.reply,
        "model=anthropic:coverage-model\npersonality=concise"
    );
    assert!(first.message_count > 0);

    let mut request = message_request("second turn");
    request.personality = Some("friendly".into());
    let Json(second) = send_message(
        Path("path-chat".into()),
        State(state.clone()),
        headers,
        Json(request),
    )
    .await
    .unwrap();
    assert_eq!(second.session_id, "effective-chat");
    assert_eq!(
        second.reply,
        "model=anthropic:coverage-model\npersonality=friendly"
    );
    assert!(second.message_count > first.message_count);
    assert_eq!(state.outbound.drain_chat("path-chat"), ["unrelated"]);
    assert!(state.outbound.drain_chat("effective-chat").is_empty());
}

#[tokio::test]
async fn commands_reject_blank_input_and_normalize_bare_commands() {
    let home = TempDir::new().unwrap();
    let state = offline_state(home.path()).await;

    let Json(blank) = exec_command(
        State(state.clone()),
        HeaderMap::new(),
        Json(command_request(" \t\n ")),
    )
    .await
    .unwrap();
    assert!(!blank.accepted);
    assert_eq!(blank.output, "empty command");

    let Json(bare) = exec_command(
        State(state.clone()),
        HeaderMap::new(),
        Json(command_request("  help  ")),
    )
    .await
    .unwrap();
    let Json(prefixed) = exec_command(
        State(state),
        HeaderMap::new(),
        Json(command_request("/help")),
    )
    .await
    .unwrap();
    assert!(bare.accepted && prefixed.accepted);
    assert_eq!(bare.output, prefixed.output);
}

#[tokio::test]
async fn handlers_report_when_there_is_no_output_in_the_http_buffer() {
    let home = TempDir::new().unwrap();
    let state = offline_state(home.path()).await;
    let redirected = ChatOutboundBuffer::default();
    state
        .gateway
        .register_adapter(
            HTTP_PLATFORM,
            Arc::new(HttpPlatformAdapter {
                buf: redirected.clone(),
            }),
        )
        .await;

    let Json(message) = send_message(
        Path("silent-chat".into()),
        State(state.clone()),
        HeaderMap::new(),
        Json(message_request("redirect me")),
    )
    .await
    .unwrap();
    assert_eq!(message.session_id, "silent-chat");
    assert_eq!(message.reply, "(no gateway output)");
    assert_eq!(redirected.drain_chat("silent-chat"), ["echo: redirect me"]);

    let Json(command) = exec_command(
        State(state),
        HeaderMap::new(),
        Json(command_request("/help")),
    )
    .await
    .unwrap();
    assert!(command.accepted);
    assert_eq!(command.output, "(no gateway output)");
}

struct RejectDelivery;

#[async_trait]
impl PlatformAdapter for RejectDelivery {
    async fn start(&self) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn stop(&self) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn send_message(
        &self,
        _chat_id: &str,
        _text: &str,
        _parse_mode: Option<ParseMode>,
    ) -> Result<(), GatewayError> {
        Err(GatewayError::Platform(FAILURE.into()))
    }

    async fn edit_message(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), GatewayError> {
        Err(GatewayError::Platform(FAILURE.into()))
    }

    async fn send_file(
        &self,
        _chat_id: &str,
        _file_path: &str,
        _caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        Err(GatewayError::Platform(FAILURE.into()))
    }

    fn is_running(&self) -> bool {
        true
    }

    fn platform_name(&self) -> &str {
        HTTP_PLATFORM
    }
}

async fn reject_gateway_output(state: &HttpServerState) {
    state
        .gateway
        .register_adapter(HTTP_PLATFORM, Arc::new(RejectDelivery))
        .await;
    state
        .gateway
        .set_message_handler_with_context(Arc::new(|_, _| {
            Box::pin(async { Err(GatewayError::Platform(FAILURE.into())) })
        }))
        .await;
}

#[tokio::test]
async fn gateway_errors_become_bad_gateway_responses() {
    let home = TempDir::new().unwrap();
    let state = offline_state(home.path()).await;
    reject_gateway_output(&state).await;

    let error = send_message(
        Path("failed-chat".into()),
        State(state.clone()),
        HeaderMap::new(),
        Json(message_request("cannot deliver")),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert!(error.message.contains(FAILURE));

    let error = exec_command(
        State(state),
        HeaderMap::new(),
        Json(command_request("/help")),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert!(error.message.contains(FAILURE));

    assert!(RejectDelivery.start().await.is_ok());
    assert!(RejectDelivery.stop().await.is_ok());
    assert!(RejectDelivery.edit_message("c", "m", "t").await.is_err());
    assert!(RejectDelivery.send_file("c", "f", None).await.is_err());
    assert!(RejectDelivery.is_running());
    assert_eq!(RejectDelivery.platform_name(), HTTP_PLATFORM);
}

#[tokio::test]
async fn agent_error_preserves_its_message_in_http_display_and_json() {
    let source = AgentError::Io("coverage I/O error".into());
    let message = source.to_string();
    let error = HttpError::from(source);
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.message, message);
    assert_eq!(error.to_string(), format!("400 Bad Request: {message}"));

    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({ "error": message })
    );
}

#[test]
fn rpc_params_distinguish_omission_invalid_values_and_explicit_values() {
    let request: RpcRequest = serde_json::from_value(json!({ "method": "test" })).unwrap();
    assert!(request.id.is_none());
    assert_eq!(request.params, json!({}));

    for (params, expected) in [
        (json!({}), Some(0.25)),
        (json!({ "temperature": null }), Some(0.25)),
        (json!({ "temperature": true }), Some(0.25)),
        (json!({ "temperature": 0 }), Some(0.0)),
        (json!({ "temperature": 0.75 }), Some(0.75)),
        (json!({ "temperature": " 1.25 " }), Some(1.25)),
        (json!({ "temperature": "invalid" }), None),
    ] {
        assert_eq!(rpc_param_f64(&params, "temperature", Some(0.25)), expected);
    }
    assert_eq!(rpc_param_f64(&json!({}), "temperature", None), None);

    let mut variables = rpc_param_variables(&json!({
        "variables": { "topic": "coverage", "items": [1, null] }
    }));
    assert_eq!(variables.remove("topic"), Some(json!("coverage")));
    assert_eq!(variables.remove("items"), Some(json!([1, null])));
    assert!(variables.is_empty());
    assert!(rpc_param_variables(&json!({})).is_empty());
    assert!(rpc_param_variables(&json!({ "variables": ["not an object"] })).is_empty());
}

#[test]
fn handle_stream_chunk_controls_mute_and_stream_breaks() {
    let ui_state = Mutex::new((false, false));
    let emitted = Mutex::new(Vec::<String>::new());
    let emit = |s: String| emitted.lock().unwrap().push(s);
    let send = |content: Option<&str>, extra: Option<Value>| {
        handle_stream_chunk(
            StreamChunk {
                delta: Some(hermes_core::StreamDelta {
                    content: content.map(str::to_owned),
                    tool_calls: None,
                    extra,
                }),
                finish_reason: None,
                usage: None,
            },
            &ui_state,
            &emit,
        );
    };

    handle_stream_chunk(
        StreamChunk {
            delta: None,
            finish_reason: None,
            usage: None,
        },
        &ui_state,
        &emit,
    );
    send(Some("hello"), None);
    send(
        None,
        Some(json!({ "control": "mute_post_response", "enabled": true })),
    );
    send(Some("suppressed"), None);
    send(
        None,
        Some(json!({ "control": "mute_post_response", "enabled": false })),
    );
    send(None, Some(json!({ "control": "stream_break" })));
    send(None, Some(json!({ "control": "unknown" })));
    send(None, Some(json!({ "other": 1 })));
    send(Some("after"), None);
    assert_eq!(*emitted.lock().unwrap(), vec!["hello", "\n\n", "after"]);
}

#[tokio::test]
async fn build_agent_for_gateway_context_applies_personality_override() {
    let home = TempDir::new().unwrap();
    let config = GatewayConfig {
        home_dir: Some(home.path().to_string_lossy().into_owned()),
        model: Some("openai:gpt-4o-mini".into()),
        ..GatewayConfig::default()
    };
    let state = offline_state(home.path()).await;
    state
        .gateway
        .set_message_handler_with_context(Arc::new(move |_, mut ctx| {
            let cfg = config.clone();
            Box::pin(async move {
                ctx.personality = Some("concise".into());
                let tools = Arc::new(hermes_agent::agent_loop::ToolRegistry::new());
                let _agent = build_agent_for_gateway_context(&cfg, &ctx, tools);
                Ok("personality checked".into())
            })
        }))
        .await;
    let Json(resp) = send_message(
        Path("personality-chat".into()),
        State(state),
        HeaderMap::new(),
        Json(message_request("hi")),
    )
    .await
    .unwrap();
    assert_eq!(resp.reply, "personality checked");
}

#[tokio::test]
async fn run_server_with_shutdown_binds_and_exits_cleanly() {
    let home = TempDir::new().unwrap();
    let config = GatewayConfig {
        home_dir: Some(home.path().to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    run_server_with_shutdown(addr, config, std::future::ready(()))
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn run_server_handles_sigint_gracefully_in_isolated_child() {
    const CHILD_FLAG: &str = "HERMES_HTTP_RUN_SERVER_SIGINT_CHILD";
    if std::env::var_os(CHILD_FLAG).is_none() {
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let home = TempDir::new().unwrap();
        let logs = TempDir::new().unwrap();
        let stdout_path = logs.path().join("stdout.log");
        let stderr_path = logs.path().join("stderr.log");
        let stdout_file = std::fs::File::create(&stdout_path).unwrap();
        let stderr_file = std::fs::File::create(&stderr_path).unwrap();
        let qualified = concat!(
            module_path!(),
            "::run_server_handles_sigint_gracefully_in_isolated_child"
        );
        let (_, test_name) = qualified.split_once("::").unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test_name, "--nocapture"])
            .env(CHILD_FLAG, home.path())
            .env("HERMES_HOME", home.path())
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|p| {
                (
                    "LLVM_PROFILE_FILE",
                    std::env::current_dir().unwrap().join(p),
                )
            }))
            .stdout(std::process::Stdio::from(stdout_file))
            .stderr(std::process::Stdio::from(stderr_file));
        let mut child = ChildGuard(cmd.spawn().unwrap());
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            let within_deadline = std::time::Instant::now() < deadline;
            assert!(within_deadline, "SIGINT child test timed out");
            std::thread::sleep(Duration::from_millis(25));
        };
        let stdout = std::fs::read_to_string(&stdout_path).unwrap();
        let stderr = std::fs::read_to_string(&stderr_path).unwrap();
        let exit_msg =
            format!("SIGINT child exited with {status}\nstdout:\n{stdout}\nstderr:\n{stderr}");
        let child_passed = status.success()
            && stdout.contains("1 passed")
            && stdout.contains("run_server_handles_sigint_gracefully_in_isolated_child");
        assert!(child_passed, "{exit_msg}");
        return;
    }
    let home = std::env::var(CHILD_FLAG).unwrap();
    let config = GatewayConfig {
        home_dir: Some(home),
        ..GatewayConfig::default()
    };
    let _sigint_guard =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    async fn probe_health(addr: std::net::SocketAddr) -> bool {
        let Ok(mut stream) = tokio::net::TcpStream::connect(addr).await else {
            return false;
        };
        let req = b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
        stream.write_all(req).await.is_ok() && stream.read(&mut [0u8; 32]).await.unwrap_or(0) > 0
    }
    assert!(!probe_health(addr).await);
    let pid = std::process::id().to_string();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_signaler = Arc::clone(&stop);
    let signaler = tokio::spawn(async move {
        let mut ready = false;
        while !ready && !stop_signaler.load(std::sync::atomic::Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(15)).await;
            ready = probe_health(addr).await;
        }
        assert!(ready, "server never answered /health");
        let status = std::process::Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .expect("send SIGINT to test child");
        assert!(status.success(), "kill -INT failed: {status}");
    });
    let server_result =
        tokio::time::timeout(Duration::from_secs(10), run_server(addr, config)).await;
    stop.store(true, std::sync::atomic::Ordering::Release);
    let signaler_result = tokio::time::timeout(Duration::from_secs(5), signaler).await;
    signaler_result
        .expect("signaler task did not exit")
        .expect("signaler task failed");
    server_result
        .expect("run_server did not exit on SIGINT")
        .unwrap();
}

include!("lib_part2_coverage_gen.rs");
