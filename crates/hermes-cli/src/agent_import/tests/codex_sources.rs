#[test]
fn codex_imports_agents_md_memories_servers_and_skills() {
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    std::fs::create_dir_all(codex.join("memories")).unwrap();
    std::fs::create_dir_all(codex.join("skills/fmt")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(codex.join("AGENTS.md"), "# Agents\n- Run tests first.\n").unwrap();
    std::fs::write(codex.join("memories/b.md"), "- Second note.\n").unwrap();
    std::fs::write(codex.join("memories/a.md"), "- First note.\n").unwrap();
    std::fs::write(codex.join("skills/fmt/SKILL.md"), "fmt\n").unwrap();
    std::fs::write(
        codex.join("config.toml"),
        r#"model = "gpt-5"

[mcp_servers.docs]
command = "docs-server"
args = ["--stdio"]
env = { DOCS_ROOT = "/docs", DOCS_API_KEY = "nope" }

[mcp_servers.remote]
url = "https://remote.example/mcp"
http_headers = { "x-region" = "eu", "x-api-key" = "nope" }
env_http_headers = { "x-team" = "TEAM_ID" }
bearer_token_env_var = "REMOTE_TOKEN"

[mcp_servers.off]
command = "off-server"
enabled = false
"#,
    )
    .unwrap();
    let report = import_agent(&AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply: true,
    });
    assert!(!report.failed, "{:#?}", report.lines);
    let text = report.lines.join("\n");
    assert!(
        text.contains("imported     MCP server docs: docs-server (1 argument)"),
        "{text}"
    );
    assert!(
        text.contains("skipped      MCP server off: it is disabled there"),
        "{text}"
    );
    assert!(text.contains("imported     skill fmt"), "{text}");
    assert!(
        text.contains(
            "mcp_servers.docs.env.DOCS_API_KEY, mcp_servers.remote.http_headers.x-api-key"
        ),
        "{text}"
    );
    assert!(!text.contains("nope"), "{text}");

    assert_eq!(
        std::fs::read_to_string(home.join("memories/MEMORY.md")).unwrap(),
        "Agents: Run tests first.\n§\nFirst note.\n§\nSecond note."
    );
    assert!(home.join("skills/codex-imports/fmt/SKILL.md").is_file());
    // Loading config.yaml with both variables unset keeps each reference as written: the
    // server gets the literal text, never an invented or empty value.
    for unset in ["REMOTE_TOKEN", "TEAM_ID"] {
        assert!(std::env::var_os(unset).is_none(), "{unset} is set");
    }
    let config = hermes_config::load_user_config_file(&home.join("config.yaml")).unwrap();
    let remote = config
        .mcp_servers
        .iter()
        .find(|server| server.name == "remote")
        .expect("remote server");
    let headers: Vec<(&str, &str)> = remote
        .headers
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    assert_eq!(
        headers,
        vec![
            ("Authorization", "Bearer ${REMOTE_TOKEN}"),
            ("x-region", "eu"),
            ("x-team", "${TEAM_ID}"),
        ]
    );
    let records = crate::mcp_config::load_mcp_config(&home.join("mcp_servers.json")).unwrap();
    let docs = records.get("docs").expect("docs record");
    assert_eq!(docs.args, vec!["--stdio"]);
    assert_eq!(docs.env.keys().collect::<Vec<_>>(), vec!["DOCS_ROOT"]);
    assert!(records.get("off").is_none());
}

#[test]
fn credentials_in_instructions_memories_and_skills_reach_neither_the_report_nor_the_home() {
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    std::fs::create_dir_all(codex.join("memories")).unwrap();
    std::fs::create_dir_all(codex.join("skills/leaky/notes")).unwrap();
    std::fs::create_dir_all(codex.join("skills/fmt")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        codex.join("AGENTS.md"),
        "- CI uses ghp_fixtureAgents01.\n- Run tests first.\n",
    )
    .unwrap();
    std::fs::write(
        codex.join("memories/a.md"),
        "- Deploy with ghp_fixtureMemory02.\n- First note.\n",
    )
    .unwrap();
    std::fs::write(codex.join("skills/leaky/SKILL.md"), "leaky\n").unwrap();
    std::fs::write(
        codex.join("skills/leaky/notes/setup.md"),
        "export GH_TOKEN=ghp_fixtureSkill03\n",
    )
    .unwrap();
    std::fs::write(codex.join("skills/fmt/SKILL.md"), "fmt\n").unwrap();
    let request = |apply| AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply,
    };

    let plan = import_agent(&request(false));
    let applied = import_agent(&request(true));
    assert!(!applied.failed, "{:#?}", applied.lines);
    let text = format!("{}\n{}", plan.lines.join("\n"), applied.lines.join("\n"));
    let files = all_text(&home);
    for planted in [
        "ghp_fixtureAgents01",
        "ghp_fixtureMemory02",
        "ghp_fixtureSkill03",
    ] {
        assert!(!text.contains(planted), "{planted} in the report:\n{text}");
        assert!(!files.contains(planted), "{planted} in the home:\n{files}");
    }
    assert_eq!(
        std::fs::read_to_string(home.join("memories/MEMORY.md")).unwrap(),
        "Run tests first.\n§\nFirst note."
    );
    for expected in [
        "1 left out as it looks like a credential",
        "skipped      skill leaky: a file in it looks like it holds a credential",
        "imported     skill fmt",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }
    assert!(!home.join("skills/codex-imports/leaky").exists());
}

#[test]
fn a_bad_codex_config_names_the_line_but_not_its_text() {
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        codex.join("config.toml"),
        "model = \"x\"\napi_key = \"sk-live-123\n",
    )
    .unwrap();
    let report = import_agent(&AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply: false,
    });
    assert!(report.failed);
    let text = report.lines.join("\n");
    assert!(
        text.contains("error        config.toml: could not parse it at line "),
        "{text}"
    );
    assert!(!text.contains("sk-live"), "{text}");
}

#[cfg(unix)]
#[test]
fn codex_memory_files_that_are_links_are_skipped() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    std::fs::create_dir_all(codex.join("memories")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(codex.join("memories/a.md"), "- Kept note.\n").unwrap();
    let outside = root.path().join("outside.md");
    std::fs::write(&outside, "- Outside note.\n").unwrap();
    symlink(&outside, codex.join("memories/b.md")).unwrap();

    let report = import_agent(&AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply: true,
    });
    let text = report.lines.join("\n");
    assert!(
        text.contains(
            "skipped      memories/b.md: it is a link, which this import does not follow"
        ),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("memories/MEMORY.md")).unwrap(),
        "Kept note."
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_memories_folder_or_skill_file_is_an_error_not_a_quiet_skip() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    std::fs::create_dir_all(codex.join("memories")).unwrap();
    std::fs::create_dir_all(codex.join("skills/locked")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(codex.join("memories/a.md"), "- A note.\n").unwrap();
    std::fs::write(codex.join("skills/locked/SKILL.md"), "locked\n").unwrap();
    std::fs::write(codex.join("skills/locked/notes.md"), "notes\n").unwrap();
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    mode(&codex.join("memories"), 0o000);
    mode(&codex.join("skills/locked/notes.md"), 0o000);
    let unreadable = std::fs::read_dir(codex.join("memories")).is_err();

    let report = import_agent(&AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply: true,
    });
    mode(&codex.join("memories"), 0o755);
    mode(&codex.join("skills/locked/notes.md"), 0o644);
    let text = report.lines.join("\n");
    assert!(
        !unreadable
            || (report.failed
                && text.contains("error        memories: could not read it: ")
                && text
                    .contains("error        skill locked: could not check it for credentials: ")
                && !text.contains("no memories folder")
                && !home.join("skills/codex-imports/locked").exists()),
        "{text}"
    );
}

#[test]
fn a_credential_in_a_skill_file_that_is_not_utf8_still_keeps_the_skill_out() {
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    std::fs::create_dir_all(codex.join("skills/blob")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(codex.join("skills/blob/SKILL.md"), "blob\n").unwrap();
    std::fs::write(
        codex.join("skills/blob/data.bin"),
        b"\xff\xfe\nexport GH_TOKEN=ghp_fixtureBinary04\n",
    )
    .unwrap();

    let report = import_agent(&AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply: true,
    });
    let text = report.lines.join("\n");
    assert!(
        text.contains("skipped      skill blob: a file in it looks like it holds a credential"),
        "{text}"
    );
    assert!(!all_text(&home).contains("ghp_fixtureBinary04"));
}

fn claude_request<'a>(source: &'a Path, home: &'a Path, apply: bool) -> AgentImportRequest<'a> {
    AgentImportRequest {
        agent: SourceAgent::ClaudeCode,
        source,
        home,
        apply,
    }
}
