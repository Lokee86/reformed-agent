//! Environment helper shared by this crate's tests.

/// Take this after the managed gateway lock and before creating any environment guards.
pub(crate) fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs `check` with `vars` set (None removes one), under the shared
/// environment lock, then restores them.
pub(crate) fn with_env<T>(
    vars: &[(&str, Option<&std::path::Path>)],
    check: impl FnOnce() -> T,
) -> T {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let _terminal = lock_env();
    let saved: Vec<_> = vars
        .iter()
        .map(|(key, _)| (*key, std::env::var_os(key)))
        .collect();
    for (key, value) in vars {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check));
    for (key, value) in saved.into_iter().rev() {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

pub(crate) const ISOLATED_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const READER_CLEANUP_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

struct PipeReader {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
    handle: std::thread::JoinHandle<std::io::Result<()>>,
}

impl PipeReader {
    fn spawn(mut reader: impl std::io::Read + Send + 'static) -> Self {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let shared = std::sync::Arc::clone(&buf);
        let (done_tx, done) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            let res = loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break Ok(()),
                    Ok(n) => shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => break Err(err),
                }
            };
            let _ = done_tx.send(());
            res
        });
        Self { buf, done, handle }
    }

    fn wait_until(&self, deadline: std::time::Instant) -> bool {
        self.done
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .is_ok()
    }

    fn finish_bounded(self, grace: std::time::Duration) -> std::io::Result<Vec<u8>> {
        if !matches!(
            self.done.recv_timeout(grace),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            self.handle.join().expect("pipe reader thread")?;
        }
        Ok(self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }
}

fn kill_process_tree(child: &mut std::process::Child) -> bool {
    let pid = child.id();
    #[cfg(unix)]
    let killed = std::process::Command::new("kill")
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    #[cfg(windows)]
    let killed = std::process::Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    #[cfg(not(any(unix, windows)))]
    let killed = false;
    let _ = child.kill();
    let _ = child.wait();
    killed
}

/// Runs `cmd` with piped stdout/stderr read concurrently and kills its process
/// group/tree if it exceeds `timeout`.
pub(crate) fn run_command_bounded(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let stdout_reader = PipeReader::spawn(child.stdout.take().expect("piped stdout"));
    let stderr_reader = PipeReader::spawn(child.stderr.take().expect("piped stderr"));

    struct ChildGuard<'a>(&'a mut std::process::Child, bool);
    impl Drop for ChildGuard<'_> {
        fn drop(&mut self) {
            if !self.1 {
                kill_process_tree(self.0);
            }
        }
    }

    let deadline = std::time::Instant::now() + timeout;
    let exited = {
        let mut guard = ChildGuard(&mut child, false);
        loop {
            if let Some(status) = guard.0.try_wait()? {
                guard.1 = true;
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };

    let timed_out_draining = exited.is_some()
        && !(stdout_reader.wait_until(deadline) && stderr_reader.wait_until(deadline));
    if timed_out_draining {
        kill_process_tree(&mut child);
    }

    let stdout_res = stdout_reader.finish_bounded(READER_CLEANUP_GRACE);
    let stderr_res = stderr_reader.finish_bounded(READER_CLEANUP_GRACE);
    let status = if timed_out_draining { None } else { exited };
    let stdout = stdout_res?;
    let stderr = stderr_res?;

    match status {
        Some(status) => Ok(std::process::Output {
            status,
            stdout,
            stderr,
        }),
        None => {
            let reason = if timed_out_draining {
                "subprocess output drain timed out"
            } else {
                "subprocess timed out"
            };
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "{reason} after {}ms\nstdout:\n{}\nstderr:\n{}",
                    timeout.as_millis(),
                    String::from_utf8_lossy(&stdout),
                    String::from_utf8_lossy(&stderr),
                ),
            ))
        }
    }
}

/// Re-runs one test alone in a bounded child test process with the isolation
/// marker set. Returns `true` in the parent once the child passed, and `false`
/// inside the child so the test body runs.
pub(crate) fn run_isolated_test(module: &str, test: &str) -> bool {
    if std::env::var_os("HERMES_COVERAGE_GEN_ISOLATED").is_some() {
        return false;
    }
    let path = format!("{module}::{test}");
    let name = path
        .split_once("::")
        .map_or(path.as_str(), |(_, rest)| rest);
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("test binary"));
    cmd.args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env("HERMES_COVERAGE_GEN_ISOLATED", "1");
    let out = run_command_bounded(&mut cmd, ISOLATED_TEST_TIMEOUT).expect("run the isolated test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "isolated test {name} failed:\n{stdout}\n{stderr}",
    );
    true
}

mod tests {
    use super::*;

    #[test]
    fn environment_recovers_after_a_panic() {
        if run_isolated_test(module_path!(), "environment_recovers_after_a_panic") {
            return;
        }
        let key = "HERMES_TEST_LOCK_RECOVERY";
        std::env::set_var(key, "original");
        let panic = std::panic::catch_unwind(|| {
            with_env(&[(key, None)], || {
                assert!(std::env::var_os(key).is_none());
                panic!("fixture panic");
            });
        })
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"fixture panic"));
        assert_eq!(std::env::var(key).unwrap(), "original");
        with_env(&[(key, None)], || assert!(std::env::var_os(key).is_none()));
        assert_eq!(std::env::var(key).unwrap(), "original");
    }

    #[test]
    fn run_command_bounded_kills_timed_out_child_and_captures_output() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", "echo bounded-out; echo bounded-err >&2; sleep 10"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("cmd");
            c.args([
                "/C",
                "echo bounded-out& echo bounded-err 1>&2& ping -n 11 127.0.0.1 >nul",
            ]);
            c
        };

        let err = run_command_bounded(&mut cmd, std::time::Duration::from_millis(250))
            .expect_err("sleeping child must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        let msg = err.to_string();
        assert!(
            msg.contains("bounded-out"),
            "missing stdout in error: {msg}"
        );
        assert!(
            msg.contains("bounded-err"),
            "missing stderr in error: {msg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_command_bounded_kills_post_exit_descendant_holding_pipes() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 5 &"]);
        let started = std::time::Instant::now();
        let err = run_command_bounded(&mut cmd, std::time::Duration::from_millis(500))
            .expect_err("descendant holding pipes must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("output drain timed out"),
            "expected post-exit drain timeout, got: {err}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(3));

        use std::os::unix::process::CommandExt;
        let mut live = std::process::Command::new("sleep");
        live.arg("30").process_group(0);
        let mut live_child = live.spawn().expect("spawn live group");
        assert!(kill_process_tree(&mut live_child));
    }

    #[test]
    fn pipe_reader_finish_bounded_returns_partial_output_without_blocking() {
        struct BlockingReader {
            step: u8,
            sent: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
        }

        impl std::io::Read for BlockingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.step {
                    0 => {
                        self.step = 1;
                        Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                    }
                    1 => {
                        self.step = 2;
                        let data = b"partial";
                        buf[..data.len()].copy_from_slice(data);
                        Ok(data.len())
                    }
                    _ => {
                        let _ = self.sent.send(());
                        let _ = self.release.recv_timeout(std::time::Duration::from_secs(2));
                        Ok(0)
                    }
                }
            }
        }

        struct FailingReader;
        impl std::io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "read failed",
                ))
            }
        }

        let (sent_tx, sent_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let reader = PipeReader::spawn(BlockingReader {
            step: 0,
            sent: sent_tx,
            release: release_rx,
        });
        sent_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("reader should store partial chunk");
        let started = std::time::Instant::now();
        let out = reader
            .finish_bounded(std::time::Duration::from_millis(50))
            .expect("bounded finish should return partial output");
        assert_eq!(out, b"partial");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        drop(release_tx);
        let _ = sent_rx.recv_timeout(std::time::Duration::from_secs(1));

        let err = PipeReader::spawn(FailingReader)
            .finish_bounded(std::time::Duration::from_secs(1))
            .expect_err("failing reader should propagate error");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }
}
