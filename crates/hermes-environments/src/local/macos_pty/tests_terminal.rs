use super::*;
use crate::local::tests::{
    assert_wait_exited, clean_test_backend, started_session_id, wait_for_process_log,
};
use crate::LocalBackend;
use hermes_core::{AgentError, TerminalBackend};
use tempfile::tempdir;

fn spawn_stty_sync_child(slave: OwnedFd, script: &str) -> std::process::Child {
    use std::os::unix::process::CommandExt;

    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", script])
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    // SAFETY: `setsid`, `ioctl(TIOCSCTTY)` and `tcsetpgrp` are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            let sid = libc::setsid();
            if sid == -1
                || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as libc::c_ulong, 0) == -1
                || libc::tcsetpgrp(libc::STDIN_FILENO, sid) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().unwrap()
}

fn wait_for_file(path: &std::path::Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn assert_pid_gone(pid: libc::pid_t, context: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        // SAFETY: signal 0 probes process existence without delivering a signal.
        if unsafe { libc::kill(pid, 0) } == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{context} (pid {pid} still exists)"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn run_sync_stty_case(dir: &std::path::Path, suffix: &str, stty_args: &str) -> libc::termios {
    let (master, slave, _) = openpty_cloexec().unwrap();
    let mut initial = get_termios(slave.as_raw_fd()).unwrap();
    initial.c_lflag |= libc::ICANON | libc::ECHO | libc::ECHOE;
    set_termios(slave.as_raw_fd(), &initial).unwrap();
    let marker_a = dir.join(format!("stty_done_{suffix}"));
    let marker_b = dir.join(format!("release_{suffix}"));
    let script = format!(
        "cat >/dev/null; stty {stty_args}; : > '{}'; while [ ! -f '{}' ]; do sleep 0.01; done",
        marker_a.display(),
        marker_b.display()
    );
    let mut child = spawn_stty_sync_child(slave.try_clone().unwrap(), &script);
    send_silent_pty_eof_with_hook(master.as_fd(), slave.as_raw_fd(), None, || {
        wait_for_file(&marker_a);
    })
    .unwrap();
    let after = get_termios(slave.as_raw_fd()).unwrap();
    std::fs::write(&marker_b, b"go").unwrap();
    assert!(child.wait().unwrap().success());
    after
}

#[test]
fn send_silent_pty_eof_preserves_synchronized_child_termios_edits() {
    let dir = tempdir().unwrap();

    // Case 1: canonical non-echo attribute changes between VEOF and restore.
    let after1 = run_sync_stty_case(dir.path(), "1", "intr ^G -opost -isig");
    assert_eq!(after1.c_cc[libc::VINTR], 7, "VINTR ^G was overwritten");
    assert_eq!(after1.c_oflag & libc::OPOST, 0, "OPOST was overwritten");
    assert_eq!(after1.c_lflag & libc::ISIG, 0, "ISIG was overwritten");
    assert_ne!(after1.c_lflag & libc::ECHO, 0, "ECHO was not restored");

    // Case 2: child leaves canonical mode (`stty -icanon -echo`) between VEOF and restore.
    let after2 = run_sync_stty_case(dir.path(), "2", "-icanon -echo");
    assert_eq!(after2.c_lflag & libc::ICANON, 0, "ICANON was overwritten");
    assert_eq!(
        after2.c_lflag & libc::ECHO,
        0,
        "ECHO was forced on raw child"
    );

    // Case 3 (S9): canonical `stty -echoe` keeps ECHOE disabled whilst restoring ECHO.
    let after3 = run_sync_stty_case(dir.path(), "3", "-echoe");
    assert_ne!(after3.c_lflag & libc::ECHO, 0, "ECHO was not restored");
    assert_eq!(after3.c_lflag & libc::ECHOE, 0, "ECHOE was overwritten");
}

#[tokio::test]
async fn macos_pty_establishes_controlling_terminal_dev_tty_and_pgid() {
    let backend = clean_test_backend();

    let fg = backend
        .execute_command(
            "[ -t 0 ] && [ -t 1 ] && [ -t 2 ] && echo fg-isatty; echo fg-tty >/dev/tty; ps -o pid=,pgid=,tpgid= -p $$",
            Some(10),
            None,
            false,
            true,
        )
        .await
        .unwrap();
    assert_eq!(fg.exit_code, 0, "{fg:?}");
    assert!(fg.stdout.contains("fg-isatty"), "{fg:?}");
    assert!(fg.stdout.contains("fg-tty"), "{fg:?}");
    let fg_ids: Vec<i32> = fg
        .stdout
        .lines()
        .rev()
        .find_map(|line| {
            let nums: Vec<i32> = line
                .split_whitespace()
                .filter_map(|tok| tok.parse::<i32>().ok())
                .collect();
            (nums.len() == 3).then_some(nums)
        })
        .unwrap_or_else(|| panic!("missing ps output in {fg:?}"));
    assert_eq!(fg_ids[0], fg_ids[1], "{fg_ids:?}");
    assert_eq!(fg_ids[1], fg_ids[2], "{fg_ids:?}");

    let started = backend
        .execute_command(
            "exec </dev/null; [ -t 1 ] && echo bg-isatty; ps -o pid=,pgid=,tpgid= -p $$; echo bg-tty-ready >/dev/tty; IFS= read -r line </dev/tty; printf 'TTY_IN=%s\\n' \"$line\"",
            Some(10),
            None,
            true,
            true,
        )
        .await
        .unwrap();
    let session_id = started_session_id(&started);
    let pid: libc::pid_t = serde_json::from_str::<serde_json::Value>(&started.stdout).unwrap()
        ["pid"]
        .as_i64()
        .unwrap() as libc::pid_t;
    let log = wait_for_process_log(&backend, &session_id, "bg-tty-ready", "tty ready").await;
    let log_out = log["output"].as_str().unwrap_or_default();
    assert!(log_out.contains("bg-isatty"), "{log}");

    // SAFETY: `getsid` reads only process session metadata.
    let child_sid = unsafe { libc::getsid(pid) };
    // SAFETY: `getsid(0)` reads caller session id.
    let self_sid = unsafe { libc::getsid(0) };
    assert_eq!(child_sid, pid, "PTY child did not lead its own session");
    assert_ne!(child_sid, self_sid, "PTY child shared caller session");

    let bg_ids: Vec<i32> = log_out
        .lines()
        .find_map(|line| {
            let nums: Vec<i32> = line
                .split_whitespace()
                .filter_map(|tok| tok.parse::<i32>().ok())
                .collect();
            (nums.len() == 3 && nums[0] == pid).then_some(nums)
        })
        .unwrap_or_else(|| panic!("missing ps line for pid {pid} in {log}"));
    assert_eq!(bg_ids[0], bg_ids[1], "{bg_ids:?}");
    assert_eq!(bg_ids[1], bg_ids[2], "{bg_ids:?}");

    let write = backend
        .write_process_stdin(&session_id, "hello-dev-tty\n")
        .await
        .unwrap();
    assert_eq!(write["status"], "ok", "{write}");
    let waited = assert_wait_exited(&backend, &session_id, 10).await;
    assert!(
        waited["output"]
            .as_str()
            .unwrap_or_default()
            .contains("TTY_IN=hello-dev-tty"),
        "{waited}"
    );
}

fn read_pid_file(path: &std::path::Path) -> libc::pid_t {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn sleeping_grandchild_cmd(
    pid_file: &std::path::Path,
    ready_file: &std::path::Path,
    survived_file: &std::path::Path,
    tail: &str,
) -> String {
    format!(
        "sh -c 'trap \"\" TERM HUP; echo $$ > \"{}\"; : > \"{}\"; sleep 30; echo survived > \"{}\"' </dev/null >/dev/null 2>&1 & {tail}",
        pid_file.display(),
        ready_file.display(),
        survived_file.display()
    )
}

#[tokio::test]
async fn macos_pty_kill_and_timeout_terminate_grandchild() {
    let dir = tempdir().unwrap();
    let backend = clean_test_backend();

    let bg_pid_file = dir.path().join("bg.pid");
    let bg_ready_file = dir.path().join("bg.ready");
    let bg_survived_file = dir.path().join("bg.survived");
    let bg_cmd = sleeping_grandchild_cmd(
        &bg_pid_file,
        &bg_ready_file,
        &bg_survived_file,
        "echo bg-started; sleep 30",
    );
    let started = backend
        .execute_command(&bg_cmd, Some(10), None, true, true)
        .await
        .unwrap();
    let session_id = started_session_id(&started);
    wait_for_file(&bg_ready_file);
    let killed = backend.kill_process(&session_id).await.unwrap();
    assert_eq!(killed["status"], "killed", "{killed}");
    assert_pid_gone(
        read_pid_file(&bg_pid_file),
        "PTY grandchild survived kill_process",
    );
    assert!(!bg_survived_file.exists());

    let fg_pid_file = dir.path().join("fg.pid");
    let fg_ready_file = dir.path().join("fg.ready");
    let fg_survived_file = dir.path().join("fg.survived");
    let fg_cmd =
        sleeping_grandchild_cmd(&fg_pid_file, &fg_ready_file, &fg_survived_file, "sleep 30");
    let timed_out = backend
        .execute_command(&fg_cmd, Some(2), None, false, true)
        .await;
    assert!(
        matches!(timed_out, Err(AgentError::Timeout(_))),
        "{timed_out:?}"
    );
    assert!(fg_ready_file.exists());
    assert_pid_gone(
        read_pid_file(&fg_pid_file),
        "PTY grandchild survived timeout",
    );
    assert!(!fg_survived_file.exists());
}

async fn await_optional_blocking_probe(probe: Option<&mut tokio::task::JoinHandle<()>>) {
    match probe {
        Some(handle) => {
            let _ = handle.await;
        }
        None => std::future::pending().await,
    }
}

async fn run_foreground_timeout_with_worker_probe(
    backend: &LocalBackend,
    cmd: &str,
    payload: &str,
    ready_file: &std::path::Path,
) -> Result<hermes_core::CommandOutput, AgentError> {
    let early_cutoff = tokio::time::Instant::now() + std::time::Duration::from_millis(1800);
    let mut exec_fut = Box::pin(backend.execute_command_with_stdin(
        cmd,
        Some(2),
        None,
        false,
        true,
        Some(payload),
    ));
    let mut probe: Option<tokio::task::JoinHandle<()>> = None;
    let mut probe_finished_after_deadline = false;
    let timed_out = loop {
        tokio::select! {
            res = &mut exec_fut => break res,
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)), if probe.is_none() && !probe_finished_after_deadline => {
                if ready_file.exists() {
                    probe = Some(tokio::task::spawn_blocking(|| {}));
                }
            }
            _ = await_optional_blocking_probe(probe.as_mut()) => {
                assert!(
                    tokio::time::Instant::now() >= early_cutoff,
                    "blocking worker became free before timeout — stdin write was not pending at timeout"
                );
                probe = None;
                probe_finished_after_deadline = true;
            }
        }
    };
    assert!(
        probe.is_some() || probe_finished_after_deadline,
        "child never started before timeout"
    );
    if let Some(handle) = probe.take() {
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("saturated PTY stdin timeout leaked tokio blocking worker")
            .unwrap();
    }
    timed_out
}

#[test]
fn macos_pty_foreground_timeout_aborts_saturated_stdin_write() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = tempdir().unwrap();
        let backend = clean_test_backend();
        let outer_pid_file = dir.path().join("fg_outer.pid");
        let pid_file = dir.path().join("fg_stdin.pid");
        let ready_file = dir.path().join("fg_stdin.ready");
        let survived_file = dir.path().join("fg_stdin.survived");
        let cmd = format!(
            "echo $$ > \"{}\"; {}",
            outer_pid_file.display(),
            sleeping_grandchild_cmd(&pid_file, &ready_file, &survived_file, "exec sleep 30")
        );
        let payload = "\n".repeat(128 * 1024);
        let start = std::time::Instant::now();
        let timed_out =
            run_foreground_timeout_with_worker_probe(&backend, &cmd, &payload, &ready_file).await;
        let elapsed = start.elapsed();

        assert!(
            matches!(timed_out, Err(AgentError::Timeout(_))),
            "{timed_out:?}"
        );
        assert!(elapsed < std::time::Duration::from_secs(10), "{elapsed:?}");
        assert_pid_gone(
            read_pid_file(&outer_pid_file),
            "PTY foreground child survived saturated stdin timeout",
        );
        assert_pid_gone(
            read_pid_file(&pid_file),
            "PTY grandchild survived saturated stdin timeout",
        );
        assert!(!survived_file.exists());
    });
}
