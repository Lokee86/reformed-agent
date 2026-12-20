#[test]
fn a_failed_config_save_leaves_both_files_as_they_were() {
    let root = claude_fixture();
    let source = root.path().join(".claude");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let records = "{\n  \"kept\": {\"command\": \"kept-server\"}\n}\n";
    let config = "mcp_servers: []\n";
    std::fs::write(home.join("mcp_servers.json"), records).unwrap();
    std::fs::write(home.join("config.yaml"), config).unwrap();

    let report = import_with(&claude_request(&source, &home, true), |_, _| {
        Err("disk full".to_string())
    });
    assert!(report.failed);
    let text = report.lines.join("\n");
    assert!(
            text.contains(
                "error        MCP servers: could not write them: disk full; mcp_servers.json and config.yaml are restored"
            ),
            "{text}"
        );
    assert_eq!(
        std::fs::read_to_string(home.join("mcp_servers.json")).unwrap(),
        records
    );
    assert_eq!(
        std::fs::read_to_string(home.join("config.yaml")).unwrap(),
        config
    );
}

#[test]
fn a_config_save_that_fails_after_writing_leaves_both_files_as_they_were() {
    let root = claude_fixture();
    let source = root.path().join(".claude");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let records = "{
  \"kept\": {\"command\": \"kept-server\"}
}
";
    let config = "mcp_servers: []
";
    std::fs::write(home.join("mcp_servers.json"), records).unwrap();
    std::fs::write(home.join("config.yaml"), config).unwrap();

    // As a saver that replaces the file and then fails, such as on its permission change.
    let report = import_with(&claude_request(&source, &home, true), |path, _| {
        std::fs::write(
            path,
            "mcp_servers: [partial]
",
        )
        .unwrap();
        Err("permission change failed".to_string())
    });
    assert!(report.failed);
    assert_eq!(
        std::fs::read_to_string(home.join("mcp_servers.json")).unwrap(),
        records
    );
    assert_eq!(
        std::fs::read_to_string(home.join("config.yaml")).unwrap(),
        config
    );
}

#[test]
fn a_server_named_like_a_credential_is_skipped_without_its_name() {
    let root = tempfile::tempdir().expect("temp root");
    let source = root.path().join(".claude");
    let home = root.path().join("home");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        source.join("settings.json"),
        r#"{"mcpServers": {
              "ghp_fixtureName01": {"command": "srv"},
              "plain": {"command": "srv"}
            }}"#,
    )
    .unwrap();

    let plan = import_agent(&claude_request(&source, &home, false));
    let applied = import_agent(&claude_request(&source, &home, true));
    assert!(!applied.failed, "{:#?}", applied.lines);
    let text = format!(
        "{}
{}",
        plan.lines.join(
            "
"
        ),
        applied.lines.join(
            "
"
        )
    );
    assert!(!text.contains("ghp_fixtureName01"), "{text}");
    assert!(!all_text(&home).contains("ghp_fixtureName01"));
    assert!(
        text.contains(
            "skipped      an MCP server: its name looks like a credential; add it yourself"
        ),
        "{text}"
    );
    let config = hermes_config::load_user_config_file(&home.join("config.yaml")).unwrap();
    let names: Vec<_> = config.mcp_servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["plain"]);
}

#[cfg(unix)]
#[test]
fn links_are_followed_neither_out_of_the_source_nor_out_of_the_home() {
    use std::os::unix::fs::symlink;
    let root = claude_fixture();
    let source = root.path().join(".claude");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(outside.join("skill")).unwrap();
    std::fs::write(outside.join("skill/SKILL.md"), "outside\n").unwrap();
    std::fs::write(outside.join("SKILL.md"), "outside\n").unwrap();
    symlink(outside.join("skill"), source.join("skills/linked")).unwrap();
    std::fs::create_dir_all(source.join("skills/linked-md")).unwrap();
    symlink(
        outside.join("SKILL.md"),
        source.join("skills/linked-md/SKILL.md"),
    )
    .unwrap();

    let home = root.path().join("home");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir_all(home.join("memories")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    symlink(&elsewhere, home.join("skills")).unwrap();
    let missing = root.path().join("missing.md");
    symlink(&missing, home.join("memories/MEMORY.md")).unwrap();

    for apply in [false, true] {
        let report = import_agent(&claude_request(&source, &home, apply));
        assert!(report.failed);
        let text = report.lines.join("\n");
        for expected in [
            "skipped      skill linked: it is a link, which this import does not follow",
            "skipped      skill linked-md: its SKILL.md is a link",
            "error        skill review: ",
            "error        CLAUDE.md: ",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        assert_eq!(
            text.matches("is a link, so it is left unchanged").count(),
            2,
            "{text}"
        );
    }
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert!(std::fs::symlink_metadata(home.join("memories/MEMORY.md"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!missing.exists());
}

#[test]
fn a_failed_config_save_removes_the_files_the_import_created() {
    let root = claude_fixture();
    let source = root.path().join(".claude");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let report = import_with(&claude_request(&source, &home, true), |path, _| {
        std::fs::write(path, "mcp_servers: [partial]\n").unwrap();
        Err("disk full".to_string())
    });
    assert!(report.failed);
    let text = report.lines.join("\n");
    assert!(
        text.contains("disk full; mcp_servers.json and config.yaml are restored"),
        "{text}"
    );
    assert!(!home.join("mcp_servers.json").exists());
    assert!(!home.join("config.yaml").exists());
}

#[cfg(unix)]
#[test]
fn an_unreadable_skills_folder_is_an_error_not_a_quiet_skip() {
    use std::os::unix::fs::PermissionsExt;
    let root = claude_fixture();
    let source = root.path().join(".claude");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let skills = source.join("skills");
    std::fs::set_permissions(&skills, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = std::fs::read_dir(&skills).is_err();

    let report = import_agent(&claude_request(&source, &home, true));
    std::fs::set_permissions(&skills, std::fs::Permissions::from_mode(0o755)).unwrap();
    let text = report.lines.join("\n");
    assert!(
        !unreadable
            || (report.failed
                && text.contains("error        skills: could not read it: ")
                && !text.contains("no skills folder")),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn a_fifo_in_the_source_is_an_error_not_a_hang() {
    use super::fifo_fixture::{make_fifo, run_in_bounded_subprocess};
    run_in_bounded_subprocess(
        module_path!(),
        "a_fifo_in_the_source_is_an_error_not_a_hang",
        || {
            let root = tempfile::tempdir().expect("temp root");
            let codex = root.path().join(".codex");
            let home = root.path().join("home");
            std::fs::create_dir_all(codex.join("skills/piped")).unwrap();
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(codex.join("skills/piped/SKILL.md"), "piped\n").unwrap();
            let fifos = [
                codex.join("config.toml"),
                codex.join("AGENTS.md"),
                codex.join("skills/piped/pipe"),
            ];
            for fifo in &fifos {
                make_fifo(fifo);
            }

            let report = import_agent(&AgentImportRequest {
                agent: SourceAgent::Codex,
                source: &codex,
                home: &home,
                apply: true,
            });
            let text = report.lines.join("\n");
            assert!(report.failed, "{text}");
            for expected in [
                "error        config.toml: ",
                "error        AGENTS.md: ",
                "error        skill piped: ",
            ] {
                assert!(text.contains(expected), "missing {expected:?} in\n{text}");
            }
            assert!(!home.join("skills/codex-imports/piped").exists());
        },
    );
}

#[cfg(unix)]
#[test]
fn a_fifo_named_as_a_memory_or_a_skill_marker_is_an_error_not_skipped() {
    use super::fifo_fixture::{make_fifo, run_in_bounded_subprocess};
    run_in_bounded_subprocess(
        module_path!(),
        "a_fifo_named_as_a_memory_or_a_skill_marker_is_an_error_not_skipped",
        || {
            let root = tempfile::tempdir().expect("temp root");
            let codex = root.path().join(".codex");
            let home = root.path().join("home");
            std::fs::create_dir_all(codex.join("memories")).unwrap();
            std::fs::create_dir_all(codex.join("skills/odd")).unwrap();
            std::fs::create_dir_all(codex.join("skills/nested/SKILL.md")).unwrap();
            std::fs::create_dir_all(&home).unwrap();
            make_fifo(&codex.join("memories/notes.md"));
            make_fifo(&codex.join("skills/odd/SKILL.md"));
            make_fifo(&codex.join("skills/stray"));

            let report = import_agent(&AgentImportRequest {
                agent: SourceAgent::Codex,
                source: &codex,
                home: &home,
                apply: true,
            });
            let text = report.lines.join("\n");
            assert!(report.failed, "{text}");
            for expected in [
                "error        memories/notes.md: ",
                "error        skill odd: ",
                "error        skill nested: ",
                "error        skill stray: ",
            ] {
                assert!(text.contains(expected), "missing {expected:?} in\n{text}");
            }
        },
    );
}

#[cfg(unix)]
#[test]
fn a_memory_gone_between_its_listing_and_its_read_is_an_error() {
    use crate::source_tree::tests::BETWEEN;
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    std::fs::create_dir_all(codex.join("memories")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let notes = codex.join("memories/notes.md");
    std::fs::write(&notes, "a note\n").unwrap();
    BETWEEN.with(|between| {
        *between.borrow_mut() = Some(Box::new(move |name: &std::ffi::OsStr| {
            if name == "notes.md" {
                let _ = std::fs::remove_file(&notes);
            }
        }))
    });
    let report = import_agent(&AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply: true,
    });
    BETWEEN.with(|between| *between.borrow_mut() = None);
    let text = report.lines.join("\n");
    assert!(report.failed, "{text}");
    assert!(
        report.lines.iter().any(|line| line.starts_with("error ")
            && line.contains("memories")
            && line.contains("it went away while it was read")),
        "missing the gone memory in\n{text}"
    );
}

#[test]
fn a_copy_that_fails_part_way_leaves_nothing_behind() {
    use crate::source_tree::{Node, Tree};
    let root = tempfile::tempdir().expect("temp root");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let file = || {
        let permissions = std::fs::metadata(root.path()).unwrap().permissions();
        Node::File(b"a skill\n".to_vec(), permissions)
    };
    // The second file cannot be created, so the write stops part way.
    let tree = Tree {
        nodes: vec![
            (PathBuf::from("a"), Node::Dir),
            (PathBuf::from("a/SKILL.md"), file()),
            (PathBuf::from("a/SKILL.md"), file()),
        ],
        links: 0,
    };

    assert!(tree.write(&home.join("skill")).is_err());
    // A partial folder would read as an existing skill on the next run.
    let left: Vec<_> = std::fs::read_dir(&home).unwrap().flatten().collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

#[cfg(unix)]
#[test]
fn files_and_links_among_the_entries_do_not_fail_the_import() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(codex.join("memories")).unwrap();
    std::fs::create_dir_all(codex.join("skills/tidy")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(codex.join("memories/a.md"), "- Kept note.\n").unwrap();
    std::fs::write(codex.join("skills/tidy/SKILL.md"), "Tidy up.\n").unwrap();
    std::fs::write(codex.join("skills/README.md"), "Not a skill.\n").unwrap();
    for folder in ["memories", "skills"] {
        symlink(
            root.path().join("missing"),
            codex.join(folder).join("gone.md"),
        )
        .unwrap();
        symlink(&outside, codex.join(folder).join("dir.md")).unwrap();
    }

    let report = import_agent(&AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply: true,
    });
    let text = report.lines.join("\n");
    assert!(!report.failed, "{text}");
    for expected in [
        "skipped      memories/dir.md: it is a link, which this import does not follow",
        "skipped      memories/gone.md: it is a link, which this import does not follow",
        "skipped      skill dir.md: it is a link, which this import does not follow",
        "skipped      skill gone.md: it is a link, which this import does not follow",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }
    assert!(!text.contains("README.md"), "{text}");
    assert_eq!(
        std::fs::read_to_string(home.join("memories/MEMORY.md")).unwrap(),
        "Kept note."
    );
    assert!(home.join("skills/codex-imports/tidy/SKILL.md").is_file());
}

#[cfg(unix)]
#[test]
fn an_entry_that_cannot_be_looked_up_is_an_error_not_a_quiet_skip() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    std::fs::create_dir_all(codex.join("memories")).unwrap();
    std::fs::create_dir_all(codex.join("skills/shut")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(codex.join("memories/a.md"), "- A note.\n").unwrap();
    std::fs::write(codex.join("skills/shut/SKILL.md"), "shut\n").unwrap();
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    // Listable but not searchable: the names can be read, their files not looked up.
    mode(&codex.join("memories"), 0o400);
    mode(&codex.join("skills/shut"), 0o600);
    let unreadable = std::fs::symlink_metadata(codex.join("memories/a.md")).is_err();

    let report = import_agent(&AgentImportRequest {
        agent: SourceAgent::Codex,
        source: &codex,
        home: &home,
        apply: true,
    });
    mode(&codex.join("memories"), 0o755);
    mode(&codex.join("skills/shut"), 0o755);
    let text = report.lines.join("\n");
    assert!(
        !unreadable
            || (report.failed
                && text.contains("error        memories: could not read it: ")
                && text.contains("error        skills: could not read it: ")
                && !text.contains("no folder with a SKILL.md")),
        "{text}"
    );
}

#[test]
fn names_that_look_like_credentials_reach_neither_the_report_nor_the_home() {
    let root = tempfile::tempdir().expect("temp root");
    let codex = root.path().join(".codex");
    let home = root.path().join("home");
    for skill in ["ghp_fixtureKey07", "tidy", "clean"] {
        std::fs::create_dir_all(codex.join("skills").join(skill)).unwrap();
        std::fs::write(
            codex.join("skills").join(skill).join("SKILL.md"),
            "A skill.\n",
        )
        .unwrap();
    }
    std::fs::write(codex.join("skills/tidy/ghp_fixtureKey08.txt"), "plain\n").unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        codex.join("config.toml"),
        r#"
[mcp_servers.local]
command = "srv"
env = { ghp_fixtureKey05 = "on", MODE = "fast" }

[mcp_servers.remote]
url = "https://r.example/mcp"
bearer_token_env_var = "ghp_fixtureKey10"
http_headers = { ghp_fixtureKey06 = "v", X-Zone = "eu" }
env_http_headers = { ghp_fixtureKey09 = "REGION", X-Team = "ghp_fixtureKey11" }
"#,
    )
    .unwrap();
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
        "ghp_fixtureKey05",
        "ghp_fixtureKey06",
        "ghp_fixtureKey07",
        "ghp_fixtureKey08",
        "ghp_fixtureKey09",
        "ghp_fixtureKey10",
        "ghp_fixtureKey11",
    ] {
        assert!(!text.contains(planted), "{planted} in the report:\n{text}");
        assert!(!files.contains(planted), "{planted} in the home:\n{files}");
    }
    for expected in [
            "skipped      a skill: its folder name looks like a credential; add it yourself",
            "skipped      skill tidy: a file in it looks like it holds a credential",
            "imported     skill clean",
            "imported     MCP server local: srv\n",
            "imported     MCP server remote: https://r.example\n",
            "mcp_servers.local.env.<a name that looks like a credential>, mcp_servers.remote.bearer_token_env_var, mcp_servers.remote.env_http_headers.<a name that looks like a credential>, mcp_servers.remote.env_http_headers.X-Team, mcp_servers.remote.http_headers.<a name that looks like a credential>",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
    let config = hermes_config::load_user_config_file(&home.join("config.yaml")).unwrap();
    let remote = config
        .mcp_servers
        .iter()
        .find(|server| server.name == "remote")
        .expect("remote server");
    assert_eq!(remote.headers.keys().collect::<Vec<_>>(), vec!["X-Zone"]);
    let records = crate::mcp_config::load_mcp_config(&home.join("mcp_servers.json")).unwrap();
    let local = records.get("local").expect("local record");
    assert_eq!(local.env.keys().collect::<Vec<_>>(), vec!["MODE"]);
}
