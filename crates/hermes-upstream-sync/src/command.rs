//! How the worker runs `git` and `gh`: as the script's
//! `subprocess.run([...], cwd=repo_root, text=True, capture_output=True)`,
//! an argument vector with no shell and the environment passed through
//! untouched, output decoded as UTF-8 with `\r\n` and `\r` read as `\n`.
//!
//! Where the port differs from the script, each where the script raised
//! and stopped the worker or could wait for ever:
//!
//! - output that is not UTF-8, a program that will not start (missing, or
//!   an argument holding NUL) and a run past [`TIMEOUT`] are each a
//!   [`WorkerError`], never an empty result; the script had no timeout;
//! - standard input is empty, where the script's child inherited it;
//! - `gh` is looked up once, when [`Tools::from_env`] runs, where the
//!   script called `shutil.which` before each call.
//!
//! The timeout covers the whole run, output included. On Unix the child
//! leads its own process group, and at the timeout the group is killed, so
//! a descendant that stays in the group (`gh` runs `git`, which may fetch)
//! does not outlive it or keep a pipe open. A descendant that leaves the
//! group (`setsid`) does both until it ends, though the wait is still
//! bounded; and because the child is no longer in the worker's group, a
//! signal that stops the worker does not reach it. Elsewhere only the child
//! is killed and a descendant holding a pipe can still delay the read until
//! the timeout.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::{log, Level};

/// How long one `git` or `gh` run may take before it is killed.
pub const TIMEOUT: Duration = Duration::from_secs(300);

/// How long one `cargo run` of a parity tool may take: the script's 1,800 s.
pub const CARGO_TIMEOUT: Duration = Duration::from_secs(1800);

/// The programs the worker runs.
pub struct Tools {
    /// `git`, by name from `PATH` unless a path is given.
    pub git: PathBuf,
    /// `gh` where `shutil.which` would find it; `None` skips each `gh` call.
    pub gh: Option<PathBuf>,
    pub timeout: Duration,
    /// `cargo`, by name from `PATH` unless a path is given; it runs the
    /// parity tools, which may build them first.
    pub cargo: PathBuf,
    pub cargo_timeout: Duration,
    /// `bash`, by name from `PATH` unless a path is given; it runs
    /// `sync-upstream.sh` and the assist hook.
    pub bash: PathBuf,
}

impl Tools {
    pub fn from_env() -> Tools {
        Tools::from_path(std::env::var_os("PATH"))
    }

    /// The tools with `gh` looked up in `path`; says once when it is not
    /// found, as every `gh` call is then skipped.
    pub fn from_path(path: Option<OsString>) -> Tools {
        let gh = find("gh", path);
        if gh.is_none() {
            log(
                Level::Warning,
                "gh not found on PATH: its calls are skipped",
            );
        }
        Tools {
            git: PathBuf::from("git"),
            gh,
            timeout: TIMEOUT,
            cargo: PathBuf::from("cargo"),
            cargo_timeout: CARGO_TIMEOUT,
            bash: PathBuf::from("bash"),
        }
    }
}

/// `shutil.which(name)` over the directories of `path`.
pub fn find(name: &str, path: Option<OsString>) -> Option<PathBuf> {
    which::which_in(name, path, ".").ok()
}

/// Why a step could not finish. Messages name the program, its first
/// argument and a file not written, each by file name only, never the
/// other arguments or the environment.
#[derive(Debug)]
pub enum WorkerError {
    /// Not started: not found, not executable, or an argument holding NUL.
    Spawn { command: String, error: io::Error },
    /// Still running at the timeout, and killed.
    TimedOut { command: String, after: Duration },
    /// Output that is not UTF-8, where the script raised.
    NotUtf8 { command: String },
    /// Output that could not be read to its end.
    Read { command: String, error: io::Error },
    /// The wait for the child failed (for example `SIGCHLD` is ignored).
    Wait { command: String, error: io::Error },
    /// A file the worker writes could not be written.
    Write { path: String, error: io::Error },
    /// A delivery id that is not a safe file name; nothing was written.
    DeliveryId(String),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkerError::Spawn { command, error } => write!(f, "{command}: not started: {error}"),
            WorkerError::TimedOut { command, after } => {
                write!(f, "{command}: killed after {} s", after.as_secs_f64())
            }
            WorkerError::NotUtf8 { command } => write!(f, "{command}: output is not UTF-8"),
            WorkerError::Read { command, error } => {
                write!(f, "{command}: output not read: {error}")
            }
            WorkerError::Wait { command, error } => {
                write!(f, "{command}: not waited for: {error}")
            }
            WorkerError::Write { path, error } => {
                let name = Path::new(path)
                    .file_name()
                    .map_or("(no file name)".into(), |name| name.to_string_lossy());
                write!(f, "{name}: not written: {error}")
            }
            WorkerError::DeliveryId(id) => write!(f, "delivery id {id:?} is not a safe file name"),
        }
    }
}

/// What a finished run printed, and whether it exited 0.
#[derive(Debug)]
pub struct Output {
    pub success: bool,
    /// The exit code, or minus the signal that ended the run, as
    /// `subprocess` reports it.
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `program` with `args` in `cwd`, waiting at most `timeout`.
pub fn run(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
) -> Result<Output, WorkerError> {
    run_with_env(program, args, cwd, timeout, &[])
}

/// [`run`] with `envs` added to the environment the child inherits.
pub fn run_with_env(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    envs: &[(&str, &str)],
) -> Result<Output, WorkerError> {
    let strict = |bytes| String::from_utf8(bytes).ok().map(|text| newlines(&text));
    let ended = run_ended(program, args, cwd, timeout, envs, strict)?;
    Ok(Output {
        success: ended.success,
        code: ended.code,
        stdout: ended.stdout?,
        stderr: ended.stderr?,
    })
}

/// `text` with `\r\n` and `\r` read as `\n`, as Python's text mode reads it.
pub fn newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// A run whose exit status is known, with each stream's text or why it
/// could not be read or decoded (the group is then killed).
pub struct Ended {
    pub success: bool,
    /// As in [`Output`].
    pub code: i32,
    pub stdout: Result<String, WorkerError>,
    pub stderr: Result<String, WorkerError>,
}

/// [`run_with_env`] with each stream decoded by `decode` (`None`: not
/// UTF-8). Once the exit status is known it is kept: output that cannot be
/// read or decoded is an error in its stream, not in the result.
pub fn run_ended(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    envs: &[(&str, &str)],
    decode: impl Fn(Vec<u8>) -> Option<String>,
) -> Result<Ended, WorkerError> {
    let name = program.file_name().unwrap_or(program.as_os_str());
    // A path (the sync script's) is named by its file name, so no local
    // folder reaches an error.
    let first = args.first().map_or(String::new(), |arg| {
        Path::new(arg)
            .file_name()
            .map_or_else(|| arg.to_string(), |n| n.to_string_lossy().into_owned())
    });
    let command = format!("{} {first}", name.to_string_lossy());
    let mut process = Command::new(program);
    process
        .args(args)
        .envs(envs.iter().copied())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut process, 0);
    let mut child = process.spawn().map_err(|error| WorkerError::Spawn {
        command: command.clone(),
        error,
    })?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let timed_out = |child: &mut Child| {
        kill_tree(child);
        WorkerError::TimedOut {
            command: command.clone(),
            after: timeout,
        }
    };
    let status = match wait_until(deadline, || child.try_wait()) {
        Ok(Some(status)) => status,
        Ok(None) => return Err(timed_out(&mut child)),
        Err(error) => {
            kill_tree(&mut child);
            return Err(WorkerError::Wait { command, error });
        }
    };
    let mut text = |stream: Receiver<io::Result<Vec<u8>>>| {
        let not_utf8 = || WorkerError::NotUtf8 {
            command: command.clone(),
        };
        match collect(&command, &stream, deadline) {
            Some(read) => {
                let text = read.and_then(|bytes| decode(bytes).ok_or_else(not_utf8));
                if text.is_err() {
                    kill_tree(&mut child);
                }
                text
            }
            None => Err(timed_out(&mut child)),
        }
    };
    let (stdout, stderr) = (text(stdout), text(stderr));
    Ok(Ended {
        success: status.success(),
        code: exit_code(status),
        stdout,
        stderr,
    })
}

#[cfg(unix)]
fn exit_code(status: ExitStatus) -> i32 {
    std::os::unix::process::ExitStatusExt::signal(&status)
        .map_or_else(|| status.code().unwrap_or(0), |signal| -signal)
}

#[cfg(not(unix))]
fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

/// Polls until `poll` gives a status, `deadline` passes (`None`) or `poll`
/// fails, which ends the wait at once rather than at the deadline.
fn wait_until(
    deadline: Instant,
    mut poll: impl FnMut() -> io::Result<Option<ExitStatus>>,
) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = poll()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// What a [`drain`] sent; `None` when `deadline` passed first.
fn collect(
    command: &str,
    bytes: &Receiver<io::Result<Vec<u8>>>,
    deadline: Instant,
) -> Option<Result<Vec<u8>, WorkerError>> {
    let left = deadline.saturating_duration_since(Instant::now());
    let read = match bytes.recv_timeout(left) {
        Ok(read) => read,
        Err(RecvTimeoutError::Timeout) => return None,
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::other("the reader stopped")),
    };
    Some(read.map_err(|error| WorkerError::Read {
        command: command.to_string(),
        error,
    }))
}

/// Kills `child` and, on Unix, the process group it leads, then reaps it.
/// The group goes by `kill`, which needs no `unsafe` or new dependency; if
/// that cannot run, only the child is killed.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-KILL", "--"])
        .arg(format!("-{}", child.id()))
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads a pipe to its end on its own thread, so a child that fills one
/// pipe whilst the other is unread cannot stall, and sends what it read.
fn drain<R: Read + Send + 'static>(stream: Option<R>) -> Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let read = stream.map_or(Ok(Vec::new()), |mut stream| {
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).map(|_| bytes)
        });
        let _ = sender.send(read);
    });
    receiver
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use super::*;

    struct Failing;

    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("broken"))
        }
    }

    struct Panicking;

    impl Read for Panicking {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("a reader that panics")
        }
    }

    #[test]
    fn what_a_reader_sent_is_bytes_or_a_named_error() {
        let soon = Instant::now() + Duration::from_secs(5);
        let sent = |read: io::Result<Vec<u8>>| {
            let (sender, receiver) = channel();
            sender.send(read).unwrap();
            collect("git show", &receiver, soon).unwrap()
        };
        assert_eq!(sent(Ok(vec![0xff])).unwrap(), [0xff]);
        assert_eq!(newlines("a\r\nb\rc"), "a\nb\nc");
        let error = sent(Err(io::Error::other("broken"))).unwrap_err();
        assert_eq!(error.to_string(), "git show: output not read: broken");

        let (sender, receiver) = channel();
        assert!(collect("git show", &receiver, Instant::now()).is_none());
        drop(sender);
        let error = collect("git show", &receiver, soon).unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "git show: output not read: the reader stopped"
        );
    }

    #[test]
    fn a_drain_sends_what_it_read_or_why_it_could_not() {
        assert_eq!(drain(Some(&b"abc"[..])).recv().unwrap().unwrap(), b"abc");
        assert_eq!(drain(None::<&[u8]>).recv().unwrap().unwrap(), b"");
        let error = drain(Some(Failing)).recv().unwrap().unwrap_err();
        assert_eq!(error.to_string(), "broken");
        assert!(drain(Some(Panicking)).recv().is_err());
    }

    #[test]
    fn a_wait_ends_at_the_deadline_or_at_a_failed_poll() {
        let far = Instant::now() + Duration::from_secs(60);
        let began = Instant::now();
        let error = wait_until(far, || Err(io::Error::other("no child"))).unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(30));
        let error = WorkerError::Wait {
            command: "git show".into(),
            error,
        };
        assert_eq!(error.to_string(), "git show: not waited for: no child");
        assert!(wait_until(Instant::now(), || Ok(None)).unwrap().is_none());
    }

    #[test]
    fn a_missing_gh_is_none() {
        assert!(Tools::from_path(Some(OsString::new())).gh.is_none());
    }
}
