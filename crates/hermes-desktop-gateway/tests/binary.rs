//! The binary as an operator starts it: loopback only, a strong token, and the readiness
//! lines Hermes Desktop's launcher reads from standard output.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_hermes-desktop-gateway");
const TOKEN_ENV: &str = "HERMES_DASHBOARD_SESSION_TOKEN";

/// Waits up to 10 seconds for `child` to exit, killing it on timeout.
fn wait_exit(child: &mut Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs the binary, which must refuse and exit within 10 seconds (a binary that serves
/// instead fails the test rather than hanging it); returns its standard error.
fn refusal(args: &[&str], token: &OsStr) -> String {
    let mut child = Command::new(BIN)
        .args(args)
        .env(TOKEN_ENV, token)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = wait_exit(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        status.is_some_and(|s| !s.success()),
        "{args:?} was not refused: {stderr}"
    );
    stderr
}

#[test]
fn refuses_a_non_loopback_bind() {
    for host in ["0.0.0.0", "::", "192.0.2.1", "example.com"] {
        let stderr = refusal(
            &["--host", host, "--port", "0"],
            OsStr::new("0123456789abcdef0123456789abcdef"),
        );
        assert!(stderr.contains("loopback"), "{host}: {stderr}");
    }
}

#[test]
fn refuses_a_short_token() {
    let stderr = refusal(&["--port", "0"], OsStr::new("short"));
    assert!(stderr.contains("at least 32"), "{stderr}");

    // 16 characters, 48 bytes: the minimum counts characters.
    let stderr = refusal(&["--port", "0"], OsStr::new(&"\u{20ac}".repeat(16)));
    assert!(stderr.contains("at least 32"), "{stderr}");
}

/// A token that is set but not valid Unicode is refused, not silently replaced.
#[cfg(unix)]
#[test]
fn refuses_a_token_that_is_not_unicode() {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = vec![b'a'; 40];
    bytes[0] = 0xff;
    let stderr = refusal(&["--port", "0"], OsStr::from_bytes(&bytes));
    assert!(stderr.contains("not valid Unicode"), "{stderr}");
}

/// The binary, serving the profile at `home`.
fn serving(home: &tempfile::TempDir) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env("HERMES_HOME", home.path());
    cmd
}

/// Starts the binary, returns the port from its first readiness line, then stops it cleanly.
fn ready_port(token: Option<&str>) -> (u16, String) {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = serving(&home);
    cmd.args(["--port", "0", "--exit-when-stdin-closes"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match token {
        Some(t) => cmd.env(TOKEN_ENV, t),
        None => cmd.env_remove(TOKEN_ENV),
    };
    let mut child = cmd.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        let first = lines.next().and_then(Result::ok);
        let second = lines.next().and_then(Result::ok);
        let _ = tx.send((first, second));
    });
    let read = rx.recv_timeout(Duration::from_secs(10));
    drop(child.stdin.take());
    let status = wait_exit(&mut child);
    let _ = reader.join();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        status.is_some_and(|s| s.success()),
        "status={status:?}\n{stderr}"
    );
    let (first, second) = read.unwrap_or_else(|e| panic!("readiness timeout ({e}): {stderr}"));
    let first = first.unwrap_or_else(|| panic!("missing first readiness line: {stderr}"));
    let second = second.unwrap_or_else(|| panic!("missing second readiness line: {stderr}"));
    let port = first
        .strip_prefix("HERMES_BACKEND_READY port=")
        .unwrap_or_else(|| panic!("first line: {first}"))
        .parse()
        .unwrap();
    assert_eq!(second, format!("HERMES_DASHBOARD_READY port={port}"));
    (port, stderr)
}

#[test]
fn announces_the_bound_port_and_keeps_a_given_token_off_the_output() {
    let token = "0123456789abcdef0123456789abcdef-given";
    let (port, stderr) = ready_port(Some(token));
    assert_ne!(port, 0);
    assert!(!stderr.contains(token));
}

#[test]
fn without_a_token_it_makes_one_and_prints_it_once() {
    let (_, stderr) = ready_port(None);
    let printed: Vec<&str> = stderr
        .lines()
        .filter_map(|l| l.trim().strip_prefix("token: "))
        .collect();
    assert_eq!(printed.len(), 1, "{stderr}");
    let token = printed[0];
    assert!(token.len() >= 32 && token.chars().all(|c| c.is_ascii_hexdigit()));
}

/// A launcher that dies without stopping the gateway (killed, or crashed) closes the pipes it
/// gave as standard input, output and error, so the token-bearing port does not outlive it
/// and the gateway still exits with status 0 without panicking on a broken stderr pipe, even
/// while a keep-alive HTTP connection stays open.
#[test]
fn stops_when_its_launchers_stdin_pipe_closes() {
    let home = tempfile::tempdir().unwrap();
    let mut child = serving(&home)
        .args(["--port", "0", "--exit-when-stdin-closes"])
        .env(TOKEN_ENV, "0123456789abcdef0123456789abcdef-given")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    let second = lines.next().unwrap().unwrap();
    let port: u16 = first
        .strip_prefix("HERMES_BACKEND_READY port=")
        .unwrap_or_else(|| panic!("first line: {first}"))
        .parse()
        .unwrap();
    assert_eq!(second, format!("HERMES_DASHBOARD_READY port={port}"));

    // Serving stays up while stdin remains open; hold the HTTP keep-alive socket open across EOF.
    let mut open_conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
    open_conn
        .write_all(format!("GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())
        .unwrap();
    let mut resp = [0u8; 32];
    let n = open_conn.read(&mut resp).unwrap();
    assert!(std::str::from_utf8(&resp[..n]).unwrap().contains("200 OK"));
    assert!(child.try_wait().unwrap().is_none());

    drop(lines);
    drop(child.stderr.take());
    drop(child.stdin.take());
    let status = wait_exit(&mut child);
    drop(open_conn);
    assert!(
        status.is_some_and(|s| s.success()),
        "gateway did not exit cleanly when stdin closed: {status:?}"
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "loopback listener stayed reachable after gateway stopped"
    );
}

/// Launcher death before readiness completes closes stdout/stderr before `serve` starts;
/// the gateway still exits 0 without leaving a listener behind.
#[test]
fn stops_cleanly_when_pipes_close_before_readiness() {
    let home = tempfile::tempdir().unwrap();
    let mut child = serving(&home)
        .args(["--port", "0", "--exit-when-stdin-closes"])
        .env(TOKEN_ENV, "0123456789abcdef0123456789abcdef-given")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    drop(child.stderr.take());
    drop(child.stdin.take());
    let status = wait_exit(&mut child);
    assert!(
        status.is_some_and(|s| s.success()),
        "gateway did not exit cleanly when pipes closed early: {status:?}"
    );
}

/// Without the flag a closed standard input (`nohup`, a service manager) changes nothing.
#[test]
fn keeps_serving_after_stdin_closes_without_the_flag() {
    let home = tempfile::tempdir().unwrap();
    let mut child = serving(&home)
        .args(["--port", "0"])
        .env(TOKEN_ENV, "0123456789abcdef0123456789abcdef-given")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    lines.next().unwrap().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let running = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(
        running,
        "the gateway stopped although stdin closing was not asked for"
    );
}

/// A child gateway, as a parent starts it, serves until the parent closes its standard input
/// (the parent stopped it or died), then exits with status 0.
#[test]
fn a_child_gateway_stops_cleanly_when_its_parents_pipe_closes() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(BIN)
        .args(["--port", "0", "--exit-when-stdin-closes", "--child"])
        .env("HERMES_HOME", home.path())
        .env(TOKEN_ENV, "0123456789abcdef0123456789abcdef-given")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    let port: u16 = first
        .strip_prefix("HERMES_BACKEND_READY port=")
        .unwrap_or_else(|| panic!("first line: {first}"))
        .parse()
        .unwrap();
    // Binding the port precedes router setup. Start the shutdown check once
    // the child can handle requests, as the parent-gateway test does.
    let mut health =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(10))
            .unwrap();
    health
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    health
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        health,
        "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    BufReader::new(health).read_line(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    drop(child.stdin.take());
    let status = wait_exit(&mut child);
    assert!(
        status.is_some_and(|s| s.success()),
        "child gateway did not exit cleanly when stdin closed: {status:?}"
    );
}

/// Like the CLI, it serves no unchosen profile: with no home variable set and nothing
/// configured in the default home (an upgraded install whose profile is still in its old
/// home), it asks for a choice instead of serving an empty profile.
#[test]
fn an_unchosen_default_profile_is_refused_until_it_is_set_up() {
    let user = tempfile::tempdir().unwrap();
    let start = || {
        Command::new(BIN)
            .args(["--port", "0"])
            .env(TOKEN_ENV, "0123456789abcdef0123456789abcdef-given")
            .env("HOME", user.path())
            .env("USERPROFILE", user.path())
            .env_remove("HERMES_HOME")
            .env_remove("REFORMED_AGENT_HOME")
            .env_remove("HERMES_MANAGED_DIR")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut child = start();
    let status = wait_exit(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.and_then(|s| s.code()), Some(2), "{stderr}");
    assert!(stderr.contains("Choose a profile"), "{stderr}");
    assert!(
        !user.path().join(".reformed-agent").exists(),
        "nothing was written"
    );

    // Once the default profile is set up, it is served.
    let own = user.path().join(".reformed-agent");
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join("config.yaml"), "model:\n  default: m\n").unwrap();
    let mut child = start();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(first.starts_with("HERMES_BACKEND_READY port="), "{first}");
}

/// An install from before the rename keeps serving its existing home, with a notice, whilst
/// the new home is absent or holds no profile; every start does, and none creates the new one.
#[test]
fn an_earlier_default_home_is_served_whilst_the_new_one_is_absent() {
    for new_home_left_by_a_lock in [false, true] {
        let user = tempfile::tempdir().unwrap();
        let earlier = user.path().join(".hermes-agent-ultra");
        std::fs::create_dir(&earlier).unwrap();
        std::fs::write(earlier.join("config.yaml"), "model:\n  default: m\n").unwrap();
        let own = user.path().join(".reformed-agent");
        if new_home_left_by_a_lock {
            std::fs::create_dir(&own).unwrap();
            std::fs::write(own.join("desktop.lock"), "").unwrap();
        }
        for _start in 0..2 {
            serves_the_earlier_home(user.path());
            assert_eq!(own.exists(), new_home_left_by_a_lock);
            if new_home_left_by_a_lock {
                assert_eq!(std::fs::read_dir(&own).unwrap().count(), 1);
            }
        }
    }
}

fn serves_the_earlier_home(user: &std::path::Path) {
    let mut child = Command::new(BIN)
        .args(["--port", "0", "--exit-when-stdin-closes"])
        .env(TOKEN_ENV, "0123456789abcdef0123456789abcdef-given")
        .env("HOME", user)
        .env("USERPROFILE", user)
        .env_remove("HERMES_HOME")
        .env_remove("REFORMED_AGENT_HOME")
        .env_remove("HERMES_MANAGED_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    // A clean stop, not a kill, so the run is recorded in full.
    drop(child.stdin.take());
    let status = wait_exit(&mut child);
    assert!(status.is_some_and(|s| s.success()), "{status:?}");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        first.starts_with("HERMES_BACKEND_READY port="),
        "{first}\n{stderr}"
    );
    assert!(stderr.contains("Using your existing home"), "{stderr}");
}

/// A default home linked into upstream Hermes's home is refused before anything is served,
/// so the gateway cannot write upstream's files.
#[cfg(unix)]
#[test]
fn a_default_home_linked_into_upstreams_is_refused() {
    let user = tempfile::tempdir().unwrap();
    let upstream = user.path().join(".hermes");
    std::fs::create_dir(&upstream).unwrap();
    std::fs::write(upstream.join("config.yaml"), "model:\n  default: m\n").unwrap();
    std::os::unix::fs::symlink(&upstream, user.path().join(".reformed-agent")).unwrap();
    let mut child = Command::new(BIN)
        .args(["--port", "0"])
        .env(TOKEN_ENV, "0123456789abcdef0123456789abcdef-given")
        .env("HOME", user.path())
        .env_remove("HERMES_HOME")
        .env_remove("REFORMED_AGENT_HOME")
        .env_remove("HERMES_MANAGED_DIR")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = wait_exit(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.and_then(|s| s.code()), Some(1), "{stderr}");
    assert!(stderr.contains("Refusing to start"), "{stderr}");
}

/// Spawns `cmd`, waits up to 10 seconds for a non-zero exit (killing and reaping on timeout),
/// and returns captured standard error.
fn wait_failure(cmd: &mut Command) -> String {
    let mut child = cmd.stderr(Stdio::piped()).spawn().unwrap();
    let status = wait_exit(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        status.is_some_and(|s| !s.success()),
        "status={status:?}\n{stderr}"
    );
    stderr
}

#[test]
fn startup_failures_exit_with_clear_errors() {
    let token = "0123456789abcdef0123456789abcdef-given";

    // Config naming a non-local terminal backend plus a type error fails closed before binding.
    let bad_cfg = tempfile::tempdir().unwrap();
    std::fs::write(
        bad_cfg.path().join("config.yaml"),
        "terminal:\n  backend: docker\nmodel:\n  max_tokens: not-a-number\n",
    )
    .unwrap();
    let stderr = wait_failure(
        serving(&bad_cfg)
            .args(["--port", "0", "--exit-when-stdin-closes"])
            .env(TOKEN_ENV, token)
            .stdin(Stdio::null())
            .stdout(Stdio::null()),
    );
    assert!(stderr.contains("cannot load the Hermes config"), "{stderr}");

    // Already-bound port fails with bind error.
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy_port = busy.local_addr().unwrap().port().to_string();
    let home = tempfile::tempdir().unwrap();
    let stderr = wait_failure(
        serving(&home)
            .args(["--port", &busy_port, "--exit-when-stdin-closes"])
            .env(TOKEN_ENV, token)
            .stdin(Stdio::null())
            .stdout(Stdio::null()),
    );
    assert!(stderr.contains("cannot bind"), "{stderr}");
    drop(busy);

    // Pre-closed stdout pipe deterministically fails readiness write (BrokenPipe, no race).
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let stderr = wait_failure(
        serving(&home)
            .args(["--port", "0"])
            .env(TOKEN_ENV, token)
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer)),
    );
    assert!(
        stderr.contains("cannot write the readiness lines"),
        "{stderr}"
    );
}
