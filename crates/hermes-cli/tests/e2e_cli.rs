use assert_cmd::Command;
use std::fs;

#[test]
fn e2e_cli_model_command_prints_current_model() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(
        dir.path().join("config.yaml"),
        r#"
model: local-test:deterministic
llm_providers:
  local-test:
    base_url: http://127.0.0.1:9/v1
    discover_models: false
    models:
      deterministic: {}
"#,
    )
    .expect("write config");
    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.env("HERMES_HOME", dir.path());
    cmd.arg("model");
    cmd.assert().success();
}

#[test]
fn e2e_cli_model_command_lists_configured_custom_provider_models() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(
        dir.path().join("config.yaml"),
        r#"
model: qianfan-coding:kimi-k2.5
llm_providers:
  qianfan-coding:
    base_url: https://qianfan.baidubce.com/v2/coding
    discover_models: false
    models:
      kimi-k2.5: {}
      glm-5: {}
"#,
    )
    .expect("write config");

    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.env("HERMES_HOME", dir.path());
    cmd.arg("model");
    let out = cmd.assert().success().get_output().stdout.clone();
    let text = std::str::from_utf8(&out).expect("utf8");
    assert!(
        text.contains("qianfan-coding"),
        "expected custom provider in model list: {text:?}"
    );
    assert!(
        text.contains("kimi-k2.5") && text.contains("glm-5"),
        "expected configured model subset in model list: {text:?}"
    );
}

#[test]
fn e2e_cli_gateway_status_command_runs() {
    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.args(["gateway", "status"]);
    cmd.assert().success();
}

#[test]
fn e2e_cli_tools_list_shows_registered_tools() {
    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.args(["tools", "list"]);
    let out = cmd.assert().success().get_output().stdout.clone();
    let text = std::str::from_utf8(&out).expect("utf8");
    assert!(
        text.contains("send_message"),
        "expected send_message in tools list: {text:?}"
    );
    assert!(
        text.contains("clarify"),
        "expected clarify in tools list: {text:?}"
    );
}

#[test]
fn e2e_cli_config_set_persists_model_to_yaml() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.env("HERMES_HOME", dir.path());
    cmd.args(["config", "set", "model", "openai:gpt-4o-mini"]);
    cmd.assert().success();
    let cfg = dir.path().join("config.yaml");
    assert!(cfg.exists(), "config.yaml should be created");
    let raw = fs::read_to_string(&cfg).expect("read config");
    assert!(
        raw.contains("gpt-4o-mini"),
        "expected model in yaml: {}",
        raw
    );
}

#[test]
fn e2e_cli_config_set_dotted_llm_and_get_masks_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path();
    let mut set = Command::cargo_bin("reformed").expect("binary exists");
    set.env("HERMES_HOME", home);
    set.args(["config", "set", "llm.openai.api_key", "sk-testkey123456"]);
    set.assert().success();

    let mut get = Command::cargo_bin("reformed").expect("binary exists");
    get.env("HERMES_HOME", home);
    get.args(["config", "get", "llm.openai.api_key"]);
    let out = get.assert().success().get_output().stdout.clone();
    let text = std::str::from_utf8(&out).expect("utf8");
    assert!(
        text.contains("***"),
        "expected masked api key, got: {text:?}"
    );
}

#[test]
fn e2e_cli_expands_tilde_in_hermes_home() {
    let user_home = tempfile::tempdir().expect("user home");
    let cwd = tempfile::tempdir().expect("cwd");
    let hermes_home = user_home.path().join("hermes-e2e");
    fs::create_dir_all(&hermes_home).expect("create hermes home");
    fs::write(
        hermes_home.join("config.yaml"),
        "model: local-test:tilde-home\n",
    )
    .expect("write config");

    // The home is named by the variable, then by a quoted --config-dir.
    for by_flag in [false, true] {
        let mut get = Command::cargo_bin("reformed").expect("binary exists");
        get.current_dir(cwd.path());
        get.env("HOME", user_home.path());
        if by_flag {
            get.env_remove("HERMES_HOME");
            get.args(["--config-dir", "~/hermes-e2e"]);
        } else {
            get.env("HERMES_HOME", "~/hermes-e2e");
        }
        get.args(["config", "get", "model"]);
        let out = get.assert().success().get_output().stdout.clone();
        let text = std::str::from_utf8(&out).expect("utf8");
        assert!(
            text.contains("local-test:tilde-home"),
            "expected the model from ~/hermes-e2e/config.yaml (by flag: {by_flag}): {text:?}"
        );
    }
    assert!(
        !cwd.path().join("~").exists(),
        "a literal `~` directory was created under the working directory"
    );
}

#[test]
fn e2e_cli_config_check_reports_unknown_platform_toolsets() {
    let check = |config: &str, mcp_servers_json: Option<&str>| -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("config.yaml"), config).expect("write config");
        if let Some(json) = mcp_servers_json {
            fs::write(dir.path().join("mcp_servers.json"), json).expect("write mcp config");
        }
        let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
        cmd.env("HERMES_HOME", dir.path());
        cmd.args(["config", "check"]);
        let out = cmd.assert().success().get_output().stdout.clone();
        String::from_utf8(out).expect("utf8")
    };

    // The default selections name only toolsets the runtime resolves.
    let clean = check("model: local-test:deterministic\n", None);
    assert!(
        !clean.contains("platform_toolsets"),
        "default toolsets were reported: {clean:?}"
    );

    let stale = check(
        r#"
model: local-test:deterministic
mcp_servers:
  - name: yaml-server
    command: "true"
platform_toolsets:
  cli:
    - hermes-cli
    - web
    - todo
    - yaml-server
    - mcp_yaml_server_search
    - mcp-json_server
    - retired-toolset
  telegram:
    - hermes-telegram
    - mcp-removed
"#,
        Some(r#"{"servers": [{"name": "json-server", "command": "true"}]}"#),
    );
    for expected in [
        "platform_toolsets.cli names 'retired-toolset'",
        "platform_toolsets.telegram names 'mcp-removed'",
    ] {
        assert!(stale.contains(expected), "missing {expected:?}: {stale:?}");
    }
    assert_eq!(
        stale.matches("platform_toolsets.").count(),
        2,
        "known names were reported: {stale:?}"
    );

    // An unreadable MCP file is named, not passed over.
    let unreadable = check(
        "model: local-test:deterministic\nplatform_toolsets:\n  cli:\n    - json-server\n",
        Some("{not json"),
    );
    assert!(
        unreadable.contains("MCP servers were not read") && unreadable.contains("mcp_servers.json"),
        "the unreadable file was not reported: {unreadable:?}"
    );
}

#[test]
fn e2e_cli_model_switch_keeps_raw_settings_without_persisting_the_old_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        "model: {default: first, provider: previous, base_url: 'https://previous.invalid', key_env: OLD_ENV}\n\
         future: {label: '${REFORMED_MODEL_TEST_LABEL}'}\n",
    )
    .unwrap();
    let mut cmd = Command::cargo_bin("reformed").unwrap();
    cmd.env("HERMES_HOME", dir.path())
        .env("REFORMED_MODEL_TEST_LABEL", "expanded-sentinel")
        .args(["model", "openai:gpt-4o-mini"])
        .assert()
        .success();
    let saved = std::fs::read_to_string(path).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
    assert_eq!(doc["model"]["default"], "gpt-4o-mini");
    assert_eq!(doc["model"]["provider"], "openai");
    assert_eq!(doc["future"]["label"], "${REFORMED_MODEL_TEST_LABEL}");
    for old in ["previous.invalid", "OLD_ENV", "expanded-sentinel"] {
        assert!(!saved.contains(old));
    }
}

#[test]
fn e2e_cli_model_switch_warns_on_stale_auxiliary_provider() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path();

    let mut set_compression_provider = Command::cargo_bin("reformed").expect("binary exists");
    set_compression_provider.env("HERMES_HOME", home);
    set_compression_provider.args(["config", "set", "auxiliary.compression.provider", "nous"]);
    set_compression_provider.assert().success();

    let mut set_compression_model = Command::cargo_bin("reformed").expect("binary exists");
    set_compression_model.env("HERMES_HOME", home);
    set_compression_model.args(["config", "set", "auxiliary.compression.model", "hermes-4"]);
    set_compression_model.assert().success();

    let mut set_vision_auto = Command::cargo_bin("reformed").expect("binary exists");
    set_vision_auto.env("HERMES_HOME", home);
    set_vision_auto.args(["config", "set", "auxiliary.vision.provider", "auto"]);
    set_vision_auto.assert().success();

    let mut switch = Command::cargo_bin("reformed").expect("binary exists");
    switch.env("HERMES_HOME", home);
    switch.args(["model", "openrouter:anthropic/claude-opus-4.8"]);
    let out = switch.assert().success().get_output().stdout.clone();
    let text = std::str::from_utf8(&out).expect("utf8");
    assert!(
        text.contains("Model switched to: openrouter:anthropic/claude-opus-4.8"),
        "expected model switch output, got: {text:?}"
    );
    assert!(
        text.contains(
            "Warning: 1 auxiliary task (compression=nous/hermes-4) still run on providers other than main 'openrouter'"
        ),
        "expected stale auxiliary warning, got: {text:?}"
    );
    assert!(
        !text.contains("vision"),
        "auto auxiliary provider should not be reported stale: {text:?}"
    );
}

#[test]
fn e2e_cli_profile_list_and_current_show_custom_alias() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path();

    let mut create = Command::cargo_bin("reformed").expect("binary exists");
    create.env("HERMES_HOME", home);
    create.args(["profile", "create", "steve", "--no-alias"]);
    create.assert().success();

    let mut alias = Command::cargo_bin("reformed").expect("binary exists");
    alias.env("HERMES_HOME", home);
    alias.args(["profile", "alias", "steve", "--name", "qiaobusi"]);
    alias.assert().success();

    let mut list = Command::cargo_bin("reformed").expect("binary exists");
    list.env("HERMES_HOME", home);
    list.args(["profile", "list"]);
    let list_out = list.assert().success().get_output().stdout.clone();
    let list_text = std::str::from_utf8(&list_out).expect("utf8");
    assert!(
        list_text.contains("  steve (alias: qiaobusi)"),
        "expected custom alias in profile list, got: {list_text:?}"
    );

    let mut use_alias = Command::cargo_bin("reformed").expect("binary exists");
    use_alias.env("HERMES_HOME", home);
    use_alias.args(["profile", "use", "qiaobusi"]);
    use_alias.assert().success();

    let mut current = Command::cargo_bin("reformed").expect("binary exists");
    current.env("HERMES_HOME", home);
    current.arg("profile");
    let current_out = current.assert().success().get_output().stdout.clone();
    let current_text = std::str::from_utf8(&current_out).expect("utf8");
    assert!(
        current_text.contains("Active:      steve"),
        "expected resolved active profile, got: {current_text:?}"
    );
    assert!(
        current_text.contains("Alias:       qiaobusi"),
        "expected custom alias in current profile output, got: {current_text:?}"
    );
}

#[test]
fn e2e_cli_sessions_optimize_runs_against_isolated_home() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.env("HERMES_HOME", dir.path());
    cmd.args(["sessions", "optimize"]);
    let out = cmd.assert().success().get_output().stdout.clone();
    let text = std::str::from_utf8(&out).expect("utf8");
    assert!(
        text.contains("Optimizing session store"),
        "expected optimize banner, got: {text:?}"
    );
    assert!(
        text.contains("Optimized") && text.contains("FTS index"),
        "expected FTS index summary, got: {text:?}"
    );
    assert!(
        text.contains("Database size:"),
        "expected database size summary, got: {text:?}"
    );
    assert!(dir.path().join("sessions.db").exists());
}

#[test]
fn e2e_cli_sessions_without_action_lists_when_piped() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir(dir.path().join("sessions")).expect("sessions dir");
    fs::write(dir.path().join("sessions").join("demo.json"), "{}").expect("write session");
    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.env("HERMES_HOME", dir.path());
    cmd.arg("sessions");
    let out = cmd.assert().success().get_output().stdout.clone();
    let text = std::str::from_utf8(&out).expect("utf8");
    assert!(
        text.contains("Saved sessions (1 total;") && !text.contains("Session Browser"),
        "expected the list header, got: {text:?}"
    );
}

#[test]
fn e2e_cli_interactive_without_tty_reports_actionable_diagnostic() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.env("HERMES_HOME", dir.path());
    cmd.env_remove("HERMES_ALLOW_PARALLEL_INTERACTIVE");
    let assert = cmd.assert().failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.contains("interactive Hermes requires a terminal (TTY)"),
        "expected TTY diagnostic in stderr, got: {stderr:?}"
    );
    assert!(
        stderr.contains("reformed chat --query"),
        "expected non-interactive prompt guidance in stderr, got: {stderr:?}"
    );
    assert!(
        stderr.contains("reformed doctor --deep --snapshot --bundle"),
        "expected doctor bundle guidance in stderr, got: {stderr:?}"
    );
}

#[test]
fn e2e_cli_resume_refuses_oneshot_prompt() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(
        dir.path().join("config.yaml"),
        r#"
model: local-test:deterministic
llm_providers:
  local-test:
    base_url: http://127.0.0.1:9/v1
    discover_models: false
    models:
      deterministic: {}
"#,
    )
    .expect("write config");
    let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
    cmd.env("HERMES_HOME", dir.path());
    cmd.args(["resume", "latest", "-z", "reply with 1"]);
    let assert = cmd.assert().failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.contains("`resume` cannot be combined with -z/--oneshot"),
        "expected resume/oneshot refusal in stderr, got: {stderr:?}"
    );
}

#[test]
fn e2e_cli_systems_status_and_reports_are_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    for args in [
        vec!["systems", "status", "--json"],
        vec!["systems", "release", "--json"],
        vec!["systems", "agent-card", "card", "--json"],
        vec!["systems", "mcp", "conformance", "--json"],
        vec!["systems", "acp", "conformance", "--json"],
        vec!["systems", "providers", "--json"],
        vec!["systems", "handoff", "template", "--json"],
        vec!["systems", "provenance", "--json"],
    ] {
        let mut cmd = Command::cargo_bin("reformed").expect("binary exists");
        cmd.env("HERMES_HOME", dir.path());
        cmd.args(args);
        let out = cmd.assert().success().get_output().stdout.clone();
        let text = std::str::from_utf8(&out).expect("utf8");
        let value: serde_json::Value = serde_json::from_str(text)
            .unwrap_or_else(|err| panic!("json parse failed: {err}; {text}"));
        assert!(
            value.get("kind").is_some() || value.get("name").is_some(),
            "expected report/card json, got {value}"
        );
    }
}

#[test]
fn e2e_cli_agent_card_serves_one_request_and_exits() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpStream};
    use std::process::{Child, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    struct Server(Child);

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let home = tempfile::tempdir().expect("isolated Hermes home");
    let mut child = Server(
        std::process::Command::new(assert_cmd::cargo::cargo_bin!("reformed"))
            .args([
                "systems",
                "agent-card",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--once",
            ])
            .env("HERMES_HOME", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start agent-card server"),
    );
    let stdout = BufReader::new(child.0.stdout.take().expect("capture server stdout"));
    let (send_address, receive_address) = mpsc::channel();
    let reader = thread::spawn(move || {
        let address = stdout.lines().map_while(Result::ok).find_map(|line| {
            let url = line.strip_prefix("Agent card server listening on http://")?;
            let (address, path) = url.split_once('/')?;
            (path == ".well-known/agent.json").then(|| address.parse::<SocketAddr>())
        });
        let _ = send_address.send(address);
    });
    let deadline = Duration::from_secs(10);
    let address = receive_address
        .recv_timeout(deadline)
        .expect("server advertised an address within the deadline")
        .expect("advertised agent card endpoint")
        .expect("parse agent card listener address");
    reader.join().expect("join stdout reader");
    assert!(address.ip().is_loopback());

    let mut client = TcpStream::connect_timeout(&address, deadline).expect("connect to agent card");
    client
        .set_read_timeout(Some(deadline))
        .expect("read deadline");
    client
        .set_write_timeout(Some(deadline))
        .expect("write deadline");
    client
        .write_all(b"GET /.well-known/agent.json HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("request agent card");
    client
        .shutdown(Shutdown::Write)
        .expect("finish sending request");

    let mut response = String::new();
    client
        .read_to_string(&mut response)
        .expect("read agent card");
    let (headers, body) = response.split_once("\r\n\r\n").expect("HTTP response");
    assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
    let card: serde_json::Value = serde_json::from_str(body).expect("agent card JSON");
    assert_eq!(card["name"], "Reformed Agent");

    let end = Instant::now() + deadline;
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("check server exit") {
            break status;
        }
        assert!(
            Instant::now() < end,
            "server did not exit after one request"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "server returned {status}");
}

#[test]
fn e2e_cli_systems_replay_reports_existing_trace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let replay_dir = dir.path().join("logs").join("replay");
    fs::create_dir_all(&replay_dir).expect("mkdir replay");
    fs::write(
        replay_dir.join("session.jsonl"),
        concat!(
            "{\"seq\":1,\"event\":\"start\",\"trace_id\":\"t\",\"prev_hash\":null,\"event_hash\":\"a\"}\n",
            "{\"seq\":2,\"event\":\"stop\",\"trace_id\":\"t\",\"prev_hash\":\"a\",\"event_hash\":\"b\"}\n"
        ),
    )
    .expect("write replay");

    let mut show = Command::cargo_bin("reformed").expect("binary exists");
    show.env("HERMES_HOME", dir.path());
    show.args(["systems", "replay", "--json"]);
    let out = show.assert().success().get_output().stdout.clone();
    let text = std::str::from_utf8(&out).expect("utf8");
    let report: serde_json::Value = serde_json::from_str(text).expect("show json");
    assert_eq!(report.get("log_count").and_then(|v| v.as_u64()), Some(1));
    assert_eq!(report.get("passed").and_then(|v| v.as_bool()), Some(true));
}

#[cfg(unix)]
#[test]
fn e2e_cli_runs_with_one_mib_main_thread_stack() {
    // Windows gives the main thread 1 MiB of stack; `ulimit -s` gives Linux the same.
    let dir = tempfile::tempdir().expect("tempdir");
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg("ulimit -s 1024 && exec \"$0\" version")
        .arg(env!("CARGO_BIN_EXE_reformed"))
        .env("HERMES_HOME", dir.path())
        .output()
        .expect("run reformed");
    assert!(
        output.status.success(),
        "status: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Run `hermes -z <prompt>` with HERMES_HOME `dir` and `env` against a mock
/// `/chat/completions` that answers with `status` and `body`. stdout is
/// captured; stderr goes to `stderr`.
async fn run_oneshot_against_mock(
    dir: tempfile::TempDir,
    env: &'static [(&'static str, &'static str)],
    status: u16,
    body: serde_json::Value,
    stderr: std::process::Stdio,
) -> (tempfile::TempDir, std::process::Output) {
    run_oneshot_with(dir, env, &[], "", vec![(status, body)], stderr).await
}

/// [`run_oneshot_against_mock`] with `args` after the prompt, `config` appended to
/// `config.yaml` and `replies` (status, body) answering the requests in order; the last
/// one answers every request after it.
async fn run_oneshot_with(
    dir: tempfile::TempDir,
    env: &'static [(&'static str, &'static str)],
    args: &'static [&'static str],
    config: &'static str,
    replies: Vec<(u16, serde_json::Value)>,
    stderr: std::process::Stdio,
) -> (tempfile::TempDir, std::process::Output) {
    let _server = mock_provider(&dir, config, replies).await;
    let mut command = oneshot_command(dir.path(), env, args);
    let output =
        tokio::task::spawn_blocking(move || command.stderr(stderr).output().expect("run hermes"))
            .await
            .expect("join");
    (dir, output)
}

/// A mock provider answering with `replies` as [`run_oneshot_with`] says, and `config.yaml`
/// in `dir` pointing at it.
async fn mock_provider(
    dir: &tempfile::TempDir,
    config: &str,
    replies: Vec<(u16, serde_json::Value)>,
) -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let last = replies.len() - 1;
    for (i, (status, body)) in replies.into_iter().enumerate() {
        let mock = Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body));
        // An exhausted mock stops matching, so the next one mounted answers.
        let mock = if i < last {
            mock.up_to_n_times(1)
        } else {
            mock
        };
        mock.mount(&server).await;
    }
    fs::write(
        dir.path().join("config.yaml"),
        format!(
            r#"
model: local-test:deterministic
llm_providers:
  local-test:
    base_url: {}
    api_key: test-key
    discover_models: false
    models:
      deterministic: {{}}
{config}"#,
            server.uri()
        ),
    )
    .expect("write config");
    server
}

/// `hermes -z` in `home` with `env` and `args`, outside the app runtime.
fn oneshot_command(
    home: &std::path::Path,
    env: &[(&str, &str)],
    args: &[&str],
) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_reformed"));
    command
        .current_dir(home)
        .env("HERMES_HOME", home)
        .env_remove("HERMES_ONESHOT_APP_RUNTIME")
        .env_remove("HERMES_QUORUM_AUTO_ARM")
        .envs(env.iter().copied())
        .args(["-z", "where did the heron nest"])
        .args(args);
    command
}

fn oneshot_reply() -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-oneshot-test",
        "object": "chat.completion",
        "created": 0,
        "model": "deterministic",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "under the willow bridge"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_oneshot_saves_session() {
    let (dir, output) = run_oneshot_against_mock(
        tempfile::tempdir().expect("tempdir"),
        &[],
        200,
        oneshot_reply(),
        std::process::Stdio::piped(),
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "under the willow bridge
"
    );
    assert!(!stderr.contains("not saved"), "stderr: {stderr}");

    let snapshots: Vec<_> = fs::read_dir(dir.path().join("sessions"))
        .expect("sessions dir")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(snapshots.len(), 1, "snapshots: {snapshots:?}");
    let snapshot: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&snapshots[0]).expect("read snapshot"))
            .expect("parse snapshot");
    assert_eq!(snapshot["source"], "oneshot");
    // The transcript is the agent result, system prompt included, as the App
    // and gateway persist it; the conversation itself is one exchange.
    let conversation: Vec<(&str, &str)> = snapshot["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|m| m["role"] != "System")
        .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
        .collect();
    assert_eq!(
        conversation,
        [
            ("User", "where did the heron nest"),
            ("Assistant", "under the willow bridge")
        ]
    );
    let session_id = snapshot["session_info"]["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    let persistence = hermes_agent::SessionPersistence::new(dir.path());
    let messages = persistence.load_session(&session_id).expect("load session");
    assert_eq!(
        Some(messages.len()),
        snapshot["messages"].as_array().map(Vec::len)
    );
    let conn = rusqlite::Connection::open(persistence.db_path()).expect("open db");
    let (platform, title): (String, Option<String>) = conn
        .query_row(
            "SELECT platform, title FROM sessions WHERE id = ?1",
            [&session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("session row");
    assert_eq!(platform, "oneshot");
    assert_eq!(title, None);
    let hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'willow' AND session_id = ?1",
            [&session_id],
            |row| row.get(0),
        )
        .expect("search");
    assert_eq!(hits, 1, "the reply should be searchable");
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_failed_oneshot_saves_no_session() {
    let (dir, output) = run_oneshot_against_mock(
        tempfile::tempdir().expect("tempdir"),
        &[],
        400,
        serde_json::json!({"error": {"message": "bad request", "type": "invalid_request_error"}}),
        std::process::Stdio::piped(),
    )
    .await;
    assert!(!output.status.success());
    assert!(!dir.path().join("sessions").exists());
    // Registering the session_search tool may create an empty sessions.db.
    let db = dir.path().join("sessions.db");
    if db.exists() {
        let conn = rusqlite::Connection::open(&db).expect("open db");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .expect("count sessions");
        assert_eq!(rows, 0);
    }
}

/// A home whose one interactive snapshot fills a one-file snapshot limit.
fn home_with_one_interactive_snapshot() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let sessions = dir.path().join("sessions");
    fs::create_dir_all(&sessions).expect("sessions dir");
    let interactive = sessions.join("interactive-a.json");
    fs::write(
        &interactive,
        r#"{"session_info":{"session_id":"interactive-a"},"messages":[]}"#,
    )
    .expect("write interactive snapshot");
    (dir, interactive)
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_oneshot_at_snapshot_limit_warns_and_keeps_interactive_snapshot() {
    let (dir, interactive) = home_with_one_interactive_snapshot();
    let sessions = dir.path().join("sessions");

    let (dir, output) = run_oneshot_against_mock(
        dir,
        &[("HERMES_SESSION_SNAPSHOT_MAX_FILES", "1")],
        200,
        oneshot_reply(),
        std::process::Stdio::piped(),
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "under the willow bridge
"
    );
    assert!(
        stderr.contains("not kept in `sessions list`"),
        "stderr: {stderr}"
    );
    let snapshots: Vec<_> = fs::read_dir(&sessions)
        .expect("sessions dir")
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(snapshots, [interactive]);
    let conn = rusqlite::Connection::open(dir.path().join("sessions.db")).expect("open db");
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE platform = 'oneshot'",
            [],
            |row| row.get(0),
        )
        .expect("count sessions");
    assert_eq!(rows, 1, "the run stays searchable");
}

// The save warning cannot be written when stderr is /dev/full; the run still
// prints its reply and exits 0.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_oneshot_save_warning_on_unwritable_stderr_keeps_exit_code() {
    let (dir, _) = home_with_one_interactive_snapshot();
    let full = fs::File::options()
        .write(true)
        .open("/dev/full")
        .expect("open /dev/full");
    let (_dir, output) = run_oneshot_against_mock(
        dir,
        &[("HERMES_SESSION_SNAPSHOT_MAX_FILES", "1")],
        200,
        oneshot_reply(),
        full.into(),
    )
    .await;
    assert!(output.status.success(), "status: {:?}", output.status);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "under the willow bridge
"
    );
}

#[tokio::test]
async fn e2e_cli_memory_setup_previews_and_saves_self_hosted_configuration() {
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let profile = tempfile::tempdir().expect("fixture profile");
    let home = profile.path();
    let server = MockServer::start().await;
    let host = server.uri();
    let profile_path = std::env::var_os("LLVM_PROFILE_FILE").map(|pattern| {
        let path = std::path::PathBuf::from(pattern);
        if path.starts_with("%t") {
            path
        } else {
            std::path::absolute(path).expect("absolute coverage profile path")
        }
    });
    let setup = |args: &[&str]| {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_reformed"));
        child
            .env_clear()
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("HERMES_HOME", home)
            .env("HERMES_MANAGED_DIR", home.join("managed"))
            .envs(
                ["SystemRoot", "TMPDIR", "TEMP", "TMP"]
                    .into_iter()
                    .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
            )
            .envs(Some("LLVM_PROFILE_FILE").zip(profile_path.as_ref()))
            .current_dir(home)
            .kill_on_drop(true)
            .args(["memory", "setup"])
            .args(args)
            .args([
                "--yes",
                "--mode",
                "selfhosted",
                "--host",
                &format!("{host}/"),
            ]);
        child
    };
    let config = home.join("mem0.json");
    let dry_run = tokio::time::timeout(Duration::from_secs(10), setup(&["--dry-run"]).output())
        .await
        .expect("dry-run timeout")
        .expect("run memory setup preview");
    assert!(dry_run.status.success(), "{dry_run:?}");
    let preview = String::from_utf8_lossy(&dry_run.stdout);
    assert!(preview.contains("Dry run complete; memory provider 'mem0' was not written."));
    assert!(preview.contains(&format!("mode=selfhosted host={host} ")));
    assert!(!config.exists());
    assert!(server
        .received_requests()
        .await
        .expect("recorded requests")
        .is_empty());

    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let saved = tokio::time::timeout(Duration::from_secs(10), setup(&["mem0"]).output())
        .await
        .expect("setup timeout")
        .expect("run memory setup");
    assert!(saved.status.success(), "{saved:?}");
    let stdout = String::from_utf8_lossy(&saved.stdout);
    assert!(stdout.contains("Configured memory provider 'mem0'."));
    assert!(stdout.contains("Mem0 self-hosted reachability check warning:"));
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(config).expect("read saved fixture config"))
            .expect("parse saved fixture config");
    assert_eq!(config["mode"], "oss");
    assert_eq!(config["host"], host);
    assert_eq!(config["base_url"], host);
    server.verify().await;
}

/// A reply asking for one more `read_file` call; 400,000 prompt tokens at the gpt-4o rate
/// cost about $1.
fn read_again_reply() -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-read-again",
        "object": "chat.completion",
        "created": 0,
        "model": "gpt-4o",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "still reading",
                "tool_calls": [{
                    "id": "call-read",
                    "type": "function",
                    "function": {"name": "read_file", "arguments": "{\"path\":\"notes.txt\"}"}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 400_000, "completion_tokens": 1, "total_tokens": 400_001}
    })
}

fn home_with_notes() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(
        dir.path().join("notes.txt"),
        "the heron nests by the weir\n",
    )
    .expect("notes");
    dir
}

fn tool_runs(output: &std::process::Output) -> usize {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains("read_file") && line.contains(" done"))
        .count()
}

fn last_stderr_line(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr.lines().last().unwrap_or_default().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_turns_flag_stops_the_run_with_exit_3() {
    // The flag beats the configured limit (1) and the unlimited-turns override; the
    // --max-cost backstop ends a run that ignores the flag at turn 5 instead of never.
    let (_dir, output) = run_oneshot_with(
        home_with_notes(),
        &[
            ("HERMES_MAX_TURNS", "1"),
            ("HERMES_MAX_TURNS_UNLIMITED", "1"),
        ],
        &["--max-turns", "2", "--max-cost", "4.5"],
        "max_turns: 1\n",
        vec![(200, read_again_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(last_stderr_line(&output), "Stopped: --max-turns 2 reached.");
    assert_eq!(tool_runs(&output), 2, "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).ends_with("still reading\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_turns_counts_execute_code_only_turns() {
    // The loop gives back a turn whose every call is `execute_code` unless the flag says
    // to count it; without that, this run would end at the tool-loop guard (turn 4) or the
    // --max-cost backstop instead. Python is refused before any process starts, so the
    // call fails the same way on every host.
    let mut code = read_again_reply();
    code["choices"][0]["message"]["tool_calls"][0]["function"] = serde_json::json!({
        "name": "execute_code",
        "arguments": "{\"code\":\"print(1)\",\"language\":\"python\"}"
    });
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[],
        &["--max-turns", "2", "--max-cost", "4.5"],
        "",
        vec![(200, code)],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(last_stderr_line(&output), "Stopped: --max-turns 2 reached.");
    // The call must be dispatched: an invalid-tool turn is never refunded, so it would
    // pass without the counted line.
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("execute_code"),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_cost_flag_stops_the_run_with_exit_3() {
    let (_dir, output) = run_oneshot_with(
        home_with_notes(),
        &[],
        &["--max-cost", "0.5"],
        "agent:\n  max_session_cost_usd: 1000\n",
        vec![(200, read_again_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let line = last_stderr_line(&output);
    assert!(
        line.starts_with("Stopped: --max-cost 0.5 reached (estimated spend $"),
        "{line}"
    );
    assert_eq!(tool_runs(&output), 0, "{output:?}");
    // The reply that crossed the cap is paid for, so its text is printed.
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with("still reading\n"),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_run_limit_flags_leave_a_finished_run_at_exit_0() {
    let mut priced = oneshot_reply();
    priced["model"] = "gpt-4o".into();
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[],
        &["--max-turns", "3", "--max-cost", "5"],
        "",
        vec![(200, priced)],
        std::process::Stdio::piped(),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "under the willow bridge\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_cost_on_an_unpriced_model_says_so_and_exits_1() {
    // `deterministic` has no known price and the reply reports no cost, so the cap
    // cannot stop the run; the run must not pass for one the cap guarded.
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[],
        &["--max-cost", "5"],
        "",
        vec![(200, oneshot_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "under the willow bridge\n"
    );
    let line = last_stderr_line(&output);
    assert_eq!(
        line,
        "Error: --max-cost 5 was not enforced: the estimated spend stayed $0 (no usage or price was reported for its replies, or their price is $0)."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_turns_0_lifts_the_turn_limit() {
    // Without the lift the configured limit (1) would end the run after one turn at exit 0;
    // the --max-cost backstop ends it instead at turn 3, after 2 tool runs.
    let (_dir, output) = run_oneshot_with(
        home_with_notes(),
        &[("HERMES_MAX_TURNS", "1")],
        &["--max-turns", "0", "--max-cost", "2.5"],
        "",
        vec![(200, read_again_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let line = last_stderr_line(&output);
    assert!(
        line.starts_with("Stopped: --max-cost 2.5 reached (estimated spend $"),
        "{line}"
    );
    assert_eq!(tool_runs(&output), 2, "{output:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_config_cost_cap_on_the_last_flag_turn_keeps_exit_0() {
    // The configured cap (0.5) stops the run on its first reply, the turn --max-turns 1
    // also allows; the config's limit stopped it, so the old exit 0 stands.
    let (_dir, output) = run_oneshot_with(
        home_with_notes(),
        &[],
        &["--max-turns", "1"],
        "agent:\n  max_session_cost_usd: 0.5\n",
        vec![(200, read_again_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(tool_runs(&output), 0, "{output:?}");
    // The kept reply is printed, and stderr says the cap stopped the run.
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with("still reading\n"),
        "{output:?}"
    );
    assert!(
        last_stderr_line(&output).starts_with("Cost guard tripped: session spend $"),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_cost_0_lifts_the_configured_cap() {
    // The configured cap (0.5) would stop the run at turn 1 with no tool run.
    let (_dir, output) = run_oneshot_with(
        home_with_notes(),
        &[],
        &["--max-cost", "0", "--max-turns", "2"],
        "agent:\n  max_session_cost_usd: 0.5\n",
        vec![(200, read_again_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(last_stderr_line(&output), "Stopped: --max-turns 2 reached.");
    assert_eq!(tool_runs(&output), 2, "{output:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_run_limit_flags_refuse_the_app_runtime() {
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[("HERMES_ONESHOT_APP_RUNTIME", "1")],
        &["--max-turns", "2"],
        "",
        vec![(200, oneshot_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(last_stderr_line(&output).contains("--max-turns and --max-cost do not apply"));
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_run_limit_flags_refuse_the_quorum_auto_arm_runtime() {
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[("HERMES_QUORUM_AUTO_ARM", "1")],
        &["--max-cost", "1"],
        "",
        vec![(200, oneshot_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(last_stderr_line(&output).contains("--max-turns and --max-cost do not apply"));
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[test]
fn e2e_cli_bad_run_limit_values_are_usage_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    for bad in [
        "--max-cost=NaN",
        "--max-cost=-0.5",
        "--max-cost=ten",
        "--max-cost=inf",
        "--max-turns=two",
        "--max-turns=-1",
        "--max-cost=1e-400",
    ] {
        let assert = Command::cargo_bin("reformed")
            .expect("hermes binary")
            .env("HERMES_HOME", dir.path())
            .args(["-z", "where did the heron nest", bad])
            .assert()
            .code(2);
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
        assert!(stderr.contains("invalid value"), "{bad}: {stderr}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_turns_flag_alone_stops_the_run_with_exit_3() {
    let (_dir, output) = run_oneshot_with(
        home_with_notes(),
        &[],
        &["--max-turns", "1"],
        "",
        vec![(200, read_again_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(last_stderr_line(&output), "Stopped: --max-turns 1 reached.");
    assert_eq!(tool_runs(&output), 1, "{output:?}");
}

#[test]
fn e2e_cli_chat_without_a_query_exits_0() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(
        dir.path().join("config.yaml"),
        "model: local-test:deterministic\nllm_providers:\n  local-test:\n    base_url: http://127.0.0.1:9\n    api_key: test-key\n    discover_models: false\n    models:\n      deterministic: {}\n",
    )
    .expect("write config");
    let assert = Command::cargo_bin("reformed")
        .expect("hermes binary")
        .current_dir(dir.path())
        .env("HERMES_HOME", dir.path())
        .args(["chat"])
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    assert!(
        stdout.contains("Starting interactive chat session..."),
        "{stdout}"
    );
}

#[test]
fn e2e_cli_run_limit_flags_refuse_a_run_without_a_query() {
    let dir = tempfile::tempdir().expect("tempdir");
    for args in [
        &["chat", "--max-turns", "2"][..],
        &["--max-cost", "1", "version"],
        // Runs before the one-shot branch, so `-z` does not make it a query run.
        &["-z", "x", "session-eval", "--max-turns", "2"],
    ] {
        let assert = Command::cargo_bin("reformed")
            .expect("hermes binary")
            .env("HERMES_HOME", dir.path())
            .args(args)
            .assert()
            .code(1);
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
        assert!(
            stderr.contains(
                "Error: --max-turns and --max-cost apply only to query runs (`-z`, `chat --query` or `chat --query-file`)."
            ),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn e2e_cli_run_limit_flags_refuse_a_slash_command() {
    // A slash command runs in the app runtime, which can start the model loop without them.
    let dir = tempfile::tempdir().expect("tempdir");
    for args in [
        &["-z", "/init", "--max-turns", "2"][..],
        &["chat", "--query", "/help", "--max-cost", "1"],
    ] {
        let assert = Command::cargo_bin("reformed")
            .expect("hermes binary")
            .current_dir(dir.path())
            .env("HERMES_HOME", dir.path())
            .env_remove("HERMES_ONESHOT_APP_RUNTIME")
            .env_remove("HERMES_QUORUM_AUTO_ARM")
            .args(args)
            .assert()
            .code(1);
        let output = assert.get_output();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            stderr.contains(
                "Error: --max-turns and --max-cost do not apply to a slash command, which runs in the app runtime."
            ),
            "{args:?}: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
    // `chat --query -` reads the query from standard input before the slash check.
    let assert = Command::cargo_bin("reformed")
        .expect("hermes binary")
        .current_dir(dir.path())
        .env("HERMES_HOME", dir.path())
        .env_remove("HERMES_ONESHOT_APP_RUNTIME")
        .env_remove("HERMES_QUORUM_AUTO_ARM")
        .args(["chat", "--query", "-", "--max-turns", "2"])
        .write_stdin("/init\n")
        .assert()
        .code(1);
    let output = assert.get_output();
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("do not apply to a slash command"),
        "{output:?}"
    );
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[test]
fn e2e_cli_query_file_dispatches_and_reports_input_errors() {
    let dir = tempfile::tempdir().unwrap();
    let prompt = dir.path().join("my prompt.txt");
    fs::write(&prompt, b"\xef\xbb\xbf/help\r\n").unwrap();
    let command = || {
        let mut cmd = Command::cargo_bin("reformed").expect("reformed binary");
        cmd.current_dir(dir.path())
            .env("HERMES_HOME", dir.path())
            .arg("chat");
        cmd
    };
    for source in [prompt.as_os_str(), std::ffi::OsStr::new("-")] {
        let result = command()
            .arg("--query-file")
            .arg(source)
            .args(["--max-turns", "1"])
            .write_stdin("/help\n")
            .assert()
            .code(1);
        let stderr = String::from_utf8_lossy(&result.get_output().stderr);
        assert!(
            stderr.contains("do not apply to a slash command"),
            "{stderr}"
        );
    }
    let conflict = command()
        .args(["--query", "hello", "--query-file", "-"])
        .assert()
        .code(2);
    assert!(String::from_utf8_lossy(&conflict.get_output().stderr).contains("cannot be used with"));
    let missing = command()
        .args(["--query-file", "missing.txt"])
        .assert()
        .code(2);
    assert!(String::from_utf8_lossy(&missing.get_output().stderr)
        .contains("Cannot read --query-file missing.txt"));
    fs::write(&prompt, b"\xff\xfe/\x00h\x00").unwrap();
    let utf16 = command().arg("--query-file").arg(&prompt).assert().code(2);
    assert!(String::from_utf8_lossy(&utf16.get_output().stderr).contains("not UTF-8 text"));
    fs::write(&prompt, b"\xef\xbb\xbf \n").unwrap();
    let blank = command().arg("--query-file").arg(&prompt).assert().code(2);
    assert!(String::from_utf8_lossy(&blank.get_output().stderr).contains("is empty"));
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_cost_keeps_an_answer_that_crosses_the_cap() {
    // The answer that crossed the cap is paid for, so it is printed; the cap was reached, so
    // the exit code still says so.
    let mut answer = oneshot_reply();
    answer["model"] = "gpt-4o".into();
    answer["usage"] = read_again_reply()["usage"].clone();
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[],
        &["--max-cost", "0.5"],
        "",
        vec![(200, answer)],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(
        last_stderr_line(&output).starts_with("Stopped: --max-cost 0.5 reached"),
        "{output:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "under the willow bridge\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_cost_strips_a_textual_tool_call_from_the_kept_reply() {
    // A tool call the model wrote as text will not run once the cap is reached; only the
    // reply's own text is printed, as on a run with no cap.
    let mut answer = oneshot_reply();
    answer["model"] = "gpt-4o".into();
    answer["usage"] = read_again_reply()["usage"].clone();
    answer["choices"][0]["message"]["content"] = concat!(
        "under the willow bridge\n",
        r#"<tool_call>{"name":"read_file","arguments":{"path":"notes.txt"}}</tool_call>"#
    )
    .into();
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[],
        &["--max-cost", "0.5"],
        "",
        vec![(200, answer)],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "under the willow bridge\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_cost_sends_no_retry_after_an_empty_reply_crosses_it() {
    // An empty reply is asked again, but this one cost about $1, past the 0.5 cap: the run
    // stops on it and the answer behind it is never requested.
    let mut empty = oneshot_reply();
    empty["model"] = "gpt-4o".into();
    empty["usage"] = read_again_reply()["usage"].clone();
    empty["choices"][0]["message"]["content"] = "".into();
    empty["choices"][0]["finish_reason"] = "length".into();
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[],
        &["--max-cost", "0.5"],
        "",
        vec![(200, empty), (200, oneshot_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "(no assistant reply)\n"
    );
    assert!(
        last_stderr_line(&output).starts_with("Stopped: --max-cost 0.5 reached"),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_cost_counts_an_unpriced_reply_as_0() {
    // About $1 priced, then an answer from a model with no known price: the estimate adds $0
    // for it, so the cap (5) is not reached and the run ends as it would without the flag.
    let (_dir, output) = run_oneshot_with(
        home_with_notes(),
        &[],
        &["--max-cost", "5"],
        "",
        vec![(200, read_again_reply()), (200, oneshot_reply())],
        std::process::Stdio::piped(),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(tool_runs(&output), 1, "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with("under the willow bridge\n"),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_turns_is_not_named_for_the_invalid_tool_stop() {
    // The model calls a tool the run does not offer on every turn; the invalid-tool guard
    // (3 tries) ends the run on turn 3, which --max-turns 3 would also allow, so the run
    // ends as it would without the flag.
    let mut unknown = read_again_reply();
    unknown["choices"][0]["message"]["tool_calls"][0]["function"]["name"] = "no_such_tool".into();
    let (_dir, output) = run_oneshot_with(
        tempfile::tempdir().expect("tempdir"),
        &[],
        &["--max-turns", "3"],
        "",
        vec![(200, unknown)],
        std::process::Stdio::piped(),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("Stopped:"),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_max_turns_stop_survives_a_failed_summary_request() {
    // The turn stop asks for a summary in one more request; when that fails, the run that
    // already happened is still printed and the limit still named.
    let (_dir, output) = run_oneshot_with(
        home_with_notes(),
        &[],
        &["--max-turns", "1"],
        "",
        vec![
            (200, read_again_reply()),
            (
                400,
                serde_json::json!({"error": {"message": "bad request"}}),
            ),
        ],
        std::process::Stdio::piped(),
    )
    .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(last_stderr_line(&output), "Stopped: --max-turns 1 reached.");
    assert_eq!(tool_runs(&output), 1, "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with("still reading\n"),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_run_limit_flags_start_no_background_review() {
    // Ten tool turns and a natural finish arm the end-of-run skill review, a second loop the
    // limits do not count. The answer is larger than a pipe buffer and stdout is read only
    // later, so hermes waits in its print whilst a review it started would send its request.
    let mut read = read_again_reply();
    read["usage"]["prompt_tokens"] = 1_000.into();
    let mut answer = oneshot_reply();
    answer["model"] = "gpt-4o".into();
    answer["choices"][0]["message"]["content"] = "x".repeat(160 * 1024).into();
    let dir = home_with_notes();
    let server = mock_provider(
        &dir,
        "",
        [vec![(200, read); 10], vec![(200, answer)]].concat(),
    )
    .await;
    let child = oneshot_command(dir.path(), &[], &["--max-turns", "20", "--max-cost", "5"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run hermes");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while server.received_requests().await.expect("recorded").len() < 11
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let output = tokio::task::spawn_blocking(move || child.wait_with_output().expect("wait"))
        .await
        .expect("join");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(tool_runs(&output), 10, "{output:?}");
    let requests = server.received_requests().await.expect("recorded");
    let review = requests.iter().filter(|request| {
        String::from_utf8_lossy(&request.body).contains("consider saving or updating a skill")
    });
    assert_eq!((requests.len(), review.count()), (11, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_run_limit_flags_run_no_cron_job() {
    // A due job is polled after 1 second and runs its own loop, which the limits do not
    // count; the answer takes 4 seconds, so the poll comes first.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut job = hermes_cron::CronJob::new("0 * * * *", "count the herons on the weir");
    job.id = "e2e-run-limit-job".to_string();
    job.next_run = Some(jiff::Timestamp::now() - jiff::SignedDuration::from_mins(5));
    job.repeat = Some(1);
    fs::create_dir_all(dir.path().join("cron")).expect("cron dir");
    fs::write(
        dir.path().join("cron").join(format!("{}.json", job.id)),
        serde_json::to_vec_pretty(&job).expect("job"),
    )
    .expect("write job");
    let server = mock_provider(&dir, "", vec![(200, oneshot_reply())]).await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(oneshot_reply())
                .set_delay(std::time::Duration::from_secs(4)),
        )
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let mut command = oneshot_command(
        dir.path(),
        &[("HERMES_CRON_TICK_SECS", "1")],
        &["--max-turns", "5"],
    );
    let output = tokio::task::spawn_blocking(move || command.output().expect("run hermes"))
        .await
        .expect("join");
    assert!(output.status.success(), "{output:?}");
    let requests = server.received_requests().await.expect("recorded");
    let cron = requests.iter().filter(|request| {
        String::from_utf8_lossy(&request.body).contains("count the herons on the weir")
    });
    assert_eq!((requests.len(), cron.count()), (1, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_cli_run_limit_flags_refuse_cron_job_run() {
    // The `cronjob` tool's `run` runs the job's own loop inside the tool call, which the
    // limits do not count, so it is refused.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut job = hermes_cron::CronJob::new("0 * * * *", "count the egrets on the weir");
    job.id = "e2e-run-limit-run".to_string();
    fs::create_dir_all(dir.path().join("cron")).expect("cron dir");
    fs::write(
        dir.path().join("cron").join(format!("{}.json", job.id)),
        serde_json::to_vec_pretty(&job).expect("job"),
    )
    .expect("write job");
    let mut run = read_again_reply();
    run["choices"][0]["message"]["tool_calls"][0]["function"] = serde_json::json!({
        "name": "cronjob",
        "arguments": "{\"action\":\"run\",\"id\":\"e2e-run-limit-run\"}"
    });
    let server = mock_provider(&dir, "", vec![(200, run), (200, oneshot_reply())]).await;
    let mut command = oneshot_command(dir.path(), &[], &["--max-turns", "5"]);
    let output = tokio::task::spawn_blocking(move || command.output().expect("run hermes"))
        .await
        .expect("join");
    assert!(output.status.success(), "{output:?}");
    let requests = server.received_requests().await.expect("recorded");
    let bodies: Vec<_> = requests
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .collect();
    let cron = bodies
        .iter()
        .filter(|body| body.contains("count the egrets on the weir"));
    assert_eq!((bodies.len(), cron.count()), (2, 0));
    assert!(
        bodies[1].contains("refused under --max-turns or --max-cost"),
        "{}",
        bodies[1]
    );
}
