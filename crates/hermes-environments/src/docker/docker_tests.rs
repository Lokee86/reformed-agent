use super::mount_guard_tests::SavedEnv;
use super::*;

#[test]
fn detects_docker_container_removed_or_stopped_messages() {
    let missing = CommandOutput {
        exit_code: 1,
        stdout: String::new(),
        stderr: "Error response from daemon: No such container: abc".to_string(),
    };
    assert!(output_indicates_container_gone(&missing));

    let stopped = CommandOutput {
        exit_code: 1,
        stdout: "Container abc is not running".to_string(),
        stderr: String::new(),
    };
    assert!(output_indicates_container_gone(&stopped));

    let normal_failure = CommandOutput {
        exit_code: 2,
        stdout: String::new(),
        stderr: "command not found".to_string(),
    };
    assert!(!output_indicates_container_gone(&normal_failure));

    let successful_text_match = CommandOutput {
        exit_code: 0,
        stdout: "No such container appeared in command output".to_string(),
        stderr: String::new(),
    };
    assert!(!output_indicates_container_gone(&successful_text_match));
}

#[test]
fn retry_after_missing_container_is_persistent_only() {
    let gone = CommandOutput {
        exit_code: 1,
        stdout: String::new(),
        stderr: "No such object: abc".to_string(),
    };
    let persistent = DockerBackend::new(
        None,
        Some("ubuntu:22.04".to_string()),
        false,
        false,
        None,
        None,
        None,
        true,
        None,
        Vec::new(),
        Vec::new(),
        30,
        1024,
    );
    assert!(persistent.should_recreate_after_exec_output(&gone));

    let ephemeral = DockerBackend::new(
        None,
        Some("ubuntu:22.04".to_string()),
        false,
        false,
        None,
        None,
        None,
        false,
        None,
        Vec::new(),
        Vec::new(),
        30,
        1024,
    );
    assert!(!ephemeral.should_recreate_after_exec_output(&gone));
    assert!(ephemeral
        .build_run_args("ubuntu:22.04")
        .iter()
        .any(|arg| arg == "--rm"));
}

#[test]
fn build_run_args_skips_cwd_mount_when_cwd_is_user_home() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let cwd = std::env::current_dir().unwrap();
    let _env = SavedEnv::set(&[("HOME", Some(&cwd)), ("USERPROFILE", Some(&cwd))]);

    let backend = DockerBackend::new(
        None,
        Some("ubuntu:22.04".to_string()),
        true,
        false,
        None,
        None,
        None,
        false,
        None,
        Vec::new(),
        Vec::new(),
        30,
        1024,
    );
    let args = backend.build_run_args("ubuntu:22.04");
    assert!(!args.windows(2).any(|w| w == ["-w", "/workspace"]));
}

#[tokio::test]
async fn container_probes_handle_spawn_error_and_timeout() {
    let mut missing = TokioCommand::new("hermes-nonexistent-docker-binary-xyz");
    assert!(
        !DockerBackend::container_is_gone_with(&mut missing, std::time::Duration::from_secs(5))
            .await
    );
    let mut missing_inspect = TokioCommand::new("hermes-nonexistent-docker-binary-xyz");
    assert!(DockerBackend::inspect_container_mounts_with(
        &mut missing_inspect,
        std::time::Duration::from_secs(5)
    )
    .await
    .is_none());

    #[cfg(unix)]
    let make_slow = || {
        let mut cmd = TokioCommand::new("sh");
        cmd.args(["-c", "sleep 5"]).kill_on_drop(true);
        cmd
    };
    #[cfg(windows)]
    let make_slow = || {
        let mut cmd = TokioCommand::new("cmd");
        cmd.args(["/C", "ping -n 6 127.0.0.1 >nul"])
            .kill_on_drop(true)
            .suppress_windows_console();
        cmd
    };
    assert!(
        !DockerBackend::container_is_gone_with(
            &mut make_slow(),
            std::time::Duration::from_millis(20)
        )
        .await
    );
    assert!(DockerBackend::inspect_container_mounts_with(
        &mut make_slow(),
        std::time::Duration::from_millis(20)
    )
    .await
    .is_none());
}
