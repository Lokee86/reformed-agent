//! Cross-platform fake-engine subprocess tests verifying `launch` and `Supervisor` end-to-end.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::channel;
use std::time::Duration;
use std::time::Instant;

use tempfile::TempDir;

use super::Clock;
use super::Config;
use super::Endpoint;
use super::EngineState;
use super::Event;
use super::Supervisor;
use super::launch::ManagedChild;
use super::launch::start;
use super::token::Token;

/// Writes a tiny OS-native stand-in engine script inside `dir` and returns a configured `Config`.
pub(crate) fn fake_engine_config(
    dir: &Path,
    mode: &str,
    port: u16,
    version: &str,
    extra: &[(&str, &str)],
    log: Arc<Mutex<Vec<String>>>,
) -> Config {
    let (engine, prefix_args) = write_fake_engine_script(dir);
    let mut cfg = Config::new(engine, dir.to_path_buf());
    cfg.prefix_args = prefix_args;
    cfg.extra_env
        .push((OsString::from("FAKE_MODE"), OsString::from(mode)));
    cfg.extra_env.push((
        OsString::from("FAKE_PORT"),
        OsString::from(port.to_string()),
    ));
    cfg.extra_env
        .push((OsString::from("FAKE_VERSION"), OsString::from(version)));
    for (k, v) in extra {
        cfg.extra_env.push((OsString::from(k), OsString::from(v)));
    }
    cfg.ready_deadline = Duration::from_secs(3);
    cfg.probe_deadline = Duration::from_secs(3);
    cfg.grace = Duration::from_secs(2);
    cfg.log = Arc::new(move |line: &str| {
        log.lock().expect("log lock").push(line.to_owned());
    });
    cfg.durable_probe = Arc::new(|_, _, _| super::DurableStatus::Ready);
    cfg
}

#[cfg(windows)]
fn write_fake_engine_script(dir: &Path) -> (PathBuf, Vec<OsString>) {
    let script = dir.join("fake_engine.cmd");
    let body = "\
@echo off\r\n\
setlocal enabledelayedexpansion\r\n\
if \"%~1\"==\"--version\" (\r\n\
  if \"!FAKE_VERSION!\"==\"hang\" goto hang\r\n\
  if defined FAKE_PROBE_MARKER echo done > \"!FAKE_PROBE_MARKER!\"\r\n\
  echo Reformed Agent !FAKE_VERSION!\r\n\
  exit /b 0\r\n\
)\r\n\
if \"!FAKE_MODE!\"==\"exit-early\" exit /b 3\r\n\
if \"!FAKE_MODE!\"==\"silent\" goto hang\r\n\
set /p TOK=\r\n\
if defined FAKE_REPORT (\r\n\
  (\r\n\
    echo TOKEN=!TOK!\r\n\
    echo HOME=!HERMES_HOME!\r\n\
    echo SUFFIX=!HERMES_DATA_DIR_SUFFIX!\r\n\
    echo APIKEY=!OPENAI_API_KEY!\r\n\
    echo SESS=!HERMES_DASHBOARD_SESSION_TOKEN!\r\n\
    echo BIN=!REFORMED_AGENT_BIN!\r\n\
    echo CWD=%CD%\r\n\
  ) > \"!FAKE_REPORT!\"\r\n\
)\r\n\
if \"!FAKE_ECHO_TOKEN!\"==\"1\" echo leaked !TOK! secret 1>&2\r\n\
if \"!FAKE_MODE!\"==\"volatile\" echo desktop prompts are kept in memory only: lock busy 1>&2\r\n\
echo HERMES_BACKEND_READY port=!FAKE_PORT!\r\n\
echo extra stdout line after ready\r\n\
if \"!FAKE_MODE!\"==\"exit-after-ready\" exit /b 1\r\n\
if \"!FAKE_MODE!\"==\"stubborn\" goto hang\r\n\
findstr \"^\" >nul 2>&1\r\n\
exit /b 0\r\n\
:hang\r\n\
goto hang\r\n";
    fs::write(&script, body).expect("write fake engine cmd script");
    (
        PathBuf::from("cmd.exe"),
        vec![
            OsString::from("/D"),
            OsString::from("/C"),
            script.into_os_string(),
        ],
    )
}

#[cfg(not(windows))]
fn write_fake_engine_script(dir: &Path) -> (PathBuf, Vec<OsString>) {
    let script = dir.join("fake_engine.sh");
    let body = "\
#!/bin/sh
if [ \"$1\" = \"--version\" ]; then
  if [ \"$FAKE_VERSION\" = \"hang\" ]; then exec sleep 30; fi
  if [ -n \"$FAKE_PROBE_MARKER\" ]; then printf 'done\\n' > \"$FAKE_PROBE_MARKER\"; fi
  printf 'Reformed Agent %s\\n' \"$FAKE_VERSION\"
  exit 0
fi
if [ \"$FAKE_MODE\" = \"exit-early\" ]; then exit 3; fi
if [ \"$FAKE_MODE\" = \"silent\" ]; then exec sleep 30; fi
IFS= read -r TOK
if [ -n \"$FAKE_REPORT\" ]; then
  {
    printf 'TOKEN=%s\\n' \"$TOK\"
    printf 'HOME=%s\\n' \"$HERMES_HOME\"
    printf 'SUFFIX=%s\\n' \"$HERMES_DATA_DIR_SUFFIX\"
    printf 'APIKEY=%s\\n' \"$OPENAI_API_KEY\"
    printf 'SESS=%s\\n' \"$HERMES_DASHBOARD_SESSION_TOKEN\"
    printf 'BIN=%s\\n' \"$REFORMED_AGENT_BIN\"
    printf 'CWD=%s\\n' \"$(pwd)\"
  } > \"$FAKE_REPORT\"
fi
if [ \"$FAKE_ECHO_TOKEN\" = \"1\" ]; then
  printf 'leaked %s secret\\n' \"$TOK\" >&2
fi
if [ \"$FAKE_MODE\" = \"volatile\" ]; then
  printf 'desktop prompts are kept in memory only: lock busy\\n' >&2
fi
printf 'HERMES_BACKEND_READY port=%s\\n' \"$FAKE_PORT\"
printf 'extra stdout line after ready\\n'
if [ \"$FAKE_MODE\" = \"exit-after-ready\" ]; then exit 1; fi
if [ \"$FAKE_MODE\" = \"stubborn\" ]; then exec sleep 30; fi
cat >/dev/null
exit 0
";
    fs::write(&script, body).expect("write fake engine sh script");
    (PathBuf::from("/bin/sh"), vec![script.into_os_string()])
}

/// Instant clock recording requested backoff durations without sleeping.
#[derive(Default)]
pub(crate) struct FastClock {
    pub(crate) waits: Mutex<Vec<Duration>>,
    pub(crate) stop_on_wait: bool,
}

impl Clock for FastClock {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn wait(&self, events: &Receiver<Event>, delay: Duration) -> Option<Event> {
        self.waits.lock().expect("waits lock").push(delay);
        if self.stop_on_wait {
            return Some(Event::Stop);
        }
        events.try_recv().ok()
    }
}

fn wait_state(rx: &Receiver<EngineState>, want: impl Fn(&EngineState) -> bool) -> EngineState {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let state = rx
            .recv_timeout(left)
            .expect("expected engine state in time");
        if want(&state) {
            return state;
        }
    }
}

fn wait_running(rx: &Receiver<EngineState>) -> Endpoint {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let EngineState::Running(ep) = rx.recv_timeout(left).expect("expected Running state") {
            return ep;
        }
    }
}

fn start_with_channel(
    cfg: Config,
    clock: Option<Arc<dyn Clock>>,
) -> (Supervisor, Receiver<EngineState>) {
    let (tx, rx) = channel();
    let cb = Arc::new(move |s: &EngineState| {
        let _ = tx.send(s.clone());
    });
    let sup = match clock {
        Some(custom) => Supervisor::start_with_clock(cfg, custom, cb),
        None => Supervisor::start(cfg, cb),
    };
    (sup, rx)
}

fn wait_for_file(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::read_to_string(path).expect("report file should exist")
}

fn wait_for_log_line(log: &Arc<Mutex<Vec<String>>>, needle: &str) -> Vec<String> {
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        std::thread::sleep(Duration::from_millis(10));
        let lines = log.lock().expect("log lock").clone();
        if lines.iter().any(|l| l.contains(needle)) || Instant::now() >= end {
            return lines;
        }
    }
}

#[test]
fn supervisor_delivers_token_on_stdin_scrubs_env_and_redacts_logs() {
    let dir = TempDir::new().expect("tempdir");
    let report = dir.path().join("report.txt");
    let log = Arc::new(Mutex::new(Vec::new()));
    let cfg = fake_engine_config(
        dir.path(),
        "ready",
        43210,
        env!("CARGO_PKG_VERSION"),
        &[
            ("FAKE_REPORT", report.to_str().expect("utf8 report path")),
            ("FAKE_ECHO_TOKEN", "1"),
            ("HERMES_DATA_DIR_SUFFIX", "-canary"),
        ],
        Arc::clone(&log),
    );
    let (mut sup, states) = start_with_channel(cfg, Some(Arc::new(FastClock::default())));
    let first = wait_running(&states);
    assert_eq!(first.run, 1);
    assert_eq!(first.addr.port(), 43210);
    assert!(matches!(sup.state(), EngineState::Running(_)));

    let body = wait_for_file(&report);
    assert!(body.contains(&format!("TOKEN={}", first.token.expose())));
    assert!(body.contains(&format!("HOME={}", dir.path().display())));
    assert!(body.contains("SUFFIX=-canary"));
    for empty_key in ["APIKEY=", "SESS=", "BIN="] {
        assert!(body.lines().any(|line| line == empty_key));
    }

    sup.lost_notifier()(first.run);
    let _ = wait_state(&states, |s| matches!(s, EngineState::Restarting { .. }));
    let second = wait_running(&states);
    assert_eq!(second.run, 2);
    assert_ne!(second.token.expose(), first.token.expose());
    sup.connection_lost(999);
    sup.stop();
    assert!(matches!(sup.state(), EngineState::Stopped { .. }));

    let lines = wait_for_log_line(&log, "leaked [removed] secret");
    assert!(lines.iter().any(|l| l.contains("leaked [removed] secret")));
    assert!(
        lines
            .iter()
            .any(|l| l.contains("extra stdout line after ready"))
    );
    assert!(lines.iter().all(|l| !l.contains(first.token.expose())));
    assert!(lines.iter().all(|l| !l.contains(second.token.expose())));
}

#[test]
fn supervisor_refuses_bad_version_and_missing_binary() {
    let dir = TempDir::new().expect("tempdir");
    let log = Arc::new(Mutex::new(Vec::new()));

    let bad_ver = fake_engine_config(dir.path(), "ready", 43211, "9.9.9", &[], Arc::clone(&log));
    let (_sup_ver, rx) = start_with_channel(bad_ver, None);
    let stopped = wait_state(&rx, |s| matches!(s, EngineState::Stopped { .. }));
    assert!(stopped.message().contains("9.9.9"));

    let mut missing = fake_engine_config(
        dir.path(),
        "ready",
        43211,
        env!("CARGO_PKG_VERSION"),
        &[],
        log,
    );
    missing.engine = dir.path().join("definitely-missing-engine");
    let (_sup_missing, rx2) = start_with_channel(missing, None);
    let stopped_missing = wait_state(&rx2, |s| matches!(s, EngineState::Stopped { .. }));
    assert!(stopped_missing.message().contains("could not be started"));
}

#[test]
fn supervisor_stops_after_seven_quick_exits() {
    let dir = TempDir::new().expect("tempdir");
    let log = Arc::new(Mutex::new(Vec::new()));
    let clock = Arc::new(FastClock::default());
    let early = fake_engine_config(
        dir.path(),
        "exit-early",
        43211,
        env!("CARGO_PKG_VERSION"),
        &[],
        log,
    );
    let (_sup, rx) = start_with_channel(early, Some(Arc::clone(&clock) as Arc<dyn Clock>));
    let given_up = wait_state(&rx, |s| matches!(s, EngineState::Stopped { .. }));
    assert!(given_up.message().contains("7 times"));
    assert_eq!(clock.waits.lock().expect("waits").len(), 6);
}

#[test]
fn supervisor_retries_version_timeout_and_stops_cleanly_during_backoff() {
    let dir = TempDir::new().expect("tempdir");
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut hang = fake_engine_config(dir.path(), "ready", 43212, "hang", &[], log);
    hang.probe_deadline = Duration::from_millis(80);
    let clock = Arc::new(FastClock {
        waits: Mutex::new(Vec::new()),
        stop_on_wait: true,
    });
    let (_sup, rx) = start_with_channel(hang, Some(clock));
    let retrying = wait_state(&rx, |s| matches!(s, EngineState::Restarting { .. }));
    assert!(retrying.message().contains("did not answer"));
    let stopped = wait_state(&rx, |s| matches!(s, EngineState::Stopped { .. }));
    assert!(stopped.message().contains("app is closing"));
}

#[test]
fn running_child_stops_politely_waits_grace_on_stubborn_and_reaps_on_drop() {
    let dir = TempDir::new().expect("tempdir");
    let log = Arc::new(Mutex::new(Vec::new()));
    let ver = env!("CARGO_PKG_VERSION");

    let polite_cfg = fake_engine_config(dir.path(), "ready", 43213, ver, &[], Arc::clone(&log));
    let (tx1, rx1) = channel();
    let mut polite = start(&polite_cfg, &Token::generate().expect("tok"), 1, &tx1).expect("spawn");
    assert!(matches!(
        rx1.recv_timeout(Duration::from_secs(5)),
        Ok(Event::Ready(1, 43213))
    ));
    assert!(!polite.ended());
    polite.stop(Duration::from_secs(2));
    assert!(polite.ended());
    assert_eq!(polite.reap(), "exit code 0");

    let stubborn_cfg =
        fake_engine_config(dir.path(), "stubborn", 43214, ver, &[], Arc::clone(&log));
    let (tx2, rx2) = channel();
    let mut stubborn =
        start(&stubborn_cfg, &Token::generate().expect("tok"), 2, &tx2).expect("spawn");
    assert!(matches!(
        rx2.recv_timeout(Duration::from_secs(5)),
        Ok(Event::Ready(2, 43214))
    ));
    let grace_start = Instant::now();
    stubborn.stop(Duration::from_millis(60));
    assert!(grace_start.elapsed() >= Duration::from_millis(45));
    assert!(!stubborn.ended());
    drop(stubborn);
    assert!(matches!(
        rx2.recv_timeout(Duration::from_secs(5)),
        Ok(Event::Closed(2))
    ));

    let early_cfg = fake_engine_config(dir.path(), "exit-early", 43215, ver, &[], log);
    let (tx3, rx3) = channel();
    let mut early = start(&early_cfg, &Token::generate().expect("tok"), 3, &tx3).expect("spawn");
    assert!(matches!(
        rx3.recv_timeout(Duration::from_secs(5)),
        Ok(Event::Closed(3))
    ));
    let wait_end = Instant::now() + Duration::from_secs(4);
    while !early.ended() && Instant::now() < wait_end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(early.reap(), "exit code 3");
}

#[test]
fn dropping_live_supervisor_stops_child_without_explicit_stop() {
    let dir = TempDir::new().expect("tempdir");
    let log = Arc::new(Mutex::new(Vec::new()));
    let cfg = fake_engine_config(
        dir.path(),
        "ready",
        43216,
        env!("CARGO_PKG_VERSION"),
        &[],
        log,
    );
    let (sup, rx) = start_with_channel(cfg, None);
    let _ = wait_running(&rx);
    drop(sup);
    let stopped = wait_state(&rx, |s| matches!(s, EngineState::Stopped { .. }));
    assert!(stopped.message().contains("app is closing"));
}
