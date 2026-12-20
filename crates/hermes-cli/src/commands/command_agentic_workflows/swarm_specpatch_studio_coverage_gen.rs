use super::*;

#[test]
fn normalize_repo_relative_path_rejects_blank_and_quoted_empty() {
    if run_isolated("normalize_repo_relative_path_rejects_blank_and_quoted_empty") {
        return;
    }

    let root = std::path::Path::new("/tmp/some-repo-root");
    assert_eq!(normalize_repo_relative_path(root, "   "), None);
    assert_eq!(normalize_repo_relative_path(root, "\"\""), None);
    assert_eq!(normalize_repo_relative_path(root, "``,"), None);
    assert_eq!(
        normalize_repo_relative_path(root, "\"src/main.rs\""),
        Some("src/main.rs".to_string())
    );
}

#[test]
fn objective_runtime_ledger_path_is_under_hermes_home_alpha() {
    if run_isolated("objective_runtime_ledger_path_is_under_hermes_home_alpha") {
        return;
    }

    let path = objective_runtime_ledger_path();
    let home = hermes_config::hermes_home();
    assert!(path.starts_with(&home));
    assert!(path.ends_with(std::path::Path::new("alpha").join("objective_runtime_ledger.jsonl")));
    assert_eq!(
        path.file_name().and_then(|s| s.to_str()),
        Some("objective_runtime_ledger.jsonl")
    );
}

#[test]
fn read_replay_export_rows_missing_file_is_io_error() {
    if run_isolated("read_replay_export_rows_missing_file_is_io_error") {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does_not_exist.json");
    let err = read_replay_export_rows(&missing).unwrap_err();
    assert!(matches!(err, AgentError::Io(_)));
}

#[test]
fn read_replay_export_rows_invalid_json_is_config_error() {
    if run_isolated("read_replay_export_rows_invalid_json_is_config_error") {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("bad.json");
    std::fs::write(&path, "{ not json").unwrap();
    let err = read_replay_export_rows(&path).unwrap_err();
    assert!(matches!(err, AgentError::Config(_)));
}

#[test]
fn read_replay_export_rows_returns_rows_array() {
    if run_isolated("read_replay_export_rows_returns_rows_array") {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("export.json");
    std::fs::write(
        &path,
        r#"{"rows":[{"event_hash":"a"},{"event_hash":"b"},{"other":1}]}"#,
    )
    .unwrap();
    let rows = read_replay_export_rows(&path).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0].get("event_hash").and_then(|v| v.as_str()),
        Some("a")
    );
}

#[test]
fn read_replay_export_rows_without_rows_key_is_empty() {
    if run_isolated("read_replay_export_rows_without_rows_key_is_empty") {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("norows.json");
    std::fs::write(&path, r#"{"something":"else","rows":"not-an-array"}"#).unwrap();
    let rows = read_replay_export_rows(&path).unwrap();
    assert!(rows.is_empty());
}

#[test]
fn specpatch_block_reason_classifies_commands() {
    if run_isolated("specpatch_block_reason_classifies_commands") {
        return;
    }

    assert_eq!(
        specpatch_block_reason("sudo RM -RF / now"),
        Some("destructive command pattern")
    );
    assert_eq!(
        specpatch_block_reason("git reset --hard HEAD"),
        Some("history/destructive git command pattern")
    );
    assert_eq!(specpatch_block_reason("cargo test"), None);
}

#[test]
fn extract_marker_paths_finds_path_and_file_markers() {
    if run_isolated("extract_marker_paths_finds_path_and_file_markers") {
        return;
    }

    let found = extract_marker_paths("saw path=src/a.rs, and file=b.txt; done");
    assert_eq!(found, vec!["src/a.rs".to_string(), "b.txt".to_string()]);
    assert!(extract_marker_paths("nothing here").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn run_shell_capture_reports_exit_code_and_streams() {
    if run_isolated("run_shell_capture_reports_exit_code_and_streams") {
        return;
    }

    let (code, stdout, stderr) = run_shell_capture("echo hello_out; echo hello_err 1>&2; exit 3")
        .await
        .unwrap();
    assert_eq!(code, 3);
    assert!(stdout.ends_with("hello_out"), "stdout={stdout:?}");
    assert!(stderr.ends_with("hello_err"), "stderr={stderr:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn run_shell_capture_success_has_zero_exit() {
    if run_isolated("run_shell_capture_success_has_zero_exit") {
        return;
    }

    let (code, stdout, _stderr) = run_shell_capture("printf 'line1\\nline2\\n'")
        .await
        .unwrap();
    assert_eq!(code, 0);
    assert!(stdout.ends_with("line1\nline2"), "stdout={stdout:?}");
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

#[tokio::test]
async fn swarm_specpatch_heatmap_and_studio_cover_remaining_branches() {
    if run_isolated("swarm_specpatch_heatmap_and_studio_cover_remaining_branches") {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("HERMES_HOME", dir.path());
    std::env::set_var("HOME", dir.path());
    std::env::set_var("USERPROFILE", dir.path());
    std::env::set_current_dir(dir.path()).unwrap();

    let cli = <crate::cli::Cli as clap::Parser>::try_parse_from(["hermes"]).unwrap();
    let mut app = App::new(cli).await.unwrap();

    // /swarm run when quorum policy is OFF + without numeric pass_override + unknown subcommand
    let _ = set_quorum_policy(false, Some(3), Some(vec!["openai:gpt-4o".to_string()])).unwrap();
    assert!(handle_swarm_command(&mut app, &["status"]).await.is_ok());
    assert!(handle_swarm_command(&mut app, &["plan"]).await.is_ok());
    assert!(handle_swarm_command(&mut app, &["run", "sequential"])
        .await
        .is_ok());
    assert!(handle_swarm_command(&mut app, &["unknown"]).await.is_ok());

    // /specpatch empty, single-segment, blocked verify, blocked candidate, and history fallback
    app.input_history.clear();
    assert!(handle_specpatch_command(&mut app, &[]).await.is_ok());
    app.input_history.push("/other something".to_string());
    assert!(handle_specpatch_command(&mut app, &["echo ok"])
        .await
        .is_ok());
    assert!(handle_specpatch_command(&mut app, &["rm -rf / | echo ok"])
        .await
        .is_ok());
    assert!(
        handle_specpatch_command(&mut app, &["true | git reset --hard"])
            .await
            .is_ok()
    );

    // /heatmap in non-git dir (tracked==0, no args -> current_dir fallback), ledger line without evidence_files, message with content: None
    let ledger = objective_runtime_ledger_path();
    if let Some(parent) = ledger.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&ledger, "{}\n").unwrap();
    let mut empty_msg = hermes_core::Message::assistant("");
    empty_msg.content = None;
    app.messages.push(empty_msg);
    assert!(handle_heatmap_command(&mut app, &[]).await.is_ok());
    let dir_str = dir.path().display().to_string();
    assert!(handle_heatmap_command(&mut app, &[dir_str.as_str()])
        .await
        .is_ok());

    // /studio empty, non-replay, and unknown replay action
    assert!(handle_studio_command(&mut app, &[]).await.is_ok());
    assert!(handle_studio_command(&mut app, &["other"]).await.is_ok());
    assert!(handle_studio_command(&mut app, &["replay", "unknown"])
        .await
        .is_ok());
}
