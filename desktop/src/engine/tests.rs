//! Unit tests for token generation, environment scrubbing (including HERMES_DATA_DIR_SUFFIX),
//! engine lookup, output redaction, version checks, backoff policy, clock, and child state loops.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::channel;
use std::time::Duration;
use std::time::Instant;

use tempfile::TempDir;

use super::Clock;
use super::Config;
use super::Decision;
use super::DurableStatus;
use super::Endpoint;
use super::EngineState;
use super::Event;
use super::Log;
use super::Policy;
use super::SystemClock;
use super::Token;
use super::child_env;
use super::is_allowed_env_name;
use super::judge_version;
use super::launch::Lines;
use super::launch::ManagedChild;
use super::launch::describe_exit_code;
use super::launch::pump;
use super::locate;
use super::parse_ready;
use super::redact;
use super::resolve;
use super::span;
use super::supervisor::Outcome;
use super::supervisor::WatchStep;
use super::supervisor::await_ready;
use super::supervisor::step_running;
use super::supervisor::watch_running;

#[test]
fn token_generates_64_lowercase_hex_redacts_debug_and_converts_to_bearer() {
    fn assert_zeroizes<T: zeroize::ZeroizeOnDrop>() {}
    assert_zeroizes::<Token>();

    let first = Token::generate().expect("os randomness should generate token");
    let second = Token::generate().expect("second token should generate");
    assert_eq!(first.expose().len(), 64);
    assert!(
        first
            .expose()
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_ne!(first.expose(), second.expose());
    assert_eq!(format!("{first:?}"), "Token(..)");

    let fixed = Token::from_bytes(&[0xab_u8; 32]);
    assert_eq!(fixed.expose(), "ab".repeat(32));
    let bearer = fixed.to_gateway_token();
    assert!(!bearer.is_ticket());
    assert_eq!(format!("{bearer:?}"), "GatewayToken(..)");

    let err = Token::generate_with(|_| Err(io::Error::other("rng unavailable")))
        .expect_err("failing RNG must return io error");
    assert!(err.to_string().contains("rng unavailable"));
}

#[test]
fn child_env_preserves_hermes_data_dir_suffix_and_drops_secrets_and_redirects() {
    let vars = [
        ("PATH", "/usr/bin"),
        ("Path", "C:\\Windows\\System32"),
        ("LOCALAPPDATA", "C:\\Users\\demo\\AppData\\Local"),
        ("HERMES_DATA_DIR_SUFFIX", "-work"),
        ("hermes_data_dir_suffix", "-dev"),
        ("LC_ALL", "C.UTF-8"),
        ("xdg_runtime_dir", "/run/user/1000"),
        ("HTTPS_PROXY", "http://127.0.0.1:8080"),
        ("HERMES_DASHBOARD_SESSION_TOKEN", "secret-session-token"),
        ("HERMES_API_KEY", "secret-hermes-key"),
        ("HERMES_HOME", "/wrong/home"),
        ("REFORMED_AGENT_BIN", "/tmp/evil-reformed"),
        ("REFORMED_AGENT_HOME", "/tmp/other-home"),
        ("HERMES_AGENT_ULTRA_HOME", "/tmp/ultra-home"),
        ("OPENAI_API_KEY", "sk-demo-not-real"),
        ("RUST_LOG", "trace"),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));

    let scrubbed = child_env(vars, Path::new("/pinned/hermes"));
    let names: HashSet<String> = scrubbed
        .iter()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    let expected: HashSet<String> = [
        "PATH",
        "Path",
        "LOCALAPPDATA",
        "HERMES_DATA_DIR_SUFFIX",
        "hermes_data_dir_suffix",
        "LC_ALL",
        "xdg_runtime_dir",
        "HTTPS_PROXY",
        "HERMES_HOME",
    ]
    .map(String::from)
    .into();
    assert_eq!(names, expected);
    let homes: Vec<&OsStr> = scrubbed
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("HERMES_HOME"))
        .map(|(_, v)| v.as_os_str())
        .collect();
    assert_eq!(homes, vec![OsStr::new("/pinned/hermes")]);
    assert!(is_allowed_env_name(OsStr::new("HERMES_DATA_DIR_SUFFIX")));
    assert!(!is_allowed_env_name(OsStr::new("HERMES_OTHER_SECRET")));
}

#[test]
fn locate_finds_sibling_reformed_then_hermes_then_fallback_and_refuses_relative() {
    let dir = TempDir::new().expect("tempdir should create");
    let exe = dir.path().join("reformed-desktop-tauri");
    let suffix = std::env::consts::EXE_SUFFIX;
    let reformed = dir.path().join(format!("reformed{suffix}"));
    let hermes = dir.path().join(format!("hermes{suffix}"));

    let rel_err = locate(Path::new("reformed-desktop"), &[]).expect_err("relative path must fail");
    assert!(rel_err.contains("not an absolute path"));

    let missing_err = locate(&exe, &[]).expect_err("missing sibling must fail");
    assert!(missing_err.contains("reformed") && !missing_err.contains("PATH"));

    fs::write(&reformed, b"").expect("write reformed placeholder");
    fs::write(&hermes, b"").expect("write hermes placeholder");
    assert_eq!(locate(&exe, &[]).expect("reformed preferred"), reformed);

    fs::remove_file(&reformed).expect("remove reformed");
    assert_eq!(locate(&exe, &[]).expect("hermes fallback"), hermes);

    let empty = TempDir::new().expect("second tempdir");
    fs::create_dir(empty.path().join(format!("reformed{suffix}"))).expect("dir is not a file");
    let other_exe = empty.path().join("reformed-desktop-tauri");
    assert!(locate(&other_exe, &[]).is_err());
    assert_eq!(
        locate(&other_exe, std::slice::from_ref(&hermes)).expect("explicit fallback"),
        hermes
    );
}

#[test]
fn resolve_and_config_discover_handle_valid_and_error_paths() {
    let dir = TempDir::new().expect("tempdir");
    let suffix = std::env::consts::EXE_SUFFIX;
    let exe = dir.path().join("reformed-desktop-tauri");
    let engine = dir.path().join(format!("reformed{suffix}"));
    fs::write(&exe, b"").expect("write exe");
    fs::write(&engine, b"").expect("write engine");

    let resolved = resolve(&exe).expect("existing exe should resolve");
    assert!(resolved.is_absolute());
    let missing = resolve(&dir.path().join("no-such-binary"))
        .expect_err("missing path must fail canonicalize");
    assert!(missing.contains("cannot find where it is installed"));

    let discovered =
        Config::discover_from(Ok(exe), dir.path()).expect("discover_from finds sibling");
    assert!(discovered.engine.is_file());
    assert_eq!(discovered.home, dir.path());

    let io_err = Config::discover_from(Err(io::Error::other("no exe")), dir.path())
        .err()
        .expect("io error must fail discovery");
    assert!(io_err.contains("cannot find where it is installed"));

    let _ = Config::discover(dir.path());
    let cfg = Config::new(engine, dir.path().to_path_buf());
    (cfg.log)("unit test default log line");
}

#[cfg(not(windows))]
#[test]
fn resolve_follows_symlinks_on_unix() {
    let dir = TempDir::new().expect("tempdir");
    let real = dir.path().join("real");
    let links = dir.path().join("links");
    fs::create_dir(&real).expect("create real dir");
    fs::create_dir(&links).expect("create links dir");
    fs::write(real.join("reformed-desktop"), b"").expect("write real exe");
    fs::write(real.join("reformed"), b"").expect("write real engine");
    fs::write(links.join("reformed"), b"").expect("write decoy engine");
    std::os::unix::fs::symlink(
        real.join("reformed-desktop"),
        links.join("reformed-desktop"),
    )
    .expect("create symlink");

    let resolved = resolve(&links.join("reformed-desktop")).expect("symlink should resolve");
    let found = locate(&resolved, &[]).expect("engine beside real exe");
    assert_eq!(
        found,
        fs::canonicalize(real.join("reformed")).expect("canonical engine")
    );
}

#[test]
fn ready_line_span_and_redaction_enforce_strict_parsing_and_secret_scrub() {
    assert_eq!(parse_ready("HERMES_BACKEND_READY port=4321"), Some(4321));
    assert_eq!(parse_ready("HERMES_BACKEND_READY port=65535"), Some(65535));
    for bad in [
        "",
        "HERMES_DASHBOARD_READY port=4321",
        "HERMES_BACKEND_READY port=0",
        "HERMES_BACKEND_READY port=+4321",
        "HERMES_BACKEND_READY port=65536",
        "HERMES_BACKEND_READY port=-1",
        "HERMES_BACKEND_READY port=",
        "HERMES_BACKEND_READY port=12 extra",
    ] {
        assert_eq!(parse_ready(bad), None);
    }

    assert_eq!(span(Duration::from_secs(1)), "1 second");
    assert_eq!(span(Duration::from_secs(10)), "10 seconds");
    assert_eq!(span(Duration::from_millis(300)), "0.3 seconds");

    let token = Token::from_bytes(&[0x5a_u8; 32]);
    let line = format!("tok={} key={} short=abc123", token.expose(), "k".repeat(32));
    assert_eq!(
        redact(&line, &token),
        "tok=[removed] key=[removed] short=abc123"
    );
    assert_eq!(redact(&"z".repeat(32), &token), "[removed]");
    assert_eq!(redact(&"z".repeat(31), &token), "z".repeat(31));
    assert_eq!(
        redact(&format!("k={}!", "a_b-".repeat(8)), &token),
        "k=[removed]!"
    );
}

#[test]
fn version_comparison_distinguishes_matching_older_newer_and_unreadable() {
    assert_eq!(
        judge_version("Reformed Agent 0.25.2\r\nmore", "0.25.2"),
        Ok(())
    );
    assert!(
        judge_version("", "0.25.2")
            .expect_err("empty")
            .contains("did not report")
    );
    assert!(
        judge_version("reformed 0.24.0", "0.25.2")
            .expect_err("older")
            .contains("Update the engine")
    );
    assert!(
        judge_version("reformed 0.26.0", "0.25.2")
            .expect_err("newer")
            .contains("Update Reformed Agent Desktop")
    );
    assert!(
        judge_version("reformed 0.25.02", "0.25.2")
            .expect_err("leading zero")
            .contains("cannot compare")
    );
    assert!(
        judge_version("reformed 0.25.2-rc1", "0.25.2")
            .expect_err("non-triple")
            .contains("cannot compare")
    );
    assert!(judge_version("reformed 1.2.3.4", "0.25.2").is_err());
}

#[test]
fn engine_state_messages_are_plain_and_never_contain_tokens() {
    let token = Token::from_bytes(&[0x5a_u8; 32]);
    let running = EngineState::Running(Endpoint {
        addr: "127.0.0.1:9000".parse().expect("loopback"),
        token: token.clone(),
        run: 1,
    });
    assert_eq!(EngineState::Starting.message(), "Starting the engine");
    assert_eq!(running.message(), "The engine is running");
    assert!(!format!("{running:?}").contains(token.expose()));
    assert_eq!(
        EngineState::Restarting {
            retry_in: Duration::from_secs(1),
            reason: "ended".to_owned(),
        }
        .message(),
        "ended. Starting it again in 1 second."
    );
    assert_eq!(
        EngineState::Restarting {
            retry_in: Duration::from_secs(4),
            reason: "ended".to_owned(),
        }
        .message(),
        "ended. Starting it again in 4 seconds."
    );
    assert_eq!(
        EngineState::Stopped {
            reason: "done".to_owned(),
        }
        .message(),
        "done"
    );
}

#[test]
fn policy_and_system_clock_enforce_backoff_reset_and_stop_wakeup() {
    let mut policy = Policy::default();
    let quick = Duration::from_secs(2);
    let outcomes: Vec<Decision> = (0..7).map(|_| policy.after_exit(quick)).collect();
    assert_eq!(
        outcomes,
        vec![
            Decision::Retry(Duration::from_secs(1)),
            Decision::Retry(Duration::from_secs(2)),
            Decision::Retry(Duration::from_secs(4)),
            Decision::Retry(Duration::from_secs(8)),
            Decision::Retry(Duration::from_secs(16)),
            Decision::Retry(Duration::from_secs(30)),
            Decision::GiveUp { failures: 7 },
        ]
    );

    let mut reset = Policy::default();
    assert_eq!(
        reset.after_exit(quick),
        Decision::Retry(Duration::from_secs(1))
    );
    assert_eq!(
        reset.after_exit(Duration::from_secs(30)),
        Decision::Retry(Duration::from_secs(1))
    );
    assert_eq!(
        reset.after_exit(Duration::from_secs(29)),
        Decision::Retry(Duration::from_secs(2))
    );

    let clock = SystemClock(Instant::now());
    let (tx, rx) = channel();
    tx.send(Event::Lost(1)).expect("send lost");
    tx.send(Event::Closed(2)).expect("send closed");
    let wait_start = Instant::now();
    assert!(clock.wait(&rx, Duration::from_millis(40)).is_none());
    assert!(wait_start.elapsed() >= Duration::from_millis(20));
    let before = clock.now();
    assert!(before > Duration::ZERO);
    tx.send(Event::Stop).expect("send stop");
    assert!(matches!(
        clock.wait(&rx, Duration::from_secs(5)),
        Some(Event::Stop)
    ));
    assert!(clock.now() >= before);
}

#[test]
fn lines_pump_and_exit_code_descriptions_cap_and_clean_output() {
    assert_eq!(describe_exit_code(Some(2)), "exit code 2");
    assert_eq!(describe_exit_code(None), "ended by the system");

    let mut seen = Vec::new();
    pump(io::Cursor::new(b"first\r\nsecond\n".as_slice()), |line| {
        seen.push(line.to_owned());
    });
    assert_eq!(seen, vec!["first", "second"]);

    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&captured);
    let log: Log = Arc::new(move |line: &str| sink.lock().expect("log lock").push(line.to_owned()));
    let token = Token::from_bytes(&[0x11_u8; 32]);
    let mut lines = Lines::with_limit(&log, &token, 10);
    lines.add("abcde");
    lines.add("12345");
    lines.add("overflow-1");
    lines.add("overflow-2");
    lines.add("overflow-3");
    assert_eq!(
        *captured.lock().expect("log lock"),
        vec![
            "engine: abcde",
            "engine: 1234",
            "engine: further engine output is not logged",
        ]
    );
}

pub(super) struct FakeChild {
    ended_checks: usize,
    end_after: usize,
    pub(super) stopped: bool,
    reaped: bool,
}

impl FakeChild {
    pub(super) fn new(end_after: usize) -> Self {
        Self {
            ended_checks: 0,
            end_after,
            stopped: false,
            reaped: false,
        }
    }
}

impl ManagedChild for FakeChild {
    fn stop(&mut self, _grace: Duration) {
        self.stopped = true;
    }

    fn ended(&mut self) -> bool {
        self.ended_checks += 1;
        self.ended_checks >= self.end_after
    }

    fn reap(&mut self) -> String {
        self.reaped = true;
        "exit code 9".to_owned()
    }
}

pub(super) fn ignore_ready_port(_port: u16, _remaining: Duration) {}

pub(super) fn await_ready_noop(
    child: &mut dyn ManagedChild,
    deadline: Duration,
    grace: Duration,
    rx: &Receiver<Event>,
    run: u64,
) -> Result<u16, Outcome> {
    await_ready(child, deadline, grace, rx, run, &mut ignore_ready_port)
}

#[test]
fn await_ready_handles_stale_events_ready_stop_early_close_and_timeout() {
    let (tx, rx) = channel();
    tx.send(Event::Ready(1, 4444)).expect("stale ready");
    tx.send(Event::Closed(1)).expect("stale closed");
    tx.send(Event::Ready(2, 5555)).expect("current ready");
    let mut child = FakeChild::new(10);
    let grace = Duration::from_millis(50);
    let tx_probe = tx.clone();
    let mut send_ready = |_: u16, _: Duration| {
        tx_probe
            .send(Event::Durable(2, DurableStatus::Ready))
            .expect("durable ready");
    };
    let ok = await_ready(
        &mut child,
        Duration::from_secs(1),
        grace,
        &rx,
        2,
        &mut send_ready,
    );
    assert_eq!(ok, Ok(5555));

    tx.send(Event::Stop).expect("stop during ready");
    assert_eq!(
        await_ready_noop(&mut child, Duration::from_secs(1), grace, &rx, 3),
        Err(Outcome::Stop)
    );
    assert!(child.stopped);

    tx.send(Event::Closed(4)).expect("closed before ready");
    let closed_early = await_ready_noop(&mut child, Duration::from_secs(1), grace, &rx, 4);
    assert!(matches!(closed_early, Err(Outcome::Exited(msg)) if msg.contains("exit code 9")));
    assert!(child.reaped);

    let timed_out = await_ready_noop(&mut child, Duration::from_millis(10), grace, &rx, 5);
    assert!(matches!(timed_out, Err(Outcome::Exited(msg)) if msg.contains("report its address")));
}

#[test]
fn step_running_handles_stale_events_poll_exit_close_lost_and_stop() {
    let grace = Duration::from_millis(50);
    let mut child = FakeChild::new(2);
    let exited = WatchStep::Done(Outcome::Exited(
        "The engine stopped unexpectedly (exit code 9)".to_owned(),
    ));
    for ignored in [
        Ok(Event::Ready(7, 1)),
        Ok(Event::Durable(7, DurableStatus::Ready)),
        Ok(Event::Closed(99)),
        Ok(Event::Lost(99)),
        Err(RecvTimeoutError::Timeout),
    ] {
        assert_eq!(
            step_running(&mut child, grace, ignored, 7),
            WatchStep::KeepWaiting
        );
    }
    assert_eq!(
        step_running(&mut child, grace, Err(RecvTimeoutError::Timeout), 7),
        exited
    );

    let mut fresh = FakeChild::new(100);
    assert_eq!(
        step_running(&mut fresh, grace, Ok(Event::Closed(7)), 7),
        exited
    );
    assert_eq!(
        step_running(&mut fresh, grace, Ok(Event::Lost(8)), 8),
        WatchStep::Done(Outcome::Exited(
            "The connection to the engine was lost".to_owned()
        ))
    );
    assert!(fresh.stopped);
    assert_eq!(
        step_running(&mut fresh, grace, Ok(Event::Stop), 9),
        WatchStep::Done(Outcome::Stop)
    );

    let (tx, rx) = channel();
    tx.send(Event::Lost(99)).expect("stale lost");
    tx.send(Event::Stop).expect("stop loop");
    assert_eq!(
        watch_running(&mut fresh, grace, Duration::from_millis(50), &rx, 9),
        Outcome::Stop
    );
}
