//! The engine supervisor against a stand-in engine (`tests/support/engine_fixture.rs`): the token's
//! route, the ready line, restarts, the version match and the child's end with the app.

#[path = "support/engine_process.rs"]
mod engine_process;

use engine_process::{file_len, fixture, stops_growing, wait_for, Parent};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reformed_desktop::engine::{child_env, Clock, Config, EngineState, Event, Supervisor};

/// A running supervisor, its states in order and the lines it logged.
struct Rig {
    supervisor: Supervisor,
    states: Receiver<EngineState>,
    log: Arc<Mutex<Vec<String>>>,
    _home: tempfile::TempDir,
}

fn config(mode: &[&str], home: &Path, log: &Arc<Mutex<Vec<String>>>) -> Config {
    let mut config = Config::new(fixture(), home.to_owned());
    config.prefix_args = mode.iter().map(OsString::from).collect();
    // The instrumented stand-in writes its profile where the test run's own go.
    config.extra_env = std::env::vars_os()
        .filter(|(name, _)| name == "LLVM_PROFILE_FILE")
        .collect();
    let sink = Arc::clone(log);
    config.log = Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_owned()));
    config
}

fn rig_with(mode: &[&str], clock: Option<Arc<dyn Clock>>, tweak: impl FnOnce(&mut Config)) -> Rig {
    let home = tempfile::tempdir().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut config = config(mode, home.path(), &log);
    tweak(&mut config);
    let (tx, states) = channel();
    let on_change = Arc::new(move |state: &EngineState| {
        let _ = tx.send(state.clone());
    });
    let supervisor = match clock {
        Some(clock) => Supervisor::start_with_clock(config, clock, on_change),
        None => Supervisor::start(config, on_change),
    };
    Rig {
        supervisor,
        states,
        log,
        _home: home,
    }
}

fn rig(mode: &[&str]) -> Rig {
    rig_with(mode, None, |_| {})
}

impl Rig {
    /// The next state matching `want`, within 30 s (a failure is reported with the states seen).
    fn until(&self, what: &str, want: impl Fn(&EngineState) -> bool) -> EngineState {
        self.until_within(30, what, want)
    }

    fn until_within(
        &self,
        seconds: u64,
        what: &str,
        want: impl Fn(&EngineState) -> bool,
    ) -> EngineState {
        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_secs(seconds);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.states.recv_timeout(left) {
                Ok(state) if want(&state) => return state,
                Ok(state) => seen.push(state.message()),
                Err(_) => panic!("no state '{what}'; saw {seen:?}"),
            }
        }
    }

    fn running(&self) -> reformed_desktop::engine::Endpoint {
        match self.until("running", |s| matches!(s, EngineState::Running(_))) {
            EngineState::Running(endpoint) => endpoint,
            _ => unreachable!(),
        }
    }

    fn logged(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

/// A clock that never sleeps and remembers what it was asked to wait.
#[derive(Default)]
struct Instant0 {
    waits: Mutex<Vec<Duration>>,
}

impl Clock for Instant0 {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn wait(&self, events: &Receiver<Event>, delay: Duration) -> Option<Event> {
        self.waits.lock().unwrap().push(delay);
        events.try_recv().ok()
    }
}

#[test]
fn repeated_quick_exits_restart_with_backoff_then_stop_with_a_plain_message() {
    let clock = Arc::new(Instant0::default());
    let rig = rig_with(&["exit-at-once"], Some(clock.clone()), |_| {});
    let last = rig.until("stopped", |s| matches!(s, EngineState::Stopped { .. }));
    let message = last.message();
    assert!(message.contains("7 times"), "{message}");
    assert!(message.contains("not being restarted"), "{message}");
    assert_eq!(
        *clock.waits.lock().unwrap(),
        [1, 2, 4, 8, 16, 30].map(Duration::from_secs)
    );
}

#[test]
fn each_start_uses_a_new_token() {
    let clock = Arc::new(Instant0::default());
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens");
    let file = tokens.to_str().unwrap().to_owned();
    let rig = rig_with(&["tokens", &file], Some(clock), |_| {});
    let mut seen = Vec::new();
    while seen.len() < 3 {
        seen.push(rig.running().token.expose().to_owned());
    }
    drop(rig);
    let written: Vec<String> = std::fs::read_to_string(&tokens)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(written.len() >= 3);
    assert_eq!(written[..3], seen[..]);
    assert_eq!(
        seen.iter().collect::<HashSet<_>>().len(),
        3,
        "tokens repeated"
    );
}

#[test]
fn the_state_shows_starting_running_then_restarting_in_so_many_seconds() {
    let clock = Arc::new(Instant0::default());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("t");
    let rig = rig_with(&["tokens", file.to_str().unwrap()], Some(clock), |_| {});
    let first = rig.until("starting", |_| true);
    assert!(matches!(first, EngineState::Starting));
    assert_eq!(first.message(), "Starting the engine");
    let endpoint = rig.running();
    assert_eq!(endpoint.addr.ip().to_string(), "127.0.0.1");
    assert_eq!(endpoint.run, 1);
    let restarting = rig.until("restarting", |s| {
        matches!(s, EngineState::Restarting { .. })
    });
    assert_eq!(
        restarting.message(),
        "The engine stopped unexpectedly (exit code 1). Starting it again in 1 second."
    );
    assert!(!rig.supervisor.state().message().is_empty());
}

#[test]
fn the_token_arrives_on_standard_input_and_nowhere_else() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report");
    let rig = rig(&["report", report.to_str().unwrap()]);
    let endpoint = rig.running();
    let token = endpoint.token.expose().to_owned();
    wait_for("the report", || report.exists());
    let text = std::fs::read_to_string(&report).unwrap();
    let (argv, rest) = text.split_once("\nENV\n").unwrap();
    let (env, rest) = rest.split_once("\nTOKEN\n").unwrap();
    let (received, rest) = rest.split_once("\nCWD\n").unwrap();
    let (cwd, dotenv) = rest.split_once("\nDOTENV\n").unwrap();
    assert_eq!(received, token, "the first stdin line");
    // The engine starts in the home the app serves, not in the folder the app was started from.
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap();
    assert_eq!(canonical(Path::new(cwd)), canonical(rig._home.path()));
    assert_eq!(dotenv.trim_end(), "none");
    assert!(!argv.contains(&token), "argv: {argv}");
    assert!(!env.contains(&token), "environment");
    assert!(
        argv.ends_with("desktop-gateway\n--private")
            || argv.ends_with("desktop-gateway\r\n--private"),
        "{argv}"
    );
    // The environment holds only what the supervisor passes.
    let allowed = child_env(std::env::vars_os(), rig._home.path());
    let allowed: HashSet<String> = allowed
        .iter()
        .map(|(n, _)| n.to_string_lossy().to_uppercase())
        .chain(["LLVM_PROFILE_FILE".to_owned()])
        .collect();
    for line in env.lines() {
        let name = line.split('=').next().unwrap().to_uppercase();
        // The system adds a few of its own: `=C:` drive folders on Windows, `__CF_...` on
        // macOS, and an instrumented stand-in sets `__LLVM_PROFILE...`.
        assert!(
            name.is_empty()
                || name.starts_with('=')
                || name.starts_with("__")
                || allowed.contains(&name),
            "unexpected variable {line}"
        );
    }
    assert!(env.contains(&format!("HERMES_HOME={}", rig._home.path().display())));
    for line in rig.logged() {
        assert!(!line.contains(&token), "log line {line}");
    }
    assert!(!format!("{:?}", rig.supervisor.state()).contains(&token));
}

#[test]
fn lines_after_the_ready_line_in_the_same_read_are_kept() {
    let rig = rig(&["burst"]);
    rig.running();
    wait_for("both later lines", || {
        let log = rig.logged();
        log.iter().any(|l| l.contains("after one")) && log.iter().any(|l| l.contains("after two"))
    });
}

#[test]
fn rubbish_and_silence_before_ready_end_the_start_at_the_deadline() {
    let clock = Arc::new(Instant0::default());
    let rig = rig_with(&["rubbish"], Some(clock), |c| {
        c.ready_deadline = Duration::from_secs(3);
    });
    let state = rig.until("restarting", |s| {
        matches!(s, EngineState::Restarting { .. })
    });
    assert!(
        state
            .message()
            .contains("did not report its address within"),
        "{}",
        state.message()
    );
    assert!(rig.logged().iter().any(|l| l.contains("not a ready line")));

    let rig = rig_with(&["silent"], None, |c| {
        c.ready_deadline = Duration::from_millis(300)
    });
    let state = rig.until("restarting", |s| {
        matches!(s, EngineState::Restarting { .. })
    });
    assert!(
        state.message().contains("did not report"),
        "{}",
        state.message()
    );
}

#[test]
fn an_exit_before_ready_is_reported_with_its_status() {
    let clock = Arc::new(Instant0::default());
    let rig = rig_with(&["exit"], Some(clock), |_| {});
    let state = rig.until("restarting", |s| {
        matches!(s, EngineState::Restarting { .. })
    });
    assert_eq!(
        state.message(),
        "The engine stopped before it was ready (exit code 3). Starting it again in 1 second."
    );
}

#[test]
fn a_noisy_error_stream_is_bounded_and_has_nothing_token_shaped() {
    let rig = rig(&["noisy"]);
    let token = rig.running().token.expose().to_owned();
    wait_for("the cap notice", || {
        rig.logged()
            .iter()
            .any(|l| l.contains("further engine output is not logged"))
    });
    let log = rig.logged();
    let bytes: usize = log.iter().map(String::len).sum();
    assert!(bytes < 100_000, "{bytes} bytes logged");
    assert!(
        log.iter().all(|l| l.len() <= 2100),
        "a line was not bounded"
    );
    assert!(log.iter().all(|l| !l.contains(&token)));
    assert!(
        log.iter().any(|l| l.contains("token is [removed] here")),
        "{:?}",
        &log[..3]
    );
    assert!(log.iter().any(|l| l.contains("key [removed] end")));
}

#[test]
fn an_engine_of_another_version_is_refused_without_starting_it() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("started");
    let rig = rig(&["wrong-version", "9.9.9", marker.to_str().unwrap()]);
    let stopped = rig.until("stopped", |s| matches!(s, EngineState::Stopped { .. }));
    assert!(stopped.message().contains("9.9.9"), "{}", stopped.message());
    assert!(
        stopped.message().contains("Update Reformed Agent Desktop"),
        "{}",
        stopped.message()
    );
    assert!(!marker.exists());
    // No restart follows a refusal.
    assert!(matches!(
        rig.states.recv_timeout(Duration::from_millis(300)),
        Err(RecvTimeoutError::Timeout)
    ));
}

#[test]
fn a_version_that_cannot_be_read_or_never_comes_is_refused() {
    let rig = rig(&["bad-version"]);
    let stopped = rig.until("stopped", |s| matches!(s, EngineState::Stopped { .. }));
    assert!(
        stopped.message().contains("version"),
        "{}",
        stopped.message()
    );
}

#[test]
fn a_version_check_that_times_out_is_retried_not_final() {
    let clock = Arc::new(Instant0::default());
    let rig = rig_with(&["hang"], Some(clock.clone()), |c| {
        c.probe_deadline = Duration::from_millis(200)
    });
    let first = rig.until("restarting", |s| {
        matches!(s, EngineState::Restarting { .. })
    });
    assert!(
        first.message().contains("did not answer"),
        "{}",
        first.message()
    );
    // It is a failed start like any other: the backoff runs, then the count stops it.
    let stopped = rig.until("stopped", |s| matches!(s, EngineState::Stopped { .. }));
    assert!(
        stopped.message().contains("7 times"),
        "{}",
        stopped.message()
    );
    assert_eq!(clock.waits.lock().unwrap().len(), 6);
}

#[test]
fn a_missing_engine_is_a_plain_final_state() {
    let rig = rig_with(&["ready"], None, |c| c.engine = c.home.join("missing"));
    let stopped = rig.until("stopped", |s| matches!(s, EngineState::Stopped { .. }));
    assert!(
        stopped.message().contains("could not be started"),
        "{}",
        stopped.message()
    );
}

#[test]
fn a_loss_reported_before_the_engine_is_running_is_ignored() {
    let rig = rig(&["ready"]);
    rig.supervisor.connection_lost(1);
    let endpoint = rig.running();
    assert_eq!(endpoint.run, 1);
    assert!(matches!(
        rig.states.recv_timeout(Duration::from_millis(300)),
        Err(RecvTimeoutError::Timeout)
    ));
}

#[test]
fn a_lost_connection_restarts_the_engine_and_an_old_run_is_ignored() {
    let clock = Arc::new(Instant0::default());
    let rig = rig_with(&["ready"], Some(clock), |_| {});
    let first = rig.running();
    rig.supervisor.connection_lost(first.run + 100);
    assert!(matches!(
        rig.states.recv_timeout(Duration::from_millis(300)),
        Err(RecvTimeoutError::Timeout)
    ));
    rig.supervisor.connection_lost(first.run);
    let state = rig.until("restarting", |s| {
        matches!(s, EngineState::Restarting { .. })
    });
    assert!(
        state
            .message()
            .contains("connection to the engine was lost"),
        "{}",
        state.message()
    );
    let second = rig.running();
    assert_eq!(second.run, first.run + 1);
    assert_ne!(second.token.expose(), first.token.expose());
}

#[test]
fn a_lost_connection_closes_the_pipe_so_the_engine_stops_itself_first() {
    let clock = Arc::new(Instant0::default());
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("eof");
    let rig = rig_with(&["ready", marker.to_str().unwrap()], Some(clock), |_| {});
    let first = rig.running();
    rig.supervisor.connection_lost(first.run);
    rig.until("restarting", |s| {
        matches!(s, EngineState::Restarting { .. })
    });
    assert!(
        marker.exists(),
        "the engine was killed before it saw the pipe close"
    );
}

#[test]
fn an_engine_that_ends_whilst_another_process_holds_its_output_is_noticed() {
    let clock = Arc::new(Instant0::default());
    let rig = rig_with(&["holder"], Some(clock), |_| {});
    rig.running();
    // The stand-in's helper holds the output for 15 s; the end must be seen well before.
    let state = rig.until_within(8, "restarting", |s| {
        matches!(s, EngineState::Restarting { .. })
    });
    assert_eq!(
        state.message(),
        "The engine stopped unexpectedly (exit code 2). Starting it again in 1 second."
    );
}

#[test]
fn closing_the_app_whilst_the_engine_starts_stops_and_reaps_it() {
    let rig = rig_with(&["silent"], None, |c| {
        c.grace = Duration::from_millis(100);
        c.ready_deadline = Duration::from_secs(60);
    });
    rig.until("starting", |_| true);
    std::thread::sleep(Duration::from_millis(300));
    let closing = Instant::now();
    drop(rig);
    assert!(closing.elapsed() < Duration::from_secs(5));
}

#[test]
fn dropping_the_supervisor_ends_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let beat = dir.path().join("beat");
    let rig = rig(&["beat", beat.to_str().unwrap()]);
    rig.running();
    wait_for("beats", || file_len(&beat) > 3);
    drop(rig);
    stops_growing(&beat);
}

#[test]
fn an_engine_that_ignores_the_closed_pipe_is_killed_when_the_supervisor_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let beat = dir.path().join("beat");
    let rig = rig_with(&["stubborn", beat.to_str().unwrap()], None, |c| {
        c.grace = Duration::from_millis(100)
    });
    rig.running();
    wait_for("beats", || file_len(&beat) > 3);
    drop(rig);
    stops_growing(&beat);
}

#[test]
fn closing_the_pipe_alone_stops_the_engine_even_with_another_child_running() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("eof");
    let rig = rig(&["ready", marker.to_str().unwrap()]);
    rig.running();
    // A second child of this process, started after the engine, must not hold the pipe open.
    let mut other = Command::new(fixture())
        .arg("hang")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    drop(rig);
    let seen = marker.exists();
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(
        seen,
        "the engine did not see the pipe close: it was killed instead"
    );
}

#[test]
fn the_child_ends_when_the_app_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let beat = dir.path().join("beat");
    let mut parent = Parent::start(&["beat", beat.to_str().unwrap()], dir.path(), dir.path());
    wait_for("beats", || file_len(&beat) > 3);
    parent.kill();
    stops_growing(&beat);
}

/// Windows only: elsewhere an engine that ignores the pipe outlives a killed app, which is why the
/// job object matters there. The grandchild is started after the job was assigned.
#[cfg(windows)]
#[test]
fn an_engine_and_its_child_that_ignore_the_pipe_end_when_the_app_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let (beat, grand) = (dir.path().join("beat"), dir.path().join("grand"));
    let args = ["stubborn", beat.to_str().unwrap(), grand.to_str().unwrap()];
    let mut parent = Parent::start(&args, dir.path(), dir.path());
    wait_for("both beating", || {
        file_len(&beat) > 3 && file_len(&grand) > 3
    });
    parent.kill();
    stops_growing(&beat);
    stops_growing(&grand);
}

#[test]
fn a_dotenv_in_the_apps_start_folder_is_not_read_by_the_engine() {
    let (start, home, out) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    std::fs::write(
        start.path().join(".env"),
        "HERMES_BASE_URL=http://elsewhere.invalid\n",
    )
    .unwrap();
    let report = out.path().join("report");
    let _parent = Parent::start(
        &["report", report.to_str().unwrap()],
        start.path(),
        home.path(),
    );
    wait_for("the report", || report.exists());
    let text = std::fs::read_to_string(&report).unwrap();
    assert!(text.contains("\nDOTENV\nnone\n"), "{text}");
}
