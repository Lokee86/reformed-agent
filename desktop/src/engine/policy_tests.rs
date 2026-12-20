//! Unit and subprocess regression tests for managed-policy forwarding, relative profile path
//! resolution, admissions-lock/volatile-queue refusal, and probe-excluded runtime measurement.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::channel;
use std::time::Duration;
use std::time::Instant;

use tempfile::TempDir;

use super::Clock;
use super::Config;
use super::DurableStatus;
use super::EngineState;
use super::Event;
use super::Supervisor;
use super::child_env;
use super::is_allowed_env_name;
use super::launch::ADMISSIONS_LOCK_FILE;
use super::launch::check_admissions_lock;
use super::launch::command;
use super::launch::describe_admissions_lock_error;
use super::launch::resolve_path_against;
use super::launch::resolve_relative_env_path;
use super::launch_tests::FastClock;
use super::launch_tests::fake_engine_config;
use super::supervisor::Outcome;
use super::supervisor::WatchStep;
use super::supervisor::await_ready;
use super::supervisor::step_running;
use super::tests::FakeChild;
use super::tests::await_ready_noop;
use super::words::is_volatile_admissions_warning;

struct ProbeAfterClock {
    marker: PathBuf,
    post_probe_calls: AtomicUsize,
}

impl Clock for ProbeAfterClock {
    fn now(&self) -> Duration {
        if !self.marker.is_file() {
            return Duration::ZERO;
        }
        let call = self.post_probe_calls.fetch_add(1, Ordering::Relaxed);
        Duration::from_secs(35 + (call as u64) * 5)
    }

    fn wait(&self, events: &Receiver<Event>, _delay: Duration) -> Option<Event> {
        events.try_recv().ok()
    }
}

struct JumpClock {
    calls: AtomicUsize,
}

impl Clock for JumpClock {
    fn now(&self) -> Duration {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        Duration::from_secs((call as u64) * 60)
    }

    fn wait(&self, events: &Receiver<Event>, _delay: Duration) -> Option<Event> {
        events.try_recv().ok()
    }
}

fn wait_stopped(rx: &Receiver<EngineState>) -> String {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let EngineState::Stopped { reason } = rx.recv_timeout(left).expect("expected Stopped") {
            return reason;
        }
    }
}

#[test]
fn relative_home_and_managed_dir_paths_resolve_against_cwd_while_absolute_stays_unchanged() {
    let base = Path::new("/work");
    let abs = std::env::current_dir().expect("cwd");
    assert_eq!(resolve_path_against(&abs, Some(base)), abs);
    assert_eq!(
        resolve_path_against(Path::new("profile"), Some(base)),
        base.join("profile")
    );
    assert_eq!(
        resolve_path_against(Path::new("profile"), None),
        PathBuf::from("profile")
    );

    let mut env_vars = vec![
        (
            OsString::from("HERMES_MANAGED_DIR"),
            OsString::from("managed"),
        ),
        (OsString::from("hermes_managed_dir"), OsString::from("   ")),
        (OsString::from("HERMES_MANAGED_DIR"), OsString::from("")),
        (OsString::from("PATH"), OsString::from("rel/bin")),
    ];
    resolve_relative_env_path(&mut env_vars, "HERMES_MANAGED_DIR", Some(base));
    assert_eq!(env_vars[0].1, base.join("managed").into_os_string());
    assert_eq!(env_vars[1].1, base.join("   ").into_os_string());
    assert_eq!(env_vars[2].1, OsString::from(""));
    assert_eq!(env_vars[3].1, OsString::from("rel/bin"));

    let rel_cfg = Config::new(PathBuf::from("reformed"), PathBuf::from("rel-profile"));
    let cmd = command(&rel_cfg, &["--version"]);
    let expected = abs.join("rel-profile");
    assert_eq!(cmd.get_current_dir(), Some(expected.as_path()));
    let exported_home = cmd
        .get_envs()
        .find(|(k, _)| *k == OsStr::new("HERMES_HOME"))
        .and_then(|(_, v)| v);
    assert_eq!(exported_home, Some(expected.as_os_str()));

    let abs_cfg = Config::new(PathBuf::from("reformed"), abs.clone());
    let abs_cmd = command(&abs_cfg, &["--version"]);
    assert_eq!(abs_cmd.get_current_dir(), Some(abs.as_path()));
}

#[test]
fn child_env_preserves_managed_policy_vars_and_still_blocks_secrets() {
    let vars = [
        ("HERMES_MANAGED_DIR", "/etc/reformed-managed"),
        ("hermes_ignore_user_config", "1"),
        ("HERMES_DASHBOARD_SESSION_TOKEN", "secret-session"),
        ("HERMES_API_KEY", "secret-key"),
        ("REFORMED_AGENT_BIN", "/tmp/evil"),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));

    let scrubbed = child_env(vars, Path::new("/pinned"));
    let names: Vec<String> = scrubbed
        .iter()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec![
            "HERMES_MANAGED_DIR",
            "hermes_ignore_user_config",
            "HERMES_HOME",
        ]
    );
    assert!(is_allowed_env_name(OsStr::new("HERMES_MANAGED_DIR")));
    assert!(is_allowed_env_name(OsStr::new("HERMES_IGNORE_USER_CONFIG")));
    assert!(!is_allowed_env_name(OsStr::new("HERMES_API_KEY")));
}

#[test]
fn admissions_lock_probe_allows_missing_or_unlocked_and_refuses_held_or_unreadable_lock() {
    let temp = TempDir::new().expect("tempdir");
    let lock_path = temp.path().join(ADMISSIONS_LOCK_FILE);

    assert_eq!(check_admissions_lock(temp.path()), Ok(()));
    assert!(!lock_path.exists());

    fs::write(&lock_path, b"").expect("create unlocked lock file");
    assert_eq!(check_admissions_lock(temp.path()), Ok(()));

    let holder = fs::OpenOptions::new()
        .write(true)
        .open(&lock_path)
        .expect("open lock holder");
    holder.try_lock().expect("hold exclusive lock");
    let held_err = check_admissions_lock(temp.path()).expect_err("held lock must fail");
    assert!(held_err.contains("Another gateway already owns"));
    drop(holder);
    assert_eq!(check_admissions_lock(temp.path()), Ok(()));

    fs::remove_file(&lock_path).expect("remove lock file");
    fs::create_dir(&lock_path).expect("directory obstacle at lock path");
    let dir_err = check_admissions_lock(temp.path()).expect_err("directory obstacle must fail");
    assert!(dir_err.contains("Cannot verify prompt-store ownership"));

    let would_block =
        describe_admissions_lock_error(&lock_path, &io::Error::from(io::ErrorKind::WouldBlock));
    assert!(would_block.contains("Another gateway already owns"));
    let other_err = describe_admissions_lock_error(&lock_path, &io::Error::other("denied"));
    assert!(other_err.contains("Cannot verify prompt-store ownership"));
}

#[test]
fn volatile_warning_stops_supervisor_during_ready_and_running_and_ignores_stale_runs() {
    assert!(is_volatile_admissions_warning(
        "WARN desktop prompts are kept in memory only: cannot lock"
    ));
    assert!(is_volatile_admissions_warning(
        "prompts are kept in memory only, recovery failed: corrupt"
    ));
    assert!(!is_volatile_admissions_warning("normal engine log line"));

    let mut child = FakeChild::new(10);
    let (tx, rx) = channel();
    let grace = Duration::from_millis(20);
    tx.send(Event::Volatile(1)).expect("stale volatile");
    tx.send(Event::Ready(2, 5556)).expect("current ready");
    let tx_probe = tx.clone();
    let mut send_ready = move |_: u16, _: Duration| {
        tx_probe
            .send(Event::Durable(2, DurableStatus::Ready))
            .expect("durable ready");
    };
    assert_eq!(
        await_ready(
            &mut child,
            Duration::from_secs(1),
            grace,
            &rx,
            2,
            &mut send_ready,
        ),
        Ok(5556)
    );
    assert!(!child.stopped);
    tx.send(Event::Volatile(2)).expect("current volatile");
    let res = await_ready_noop(&mut child, Duration::from_secs(1), grace, &rx, 2);
    assert!(matches!(res, Err(Outcome::Fatal(ref m)) if m.contains("durable prompt storage")));
    assert!(child.stopped);

    let mut child2 = FakeChild::new(10);
    assert_eq!(
        step_running(&mut child2, grace, Ok(Event::Volatile(99)), 5),
        WatchStep::KeepWaiting
    );
    assert!(!child2.stopped);
    let stopped = step_running(&mut child2, grace, Ok(Event::Volatile(5)), 5);
    assert!(matches!(
        stopped,
        WatchStep::Done(Outcome::Fatal(ref m)) if m.contains("durable prompt storage")
    ));
    assert!(child2.stopped);
}

#[test]
fn supervisor_refuses_locked_home_and_volatile_child_output() {
    let locked_dir = TempDir::new().expect("tempdir");
    let lock_path = locked_dir.path().join(ADMISSIONS_LOCK_FILE);
    let holder = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .expect("open lock");
    holder.try_lock().expect("hold admissions lock");
    let cfg_locked = fake_engine_config(
        locked_dir.path(),
        "ready",
        43230,
        env!("CARGO_PKG_VERSION"),
        &[],
        Arc::new(Mutex::new(Vec::new())),
    );
    let (tx1, rx1) = channel();
    let _sup1 = Supervisor::start_with_clock(
        cfg_locked,
        Arc::new(FastClock::default()),
        Arc::new(move |s: &EngineState| _ = tx1.send(s.clone())),
    );
    assert!(wait_stopped(&rx1).contains("Another gateway already owns"));
    drop(holder);

    let vol_dir = TempDir::new().expect("tempdir");
    let cfg_vol = fake_engine_config(
        vol_dir.path(),
        "volatile",
        43231,
        env!("CARGO_PKG_VERSION"),
        &[],
        Arc::new(Mutex::new(Vec::new())),
    );
    let (tx2, rx2) = channel();
    let _sup2 = Supervisor::start_with_clock(
        cfg_vol,
        Arc::new(FastClock::default()),
        Arc::new(move |s: &EngineState| _ = tx2.send(s.clone())),
    );
    assert!(wait_stopped(&rx2).contains("durable prompt storage"));
}

#[test]
fn supervisor_excludes_version_probe_from_child_runtime() {
    let probe_dir = TempDir::new().expect("tempdir");
    let probe_marker = probe_dir.path().join("probe-done.txt");
    let cfg_probe = fake_engine_config(
        probe_dir.path(),
        "exit-after-ready",
        43232,
        env!("CARGO_PKG_VERSION"),
        &[(
            "FAKE_PROBE_MARKER",
            probe_marker.to_str().expect("utf8 marker path"),
        )],
        Arc::new(Mutex::new(Vec::new())),
    );
    let clock = Arc::new(ProbeAfterClock {
        marker: probe_marker,
        post_probe_calls: AtomicUsize::new(0),
    });
    let (tx3, rx3) = channel();
    let _sup3 = Supervisor::start_with_clock(
        cfg_probe,
        clock,
        Arc::new(move |s: &EngineState| _ = tx3.send(s.clone())),
    );
    assert!(wait_stopped(&rx3).contains("7 times"));

    let timeout_dir = TempDir::new().expect("tempdir");
    let mut cfg_timeout = fake_engine_config(
        timeout_dir.path(),
        "ready",
        43233,
        "hang",
        &[],
        Arc::new(Mutex::new(Vec::new())),
    );
    cfg_timeout.probe_deadline = Duration::from_millis(60);
    let (tx4, rx4) = channel();
    let _sup4 = Supervisor::start_with_clock(
        cfg_timeout,
        Arc::new(JumpClock {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(move |s: &EngineState| _ = tx4.send(s.clone())),
    );
    assert!(wait_stopped(&rx4).contains("7 times"));
}
