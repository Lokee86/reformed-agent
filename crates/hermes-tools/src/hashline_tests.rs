use super::*;

#[test]
fn format_and_apply_single_line_lf_preserves_trailing_newline() {
    let src = "fn configure() {\n    let enabled = true;\n    initialize(enabled);\n}\n";
    let view = format_hashline_view(src);
    assert_eq!(view.line_count, 4);
    assert_eq!(view.file_revision, file_revision(src.as_bytes()));
    let h2 = line_hash("    let enabled = true;");
    assert!(view
        .rendered
        .contains(&format!("L2:{h2}|     let enabled = true;")));

    let edited = apply_hashline_edit(
        src,
        &HashlineEdit {
            file_revision: view.file_revision,
            start: format!("L2:{h2}"),
            end: format!("L2:{h2}"),
            replacement_lines: vec!["    let enabled = false;".to_string()],
        },
    )
    .expect("valid hashline edit must succeed");
    assert_eq!(
        edited,
        "fn configure() {\n    let enabled = false;\n    initialize(enabled);\n}\n"
    );
}

#[test]
fn preserves_crlf_and_no_trailing_newline() {
    let src = "alpha\r\nbeta\r\ngamma";
    let view = format_hashline_view(src);
    assert_eq!(view.line_count, 3);
    let h1 = line_hash("alpha");
    let h2 = line_hash("beta");
    let edited = apply_hashline_edit(
        src,
        &HashlineEdit {
            file_revision: view.file_revision,
            start: format!("L1:{h1}"),
            end: format!("L2:{h2}"),
            replacement_lines: vec!["ONE\r\n".to_string(), "TWO\n".to_string()],
        },
    )
    .expect("CRLF range replacement must succeed");
    assert_eq!(edited, "ONE\r\nTWO\r\ngamma");
}

#[test]
fn deleting_all_lines_yields_empty_string() {
    let src = "only line\n";
    let view = format_hashline_view(src);
    let h1 = line_hash("only line");
    let edited = apply_hashline_edit(
        src,
        &HashlineEdit {
            file_revision: view.file_revision,
            start: format!("L1:{h1}"),
            end: format!("L1:{h1}"),
            replacement_lines: vec![],
        },
    )
    .unwrap();
    assert_eq!(edited, "");
}

#[test]
fn empty_file_view_and_error_cases() {
    let empty = format_hashline_view("");
    assert_eq!(empty.line_count, 0);
    assert_eq!(empty.rendered, "");

    let stale = apply_hashline_edit(
        "hello\n",
        &HashlineEdit {
            file_revision: "0".repeat(64),
            start: format!("L1:{}", line_hash("hello")),
            end: format!("L1:{}", line_hash("hello")),
            replacement_lines: vec!["world".to_string()],
        },
    )
    .unwrap_err();
    assert!(matches!(stale, HashlineError::StaleRevision { .. }));
    assert!(stale.to_string().contains("stale file_revision"));

    for bad in [
        "1:abcd", "Labcd", "L0:abcd", "L1:ABC1", "L1:abc", "L1:abcde", "L1:zzzz",
    ] {
        let err = parse_anchor(bad).unwrap_err();
        assert!(matches!(err, HashlineError::InvalidAnchor(_)), "bad={bad}");
        assert!(err.to_string().contains("invalid hashline anchor"));
    }

    let rev = file_revision(b"a\nb\n");
    let ha = line_hash("a");
    let hb = line_hash("b");

    let rev_range = apply_hashline_edit(
        "a\nb\n",
        &HashlineEdit {
            file_revision: rev.clone(),
            start: format!("L2:{hb}"),
            end: format!("L1:{ha}"),
            replacement_lines: vec![],
        },
    )
    .unwrap_err();
    assert!(matches!(rev_range, HashlineError::InvalidRange { .. }));
    assert!(rev_range.to_string().contains("invalid line range"));

    let oob = apply_hashline_edit(
        "a\nb\n",
        &HashlineEdit {
            file_revision: rev.clone(),
            start: format!("L1:{ha}"),
            end: "L3:0000".to_string(),
            replacement_lines: vec![],
        },
    )
    .unwrap_err();
    assert!(matches!(oob, HashlineError::InvalidRange { .. }));

    let bad_start = apply_hashline_edit(
        "a\nb\n",
        &HashlineEdit {
            file_revision: rev.clone(),
            start: "L1:0000".to_string(),
            end: format!("L2:{hb}"),
            replacement_lines: vec![],
        },
    )
    .unwrap_err();
    assert!(matches!(
        bad_start,
        HashlineError::HashMismatch { line: 1, .. }
    ));
    assert!(bad_start.to_string().contains("hash mismatch at L1"));

    let bad_end = apply_hashline_edit(
        "a\nb\n",
        &HashlineEdit {
            file_revision: rev,
            start: format!("L1:{ha}"),
            end: "L2:0000".to_string(),
            replacement_lines: vec![],
        },
    )
    .unwrap_err();
    assert!(matches!(
        bad_end,
        HashlineError::HashMismatch { line: 2, .. }
    ));

    assert!(HashlineError::Disabled.to_string().contains("disabled"));
}

#[tokio::test]
async fn hashline_tool_bridge_enforces_opt_in_and_applies_edits() {
    use crate::tools::file::{PatchHandler, ReadFileHandler};
    use hermes_core::ToolHandler;
    use serde_json::json;
    use std::sync::Arc;

    assert_eq!(
        parse_addressing_mode(&json!({"addressing": "hashline"})).unwrap(),
        AddressingMode::Hashline
    );
    assert_eq!(
        parse_addressing_mode(&json!({"addressing": "HASHLINE"})).unwrap(),
        AddressingMode::Hashline
    );
    assert_eq!(
        parse_addressing_mode(&json!({})).unwrap(),
        AddressingMode::Default
    );

    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("sample.txt");
    std::fs::write(&file_path, "hello\nworld\n").unwrap();
    let path_str = file_path.to_string_lossy().into_owned();
    let backend = Arc::new(hermes_environments::LocalBackend::new(30, 100_000));

    // ReadFileHandler / PatchHandler default to disabled and fail closed.
    let read_handler = ReadFileHandler::new(backend);
    let patch_handler =
        PatchHandler::new(Arc::new(crate::backends::file::LocalPatchBackend::new()));
    let handler_read_err = read_handler
        .execute(json!({"path": path_str, "addressing": "hashline"}))
        .await
        .unwrap_err();
    assert!(handler_read_err.to_string().contains("disabled"));
    let handler_patch_err = patch_handler
        .execute(json!({"path": path_str, "addressing": "hashline"}))
        .await
        .unwrap_err();
    assert!(handler_patch_err.to_string().contains("disabled"));

    // execute_hashline_read: disabled, non-local, missing file, oversized, valid.
    let disabled_read = execute_hashline_read(&path_str, "sample.txt", true, false, 1024)
        .await
        .unwrap_err();
    assert!(disabled_read.to_string().contains("disabled"));

    let remote_read = execute_hashline_read(&path_str, "sample.txt", false, true, 1024)
        .await
        .unwrap_err();
    assert!(remote_read.to_string().contains("local backend"));

    let missing_path = tmp
        .path()
        .join("missing.txt")
        .to_string_lossy()
        .into_owned();
    assert!(
        execute_hashline_read(&missing_path, "missing.txt", true, true, 1024)
            .await
            .is_err()
    );

    let too_large = execute_hashline_read(&path_str, "sample.txt", true, true, 4)
        .await
        .unwrap_err();
    assert!(too_large.to_string().contains("safety limit"));

    let rendered = execute_hashline_read(&path_str, "sample.txt", true, true, 1024)
        .await
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(parsed["addressing"], "hashline");
    assert_eq!(parsed["line_count"], 2);
    let rev = parsed["file_revision"].as_str().unwrap().to_string();

    // Disabled & non-local patch fail closed.
    let err = execute_hashline_patch(&json!({"path": path_str}), true, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disabled"));
    let remote_patch = execute_hashline_patch(&json!({"path": path_str}), false, true)
        .await
        .unwrap_err();
    assert!(remote_patch.to_string().contains("local backend"));

    // Missing params fail cleanly.
    assert!(execute_hashline_patch(&json!({}), true, true)
        .await
        .is_err());
    assert!(parse_hashline_edit(&json!({})).is_err());
    assert!(parse_hashline_edit(&json!({
        "file_revision": rev,
        "start": "L1:0000",
        "end": "L1:0000",
        "replacement_lines": [123]
    }))
    .is_err());

    // Missing file fails cleanly.
    let h1 = line_hash("hello");
    assert!(execute_hashline_patch(
        &json!({
            "path": missing_path,
            "file_revision": rev,
            "start": format!("L1:{h1}"),
            "end": format!("L1:{h1}"),
            "replacement_lines": ["hi"]
        }),
        true,
        true,
    )
    .await
    .is_err());

    // Valid patch succeeds and updates file revision.
    let reply = execute_hashline_patch(
        &json!({
            "path": path_str,
            "file_revision": rev,
            "start": format!("L1:{h1}"),
            "end": format!("L1:{h1}"),
            "replacement_lines": ["greetings"]
        }),
        true,
        true,
    )
    .await
    .unwrap();
    let reply_json: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply_json["status"], "ok");
    let updated = std::fs::read_to_string(&file_path).unwrap();
    assert_eq!(updated, "greetings\nworld\n");
    assert_eq!(
        reply_json["file_revision"],
        file_revision(updated.as_bytes())
    );

    // Reject unknown/non-string addressing modes and conflicting V4A/replace params.
    assert_eq!(
        parse_addressing_mode(&json!({})).unwrap(),
        AddressingMode::Default
    );
    assert_eq!(
        parse_addressing_mode(&json!({"addressing": "default"})).unwrap(),
        AddressingMode::Default
    );
    assert_eq!(
        parse_addressing_mode(&json!({"addressing": "hashline"})).unwrap(),
        AddressingMode::Hashline
    );
    assert!(parse_addressing_mode(&json!({"addressing": "bogus"})).is_err());
    assert!(parse_addressing_mode(&json!({"addressing": ""})).is_err());
    assert!(parse_addressing_mode(&json!({"addressing": null})).is_err());
    assert!(parse_addressing_mode(&json!({"addressing": 42})).is_err());
    assert!(reject_conflicting_patch_params(&json!({"patch": "*** Begin Patch"})).is_err());
    assert!(reject_conflicting_patch_params(&json!({"old_string": "a"})).is_err());

    // Reject mixed CRLF/LF endings and embedded newlines in replacement_lines.
    let mixed = "alpha\r\nbeta\ngamma\n";
    let mixed_edit = HashlineEdit {
        file_revision: file_revision(mixed.as_bytes()),
        start: format!("L1:{}", line_hash("alpha")),
        end: format!("L1:{}", line_hash("alpha")),
        replacement_lines: vec!["ALPHA".into()],
    };
    assert_eq!(
        apply_hashline_edit(mixed, &mixed_edit).unwrap_err(),
        HashlineError::MixedLineEndings
    );
    assert!(HashlineError::MixedLineEndings
        .to_string()
        .contains("mixes CRLF and LF"));
    let embedded_edit = HashlineEdit {
        file_revision: file_revision(b"one\ntwo\n"),
        start: format!("L1:{}", line_hash("one")),
        end: format!("L1:{}", line_hash("one")),
        replacement_lines: vec!["a\nb".into()],
    };
    assert_eq!(
        apply_hashline_edit("one\ntwo\n", &embedded_edit).unwrap_err(),
        HashlineError::EmbeddedNewlineInReplacement
    );
    assert!(HashlineError::EmbeddedNewlineInReplacement
        .to_string()
        .contains("embedded newlines"));

    // Directory and oversized output are refused fail-closed.
    assert!(execute_hashline_read(
        tmp.path().to_str().unwrap(),
        tmp.path().to_str().unwrap(),
        true,
        true,
        1024,
    )
    .await
    .is_err());
    let rev2 = file_revision(updated.as_bytes());
    let big_line = "x".repeat(MAX_HASHLINE_PATCH_BYTES + 16);
    assert!(execute_hashline_patch(
        &json!({
            "path": path_str,
            "file_revision": rev2,
            "start": format!("L1:{}", line_hash("greetings")),
            "end": format!("L1:{}", line_hash("greetings")),
            "replacement_lines": [big_line]
        }),
        true,
        true,
    )
    .await
    .unwrap_err()
    .to_string()
    .contains("limit"));
    // Excessive replacement_lines cardinality is rejected before reserving vector capacity.
    let too_many_lines = vec![json!(""); MAX_HASHLINE_PATCH_BYTES / 2 + 1];
    assert!(parse_hashline_edit(&json!({
        "file_revision": rev2,
        "start": format!("L1:{}", line_hash("greetings")),
        "end": format!("L1:{}", line_hash("greetings")),
        "replacement_lines": too_many_lines
    }))
    .unwrap_err()
    .to_string()
    .contains("budget"));

    // Cover projected output limit, missing edit fields, size cap, invalid UTF-8, symlinks,
    // default trait methods (TerminalBackend/PatchBackend::is_local_backend), and enabled ReadFileHandler.
    assert!(io_exec_err("open", "x", "boom")
        .to_string()
        .contains("Failed to open"));
    let near_limit = format!("{}\n", "a".repeat(MAX_HASHLINE_PATCH_BYTES - 10));
    let nl_rev = file_revision(near_limit.as_bytes());
    let nl_h = line_hash(&"a".repeat(MAX_HASHLINE_PATCH_BYTES - 10));
    assert!(apply_hashline_edit(
        &near_limit,
        &HashlineEdit {
            file_revision: nl_rev,
            start: format!("L1:{nl_h}"),
            end: format!("L1:{nl_h}"),
            replacement_lines: vec!["b".repeat(MAX_HASHLINE_PATCH_BYTES + 1)],
        },
    )
    .unwrap_err()
    .to_string()
    .contains("projected output size"));
    assert!(parse_hashline_edit(&json!({"replacement_lines": []}))
        .unwrap_err()
        .to_string()
        .contains("Missing 'file_revision'"));
    assert!(
        read_regular_file_bounded_no_follow(&file_path, "sample.txt", 2)
            .unwrap_err()
            .to_string()
            .contains("size limit")
    );
    assert!(read_opened_regular_file_bounded(
        std::fs::File::open(&file_path).unwrap(),
        "sample.txt",
        2,
    )
    .unwrap_err()
    .to_string()
    .contains("size limit"));
    #[cfg(unix)]
    assert!(
        read_opened_regular_file_bounded(std::fs::File::open(tmp.path()).unwrap(), "dir", 64,)
            .unwrap_err()
            .to_string()
            .contains("requires a regular file")
    );
    let bad_utf8 = tmp.path().join("bad.bin");
    std::fs::write(&bad_utf8, [0xffu8, 0xfe]).unwrap();
    assert!(
        read_regular_file_bounded_no_follow(&bad_utf8, "bad.bin", 64)
            .unwrap_err()
            .to_string()
            .contains("UTF-8")
    );
    #[cfg(unix)]
    {
        let link_path = tmp.path().join("link.txt");
        std::os::unix::fs::symlink(&file_path, &link_path).unwrap();
        assert!(
            read_regular_file_bounded_no_follow(&link_path, "link.txt", 1024)
                .unwrap_err()
                .to_string()
                .contains("symlink")
        );
    }

    struct DummyRemoteTerminal;
    #[async_trait::async_trait]
    impl hermes_core::TerminalBackend for DummyRemoteTerminal {
        async fn execute_command(
            &self,
            _: &str,
            _: Option<u64>,
            _: Option<&str>,
            _: bool,
            _: bool,
        ) -> Result<hermes_core::CommandOutput, hermes_core::AgentError> {
            Ok(hermes_core::CommandOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
        async fn read_file(
            &self,
            _: &str,
            _: Option<u64>,
            _: Option<u64>,
        ) -> Result<String, hermes_core::AgentError> {
            Ok(String::new())
        }
        async fn write_file(&self, _: &str, _: &str) -> Result<(), hermes_core::AgentError> {
            Ok(())
        }
        async fn file_exists(&self, _: &str) -> Result<bool, hermes_core::AgentError> {
            Ok(false)
        }
    }
    struct DummyRemotePatch;
    #[async_trait::async_trait]
    impl crate::tools::file::PatchBackend for DummyRemotePatch {
        async fn patch_file(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: bool,
        ) -> Result<String, hermes_core::ToolError> {
            Ok(String::new())
        }
    }
    assert!(!hermes_core::TerminalBackend::is_local_backend(
        &DummyRemoteTerminal
    ));
    assert!(hermes_core::TerminalBackend::execute_command(
        &DummyRemoteTerminal,
        "",
        None,
        None,
        false,
        false
    )
    .await
    .is_ok());
    assert!(
        hermes_core::TerminalBackend::read_file(&DummyRemoteTerminal, "", None, None)
            .await
            .is_ok()
    );
    assert!(
        hermes_core::TerminalBackend::write_file(&DummyRemoteTerminal, "", "")
            .await
            .is_ok()
    );
    assert!(
        !hermes_core::TerminalBackend::file_exists(&DummyRemoteTerminal, "")
            .await
            .unwrap()
    );
    assert!(!crate::tools::file::PatchBackend::is_local_backend(
        &DummyRemotePatch
    ));
    assert!(
        crate::tools::file::PatchBackend::patch_file(&DummyRemotePatch, "", "", "", false)
            .await
            .is_ok()
    );

    let ok_read = ReadFileHandler::execute_hashline_preflight_read(&path_str, true, true).await;
    let dir_read =
        ReadFileHandler::execute_hashline_preflight_read(tmp.path().to_str().unwrap(), true, true)
            .await;
    assert!(ok_read.unwrap().contains("\"addressing\":\"hashline\""));
    assert!(dir_read.unwrap_err().to_string().contains("regular file"));
}

#[cfg(windows)]
#[test]
fn windows_reparse_point_symlink_is_rejected() {
    use std::os::windows::fs::OpenOptionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("target.txt");
    std::fs::write(&file_path, "hello\n").unwrap();
    let link_path = tmp.path().join("link.txt");
    if let Err(err) = std::os::windows::fs::symlink_file(&file_path, &link_path) {
        assert!(
            err.raw_os_error() == Some(1314) && std::env::var_os("CI").is_none(),
            "symlink_file failed: {err}"
        );
        return;
    }
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x0020_0000)
        .open(&link_path)
        .unwrap();
    assert!(read_opened_regular_file_bounded(opened, "link.txt", 1024)
        .unwrap_err()
        .to_string()
        .contains("reparse point"));
}
