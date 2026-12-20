//! Spawning one child `reformed desktop-gateway --private` process with scrubbed environment,
//! stdin token handoff, bounded redacted output pumping, and graceful stop/reap.

use std::env;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::Config;
use super::Log;
use super::env::child_env;
use super::platform::new_child_command;
use super::supervisor::Event;
use super::token::Token;
use super::words::is_volatile_admissions_warning;
use super::words::judge_version;
use super::words::parse_ready;
use super::words::redact;
use super::words::span;

/// Maximum bytes read for a single captured line before splitting.
const MAX_LINE: u64 = 2048;
/// Maximum bytes logged per output stream before silencing further output (64 KiB).
const LOG_BYTES: usize = 65_536;
/// Lock filename held exclusively by the gateway owning `<home>/desktop_admissions.db`.
pub(super) const ADMISSIONS_LOCK_FILE: &str = "desktop_admissions.lock";
const MANAGED_DIR_ENV: &str = "HERMES_MANAGED_DIR";

/// Process handle interface used by the supervisor so lifecycle transitions stay unit-testable.
pub(super) trait ManagedChild {
    fn stop(&mut self, grace: Duration);
    fn ended(&mut self) -> bool;
    fn reap(&mut self) -> String;
}

/// Resolves `path` against `base` when relative, preserving existing absolute paths.
pub(super) fn resolve_path_against(path: &Path, base: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match base {
        Some(dir) => dir.join(path),
        None => path.to_path_buf(),
    }
}

/// Resolves `home` against the parent working directory when relative.
pub(super) fn resolve_config_home(home: &Path) -> PathBuf {
    let cwd = env::current_dir().ok();
    resolve_path_against(home, cwd.as_deref())
}

/// Resolves any non-empty relative value for `target_name` against `base` before changing CWD.
pub(super) fn resolve_relative_env_path(
    vars: &mut [(OsString, OsString)],
    target_name: &str,
    base: Option<&Path>,
) {
    for (name, val) in vars {
        if name.eq_ignore_ascii_case(target_name) && !val.is_empty() {
            let resolved = resolve_path_against(Path::new(val.as_os_str()), base);
            *val = resolved.into_os_string();
        }
    }
}

/// Formats an admissions-lock probe failure into a clear refusal message.
pub(super) fn describe_admissions_lock_error(path: &Path, err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::WouldBlock {
        format!(
            "Another gateway already owns this profile's prompt store (lock {}). Close that gateway or connect to it directly in Gateway settings.",
            path.display()
        )
    } else {
        format!(
            "Cannot verify prompt-store ownership ({}): {err}. Close any other gateway or connect to it directly in Gateway settings.",
            path.display()
        )
    }
}

/// Refuses auto-spawning a private child when another gateway already holds the home's
/// `desktop_admissions.lock` (which would force a volatile in-memory prompt queue).
pub(super) fn check_admissions_lock(home: &Path) -> Result<(), String> {
    let path = home.join(ADMISSIONS_LOCK_FILE);
    let file = match OpenOptions::new().write(true).open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(describe_admissions_lock_error(&path, &err)),
    };
    if let Err(err) = file.try_lock().map_err(io::Error::from) {
        return Err(describe_admissions_lock_error(&path, &err));
    }
    let _ = file.unlock();
    Ok(())
}

/// Builds a scrubbed `Command` running inside resolved `config.home` with `HERMES_HOME` pinned.
pub(super) fn command(config: &Config, tail: &[&str]) -> Command {
    let cwd = env::current_dir().ok();
    let home = resolve_path_against(&config.home, cwd.as_deref());
    let mut env_vars = child_env(env::vars_os(), &home);
    resolve_relative_env_path(&mut env_vars, MANAGED_DIR_ENV, cwd.as_deref());
    let mut cmd = new_child_command(&config.engine);
    cmd.current_dir(&home)
        .args(&config.prefix_args)
        .args(tail)
        .env_clear()
        .envs(env_vars)
        .envs(config.extra_env.iter().cloned())
        .env("HERMES_HOME", &home);
    cmd
}

/// Result of running `<engine> --version`.
pub(super) enum Probe {
    Match,
    Refused(String),
    NoAnswer(String),
}

/// Probes the child engine version within `config.probe_deadline`.
pub(super) fn probe_version(config: &Config) -> io::Result<Probe> {
    let mut child = command(config, &["--version"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let out = child.stdout.take().expect("standard output was piped");
    let (tx, answer) = channel();
    thread::spawn(move || {
        let mut text = Vec::new();
        let _ = out.take(MAX_LINE).read_to_end(&mut text);
        let _ = tx.send(String::from_utf8_lossy(&text).into_owned());
    });
    let answered = answer.recv_timeout(config.probe_deadline);
    let _ = child.kill();
    let _ = child.wait();
    let Ok(text) = answered else {
        return Ok(Probe::NoAnswer(format!(
            "The engine did not answer its version check within {}",
            span(config.probe_deadline)
        )));
    };
    Ok(match judge_version(&text, &config.expected_version) {
        Ok(()) => Probe::Match,
        Err(message) => Probe::Refused(message),
    })
}

/// Formats an optional process exit code without relying on OS-specific kill semantics.
pub(super) fn describe_exit_code(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("exit code {code}"),
        None => "ended by the system".to_owned(),
    }
}

/// One live child gateway process, reaped cleanly when stopped or dropped.
pub(super) struct Running {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl ManagedChild for Running {
    fn stop(&mut self, grace: Duration) {
        drop(self.stdin.take());
        let deadline = Instant::now() + grace;
        while matches!(self.child.try_wait(), Ok(None)) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }

    fn ended(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    fn reap(&mut self) -> String {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let code = self.child.wait().ok().and_then(|exit| exit.code());
        describe_exit_code(code)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.reap();
    }
}

/// Spawns `reformed desktop-gateway --private`, writes `token` on line 1 of stdin (keeping the
/// pipe open so EOF stops the child), and pumps stdout/stderr through the log redactor.
pub(super) fn start(
    config: &Config,
    token: &Token,
    run: u64,
    events: &Sender<Event>,
) -> io::Result<Running> {
    let mut child = command(config, &["desktop-gateway", "--private"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("standard input was piped");
    let out = child.stdout.take().expect("standard output was piped");
    let err = child.stderr.take().expect("standard error was piped");

    // A failed write means the child already exited; Closed is reported by the stdout pump.
    let _ = stdin.write_all(token.expose().as_bytes());
    let _ = stdin.write_all(b"\n");
    let _ = stdin.flush();

    let running = Running {
        child,
        stdin: Some(stdin),
    };
    spawn_output_pumps(out, err, &config.log, token, run, events.clone());
    Ok(running)
}

fn spawn_output_pumps(
    out: impl Read + Send + 'static,
    err: impl Read + Send + 'static,
    log: &Log,
    token: &Token,
    run: u64,
    events: Sender<Event>,
) {
    let mut stdout_lines = Lines::new(log, token);
    let stdout_events = events.clone();
    thread::spawn(move || {
        let mut ready = false;
        pump(out, |line| match (ready, parse_ready(line)) {
            (false, Some(port)) => {
                ready = true;
                let _ = stdout_events.send(Event::Ready(run, port));
            }
            _ => pump_log_line(&mut stdout_lines, line, run, &stdout_events),
        });
        let _ = stdout_events.send(Event::Closed(run));
    });

    let mut stderr_lines = Lines::new(log, token);
    thread::spawn(move || {
        pump(err, |line| {
            pump_log_line(&mut stderr_lines, line, run, &events);
        });
    });
}

fn pump_log_line(lines: &mut Lines, line: &str, run: u64, events: &Sender<Event>) {
    if is_volatile_admissions_warning(line) {
        let _ = events.send(Event::Volatile(run));
    }
    lines.add(line);
}

/// Reads lines bounded to `MAX_LINE` bytes until EOF so child pipes never stall.
pub(super) fn pump(reader: impl Read, mut each: impl FnMut(&str)) {
    let mut buffered = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read = buffered.by_ref().take(MAX_LINE).read_until(b'\n', &mut buf);
        if read.unwrap_or(0) == 0 {
            return;
        }
        each(String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']));
    }
}

/// Redacted, byte-capped sink for one child output stream.
pub(super) struct Lines {
    log: Log,
    token: Token,
    left: usize,
    said: bool,
}

impl Lines {
    pub(super) fn new(log: &Log, token: &Token) -> Self {
        Self::with_limit(log, token, LOG_BYTES)
    }

    pub(super) fn with_limit(log: &Log, token: &Token, limit: usize) -> Self {
        Self {
            log: Arc::clone(log),
            token: token.clone(),
            left: limit,
            said: false,
        }
    }

    pub(super) fn add(&mut self, line: &str) {
        if self.left == 0 {
            if !mem::replace(&mut self.said, true) {
                (self.log)("engine: further engine output is not logged");
            }
            return;
        }
        let cleaned = redact(line, &self.token);
        let kept = &cleaned[..cleaned.floor_char_boundary(self.left)];
        self.left = self.left.saturating_sub(kept.len() + 1);
        (self.log)(&format!("engine: {kept}"));
    }
}
