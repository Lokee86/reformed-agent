//! `hermes [--profile P] gateway ensure --json`, the command upstream Hermes Desktop v0.23.2
//! runs to start or find its local backend (apps/desktop/electron/local-gateway.ts), with
//! upstream's verdict, exit codes and `gateway run` owner (hermes_cli/gateway_runtime_cli.py).
#![cfg(unix)]

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use assert_cmd::cargo::cargo_bin;
use serde_json::Value;

/// A root under /tmp, whose short path leaves room for the socket wherever TMPDIR points.
fn private_root() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    (dir, root)
}

fn hermes(home: &Path, args: &[&str]) -> Output {
    Command::new(cargo_bin("reformed"))
        .env("HERMES_HOME", home)
        .args(args)
        .output()
        .unwrap()
}

fn verdict(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().count(), 1, "one line on stdout: {stdout:?}");
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout:?}"))
}

/// The pid `gateway.lock` names; none while it is empty (between owners).
fn lock_record_pid(home: &Path) -> Option<u32> {
    let raw = std::fs::read(home.join("gateway.lock")).ok()?;
    let lock: Value = serde_json::from_slice(&raw).ok()?;
    u32::try_from(lock["pid"].as_u64()?).ok()
}

fn lock_pid(home: &Path) -> u32 {
    lock_record_pid(home).expect("gateway.lock names an owner")
}

fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .unwrap()
        .success()
}

/// Ends the owner a test started, whatever the test's outcome.
struct Owner(PathBuf);

impl Drop for Owner {
    fn drop(&mut self) {
        if let Ok(raw) = std::fs::read(self.0.join("gateway.lock")) {
            if let Some(pid) = serde_json::from_slice::<Value>(&raw)
                .ok()
                .and_then(|lock| lock["pid"].as_u64())
            {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
        }
    }
}

#[test]
fn ensure_starts_one_gateway_run_owner_and_then_attaches_to_it() {
    let (_dir, home) = private_root();
    let _owner = Owner(home.clone());
    let first = hermes(&home, &["gateway", "ensure", "--json"]);
    let stderr = String::from_utf8_lossy(&first.stderr);
    let ready = verdict(&first);
    assert_eq!(first.status.code(), Some(0), "{ready} {stderr}");
    assert_eq!(ready["state"], "ready");
    let endpoint = &ready["endpoint"];
    assert_eq!(endpoint["profile_id"], home.to_str().unwrap());
    assert_eq!(endpoint["runtime_protocol"], 1);
    assert_eq!(
        endpoint["capabilities"],
        serde_json::json!(["session-authority-v1"])
    );
    assert!(endpoint["api_origin"]
        .as_str()
        .unwrap()
        .starts_with("http://127.0.0.1:"));

    // The owner is a `gateway run` process (upstream's e2e census reads its command line and
    // gateway.lock), detached from the ensure client that started it.
    let pid = lock_pid(&home);
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|raw| String::from_utf8_lossy(&raw).replace('\0', " "))
        .unwrap_or_default();
    if cfg!(target_os = "linux") {
        assert!(cmdline.contains(" gateway run"), "{cmdline:?}");
    }
    let state: Value =
        serde_json::from_slice(&std::fs::read(home.join("gateway_state.json")).unwrap()).unwrap();
    assert_eq!(state["gateway_state"], "running");
    assert_eq!(state["pid"], pid);

    let second = hermes(&home, &["gateway", "ensure", "--json"]);
    let again = verdict(&second);
    assert_eq!(second.status.code(), Some(0), "{again}");
    assert_eq!(again["endpoint"]["instance_id"], endpoint["instance_id"]);
    assert_eq!(lock_pid(&home), pid, "no second owner");

    let stop = hermes(&home, &["gateway", "stop"]);
    assert!(stop.status.success(), "{stop:?}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!alive(pid), "gateway stop ends the owner");
    let deadline = Instant::now() + Duration::from_secs(10);
    while home.join("gateway.sock").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !home.join("gateway.sock").exists(),
        "the owner removed its socket"
    );
}

#[test]
fn concurrent_ensures_converge_on_one_owner() {
    let (_dir, home) = private_root();
    let _owner = Owner(home.clone());
    let clients: Vec<_> = (0..2)
        .map(|_| {
            Command::new(cargo_bin("reformed"))
                .env("HERMES_HOME", &home)
                .args(["gateway", "ensure", "--json"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let verdicts: Vec<Value> = clients
        .into_iter()
        .map(|client| {
            let output = client.wait_with_output().unwrap();
            let ready = verdict(&output);
            assert_eq!(output.status.code(), Some(0), "{ready}");
            ready
        })
        .collect();
    assert_eq!(
        verdicts[0]["endpoint"]["instance_id"],
        verdicts[1]["endpoint"]["instance_id"]
    );
    assert!(alive(lock_pid(&home)));
}

/// A home whose socket path would not fit runs the messaging gateway as before, without local mode.
#[test]
fn gateway_run_in_a_home_too_deep_for_a_socket_runs_without_local_mode() {
    let (_dir, root) = private_root();
    let home = root.join("d".repeat(100));
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut run = Command::new(cargo_bin("reformed"))
        .env("HERMES_HOME", &home)
        .args(["gateway", "run"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid_file = home.join("gateway.pid");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pid_file.exists() && run.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    // Read before the kill: a stopping gateway removes its pid file.
    let ready = run.try_wait().unwrap().is_none() && pid_file.exists();
    let lockless = !home.join("gateway.lock").exists();
    // With no lock to prove it, stop still finds the run by its pid and command line, even
    // whilst another process holds a gateway.lock the run never claims here.
    let _lock = hold_lock(&home, std::process::id());
    let stop = hermes(&home, &["gateway", "stop"]);
    let _ = Command::new("kill").arg(run.id().to_string()).status();
    let output = run.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(ready, "{stderr}");
    assert!(stderr.contains("Desktop local mode is off"), "{stderr}");
    assert!(lockless);
    let stopped = String::from_utf8_lossy(&stop.stdout);
    assert!(stopped.contains("Sent SIGTERM"), "{stopped}");
}

/// In a home too deep for local mode a run claims no lock, so a second run defers to the first
/// by its pid and command line, even whilst another process holds a gateway.lock naming itself.
#[test]
fn a_run_in_a_home_too_deep_for_a_socket_defers_to_the_running_gateway() {
    let (_dir, root) = private_root();
    let home = root.join("d".repeat(100));
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut first = Decoy::start();
    std::fs::write(home.join("gateway.pid"), format!("{}\n", first.0.id())).unwrap();
    let _lock = hold_lock(&home, std::process::id());
    let second = second_run(&home);
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(second.status.success(), "{second:?}");
    assert!(stdout.contains("already appears to be running"), "{stdout}");
    assert!(first.running());
}

/// Runs `gateway run` in `home` until it exits, or for 30 s: a run that does not defer goes on
/// serving, so it is ended rather than waited on forever.
fn second_run(home: &Path) -> Output {
    let mut run = Command::new(cargo_bin("reformed"))
        .env("HERMES_HOME", home)
        .args(["gateway", "run"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while run.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = run.kill();
    run.wait_with_output().unwrap()
}

/// `status` and `restart` must leave the lock inode a live owner holds: a new inode would let a
/// second owner claim the home whilst the first still runs.
#[test]
fn status_and_restart_keep_the_owners_lock_and_one_owner() {
    let (_dir, home) = private_root();
    let _owner = Owner(home.clone());
    let first = hermes(&home, &["gateway", "ensure", "--json"]);
    let ready = verdict(&first);
    assert_eq!(first.status.code(), Some(0), "{ready}");
    let old = lock_pid(&home);
    let inode = || std::fs::metadata(home.join("gateway.lock")).unwrap().ino();
    let before = inode();

    assert!(hermes(&home, &["gateway", "status"]).status.success());
    assert_eq!(inode(), before, "status kept the lock");
    assert!(alive(old));

    let mut restart = Command::new(cargo_bin("reformed"))
        .env("HERMES_HOME", &home)
        .args(["gateway", "restart"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while lock_record_pid(&home) != Some(restart.id()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let owner = lock_record_pid(&home);
    let _ = restart.kill();
    let _ = restart.wait();
    assert_eq!(owner, Some(restart.id()), "the restarted run owns the home");
    assert_eq!(inode(), before, "restart kept the lock inode");
    assert!(!alive(old), "the old owner is gone");
}

/// A signalled run withdraws local mode before its slower shutdown, so ensure cannot report it
/// ready once its pid file is gone: by the time it says it is shutting down, the socket and state
/// file are gone.
#[test]
fn a_signalled_run_withdraws_local_mode_before_it_shuts_down() {
    use std::io::{BufRead, BufReader};
    let (_dir, home) = private_root();
    let _owner = Owner(home.clone());
    let mut run = Command::new(cargo_bin("reformed"))
        .env("HERMES_HOME", &home)
        .args(["gateway", "run"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(run.stdout.take().unwrap()).lines();
    let mut next_line_starting = |prefix: &str| {
        lines
            .by_ref()
            .map_while(Result::ok)
            .any(|line| line.starts_with(prefix))
    };
    assert!(next_line_starting("Gateway is ready"), "the run started");
    assert!(home.join("gateway.sock").exists());
    let signalled = Command::new("kill")
        .args(["-TERM", &run.id().to_string()])
        .status()
        .unwrap();
    assert!(signalled.success());
    assert!(next_line_starting("Shutting down gateway"));
    assert!(!home.join("gateway.sock").exists(), "socket still served");
    assert!(!home.join("gateway_state.json").exists());
    assert!(run.wait().unwrap().success());
}

/// `gateway stop` sends SIGTERM as soon as the pid file names the owner, before the owner has
/// reported ready: the owner must already be listening then, or it dies leaving its socket.
/// The window is short, so without listeners this fails only intermittently (often under load):
/// a green run is not proof.
#[test]
fn a_run_signalled_once_its_pid_file_appears_still_shuts_down() {
    let (_dir, home) = private_root();
    let _owner = Owner(home.clone());
    let mut run = Command::new(cargo_bin("reformed"))
        .env("HERMES_HOME", &home)
        .args(["gateway", "run"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid_file = home.join("gateway.pid");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pid_file.exists() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(pid_file.exists(), "the run wrote its pid file");
    let signalled = Command::new("kill")
        .args(["-TERM", &run.id().to_string()])
        .status()
        .unwrap();
    assert!(signalled.success());
    let status = wait_for_signalled_gateway(&mut run);
    assert!(status.success(), "the run ended on the signal: {status:?}");
    assert!(!home.join("gateway.sock").exists(), "the socket was left");
    assert!(!home.join("gateway_state.json").exists());
}

/// The first `gateway stop` removes the pid file, so a run whose shutdown hangs is found only by
/// the gateway.lock it still holds: a second stop must say it is still stopping, not that nothing
/// runs.
#[test]
fn stop_reports_a_run_still_holding_the_lock_as_stopping() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let (_dir, home) = private_root();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(home.join("gateway.lock"))
        .unwrap();
    // SAFETY: flock on a descriptor `lock` keeps open; LOCK_NB makes it return at once.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let stop = hermes(&home, &["gateway", "stop"]);
    let stdout = String::from_utf8_lossy(&stop.stdout);
    assert!(stop.status.success(), "{stop:?}");
    assert!(stdout.contains("still stopping"), "{stdout}");

    drop(lock);
    let stop = hermes(&home, &["gateway", "stop"]);
    let stdout = String::from_utf8_lossy(&stop.stdout);
    assert!(stdout.contains("nothing to stop"), "{stdout}");
}

/// A process that reused a dead gateway's pid, as the gateway commands see it: its command line
/// reads as a gateway run's, but it holds no home's gateway.lock.
struct Decoy(std::process::Child);

impl Decoy {
    fn start() -> Self {
        use std::os::unix::process::CommandExt;
        let child = Command::new("sleep")
            .arg0("hermes gateway run")
            .arg("60")
            .spawn()
            .unwrap();
        Self(child)
    }

    /// Still running a moment after the command under test returned: a SIGTERM sent to it would
    /// have ended it by then.
    fn running(&mut self) -> bool {
        std::thread::sleep(Duration::from_millis(300));
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Decoy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_hermes(home: &Path, args: &[&str]) -> std::process::Child {
    Command::new(cargo_bin("reformed"))
        .env("HERMES_HOME", home)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

fn wait_for_signalled_gateway(child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("gateway did not exit after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether `child` wrote its pid to `<home>/gateway.pid` within `limit`; ends it either way.
fn wrote_pid_file_within(home: &Path, mut child: std::process::Child, limit: Duration) -> bool {
    let wrote = pid_file_names_within(home, &mut child, limit);
    let _ = child.kill();
    let _ = child.wait();
    wrote
}

/// Whether `child` wrote its pid to `<home>/gateway.pid` within `limit`, leaving it running.
fn pid_file_names_within(home: &Path, child: &mut std::process::Child, limit: Duration) -> bool {
    let pid_file = home.join("gateway.pid");
    let id = child.id();
    let names_child = || {
        std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok())
            == Some(id)
    };
    let deadline = Instant::now() + limit;
    while !names_child() && child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    names_child()
}

/// Holds `<home>/gateway.lock` as a run does, its record naming `pid`, until the file is dropped.
fn hold_lock(home: &Path, pid: u32) -> std::fs::File {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let mut lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(home.join("gateway.lock"))
        .unwrap();
    // SAFETY: flock on a descriptor `lock` keeps open; LOCK_NB makes it return at once.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    write!(lock, r#"{{"pid":{pid}}}"#).unwrap();
    lock
}

/// A pid file naming a process that is not the home's gateway (its pid reused) must not get that
/// process signalled: `stop` signals only the pid the live holder of gateway.lock names.
#[test]
fn stop_signals_no_pid_the_lock_does_not_name() {
    let (_dir, home) = private_root();
    let pid_file = home.join("gateway.pid");
    let mut decoy = Decoy::start();

    // No run holds the lock.
    std::fs::write(&pid_file, format!("{}\n", decoy.0.id())).unwrap();
    let stop = hermes(&home, &["gateway", "stop"]);
    let stdout = String::from_utf8_lossy(&stop.stdout);
    assert!(stop.status.success(), "{stop:?}");
    assert!(!stdout.contains("Sent SIGTERM"), "{stdout}");
    assert!(decoy.running(), "stop signalled a free lock's stale pid");
    assert!(!pid_file.exists(), "the stale pid file stayed");

    // Another process holds it.
    let _lock = hold_lock(&home, std::process::id());
    std::fs::write(&pid_file, format!("{}\n", decoy.0.id())).unwrap();
    let stop = hermes(&home, &["gateway", "stop"]);
    let stdout = String::from_utf8_lossy(&stop.stdout);
    assert!(!stdout.contains("Sent SIGTERM"), "{stdout}");
    assert!(
        decoy.running(),
        "stop signalled a pid the lock does not name"
    );
}

/// `restart` stops only what `stop` would: the decoy in a stale pid file lives on, and the
/// restarted run becomes the home's gateway.
#[test]
fn restart_signals_no_pid_the_lock_does_not_name() {
    let (_dir, home) = private_root();
    let mut decoy = Decoy::start();
    std::fs::write(home.join("gateway.pid"), format!("{}\n", decoy.0.id())).unwrap();
    let restart = spawn_hermes(&home, &["gateway", "restart"]);
    let started = wrote_pid_file_within(&home, restart, Duration::from_secs(60));
    assert!(decoy.running(), "restart signalled the decoy");
    assert!(started, "the restarted run did not start");
}

/// A run that owns the home replaces a pid file naming another process instead of reading it as a
/// gateway already running.
#[test]
fn run_replaces_a_pid_file_the_lock_does_not_name() {
    let (_dir, home) = private_root();
    let mut decoy = Decoy::start();
    std::fs::write(home.join("gateway.pid"), format!("{}\n", decoy.0.id())).unwrap();
    let run = spawn_hermes(&home, &["gateway", "run"]);
    let started = wrote_pid_file_within(&home, run, Duration::from_secs(60));
    assert!(started, "the run deferred to the decoy");
    assert!(decoy.running());
}

/// A gateway.lock restart cannot use (here a link) is not waited on for restart's full 30 s: the
/// run starts at once, without local mode, and names the refusal itself.
#[test]
fn restart_does_not_wait_on_a_lock_it_cannot_use() {
    let (_dir, home) = private_root();
    std::os::unix::fs::symlink(home.join("elsewhere"), home.join("gateway.lock")).unwrap();
    // A stale pid file, as a crashed run leaves.
    let mut gone = Command::new("true").spawn().unwrap();
    let dead = gone.id();
    gone.wait().unwrap();
    std::fs::write(home.join("gateway.pid"), format!("{dead}\n")).unwrap();
    let restart = spawn_hermes(&home, &["gateway", "restart"]);
    assert!(
        wrote_pid_file_within(&home, restart, Duration::from_secs(25)),
        "restart waited on the refused lock"
    );
}

/// A run claiming the lock rewrites its record only once it holds the lock, so for a moment the
/// record still names the crashed owner. Once reused, that pid must not be signalled: the holder's
/// pid must also read as a gateway process.
#[test]
fn stop_signals_no_lock_holder_that_is_not_a_gateway() {
    let (_dir, home) = private_root();
    let mut sleeper = Decoy(Command::new("sleep").arg("60").spawn().unwrap());
    let _lock = hold_lock(&home, sleeper.0.id());
    std::fs::write(home.join("gateway.pid"), format!("{}\n", sleeper.0.id())).unwrap();
    let stop = hermes(&home, &["gateway", "stop"]);
    let stdout = String::from_utf8_lossy(&stop.stdout);
    assert!(!stdout.contains("Sent SIGTERM"), "{stdout}");
    assert!(
        sleeper.running(),
        "stop signalled a holder that is not a gateway"
    );
}

/// A gateway.lock this user cannot write leaves the run without the lock whilst the read-only
/// probe finds it free, so `stop` must still find the run by its pid and command line.
#[test]
fn stop_signals_a_run_a_read_only_lock_left_lockless() {
    let (_dir, home) = private_root();
    let lock = home.join("gateway.lock");
    std::fs::write(&lock, "").unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&lock).is_ok() {
        eprintln!("skipped: this user can write a mode 0400 file, so the run claims the lock");
        return;
    }
    let mut run = spawn_hermes(&home, &["gateway", "run"]);
    let ready = pid_file_names_within(&home, &mut run, Duration::from_secs(60));
    let stop = hermes(&home, &["gateway", "stop"]);
    let status = wait_for_signalled_gateway(&mut run);
    assert!(ready, "the run did not start");
    let stdout = String::from_utf8_lossy(&stop.stdout);
    assert!(stdout.contains("Sent SIGTERM"), "{stdout}");
    assert!(status.success(), "the run ended on the signal: {status:?}");
}

/// Holds a mode 0400 `<home>/gateway.lock` exclusively, as another process of this user can
/// (flock needs no write access), its record naming this test; None when this user can write the
/// file anyway, so a run would claim it.
fn hold_read_only_lock(home: &Path) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let lock = home.join("gateway.lock");
    std::fs::write(&lock, format!(r#"{{"pid":{}}}"#, std::process::id())).unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&lock).is_ok() {
        eprintln!("skipped: this user can write a mode 0400 file, so the run claims the lock");
        return None;
    }
    let file = std::fs::File::open(&lock).unwrap();
    // SAFETY: flock on a descriptor `file` keeps open; LOCK_NB makes it return at once.
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    Some(file)
}

/// A read-only gateway.lock another process holds leaves the run lockless, so `stop` must find the
/// run by its pid and command line, not by the pid the holder's record names.
#[test]
fn stop_signals_a_lockless_run_whilst_another_process_holds_a_read_only_lock() {
    let (_dir, home) = private_root();
    let Some(_lock) = hold_read_only_lock(&home) else {
        return;
    };
    let mut run = spawn_hermes(&home, &["gateway", "run"]);
    let ready = pid_file_names_within(&home, &mut run, Duration::from_secs(60));
    let stop = hermes(&home, &["gateway", "stop"]);
    let status = wait_for_signalled_gateway(&mut run);
    assert!(ready, "the run did not start");
    let stdout = String::from_utf8_lossy(&stop.stdout);
    assert!(stdout.contains("Sent SIGTERM"), "{stdout}");
    assert!(status.success(), "the run ended on the signal: {status:?}");
}

/// Whilst another process holds a read-only gateway.lock, a second run claims no lock either, so
/// it defers to the running gateway by its pid and command line.
#[test]
fn a_run_defers_to_a_lockless_run_whilst_another_process_holds_a_read_only_lock() {
    let (_dir, home) = private_root();
    let Some(_lock) = hold_read_only_lock(&home) else {
        return;
    };
    let mut first = Decoy::start();
    std::fs::write(home.join("gateway.pid"), format!("{}\n", first.0.id())).unwrap();
    let second = second_run(&home);
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(second.status.success(), "{second:?}");
    assert!(stdout.contains("already appears to be running"), "{stdout}");
    assert!(first.running());
}

/// A run without the lock (here a refused link) that is slow to stop is waited on before restart
/// starts the next run, so 2 runs never share the home.
#[test]
fn restart_waits_for_a_lockless_run_it_signalled() {
    use std::os::unix::process::CommandExt;
    let (_dir, home) = private_root();
    std::os::unix::fs::symlink(home.join("elsewhere"), home.join("gateway.lock")).unwrap();
    // A gateway run that takes 10 s to stop on SIGTERM, reaped by a thread so no zombie remains.
    let mut old = Command::new("sh")
        .arg0("hermes gateway run")
        .args([
            "-c",
            "trap 'sleep 10; exit 0' TERM; while :; do sleep 0.1; done",
        ])
        .spawn()
        .unwrap();
    let old_pid = old.id();
    std::fs::write(home.join("gateway.pid"), format!("{old_pid}\n")).unwrap();
    let (ended, reaped) = std::sync::mpsc::channel();
    let reaper = std::thread::spawn(move || {
        let _ = old.wait();
        let _ = ended.send(());
    });
    let mut restart = spawn_hermes(&home, &["gateway", "restart"]);
    let started = pid_file_names_within(&home, &mut restart, Duration::from_secs(60));
    // The reaper reports a moment after the wait returns; without the wait the old run would
    // still have about 10 s to live.
    let old_ended_first = reaped.recv_timeout(Duration::from_millis(500)).is_ok();
    let _ = restart.kill();
    let _ = restart.wait();
    if !old_ended_first {
        let _ = Command::new("kill")
            .args(["-9", &old_pid.to_string()])
            .status();
    }
    let _ = reaper.join();
    assert!(started, "the restarted run did not start");
    assert!(
        old_ended_first,
        "restart started a run whilst the old one was stopping"
    );
}

/// A run that cannot own the home must leave the owner's pid file alone, even when the file names
/// a dead pid: removing it would leave a ready owner that `gateway stop` cannot find.
#[test]
fn a_run_refused_the_lock_leaves_the_pid_file() {
    let (_dir, home) = private_root();
    let _owner = Owner(home.clone());
    let first = hermes(&home, &["gateway", "ensure", "--json"]);
    let ready = verdict(&first);
    assert_eq!(first.status.code(), Some(0), "{ready}");
    let pid_file = home.join("gateway.pid");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pid_file.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    // As a second run sees it when it reads the pid file before the owner rewrites it.
    let mut gone = Command::new("true").spawn().unwrap();
    let dead = gone.id();
    gone.wait().unwrap();
    std::fs::write(&pid_file, format!("{dead}\n")).unwrap();

    let second = hermes(&home, &["gateway", "run"]);
    assert!(!second.status.success(), "the second run was refused");
    assert_eq!(
        std::fs::read_to_string(&pid_file).unwrap().trim(),
        dead.to_string(),
        "the refused run left the pid file"
    );
}

#[test]
fn profile_selects_the_named_profile_home_or_the_root_for_default() {
    let (_dir, root) = private_root();
    let work = root.join("profiles").join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::set_permissions(
        root.join("profiles"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _owners = (Owner(root.clone()), Owner(work.clone()));

    let named = hermes(&root, &["--profile", "work", "gateway", "ensure", "--json"]);
    let named_verdict = verdict(&named);
    assert_eq!(named.status.code(), Some(0), "{named_verdict}");
    assert_eq!(
        named_verdict["endpoint"]["profile_id"],
        work.to_str().unwrap()
    );
    assert!(work.join("gateway.lock").exists());
    assert!(!root.join("gateway.lock").exists());

    let default = hermes(
        &root,
        &["--profile", "default", "gateway", "ensure", "--json"],
    );
    let default_verdict = verdict(&default);
    assert_eq!(default.status.code(), Some(0), "{default_verdict}");
    assert_eq!(
        default_verdict["endpoint"]["profile_id"],
        root.to_str().unwrap()
    );
    assert_ne!(
        default_verdict["endpoint"]["instance_id"],
        named_verdict["endpoint"]["instance_id"]
    );
}

#[test]
fn a_missing_or_invalid_profile_is_refused_before_anything_runs() {
    let (_dir, root) = private_root();
    for (name, message) in [
        ("nope", "Profile 'nope' does not exist"),
        ("../escape", "Invalid profile name"),
    ] {
        let output = hermes(&root, &["--profile", name, "gateway", "ensure", "--json"]);
        assert_eq!(output.status.code(), Some(1), "{name}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{name}: {stderr}");
        assert!(output.stdout.is_empty(), "{name}");
    }
    assert!(!root.join("gateway.lock").exists());
}

#[test]
fn an_unusable_timeout_is_an_invalid_invocation() {
    let (_dir, home) = private_root();
    for timeout in ["soon", "-1", "nan", "1e20"] {
        let output = hermes(
            &home,
            &["gateway", "ensure", "--json", "--timeout", timeout],
        );
        assert_eq!(output.status.code(), Some(2), "{timeout}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            r#"{"endpoint":null,"reason_code":"invalid_invocation","state":"inaccessible"}"#,
            "{timeout}"
        );
    }
    assert!(!home.join("gateway.lock").exists());
}
