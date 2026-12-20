#[test]
fn mcp_test_rejects_invalid_http_url_during_config_load() {
    let sandbox = McpSandbox::new();
    let servers = json!({
        "invalid-url": {
            "url": "http://127.0.0.1:65536/mcp",
            "supports_parallel_tool_calls": false,
            "keepalive_interval": 17
        }
    });
    sandbox.write_json(SERVERS_FILE, &servers);

    let output = run_child(sandbox.cli(Some("test")).env(NAME, "invalid-url"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.lines().any(|line| {
            line.starts_with("coverage-result: config: invalid MCP config ")
                && line.contains("MCP server 'invalid-url' has invalid url")
                && line.contains("invalid port number")
        }),
        "expected an invalid URL configuration error:\n{stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Status:"));
    assert_eq!(sandbox.read_json(SERVERS_FILE), servers);
}

#[test]
fn mcp_login_and_remove_update_only_the_selected_server() {
    let sandbox = McpSandbox::new();
    for name in ["worker", "pipe-token"] {
        expect_ok(
            sandbox
                .cli(Some("add"))
                .env(NAME, name)
                .env(COMMAND, "coverage-worker"),
            &["added to"],
        );
    }

    // EOF on redirected stdin is an empty token without a real terminal.
    expect_error(
        sandbox.cli(Some("login")).env(NAME, "pipe-token"),
        "config: Empty token; aborting mcp login",
    );
    assert!(!sandbox.path(AUTH_FILE).exists());

    expect_ok(
        sandbox
            .cli(Some("login"))
            .env(NAME, "worker")
            .env("MCP_WORKER_TOKEN", "  fixture-env-token  "),
        &["Stored MCP auth token for 'worker'"],
    );
    let auth = sandbox.read_json(AUTH_FILE);
    assert_eq!(auth["worker"]["token"], "fixture-env-token");
    assert!(auth["worker"]["updated_at"]
        .as_str()
        .unwrap()
        .parse::<jiff::Timestamp>()
        .is_ok());

    let input = sandbox.path("token-input");
    fs::write(&input, b"  fixture-stdin-token  \n").unwrap();
    expect_ok(
        sandbox
            .cli(Some("login"))
            .env(SERVER, "pipe-token")
            .stdin(Stdio::from(fs::File::open(input).unwrap())),
        &[
            "Token for 'pipe-token':",
            "Stored MCP auth token for 'pipe-token'",
        ],
    );
    let updated_auth = sandbox.read_json(AUTH_FILE);
    assert_eq!(updated_auth["worker"], auth["worker"]);
    assert_eq!(updated_auth["pipe-token"]["token"], "fixture-stdin-token");

    expect_ok(
        sandbox
            .cli(Some("remove"))
            .env(NAME, "worker")
            .env(SERVER, "pipe-token"),
        &["MCP server 'worker' removed."],
    );
    let servers = sandbox.read_json(SERVERS_FILE);
    assert!(servers.get("worker").is_none());
    assert_eq!(servers["pipe-token"]["command"], "coverage-worker");
    let yaml = sandbox.yaml_servers();
    assert_eq!(yaml.len(), 1);
    assert_eq!(yaml[0].name, "pipe-token");
    assert_eq!(
        sandbox.read_json(AUTH_FILE),
        json!({ "pipe-token": updated_auth["pipe-token"] })
    );
}

#[test]
fn mcp_profile_commands_sync_json_and_yaml_and_report_path_status() {
    let sandbox = McpSandbox::new();
    expect_ok(
        &mut sandbox.cli(Some("sentrux-status")),
        &[
            "binary_on_path: no",
            "in_mcp_servers.json: no",
            "in_config.yaml: no",
        ],
    );
    fs::write(sandbox.path(SERVERS_FILE), "{").unwrap();
    expect_ok(
        &mut sandbox.cli(Some("setup-sentrux")),
        &[
            "not currently on PATH",
            "Configured MCP server",
            "Runtime hint",
        ],
    );

    // Detection checks existence; this fixture is never executed.
    fs::write(sandbox.bin.join(SENTRUX_MCP_COMMAND), "").unwrap();
    expect_ok(
        &mut sandbox.cli(Some("sentrux")),
        &["Detected", "Configured MCP server"],
    );
    expect_ok(
        &mut sandbox.cli(Some("sentrux-status")),
        &[
            "binary_on_path: yes",
            "in_mcp_servers.json: yes",
            "in_config.yaml: yes",
        ],
    );

    expect_ok(
        &mut sandbox.cli(Some("unreal-setup")),
        &["Configured MCP server", UNREAL_MCP_URL, "Runtime hint"],
    );
    expect_ok(
        &mut sandbox.cli(Some("unreal-engine-status")),
        &[
            UNREAL_MCP_URL,
            "in_mcp_servers.json: yes",
            "in_config.yaml: yes",
            "parallel_tool_calls: off",
        ],
    );
    let servers = sandbox.read_json(SERVERS_FILE);
    assert_eq!(
        servers[SENTRUX_MCP_SERVER_NAME],
        json!({
            "command": SENTRUX_MCP_COMMAND,
            "args": [SENTRUX_MCP_ARG],
            "enabled": true,
            "supports_parallel_tool_calls": true
        })
    );
    assert_eq!(
        servers[UNREAL_MCP_SERVER_NAME],
        json!({
            "url": UNREAL_MCP_URL,
            "enabled": true,
            "supports_parallel_tool_calls": false,
            "keepalive_interval": 10
        })
    );
    let yaml = sandbox.yaml_servers();
    assert_eq!(yaml.len(), 2);
    let sentrux = yaml
        .iter()
        .find(|entry| entry.name == SENTRUX_MCP_SERVER_NAME)
        .unwrap();
    assert_eq!(
        sentrux.command.as_deref(),
        Some(format!("{SENTRUX_MCP_COMMAND} {SENTRUX_MCP_ARG}").as_str())
    );
    assert!(sentrux.supports_parallel_tool_calls);
    let unreal = yaml
        .iter()
        .find(|entry| entry.name == UNREAL_MCP_SERVER_NAME)
        .unwrap();
    assert_eq!(unreal.url.as_deref(), Some(UNREAL_MCP_URL));
    assert_eq!(unreal.keepalive_interval, Some(10));
    assert!(!unreal.supports_parallel_tool_calls);

    expect_ok(&mut sandbox.cli(Some("sentrux-remove")), &["Removed"]);
    let remaining = sandbox.read_json(SERVERS_FILE);
    assert!(remaining.get(SENTRUX_MCP_SERVER_NAME).is_none());
    assert_eq!(
        remaining[UNREAL_MCP_SERVER_NAME],
        servers[UNREAL_MCP_SERVER_NAME]
    );

    // With only the YAML copy left, both removal commands must leave JSON absent.
    fs::remove_file(sandbox.path(SERVERS_FILE)).unwrap();
    expect_ok(
        &mut sandbox.cli(Some("unreal-engine-status")),
        &["in_mcp_servers.json: no", "in_config.yaml: yes"],
    );
    expect_ok(&mut sandbox.cli(Some("unreal-engine-remove")), &["Removed"]);
    expect_ok(&mut sandbox.cli(Some("sentrux-remove")), &["Removed"]);
    assert!(!sandbox.path(SERVERS_FILE).exists());
    assert!(sandbox.yaml_servers().is_empty());
}

#[test]
fn reliquary_mcp_profile_roundtrip_and_path_detection() {
    let sandbox = McpSandbox::new();
    let empty_bin = sandbox.path("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    let fake_bin = sandbox.path("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    fs::write(fake_bin.join(RELIQUARY_MCP_COMMAND), "stub").unwrap();

    // Missing binary path prints warning and still writes JSON + YAML entries.
    expect_ok(
        sandbox
            .cli(Some("reliquary"))
            .env("PATH", empty_bin.as_os_str()),
        &[
            "not currently on PATH",
            "Configured MCP server",
            RELIQUARY_MCP_SERVER_NAME,
            "workspace.rel",
            "reliquary.cfg",
        ],
    );
    expect_ok(
        sandbox
            .cli(Some("reliquary-status"))
            .env("PATH", empty_bin.as_os_str()),
        &[
            "binary_on_path: no",
            "in_mcp_servers.json: yes",
            "in_config.yaml: yes",
            "preset_parallel_tool_calls: off",
        ],
    );

    // Detected binary path prints detected message and reports binary_on_path: yes.
    expect_ok(
        sandbox
            .cli(Some("setup-reliquary"))
            .env("PATH", fake_bin.as_os_str()),
        &["Detected 'reliquary' on PATH", "Configured MCP server"],
    );
    expect_ok(
        sandbox
            .cli(Some("reliquary-status"))
            .env("PATH", fake_bin.as_os_str()),
        &[
            "binary_on_path: yes",
            "in_mcp_servers.json: yes",
            "in_config.yaml: yes",
        ],
    );

    let rel_path = sandbox.root.path().join("reliquary").join("workspace.rel");
    let cfg_path = sandbox.root.path().join("reliquary").join("reliquary.cfg");
    let servers = sandbox.read_json(SERVERS_FILE);
    assert_eq!(
        servers[RELIQUARY_MCP_SERVER_NAME],
        json!({
            "command": RELIQUARY_MCP_COMMAND,
            "args": [
                "mcp",
                "--rel",
                rel_path.to_string_lossy(),
                "--config",
                cfg_path.to_string_lossy()
            ],
            "enabled": true,
            "supports_parallel_tool_calls": false
        })
    );
    let yaml = sandbox.yaml_servers();
    assert_eq!(yaml.len(), 1);
    assert_eq!(yaml[0].name, RELIQUARY_MCP_SERVER_NAME);
    assert!(!yaml[0].supports_parallel_tool_calls);
    assert_eq!(
        yaml[0].command.as_deref(),
        Some(
            format!(
                "{RELIQUARY_MCP_COMMAND} mcp --rel {} --config {}",
                rel_path.display(),
                cfg_path.display()
            )
            .as_str()
        )
    );

    // Delete JSON while YAML still contains Reliquary (I2), verify status and YAML cleanup.
    fs::remove_file(sandbox.path(SERVERS_FILE)).unwrap();
    expect_ok(
        &mut sandbox.cli(Some("reliquary-status")),
        &["in_mcp_servers.json: no", "in_config.yaml: yes"],
    );
    expect_ok(&mut sandbox.cli(Some("reliquary-remove")), &["Removed"]);
    assert!(!sandbox.path(SERVERS_FILE).exists());
    assert!(sandbox.yaml_servers().is_empty());

    // Re-add then remove with both JSON and YAML present.
    expect_ok(&mut sandbox.cli(Some("reliquary")), &["Configured MCP server"]);
    expect_ok(&mut sandbox.cli(Some("reliquary-remove")), &["Removed"]);
    assert!(sandbox.read_json(SERVERS_FILE).get(RELIQUARY_MCP_SERVER_NAME).is_none());
    assert!(sandbox.yaml_servers().is_empty());

    // Malformed JSON and non-object JSON roots are rejected without overwriting files (S1),
    // and status reports "error" rather than "no" for corrupt files (S4).
    for bad in ["{truncated", "[]"] {
        fs::write(sandbox.path(SERVERS_FILE), bad).unwrap();
        expect_error(&mut sandbox.cli(Some("reliquary")), "config:");
        expect_error(&mut sandbox.cli(Some("reliquary-remove")), "config:");
        assert_eq!(fs::read_to_string(sandbox.path(SERVERS_FILE)).unwrap(), bad);
    }
    expect_ok(
        &mut sandbox.cli(Some("reliquary-status")),
        &["in_mcp_servers.json: error", "in_config.yaml: no"],
    );
    fs::remove_file(sandbox.path(SERVERS_FILE)).unwrap();
    fs::remove_file(sandbox.path("config.yaml")).unwrap();
    // Missing config.yaml reports "no".
    expect_ok(
        &mut sandbox.cli(Some("reliquary-status")),
        &["in_mcp_servers.json: no", "in_config.yaml: no"],
    );
    // Unreadable config.yaml (directory) reports "error" (S4).
    fs::create_dir(sandbox.path("config.yaml")).unwrap();
    expect_ok(
        &mut sandbox.cli(Some("reliquary-status")),
        &["in_mcp_servers.json: no", "in_config.yaml: error"],
    );
    fs::remove_dir(sandbox.path("config.yaml")).unwrap();
    // Corrupt YAML reports "error" (S4).
    fs::write(sandbox.path("config.yaml"), "mcp_servers: [unclosed").unwrap();
    expect_ok(
        &mut sandbox.cli(Some("reliquary-status")),
        &["in_mcp_servers.json: no", "in_config.yaml: error"],
    );

    // Paths containing whitespace fail closed because config.yaml splits commands on whitespace (Q1).
    let spaced_home = sandbox.path("home with spaces");
    fs::create_dir_all(&spaced_home).unwrap();
    assert!(upsert_reliquary_mcp_profile(&spaced_home).is_err());
    // Missing config directory exercises the JSON write error path cleanly on all OSes.
    assert!(upsert_reliquary_mcp_profile(&sandbox.path("missing-parent")).is_err());
}

#[test]
fn mcp_config_reads_report_io_errors() {
    let sandbox = McpSandbox::new();
    fs::create_dir(sandbox.path(SERVERS_FILE)).unwrap();
    for action in [
        "add",
        "remove",
        "sentrux",
        "reliquary",
        "reliquary-remove",
        "unreal-engine",
    ] {
        expect_error(
            sandbox
                .cli(Some(action))
                .env(NAME, "worker")
                .env(COMMAND, "coverage-worker"),
            "io: ",
        );
    }
    assert!(sandbox.path(SERVERS_FILE).is_dir());
    assert!(!sandbox.path("config.yaml").exists());

    fs::remove_dir(sandbox.path(SERVERS_FILE)).unwrap();
    sandbox.write_json(
        SERVERS_FILE,
        &json!({ "worker": { "command": "coverage-worker" } }),
    );
    fs::create_dir(sandbox.path(AUTH_FILE)).unwrap();
    expect_error(
        sandbox
            .cli(Some("login"))
            .env(NAME, "worker")
            .env("MCP_WORKER_TOKEN", "fixture-token"),
        "io: ",
    );
    assert!(sandbox.path(AUTH_FILE).is_dir());
}

#[test]
fn mcp_serve_starts_and_returns_on_stdin_eof() {
    let sandbox = McpSandbox::new();
    fs::write(sandbox.path("config.yaml"), "{}\n").unwrap();

    // The worker's null stdin supplies EOF without a terminal or a request
    // whose response could race with transport shutdown.
    let output = ok_output(&mut sandbox.cli(Some("serve")));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line == "Starting Reformed Agent as MCP server on stdio..."),
        "expected stdio server startup message:\n{stderr}"
    );
}

#[test]
fn mcp_path_check_handles_blank_and_explicit_paths() {
    let sandbox = McpSandbox::new();
    let candidate = sandbox.bin.join("coverage-command");
    assert!(!command_on_path(" \t "));
    assert!(!command_on_path(candidate.to_str().unwrap()));
    fs::write(&candidate, "").unwrap();
    assert!(command_on_path(candidate.to_str().unwrap()));
}

#[test]
fn mcp_list_test_configure_and_add_redact_credentials() {
    let sandbox = McpSandbox::new();
    let secrets = [
        "sk-live-supersecret999",
        "sk-live-cmdsecret888",
        "argsecret777",
        "flagsecret666",
        "envsecret555",
        "legacysecret444",
    ];
    sandbox.write_json(
        SERVERS_FILE,
        &json!({
            // Port 1 refuses, so `test` reports the request error.
            "secret_srv": { "url": "http://127.0.0.1:1/mcp?token=sk-live-supersecret999" },
            "secret_cmd": {
                "command": "env MCP_TOKEN=sk-live-cmdsecret888 ./server",
                "args": ["https://api.example.com/mcp?token=argsecret777", "--token", "flagsecret666"],
                "env": { "SERVER_API_KEY": "envsecret555" }
            }
        }),
    );
    let mut stdout = String::new();
    for command in [
        sandbox.cli(Some("list")),
        {
            let mut command = sandbox.cli(Some("test"));
            command.env(SERVER, "secret_srv");
            command
        },
        {
            let mut command = sandbox.cli(Some("configure"));
            command.env(NAME, "secret_cmd");
            command
        },
        {
            let mut command = sandbox.cli(Some("add"));
            command.env(SERVER, "https://legacysecret444@legacy.invalid/mcp");
            command
        },
    ]
    .iter_mut()
    {
        stdout.push_str(&String::from_utf8_lossy(&ok_output(command).stdout));
    }
    assert!(stdout.contains("Status: unreachable"), "{stdout}");
    assert!(stdout.contains("\"SERVER_API_KEY\": \"***\""), "{stdout}");
    for secret in secrets {
        assert!(!stdout.contains(secret), "{secret} leaked:\n{stdout}");
    }
}

#[test]
fn mcp_commands_redact_a_server_named_after_its_url() {
    let sandbox = McpSandbox::new();
    // The legacy `add --server <url>` form names the entry after its URL; a
    // `command` beside the `url` adds a warning that names it too.
    let name = "https://tok@legacy.invalid/mcp?token=abc";
    sandbox.write_json(
        SERVERS_FILE,
        &json!({ name: { "url": "http://127.0.0.1:1/mcp", "command": "./server" } }),
    );
    let mut stdout = String::new();
    for action in ["list", "test", "configure"] {
        let mut command = sandbox.cli(Some(action));
        command.env(NAME, name);
        stdout.push_str(&String::from_utf8_lossy(&ok_output(&mut command).stdout));
    }
    assert!(stdout.contains("Testing MCP server: https://***@legacy.invalid/mcp?token=***..."));
    assert!(stdout.contains("Warning: MCP server 'https://***@legacy.invalid/mcp?token=***'"));
    assert!(stdout.contains("Status: unreachable"), "{stdout}");
    // `login` prompts for the token, then fails on the empty one; `remove` then finds
    // the server, and a second `remove` does not.
    let mut login = sandbox.cli(Some("login"));
    let output = run_child(login.env(NAME, name));
    stdout.push_str(&String::from_utf8_lossy(&output.stdout));
    for _ in 0..2 {
        let mut command = sandbox.cli(Some("remove"));
        command.env(NAME, name);
        stdout.push_str(&String::from_utf8_lossy(&ok_output(&mut command).stdout));
    }
    assert!(stdout.contains("Token for 'https://***@legacy.invalid/mcp?token=***':"));
    assert!(stdout.contains("MCP server 'https://***@legacy.invalid/mcp?token=***' removed."));
    assert!(stdout.contains("MCP server 'https://***@legacy.invalid/mcp?token=***' not found."));
    assert!(!stdout.contains("tok@"), "{stdout}");
    assert!(!stdout.contains("token=abc"), "{stdout}");
}

#[test]
fn mcp_login_names_a_server_redacted() {
    let sandbox = McpSandbox::new();
    let name = "https://tok@legacy.invalid/mcp?token=abc";
    sandbox.write_json(
        SERVERS_FILE,
        &json!({ name: { "url": "http://127.0.0.1:1/mcp" } }),
    );
    let mut unknown = sandbox.cli(Some("login"));
    let refused = run_child(unknown.env(NAME, "https://tok@other.invalid/mcp?token=abc"));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("MCP server 'https://***@other.invalid/mcp?token=***' is not configured"),
        "{stderr}"
    );
    assert!(!stderr.contains("token=abc"), "{stderr}");

    let input = sandbox.path("token-input");
    fs::write(&input, b"fixture-stdin-token\n").unwrap();
    let mut login = sandbox.cli(Some("login"));
    login
        .env(NAME, name)
        .stdin(Stdio::from(fs::File::open(input).unwrap()));
    let stdout = String::from_utf8_lossy(&ok_output(&mut login).stdout).into_owned();
    assert!(
        stdout.contains("Stored MCP auth token for 'https://***@legacy.invalid/mcp?token=***' in"),
        "{stdout}"
    );
    assert!(!stdout.contains("token=abc"), "{stdout}");
}
