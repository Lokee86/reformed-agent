use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
fn kill_process_tree(pid: u32) -> bool {
    use std::process::{Command, Stdio};

    #[cfg(unix)]
    let status = Command::new("kill")
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    #[cfg(windows)]
    let status = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    status.is_ok_and(|status| status.success())
}

#[cfg(test)]
struct PipeReader {
    handle: Option<std::thread::JoinHandle<()>>,
    done: std::sync::mpsc::Receiver<bool>,
    clean_eof: Option<bool>,
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

#[cfg(test)]
impl PipeReader {
    fn spawn<R: std::io::Read + Send + 'static>(mut pipe: R) -> Self {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer_buf = std::sync::Arc::clone(&buf);
        let handle = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            let clean = loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break true,
                    Ok(read) => writer_buf
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend_from_slice(&chunk[..read]),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break false,
                }
            };
            let _ = done_tx.send(clean);
        });
        Self {
            handle: Some(handle),
            done: done_rx,
            clean_eof: None,
            buf,
        }
    }

    fn wait_until(&mut self, deadline: std::time::Instant) -> bool {
        if let Some(clean) = self.clean_eof {
            return clean;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if let Ok(clean) = self.done.recv_timeout(remaining) {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            self.clean_eof = Some(clean);
            return clean;
        }
        false
    }

    fn finish_bounded(mut self, timeout: std::time::Duration) -> (Vec<u8>, bool) {
        let finished = self.wait_until(std::time::Instant::now() + timeout);
        let bytes = self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        (bytes, finished)
    }
}

#[cfg(test)]
fn collect_post_exit_output(
    status: std::process::ExitStatus,
    stdout: PipeReader,
    stderr: PipeReader,
    timeout: std::time::Duration,
) -> Result<std::process::Output, String> {
    let (stdout_bytes, stdout_ok) = stdout.finish_bounded(timeout);
    let (stderr_bytes, stderr_ok) = stderr.finish_bounded(timeout);
    if !stdout_ok || !stderr_ok {
        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(format!(
            "bounded test child pipes did not drain after exit ({status}):\n{stdout}\n{stderr}"
        ));
    }
    Ok(std::process::Output {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    })
}

#[cfg(test)]
pub(crate) fn run_command_bounded(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
) -> Result<std::process::Output, String> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    const POST_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bounded test child");
    let pid = child.id();
    let mut stdout = PipeReader::spawn(child.stdout.take().expect("piped stdout"));
    let mut stderr = PipeReader::spawn(child.stderr.take().expect("piped stderr"));

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll bounded test child") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = kill_process_tree(pid);
            let _ = child.kill();
            let status = child.wait().expect("reap timed-out test child");
            let (stdout_bytes, _) = stdout.finish_bounded(POST_EXIT_DRAIN_TIMEOUT);
            let (stderr_bytes, _) = stderr.finish_bounded(POST_EXIT_DRAIN_TIMEOUT);
            let stdout = String::from_utf8_lossy(&stdout_bytes);
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            return Err(format!(
                "bounded test child timed out after {timeout:?} ({status}):\n{stdout}\n{stderr}"
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let drain_deadline = Instant::now() + POST_EXIT_DRAIN_TIMEOUT;
    let drained = stdout.wait_until(drain_deadline) && stderr.wait_until(drain_deadline);
    if !drained {
        let _ = kill_process_tree(pid);
    }

    collect_post_exit_output(status, stdout, stderr, POST_EXIT_DRAIN_TIMEOUT)
}

const DEFAULT_HOME_DIR: &str = ".reformed-agent";
/// Same rule as `hermes_config::hermes_home`: upstream's `~/.hermes` is never
/// chosen implicitly.
pub(crate) fn default_hermes_home() -> PathBuf {
    if let Some(home) = env_var_path("HERMES_HOME") {
        return home;
    }
    if let Some(home) = env_var_path("REFORMED_AGENT_HOME") {
        return home;
    }
    user_home_dir().join(DEFAULT_HOME_DIR)
}

fn env_var_path(var: &str) -> Option<PathBuf> {
    std::env::var(var)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn user_home_dir() -> PathBuf {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|home| !home.is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

pub(crate) fn read_json_object(path: &Path) -> Map<String, Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Map::new();
    };
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

pub(crate) fn json_file_has_nonempty_string(path: &Path, keys: &[&str]) -> bool {
    let object = read_json_object(path);
    keys.iter().any(|key| {
        object
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    })
}

pub(crate) fn merge_and_write_owner_only(path: &Path, values: &Value) -> Result<(), String> {
    let incoming = values
        .as_object()
        .ok_or_else(|| "config must be a JSON object".to_string())?;
    let mut existing = read_json_object(path);
    merge_object_values(&mut existing, incoming);
    write_owner_only_atomic(path, &Value::Object(existing))
}

fn merge_object_values(existing: &mut Map<String, Value>, incoming: &Map<String, Value>) {
    for (key, value) in incoming {
        match (existing.get_mut(key), value) {
            (Some(Value::Object(existing_child)), Value::Object(incoming_child)) => {
                merge_object_values(existing_child, incoming_child);
            }
            _ => {
                existing.insert(key.clone(), value.clone());
            }
        }
    }
}

pub(crate) fn write_owner_only_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let mut raw = serde_json::to_vec_pretty(value).map_err(|e| format!("serialize config: {e}"))?;
    raw.push(b'\n');
    hermes_config::atomic_write_owner_only(path, &raw).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var(key).ok();
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn owner_only_atomic_write_creates_private_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("secret.json");

        write_owner_only_atomic(&path, &json!({"api_key": "secret"})).expect("write config");

        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(parsed["api_key"], "secret");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn owner_only_atomic_write_keeps_a_symlinked_config() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("dotfiles").join("honcho.json");
        fs::create_dir_all(real.parent().expect("parent")).expect("dotfiles dir");
        fs::write(&real, "{}").expect("seed");
        let link = tmp.path().join("honcho.json");
        std::os::unix::fs::symlink(&real, &link).expect("link");

        write_owner_only_atomic(&link, &json!({"api_key": "new"})).expect("write config");

        assert!(link.is_symlink(), "the config link was replaced");
        assert!(fs::read_to_string(&real).expect("read").contains("new"));
        let mode = fs::metadata(&real).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn owner_only_atomic_write_refuses_a_link_whose_target_folder_is_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // As a link into a file system that is not mounted leaves it.
        let missing = tmp.path().join("unmounted");
        let link = tmp.path().join("honcho.json");
        std::os::unix::fs::symlink(missing.join("honcho.json"), &link).expect("link");

        assert!(write_owner_only_atomic(&link, &json!({"api_key": "new"})).is_err());
        assert!(!missing.exists(), "the link's target folder was created");
    }

    #[test]
    fn default_home_matches_ultra_home_precedence() {
        let _guard = TEST_ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = EnvGuard::remove("HERMES_HOME");
        let _ultra = EnvGuard::remove("REFORMED_AGENT_HOME");
        let _userprofile = EnvGuard::remove("USERPROFILE");
        let _home_dir = EnvGuard::set("HOME", tmp.path());

        assert_eq!(default_hermes_home(), tmp.path().join(DEFAULT_HOME_DIR));

        let ultra_override = tmp.path().join("custom-ultra-home");
        let _ultra = EnvGuard::set("REFORMED_AGENT_HOME", &ultra_override);
        assert_eq!(default_hermes_home(), ultra_override);
    }

    #[test]
    fn default_home_never_adopts_upstream_hermes_home() {
        let _guard = TEST_ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = EnvGuard::remove("HERMES_HOME");
        let _ultra = EnvGuard::remove("REFORMED_AGENT_HOME");
        let _userprofile = EnvGuard::remove("USERPROFILE");
        let _home_dir = EnvGuard::set("HOME", tmp.path());
        std::fs::create_dir_all(tmp.path().join(".hermes")).expect("upstream home");

        assert_eq!(default_hermes_home(), tmp.path().join(DEFAULT_HOME_DIR));
    }

    /// The plugins must read their configs from the home the file tools'
    /// write rule protects and `hermes memory setup` writes.
    #[test]
    fn the_runtime_memory_home_is_the_configured_hermes_home() {
        let _guard = TEST_ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = EnvGuard::remove("HERMES_HOME");
        let _ultra = EnvGuard::remove("REFORMED_AGENT_HOME");
        let _userprofile = EnvGuard::set("USERPROFILE", tmp.path());
        let expected = tmp.path().join(DEFAULT_HOME_DIR);

        // Windows launched from a shell that sets no HOME.
        let _home_dir = EnvGuard::remove("HOME");
        assert_eq!(hermes_config::hermes_home(), expected);
        assert_eq!(PathBuf::from(crate::default_memory_home()), expected);

        let _home_dir = EnvGuard::set("HOME", "");
        assert_eq!(PathBuf::from(crate::default_memory_home()), expected);

        let padded = tmp.path().join("profile");
        let _home = EnvGuard::set("HERMES_HOME", format!("  {}  ", padded.display()));
        assert_eq!(hermes_config::hermes_home(), padded);
        assert_eq!(PathBuf::from(crate::default_memory_home()), padded);
    }

    #[test]
    fn bounded_command_timeout_kills_and_reaps_child() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "echo partial-stdout & ping -n 30 127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = std::process::Command::new("sh");
            c.args([
                "-c",
                "printf 'partial-stdout'; printf 'partial-stderr' >&2; sleep 30",
            ]);
            c
        };
        let started = std::time::Instant::now();
        let err = run_command_bounded(&mut cmd, std::time::Duration::from_millis(1500))
            .expect_err("hung child should time out");
        let elapsed = started.elapsed();
        assert!(err.contains("timed out"), "{err}");
        assert!(err.contains("partial-stdout"), "{err}");
        #[cfg(not(windows))]
        assert!(err.contains("partial-stderr"), "{err}");
        assert!(
            elapsed < std::time::Duration::from_secs(8),
            "bounded timeout took too long: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_process_tree_terminates_live_process_group() {
        use std::os::unix::process::CommandExt;

        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        let mut live_child = cmd.spawn().expect("spawn live child");

        assert!(kill_process_tree(live_child.id()));
        let status = live_child.wait().expect("reap killed child");
        assert!(!status.success(), "killed child should not succeed");
    }

    fn spawn_blocking_pipe(chunk: &'static [u8]) -> (PipeReader, std::sync::mpsc::Sender<()>) {
        struct BlockingAfterFirstRead {
            chunk: Option<&'static [u8]>,
            ready: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
        }

        impl std::io::Read for BlockingAfterFirstRead {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(bytes) = self.chunk.take() {
                    buf[..bytes.len()].copy_from_slice(bytes);
                    return Ok(bytes.len());
                }
                let _ = self.ready.send(());
                let _ = self.release.recv_timeout(std::time::Duration::from_secs(3));
                Ok(0)
            }
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let reader = PipeReader::spawn(BlockingAfterFirstRead {
            chunk: Some(chunk),
            ready: ready_tx,
            release: release_rx,
        });
        ready_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("first chunk recorded");
        (reader, release_tx)
    }

    #[test]
    fn pipe_reader_finish_bounded_returns_partial_output_without_blocking() {
        let (reader, release_tx) = spawn_blocking_pipe(b"partial");

        let started = std::time::Instant::now();
        let (bytes, finished) = reader.finish_bounded(std::time::Duration::from_millis(50));
        let elapsed = started.elapsed();
        let _ = release_tx.send(());

        assert_eq!(bytes, b"partial");
        assert!(!finished);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "bounded pipe finish took too long: {elapsed:?}"
        );
    }

    #[test]
    fn pipe_reader_retries_eintr_and_stops_on_other_errors() {
        struct ScriptedRead(std::collections::VecDeque<std::io::Result<&'static [u8]>>);

        impl std::io::Read for ScriptedRead {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.pop_front().unwrap_or(Ok(&[])) {
                    Ok(bytes) => {
                        buf[..bytes.len()].copy_from_slice(bytes);
                        Ok(bytes.len())
                    }
                    Err(err) => Err(err),
                }
            }
        }

        let reader = PipeReader::spawn(ScriptedRead(std::collections::VecDeque::from([
            Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
            Ok(&b"ok"[..]),
            Ok(&b""[..]),
        ])));
        assert_eq!(
            reader.finish_bounded(std::time::Duration::from_secs(2)),
            (b"ok".to_vec(), true)
        );

        let mut reader = PipeReader::spawn(ScriptedRead(std::collections::VecDeque::from([
            Ok(&b"before"[..]),
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
        ])));
        assert!(!reader.wait_until(std::time::Instant::now() + std::time::Duration::from_secs(2)));
        assert_eq!(
            reader.finish_bounded(std::time::Duration::from_secs(2)),
            (b"before".to_vec(), false)
        );
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;
        let broken = PipeReader::spawn(ScriptedRead(std::collections::VecDeque::from([
            Ok(&b"partial-broken"[..]),
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
        ])));
        let err = collect_post_exit_output(
            std::process::ExitStatus::from_raw(0),
            broken,
            PipeReader::spawn(&b"ok-err"[..]),
            std::time::Duration::from_secs(2),
        )
        .expect_err("terminal read error should return error");
        assert!(err.contains("partial-broken"), "{err}");
        assert!(err.contains("ok-err"), "{err}");
    }

    #[test]
    fn collect_post_exit_output_errors_when_either_pipe_fails_to_drain() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        let status = std::process::ExitStatus::from_raw(0);

        let (stdout, stdout_release) = spawn_blocking_pipe(b"partial-out");
        let stderr = PipeReader::spawn(&b"done-err"[..]);
        let err =
            collect_post_exit_output(status, stdout, stderr, std::time::Duration::from_millis(50))
                .expect_err("undrained stdout should return error");
        let _ = stdout_release.send(());
        assert!(err.contains("did not drain"), "{err}");
        assert!(err.contains("partial-out"), "{err}");
        assert!(err.contains("done-err"), "{err}");

        let stdout = PipeReader::spawn(&b"done-out"[..]);
        let (stderr, stderr_release) = spawn_blocking_pipe(b"partial-err");
        let err =
            collect_post_exit_output(status, stdout, stderr, std::time::Duration::from_millis(50))
                .expect_err("undrained stderr should return error");
        let _ = stderr_release.send(());
        assert!(err.contains("did not drain"), "{err}");
        assert!(err.contains("done-out"), "{err}");
        assert!(err.contains("partial-err"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_kills_descendant_holding_pipes_after_exit() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "printf 'hello'; sleep 30 &"]);
        let started = std::time::Instant::now();
        let output = run_command_bounded(&mut cmd, std::time::Duration::from_secs(5))
            .expect("child should exit and drain after killing descendant");
        let elapsed = started.elapsed();
        assert!(output.status.success(), "{:?}", output.status);
        assert_eq!(String::from_utf8_lossy(&output.stdout), "hello");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "post-exit drain took too long: {elapsed:?}"
        );
    }
}
