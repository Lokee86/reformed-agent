use super::*;

struct FailingReader;

impl std::io::Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("boom"))
    }
}

#[test]
fn read_chat_query_maps_stdin_read_failure_to_io_error() {
    let err = read_chat_query(Some("-".to_string()), FailingReader)
        .expect_err("a failing reader must produce an error");
    assert!(
        matches!(
            &err,
            hermes_core::AgentError::Io(msg)
                if msg.contains("Failed to read the query from standard input") && msg.contains("boom")
        ),
        "unexpected error variant: {err:?}"
    );
}

#[test]
fn read_chat_query_passes_through_non_dash_query() {
    let out = read_chat_query(Some("hello".to_string()), FailingReader).unwrap();
    assert_eq!(out.as_deref(), Some("hello"));
}

#[test]
fn query_file_preserves_the_prompt_and_decodes_utf8_text_files() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("my prompt.txt");
    std::fs::write(&file, b"\xef\xbb\xbf  first\r\nsecond\r").unwrap();
    assert_eq!(
        read_chat_query_file(&file, FailingReader).unwrap(),
        "  first\nsecond\n"
    );
    // Bytes that are not UTF-8, including UTF-16 with its byte-order mark, are refused.
    for bytes in [&b"second\xff\n"[..], b"\xff\xfe/\x00h\x00e\x00l\x00p\x00"] {
        std::fs::write(&file, bytes).unwrap();
        for source in [file.as_path(), std::path::Path::new("-")] {
            let err = read_chat_query_file(source, bytes).unwrap_err();
            assert!(
                matches!(&err, hermes_core::AgentError::Io(msg) if msg.contains("not UTF-8")),
                "{err:?}"
            );
        }
    }
    std::fs::write(&file, "-").unwrap();
    assert_eq!(read_chat_query_file(&file, FailingReader).unwrap(), "-");

    let stdin = std::path::Path::new("-");
    // A trailing separator still names a filesystem path.
    assert!(matches!(
        read_chat_query_file(std::path::Path::new("-/"), &b"from stdin"[..]),
        Err(hermes_core::AgentError::Io(_))
    ));
    assert_eq!(
        read_chat_query_file(stdin, &b"  from stdin\n"[..]).unwrap(),
        "  from stdin\n"
    );
    assert!(matches!(
        read_chat_query_file(stdin, FailingReader),
        Err(hermes_core::AgentError::Io(_))
    ));
    assert!(matches!(
        read_chat_query_file(stdin, &b" \t\n"[..]),
        Err(hermes_core::AgentError::Config(_))
    ));
}

#[test]
fn query_file_gives_the_same_prompt_from_a_file_and_from_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prompt.txt");
    let bytes = b"\xef\xbb\xbf/help\r\nmore\r";
    std::fs::write(&file, bytes).unwrap();
    let from_file = read_chat_query_file(&file, FailingReader).unwrap();
    let from_stdin = read_chat_query_file(std::path::Path::new("-"), &bytes[..]).unwrap();
    assert_eq!(from_file, "/help\nmore\n");
    assert_eq!(from_stdin, from_file);
    // A byte-order mark alone is an empty prompt by either route.
    std::fs::write(&file, b"\xef\xbb\xbf").unwrap();
    for source in [file.as_path(), std::path::Path::new("-")] {
        assert!(matches!(
            read_chat_query_file(source, &b"\xef\xbb\xbf"[..]),
            Err(hermes_core::AgentError::Config(_))
        ));
    }
}

#[test]
fn query_file_accepts_the_size_limit_and_refuses_one_byte_more() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.txt");
    let stdin = std::path::Path::new("-");
    let at_limit = vec![b'a'; MAX_QUERY_FILE_BYTES];
    std::fs::write(&file, &at_limit).unwrap();
    assert_eq!(
        read_chat_query_file(&file, FailingReader).unwrap().len(),
        MAX_QUERY_FILE_BYTES
    );
    assert_eq!(
        read_chat_query_file(stdin, &at_limit[..]).unwrap().len(),
        MAX_QUERY_FILE_BYTES
    );
    let over = vec![b'a'; MAX_QUERY_FILE_BYTES + 1];
    std::fs::write(&file, &over).unwrap();
    for source in [file.as_path(), stdin] {
        let err = read_chat_query_file(source, &over[..]).unwrap_err();
        assert!(
            matches!(&err, hermes_core::AgentError::Io(msg) if msg.contains("larger than")),
            "{err:?}"
        );
    }
}

#[test]
fn stdin_prompt_hint_is_printed_only_for_a_terminal() {
    let mut out = Vec::new();
    announce_stdin_prompt(false, &mut out);
    assert!(out.is_empty());
    announce_stdin_prompt(true, &mut out);
    let line = String::from_utf8(out).unwrap();
    assert!(
        line.starts_with("Reading the prompt from standard input"),
        "{line}"
    );
    assert!(
        line.contains(if cfg!(windows) { "Ctrl-Z" } else { "Ctrl-D" }),
        "{line}"
    );
    assert_eq!(line.lines().count(), 1);
}

#[test]
fn skills_extra_has_flag_matches_whole_words_only() {
    assert!(skills_extra_has_flag(Some("--remove --yes"), "--remove"));
    assert!(skills_extra_has_flag(Some("  -y  "), "-y"));
    assert!(!skills_extra_has_flag(Some("--removed"), "--remove"));
    assert!(!skills_extra_has_flag(None, "--sync"));
    assert!(!skills_extra_has_flag(Some(""), "--sync"));
}

#[test]
fn env_path_or_default_uses_default_when_unset() {
    let key = "HERMES_COVERAGE_GEN_SURELY_UNSET_KEY_8f3a2c";
    let default = std::path::PathBuf::from("/tmp/default-path-for-test");
    assert_eq!(env_path_or_default(key, default.clone()), default);
}

#[test]
fn env_path_or_default_uses_env_value_when_set() {
    let value = std::env::var("PATH").expect("PATH must be set");
    let trimmed = value.trim();
    assert!(!trimmed.is_empty());
    let default = std::path::PathBuf::from("/nonexistent-default");
    assert_eq!(
        env_path_or_default("PATH", default),
        std::path::PathBuf::from(trimmed)
    );
}

#[test]
fn repo_root_for_skill_sync_returns_non_empty_path() {
    let root = repo_root_for_skill_sync();
    assert!(!root.as_os_str().is_empty());
}

#[tokio::test]
async fn remediation_target_is_none_for_dynamic_selector() {
    assert!(query_mode_remediation_target("anthropic:dynamic")
        .await
        .is_none());
    assert!(query_mode_remediation_target("dynamic").await.is_none());
}

#[tokio::test]
async fn remediation_target_is_none_for_empty_model() {
    assert!(query_mode_remediation_target("").await.is_none());
}

fn action_blocked(action: &str, name: Option<&str>) -> bool {
    !skills_tier_bypass_enabled()
        && skills_action_blocked_by_tier(skills_execution_tier(), action, name)
}

#[tokio::test]
async fn handle_cli_skills_unknown_action_is_ok_unless_tier_blocks() {
    let action = "definitely-not-an-action";
    let blocked = action_blocked(action, None);
    let result = handle_cli_skills(Some(action.to_string()), None, None, false, false, false).await;
    assert_eq!(result.is_err(), blocked);
}

#[tokio::test]
async fn handle_cli_skills_search_without_query_prints_usage() {
    let blocked = action_blocked("search", None);
    let result =
        handle_cli_skills(Some("search".to_string()), None, None, false, false, false).await;
    assert_eq!(result.is_err(), blocked);
}

#[tokio::test]
async fn handle_cli_skills_reset_without_name_errors() {
    let blocked = action_blocked("reset", None);
    let err = handle_cli_skills(Some("reset".to_string()), None, None, false, false, false)
        .await
        .expect_err("reset without a name must fail");
    let msg = err.to_string();
    if blocked {
        assert!(msg.contains("blocked by skills tier"));
    } else {
        assert!(msg.contains("Missing skill name"));
    }
}

#[tokio::test]
async fn handle_cli_skills_uninstall_without_name_errors() {
    let blocked = action_blocked("uninstall", None);
    let err = handle_cli_skills(
        Some("uninstall".to_string()),
        None,
        None,
        false,
        false,
        false,
    )
    .await
    .expect_err("uninstall without a name must fail");
    let msg = err.to_string();
    if blocked {
        assert!(msg.contains("blocked by skills tier"));
    } else {
        assert!(msg.contains("Missing skill name"));
    }
}

#[tokio::test]
async fn handle_cli_skills_subscribe_without_source_errors() {
    let blocked = action_blocked("subscribe", None);
    let err = handle_cli_skills(
        Some("subscribe".to_string()),
        None,
        None,
        false,
        false,
        false,
    )
    .await
    .expect_err("subscribe without a source must fail");
    let msg = err.to_string();
    if blocked {
        assert!(msg.contains("blocked by skills tier"));
    } else {
        assert!(msg.contains("Missing source"));
    }
}

#[tokio::test]
async fn cli_skill_config_persists_values_and_reports_write_errors() {
    if !crate::isolated_test_profile::enter(
        "commands::coverage_gen_commands_command_cli_chat_skills::cli_skill_config_persists_values_and_reports_write_errors",
    ) {
        return;
    }
    std::env::set_var("HERMES_SKILLS_EXECUTION_TIER", "open");
    let config = |name: Option<&str>, key: Option<&str>| {
        handle_cli_skills(
            Some("config".into()),
            name.map(str::to_owned),
            key.map(str::to_owned),
            false,
            false,
            false,
        )
    };
    let missing_name = config(None, None).await.unwrap_err();
    assert!(matches!(
        missing_name,
        hermes_core::AgentError::Config(message) if message.contains("Missing skill name")
    ));

    let skills = hermes_config::hermes_home().join("skills");
    let dir = skills.join("fixture");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    config(Some("fixture"), None).await.unwrap();
    config(Some("fixture"), Some("query")).await.unwrap();
    assert!(!path.exists());

    config(Some("fixture"), Some("source=field-notes"))
        .await
        .unwrap();
    config(Some("fixture"), Some("query=bird=heron"))
        .await
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&original).unwrap(),
        serde_json::json!({"source": "field-notes", "query": "bird=heron"})
    );
    config(Some("fixture"), Some("query")).await.unwrap();
    config(Some("fixture"), Some("unknown")).await.unwrap();
    config(Some("fixture"), None).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);

    let blocked = skills.join("blocked").join("config.json");
    std::fs::create_dir_all(&blocked).unwrap();
    let error = config(Some("blocked"), None).await.unwrap_err();
    assert!(matches!(error, hermes_core::AgentError::Io(_)));
    let error = config(Some("blocked"), Some("query=bird"))
        .await
        .unwrap_err();
    assert!(matches!(error, hermes_core::AgentError::Io(_)));
    assert!(blocked.is_dir());
}

#[cfg(unix)]
#[tokio::test]
async fn skills_snapshot_round_trips_a_local_tree_and_reports_archive_errors() {
    if !crate::isolated_test_profile::enter(
        "commands::coverage_gen_commands_command_cli_chat_skills::skills_snapshot_round_trips_a_local_tree_and_reports_archive_errors",
    ) {
        return;
    }
    let snapshot = |action: Option<&str>, path: Option<&str>| {
        handle_cli_skills(
            Some("snapshot".into()),
            action.map(str::to_string),
            path.map(str::to_string),
            false,
            false,
            false,
        )
    };
    let home = hermes_config::hermes_home();
    let skills = home.join("skills");
    snapshot(None, None).await.unwrap();
    assert!(!skills.exists());

    let archive = home.join("fixture-skills.tar.gz");
    let archive_path = archive.to_str().unwrap();
    let nested = skills.join("fixture");
    std::fs::create_dir_all(&nested).unwrap();
    let content = b"# Fixture skill\n";
    std::fs::write(nested.join("SKILL.md"), content).unwrap();
    let missing_parent = home.join("missing-parent/fixture.tar.gz");
    let error = snapshot(Some("export"), missing_parent.to_str())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Failed to create archive"));
    snapshot(Some("export"), Some(archive_path)).await.unwrap();
    assert!(archive.is_file());
    std::fs::rename(&skills, home.join("before-import")).unwrap();

    let blocked = snapshot(Some("import"), Some(archive_path))
        .await
        .unwrap_err();
    assert!(blocked.to_string().contains("blocked by skills tier"));
    assert!(!skills.exists());
    std::env::set_var("HERMES_SKILLS_EXECUTION_TIER", "open");
    let missing = snapshot(Some("import"), None).await.unwrap_err();
    assert!(missing.to_string().contains("Missing snapshot path"));
    let absent_path = home.join("absent.tar.gz");
    let absent = snapshot(Some("import"), absent_path.to_str())
        .await
        .unwrap_err();
    assert!(absent.to_string().contains("Failed to open archive"));
    snapshot(Some("import"), Some(archive_path)).await.unwrap();
    assert_eq!(std::fs::read(nested.join("SKILL.md")).unwrap(), content);
    assert_eq!(
        std::fs::read(home.join("before-import/fixture/SKILL.md")).unwrap(),
        content
    );

    let invalid_path = home.join("invalid.tar.gz");
    std::fs::write(&invalid_path, "fixture is not an archive").unwrap();
    let invalid = snapshot(Some("import"), invalid_path.to_str())
        .await
        .unwrap_err();
    assert!(invalid.to_string().contains("Failed to extract archive"));
    assert_eq!(std::fs::read(nested.join("SKILL.md")).unwrap(), content);

    std::fs::remove_dir_all(&skills).unwrap();
    std::fs::write(&skills, "not a directory").unwrap();
    let export_err = snapshot(Some("export"), Some(archive_path))
        .await
        .unwrap_err();
    assert!(export_err.to_string().contains("Failed to archive"));
    let import_err = snapshot(Some("import"), Some(archive_path))
        .await
        .unwrap_err();
    assert!(import_err
        .to_string()
        .contains("Failed to create skills dir"));

    let missing_tap = handle_cli_skills(
        Some("tap".into()),
        Some("remove".into()),
        None,
        false,
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(missing_tap.to_string().contains("Missing tap URL"));
}
