//! Starting one engine process: the scrubbed command, the token down the pipe, and the threads
//! that read what it prints.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Sender};
use std::time::{Duration, Instant};

use super::supervisor::Event;
use super::words::{judge_version, parse_ready, redact, span};
use super::{child_env, Config, Job, Log, Token};

/// A line longer than this is read as several.
const MAX_LINE: u64 = 2048;
/// The most one stream of the engine's output adds to the log; the rest is read and dropped.
const LOG_BYTES: usize = 64 * 1024;

/// A console program started by a window app must not flash a console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Start the gateway suspended on Windows so it joins the kill-on-close job before running.
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// The engine with `tail` as its arguments, in the scrubbed environment: only what
/// [`child_env`] names, plus `config.extra_env`, with `HERMES_HOME` always pinned to
/// `config.home`. The token is never an argument or a variable.
/// It runs in the home, which the app serves, and not in the folder the app was started from.
fn command(config: &Config, tail: &[&str]) -> Command {
    let mut command = Command::new(&config.engine);
    command
        .current_dir(&config.home)
        .args(&config.prefix_args)
        .args(tail)
        .env_clear()
        .envs(child_env(std::env::vars_os(), &config.home))
        .envs(config.extra_env.iter().cloned())
        .env("HERMES_HOME", &config.home);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    command
}

/// What `--version` said.
pub(super) enum Probe {
    /// The app's own version.
    Match,
    /// Another version, or none that can be read: starting again would not help.
    Refused(String),
    /// No answer in time (a slow first start, say): worth another try.
    NoAnswer(String),
}

/// Runs `--version`. The error is a program that could not be started.
pub(super) fn probe_version(config: &Config) -> std::io::Result<Probe> {
    let mut child = command(config, &["--version"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let out = child.stdout.take().expect("standard output was piped");
    let (tx, answer) = channel();
    std::thread::spawn(move || {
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

/// One engine process, ended (politely, then by force) when this is dropped.
pub(super) struct Running {
    child: Child,
    stdin: Option<ChildStdin>,
    _job: Option<Job>,
}

impl Running {
    /// Closes the pipe, which stops a well-behaved engine, and waits up to `grace` for it.
    pub(super) fn stop(&mut self, grace: Duration) {
        drop(self.stdin.take());
        let end = Instant::now() + grace;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether the process has ended, whatever its output pipes are doing.
    pub(super) fn ended(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    /// Ends the process if it is still running and says how it ended.
    pub(super) fn reap(&mut self) -> String {
        let status = match self.child.try_wait() {
            Ok(Some(status)) => Ok(status),
            _ => {
                let _ = self.child.kill();
                self.child.wait()
            }
        };
        match status.ok().and_then(|status| status.code()) {
            Some(code) => format!("exit code {code}"),
            None => "ended by the system".to_owned(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.reap();
    }
}

/// Starts the gateway with `token` as the first line of its standard input and the pipe left
/// open. Its output is read by 2 threads that tell `events` about run `run`: the address line
/// (`Ready`) and the end of its output (`Closed`).
pub(super) fn start(
    config: &Config,
    token: &Token,
    run: u64,
    events: &Sender<Event>,
) -> std::io::Result<Running> {
    let mut cmd = command(config, &["desktop-gateway", "--private"]);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut cmd,
        CREATE_NO_WINDOW | CREATE_SUSPENDED,
    );
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take();
    let out = child.stdout.take().expect("standard output was piped");
    let err = child.stderr.take().expect("standard error was piped");
    let mut running = Running {
        child,
        stdin,
        _job: None,
    };
    #[cfg(windows)]
    {
        running._job = Some(Job::attach(&running.child)?);
        Job::resume(&running.child)?;
    }
    #[cfg(not(windows))]
    {
        running._job = Some(Job::attach(&running.child)?);
    }
    // A failed write means the engine is already gone; its end is reported by `Closed`.
    if let Some(stdin) = running.stdin.as_mut() {
        let _ = stdin.write_all(token.expose().as_bytes());
        let _ = stdin.write_all(b"\n");
        let _ = stdin.flush();
    }
    let mut lines = Lines::new(&config.log, token);
    let events = events.clone();
    std::thread::spawn(move || {
        let mut ready = false;
        pump(out, |line| match (ready, parse_ready(line)) {
            (false, Some(port)) => {
                ready = true;
                let _ = events.send(Event::Ready(run, port));
            }
            _ => lines.add(line),
        });
        let _ = events.send(Event::Closed(run));
    });
    let mut lines = Lines::new(&config.log, token);
    std::thread::spawn(move || pump(err, |line| lines.add(line)));
    Ok(running)
}

/// Calls `each` with every line of `reader`, bounded to [`MAX_LINE`] bytes each, until it ends.
/// Everything is read, whether or not `each` keeps it, so the engine never blocks on a full pipe
/// and no line read together with an earlier one is lost.
fn pump(reader: impl Read, mut each: impl FnMut(&str)) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read = reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut buf);
        if read.unwrap_or(0) == 0 {
            return;
        }
        each(String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']));
    }
}

/// The engine's lines on their way to the log: cleaned, and capped at [`LOG_BYTES`].
struct Lines {
    log: Log,
    token: Token,
    left: usize,
    said: bool,
}

impl Lines {
    fn new(log: &Log, token: &Token) -> Lines {
        Lines {
            log: log.clone(),
            token: token.clone(),
            left: LOG_BYTES,
            said: false,
        }
    }

    fn add(&mut self, line: &str) {
        if self.left == 0 {
            if !std::mem::replace(&mut self.said, true) {
                (self.log)("engine: further engine output is not logged");
            }
            return;
        }
        let line = redact(line, &self.token);
        let kept = &line[..line.floor_char_boundary(self.left)];
        self.left = self.left.saturating_sub(kept.len() + 1);
        (self.log)(&format!("engine: {kept}"));
    }
}
