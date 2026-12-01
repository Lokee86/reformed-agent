//! In PTY mode `script` runs the command in a session of its own, outside the
//! process group the backend ends. A timeout or `kill_process` must still end
//! a grandchild there that ignores the terminal's hangup (`nohup`).
#![cfg(target_os = "linux")]

use std::path::Path;
use std::time::{Duration, Instant};

use hermes_core::{AgentError, TerminalBackend};
use hermes_environments::LocalBackend;

/// Starts a `nohup` grandchild, records its pid in `pid_file`, then waits.
fn command(pid_file: &Path) -> String {
    format!(
        "nohup sleep 300 >/dev/null 2>&1 &\necho $! > '{}'\nsleep 60\n",
        pid_file.display()
    )
}

async fn recorded_pid(pid_file: &Path) -> libc::pid_t {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = std::fs::read_to_string(pid_file)
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "no pid in {}",
            pid_file.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether `pid` has ended (gone, or a zombie awaiting its reaper) within 3 s.
async fn ends(pid: libc::pid_t) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => return true,
            Ok(stat)
                if stat
                    .rsplit(')')
                    .next()
                    .unwrap_or("")
                    .trim_start()
                    .starts_with('Z') =>
            {
                return true
            }
            Ok(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    false
}

#[tokio::test]
async fn a_pty_timeout_ends_a_nohup_grandchild() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let backend = LocalBackend::default();
    let result = backend
        .execute_command(&command(&pid_file), Some(2), None, false, true)
        .await;
    assert!(matches!(result, Err(AgentError::Timeout(_))), "{result:?}");
    let pid = recorded_pid(&pid_file).await;
    assert!(ends(pid).await, "the nohup grandchild outlived the timeout");
}

/// A grandchild that starts a session of its own from inside the PTY
/// command's session is ended too.
#[tokio::test]
async fn a_pty_timeout_ends_a_grandchild_in_a_session_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let command = format!(
        "setsid sh -c 'echo $$ > \"$0\"; exec sleep 300' '{}' >/dev/null 2>&1 &\nsleep 60\n",
        pid_file.display()
    );
    let backend = LocalBackend::default();
    let result = backend
        .execute_command(&command, Some(2), None, false, true)
        .await;
    assert!(matches!(result, Err(AgentError::Timeout(_))), "{result:?}");
    let pid = recorded_pid(&pid_file).await;
    assert!(
        ends(pid).await,
        "the setsid grandchild outlived the timeout"
    );
}

#[tokio::test]
async fn kill_process_ends_a_pty_sessions_nohup_grandchild() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let backend = LocalBackend::default();
    let started = backend
        .execute_command(&command(&pid_file), Some(10), None, true, true)
        .await
        .unwrap();
    let started: serde_json::Value = serde_json::from_str(&started.stdout).unwrap();
    let session_id = started["session_id"].as_str().unwrap();
    let pid = recorded_pid(&pid_file).await;
    let killed = backend.kill_process(session_id).await.unwrap();
    assert_eq!(killed["status"], "killed", "{killed}");
    assert!(
        ends(pid).await,
        "the nohup grandchild outlived kill_process"
    );
}
