//! Shared helpers for ported operational gates, harnesses and report scripts.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use regex::Regex;

use crate::py::{self, Py};
use crate::report_io::{ensure_parent, resolve_argument};

pub(crate) fn resolve_repo_root(raw: &str) -> Result<PathBuf, String> {
    resolve_argument(&py::expanduser(raw)?)
}

pub(crate) fn require_existing_dir(path: &Path, label: &str) -> Result<(), String> {
    if path.exists() {
        Ok(())
    } else {
        Err(format!("{label} does not exist: {}", py::path_str(path)))
    }
}

pub(crate) fn default_sync_report_path(repo_root: &Path, prefix: &str) -> PathBuf {
    repo_root
        .join(".sync-reports")
        .join(format!("{prefix}-{}.json", py::utc_stamp()))
}

pub(crate) fn resolve_report_path(
    repo_root: &Path,
    explicit: &str,
    prefix: &str,
) -> Result<PathBuf, String> {
    if explicit.is_empty() {
        Ok(default_sync_report_path(repo_root, prefix))
    } else {
        resolve_argument(&py::expanduser(explicit)?)
    }
}

pub(crate) fn write_json_pretty(path: &Path, value: &Py, sort_keys: bool) -> Result<(), String> {
    write_text_creating_parents(path, &(py::dumps(value, Some(2), sort_keys) + "\n"))
}

pub(crate) fn write_text_creating_parents(path: &Path, content: &str) -> Result<(), String> {
    ensure_parent(path)?;
    fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn tail_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    let start = text
        .char_indices()
        .rev()
        .nth(max_chars - 1)
        .map_or(0, |(index, _)| index);
    &text[start..]
}

pub(crate) fn py_splitlines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let stripped = text.strip_suffix('\n').unwrap_or(text);
    stripped.split('\n').collect()
}

pub(crate) fn tail_lines(text: &str, max_lines: usize) -> Vec<String> {
    let lines = py_splitlines(py::strip(text));
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].iter().map(|s| (*s).to_string()).collect()
}

pub(crate) fn shlex_split(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            // Python shlex's whitespace; a form feed or vertical tab is part of a word.
            ' ' | '\t' | '\r' | '\n' => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => current.push(c),
                        None => return Err("No closing quotation".to_string()),
                    }
                }
            }
            '"' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        // Python shlex, unlike a POSIX shell, escapes only `"` and `\` here.
                        Some('\\') => match chars.next() {
                            Some(esc @ ('"' | '\\')) => current.push(esc),
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                            }
                            None => return Err("No escaped character".to_string()),
                        },
                        Some(c) => current.push(c),
                        None => return Err("No closing quotation".to_string()),
                    }
                }
            }
            '\\' => {
                in_token = true;
                // No line continuation: Python keeps an escaped newline.
                match chars.next() {
                    Some(c) => current.push(c),
                    None => return Err("No escaped character".to_string()),
                }
            }
            c => {
                in_token = true;
                current.push(c);
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

#[cfg(test)]
#[path = "script_helpers_shlex_tests.rs"]
mod shlex_tests;

pub(crate) fn shlex_quote(token: &str) -> String {
    if token.is_empty() {
        return "''".to_string();
    }
    let safe = token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b));
    if safe {
        return token.to_string();
    }
    format!("'{}'", token.replace('\'', "'\"'\"'"))
}

pub(crate) fn shlex_join(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| shlex_quote(t))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) struct CaptureResult {
    pub(crate) exit_code: i32,
    pub(crate) ok: bool,
    pub(crate) timed_out: bool,
    pub(crate) started: Timestamp,
    pub(crate) finished: Timestamp,
    pub(crate) elapsed_ms: i128,
    pub(crate) duration_seconds: f64,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

fn normalize_newlines(bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes)
        .map(|s| s.replace("\r\n", "\n").replace('\r', "\n"))
        .map_err(|e| format!("command output is not valid UTF-8: {e}"))
}

#[cfg(unix)]
fn status_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|s| -s))
        .unwrap_or(1)
}

#[cfg(not(unix))]
fn status_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

pub(crate) fn run_process(
    argv: &[String],
    cwd: &Path,
    timeout_secs: Option<u64>,
) -> Result<CaptureResult, String> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| "cannot run empty command".to_string())?;
    let started = Timestamp::now();
    let timer = Instant::now();
    let deadline = timeout_secs.map(|s| timer + Duration::from_secs(s));
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    let (status, out_bytes, err_bytes) = run_command_bounded(&mut cmd, deadline, program)?;

    let timed_out = status.is_none();

    let finished = Timestamp::now();
    let elapsed_secs = timer.elapsed().as_secs_f64();
    let elapsed_ms = (elapsed_secs * 1000.0) as i128;
    let duration_seconds = (elapsed_secs * 1000.0).round_ties_even() / 1000.0;
    let exit_code = if timed_out {
        124
    } else {
        status.map_or(1, status_code)
    };
    let ok = !timed_out && exit_code == 0;
    Ok(CaptureResult {
        exit_code,
        ok,
        timed_out,
        started,
        finished,
        elapsed_ms,
        duration_seconds,
        stdout: normalize_newlines(out_bytes)?,
        stderr: normalize_newlines(err_bytes)?,
    })
}

/// `bash` as a shell finds it on PATH. Windows searches its system folder
/// before PATH, and WSL installs a `bash.exe` there (Store WSL registers one
/// as an app alias in `WindowsApps`), so on Windows take the first `bash.exe`
/// on PATH outside both folders. This helps only when another folder holding
/// `bash.exe` (Git's `usr\bin`, or MSYS2's) is on PATH; otherwise the caller
/// starts bare `bash`, WSL's where it is installed.
pub(crate) fn bash() -> String {
    #[cfg(windows)]
    let path = std::env::var_os("PATH");
    #[cfg(not(windows))]
    let path: Option<std::ffi::OsString> = None;
    bash_on_path(path.as_deref(), Path::is_file)
}

/// The first `bash.exe` in an absolute `path` entry for which `is_file`
/// holds, else `bash`. Empty and relative entries are skipped, so a
/// `bash.exe` in the current folder is never chosen, and nor is a `System32`
/// or `WindowsApps` entry (any case), which hold WSL's launcher.
fn bash_on_path(path: Option<&std::ffi::OsStr>, is_file: impl Fn(&Path) -> bool) -> String {
    path.and_then(|path| {
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .filter(|dir| {
                !dir.file_name().is_some_and(|name| {
                    ["System32", "WindowsApps"]
                        .iter()
                        .any(|skip| name.eq_ignore_ascii_case(skip))
                })
            })
            .map(|dir| dir.join("bash.exe"))
            // A path that is not Unicode cannot be passed on as a String.
            .filter_map(|exe| exe.into_os_string().into_string().ok())
            .find(|exe| is_file(Path::new(exe)))
    })
    .unwrap_or_else(|| "bash".to_string())
}

#[cfg(test)]
#[path = "script_helpers_bash_tests.rs"]
mod bash_tests;

pub(crate) fn run_bash_lc(command: &str, cwd: &Path) -> Result<CaptureResult, String> {
    let argv = vec![bash(), "-lc".to_string(), command.to_string()];
    run_process(&argv, cwd, None)
}

pub(crate) fn isoformat_secs(ts: Timestamp) -> String {
    ts.strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

pub(crate) fn extract_report_path(output: &str, patterns: &[&str]) -> Option<String> {
    let compiled: Vec<Regex> = patterns
        .iter()
        .map(|p| Regex::new(p).expect("valid report pattern"))
        .collect();
    for line in py_splitlines(output) {
        for re in &compiled {
            if let Some(m) = re.captures(line).and_then(|cap| cap.get(1)) {
                return Some(py::strip(m.as_str()).to_string());
            }
        }
    }
    None
}

pub(crate) fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.is_file() && path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out.sort();
    Ok(())
}

pub(crate) fn read_rust_surface(path: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    if path.is_file() {
        parts.push(read_utf8(path)?);
    }
    if path.is_dir() {
        let mut files = Vec::new();
        collect_rs_files(path, &mut files)?;
        for file in files {
            parts.push(read_utf8(&file)?);
        }
    } else if path.extension().is_some_and(|e| e == "rs") {
        let split_dir = path.with_extension("");
        if split_dir.is_dir() {
            let mut files = Vec::new();
            collect_rs_files(&split_dir, &mut files)?;
            for file in files {
                parts.push(read_utf8(&file)?);
            }
        }
    }
    if parts.is_empty() {
        return read_utf8(path);
    }
    Ok(parts.join("\n"))
}

pub(crate) fn read_utf8(path: &Path) -> Result<String, String> {
    fs::read_to_string(path)
        .map(|s| s.replace("\r\n", "\n").replace('\r', "\n"))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Python `int(d.get(key, default))`: a missing key gives `default`; any
/// value `int()` rejects is an error, and so is one outside `i128`, which
/// Python would accept.
pub(crate) fn py_int(value: Option<&Py>, default: i128) -> Result<i128, String> {
    let type_error = |name: &str| {
        format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{name}'"
        )
    };
    let too_large = |value: &Py| format!("integer too large: {}", py::repr(value));
    match value {
        None => Ok(default),
        Some(Py::Int(i)) => Ok(*i),
        Some(Py::Bool(b)) => Ok(i128::from(*b)),
        // i128::MAX as f64 is 2^127, the first float past the range.
        Some(Py::Float(f)) if (i128::MIN as f64..i128::MAX as f64).contains(f) => Ok(*f as i128),
        Some(value @ Py::Float(f)) if f.is_finite() => Err(too_large(value)),
        Some(Py::Float(f)) => Err(format!(
            "cannot convert float {} to integer",
            if f.is_nan() { "NaN" } else { "infinity" }
        )),
        Some(value @ Py::Str(s)) => {
            let digits = py::strip(s);
            let unsigned = digits.trim_start_matches(['+', '-']);
            let invalid = || {
                format!(
                    "invalid literal for int() with base 10: {}",
                    py::repr(value)
                )
            };
            if unsigned.starts_with('_') || unsigned.ends_with('_') || unsigned.contains("__") {
                return Err(invalid());
            }
            digits
                .replace('_', "")
                .parse()
                .map_err(|e: std::num::ParseIntError| match e.kind() {
                    std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                        too_large(value)
                    }
                    _ => invalid(),
                })
        }
        Some(Py::Null) => Err(type_error("NoneType")),
        Some(Py::List(_)) => Err(type_error("list")),
        Some(Py::Dict(_)) => Err(type_error("dict")),
    }
}

/// Python `int(value or 0)`: a missing or falsy value gives 0.
pub(crate) fn py_int_or_zero(value: Option<&Py>) -> Result<i128, String> {
    py_int(value.filter(|v| crate::report_io::truth(v)), 0)
}

pub(crate) fn py_float(value: Option<&Py>, default: f64) -> f64 {
    match value {
        Some(Py::Float(f)) => *f,
        Some(Py::Int(i)) => *i as f64,
        Some(Py::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Py::Str(s)) => py::strip(s).parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

fn poll_child(
    mut try_wait: impl FnMut() -> std::io::Result<Option<std::process::ExitStatus>>,
    deadline: Option<Instant>,
    program: &str,
) -> Result<Option<std::process::ExitStatus>, String> {
    loop {
        match try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {
                if deadline.is_some_and(|limit| Instant::now() >= limit) {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("failed while waiting for {program}: {e}")),
        }
    }
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

#[cfg(unix)]
fn kill_process_group(pid: u32) -> bool {
    Command::new("kill")
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(windows)]
fn kill_process_group(pid: u32) -> bool {
    Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(any(unix, windows)))]
fn kill_process_group(_pid: u32) -> bool {
    false
}

const POST_KILL_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

struct PipeReader {
    buf: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
    handle: std::thread::JoinHandle<std::io::Result<()>>,
}

impl PipeReader {
    fn spawn(mut pipe: impl Read + Send + 'static) -> Self {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&buf);
        let (done_tx, done) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            let res = loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break Ok(()),
                    Ok(n) => shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => break Err(e),
                }
            };
            let _ = done_tx.send(());
            res
        });
        Self { buf, done, handle }
    }

    fn wait_until(&self, deadline: Instant) -> bool {
        !matches!(
            self.done
                .recv_timeout(deadline.saturating_duration_since(Instant::now())),
            Err(mpsc::RecvTimeoutError::Timeout)
        )
    }

    fn finish_bounded(
        self,
        grace: Option<Duration>,
        stream: &str,
        program: &str,
    ) -> Result<Vec<u8>, String> {
        let should_join = match grace {
            None => true,
            Some(limit) => !matches!(
                self.done.recv_timeout(limit),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
        };
        if should_join {
            self.handle
                .join()
                .map_err(|_| format!("{stream} reader thread panicked for {program}"))?
                .map_err(|e| format!("failed reading {stream} from {program}: {e}"))?;
        }
        Ok(self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }
}

type BoundedCommandResult = (Option<std::process::ExitStatus>, Vec<u8>, Vec<u8>);

fn run_command_bounded(
    command: &mut Command,
    deadline: Option<Instant>,
    program: &str,
) -> Result<BoundedCommandResult, String> {
    configure_process_group(command);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run {program}: {e}"))?;
    let pid = child.id();

    let out_reader = PipeReader::spawn(child.stdout.take().expect("stdout piped"));
    let err_reader = PipeReader::spawn(child.stderr.take().expect("stderr piped"));

    let wait_res = poll_child(|| child.try_wait(), deadline, program);
    if !matches!(wait_res, Ok(Some(_))) {
        let _killed = kill_process_group(pid);
        let _ = child.kill();
        let _ = child.wait();
    }

    let timed_out_draining = matches!(wait_res, Ok(Some(_)))
        && deadline
            .is_some_and(|limit| !(out_reader.wait_until(limit) && err_reader.wait_until(limit)));
    if timed_out_draining {
        let _killed = kill_process_group(pid);
    }

    let drain_grace = if deadline.is_none() && matches!(wait_res, Ok(Some(_))) {
        None
    } else {
        Some(POST_KILL_DRAIN_TIMEOUT)
    };
    let out_res = out_reader.finish_bounded(drain_grace, "stdout", program);
    let err_res = err_reader.finish_bounded(drain_grace, "stderr", program);
    let status = if timed_out_draining { None } else { wait_res? };
    Ok((status, out_res?, err_res?))
}

#[cfg(test)]
const ISOLATED_TEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs test `test` of `module` (its `module_path!()`) again in a child of this test binary,
/// with every `GIT_*` variable removed, Git's home and global config in `home`, and `env` added.
#[cfg(test)]
pub(crate) fn rerun_test_isolated(
    module: &str,
    test: &str,
    home: &Path,
    env: &[(&str, &std::ffi::OsStr)],
) -> std::process::Output {
    rerun_test_isolated_with_timeout(module, test, home, env, ISOLATED_TEST_TIMEOUT)
}

#[cfg(test)]
fn rerun_test_isolated_with_timeout(
    module: &str,
    test: &str,
    home: &Path,
    env: &[(&str, &std::ffi::OsStr)],
    timeout: Duration,
) -> std::process::Output {
    let (_, module) = module.split_once("::").unwrap();
    let name = format!("{module}::{test}");
    let mut child = Command::new(std::env::current_exe().unwrap()); // nosemgrep: rust.lang.security.current-exe.current-exe
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            child.env_remove(key);
        }
    }
    child
        .args(["--exact", &name, "--nocapture"])
        .envs(env.iter().copied())
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home)
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1");

    let (status, stdout, stderr) =
        run_command_bounded(&mut child, Some(Instant::now() + timeout), &name)
            .expect("run isolated test");
    let Some(status) = status else {
        let stdout = String::from_utf8_lossy(&stdout);
        let stderr = String::from_utf8_lossy(&stderr);
        panic!(
            "isolated test `{name}` timed out after {timeout:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    };
    std::process::Output {
        status,
        stdout,
        stderr,
    }
}

#[cfg(test)]
#[path = "script_helpers_w6r4_tests.rs"]
mod w6r4_tests;

#[cfg(test)]
mod tests {
    use super::{
        collect_rs_files, extract_report_path, fs, py, py_float, py_int, py_int_or_zero,
        read_rust_surface, run_process, shlex_join, shlex_split, Py,
    };
    use std::path::Path;

    #[test]
    fn quoted_command_arguments_round_trip_without_losing_empty_values() {
        let args = [
            "report",
            "weekly summary",
            "",
            "O'Brien",
            r"C:\reports\archive",
        ]
        .map(String::from);
        assert_eq!(shlex_split(&shlex_join(&args)).unwrap(), args);
        let input = r#"report "weekly \"status\"" 'a''b' "kept\z""#;
        assert_eq!(
            shlex_split(input).unwrap(),
            ["report", "weekly \"status\"", "ab", "kept\\z"]
        );

        for unfinished in ["'weekly", "\"weekly"] {
            assert_eq!(shlex_split(unfinished).unwrap_err(), "No closing quotation");
        }
        assert_eq!(shlex_split("weekly\\").unwrap_err(), "No escaped character");
    }

    #[cfg(unix)]
    #[test]
    fn process_timeout_returns_exit_124_with_no_output() {
        let cwd = tempfile::tempdir().unwrap();
        let args = ["sh", "-c", "exec sleep 30"].map(String::from);
        let result = run_process(&args, cwd.path(), Some(0)).unwrap();

        assert!(result.timed_out);
        assert!(!result.ok);
        assert_eq!(result.exit_code, 124);
        assert!(result.stdout.is_empty());
        assert!(result.stderr.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn post_exit_descendant_holding_pipes_times_out_and_is_killed() {
        let cwd = tempfile::tempdir().unwrap();
        let args = ["sh", "-c", "printf partial; sleep 5 &"].map(String::from);
        let started = std::time::Instant::now();
        let result = run_process(&args, cwd.path(), Some(1)).unwrap();

        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        assert!(result.timed_out);
        assert!(!result.ok);
        assert_eq!(result.exit_code, 124);
        assert_eq!(result.stdout, "partial");
    }

    #[test]
    fn source_surface_includes_sorted_rust_siblings_and_reports_missing_files() {
        let root = tempfile::tempdir().unwrap();
        let module = root.path().join("report.rs");
        let parts = module.with_extension("");
        fs::create_dir_all(parts.join("a")).unwrap();
        fs::write(&module, "pub fn summary() {}\r\n").unwrap();
        fs::write(parts.join("z.rs"), "fn z() {}\r\n").unwrap();
        fs::write(parts.join("a").join("first.rs"), "fn first() {}\r\n").unwrap();
        fs::write(parts.join("notes.txt"), "fixture notes").unwrap();
        assert_eq!(
            read_rust_surface(&module).unwrap(),
            "pub fn summary() {}\n\nfn first() {}\n\nfn z() {}\n"
        );
        assert_eq!(
            read_rust_surface(&parts).unwrap(),
            "fn first() {}\n\nfn z() {}\n"
        );

        let last = parts.join("zz.rs");
        let mut files = vec![last.clone()];
        collect_rs_files(&parts, &mut files).unwrap();
        assert_eq!(
            files,
            [parts.join("a").join("first.rs"), parts.join("z.rs"), last]
        );

        let missing = root.path().join("missing.rs");
        assert!(super::require_existing_dir(&missing, "repo").is_err());
        assert_eq!(super::tail_chars("abc", 0), "");
        assert_eq!(
            read_rust_surface(&parts.join("notes.txt")).unwrap(),
            "fixture notes"
        );
        assert!(read_rust_surface(&missing)
            .unwrap_err()
            .contains("missing.rs"));
        assert!(collect_rs_files(&missing, &mut Vec::new())
            .unwrap_err()
            .contains("missing.rs"));
    }

    #[test]
    fn numeric_coercion_and_report_path_match_the_python_contract() {
        assert_eq!(py_int(None, 7), Ok(7));
        assert_eq!(py_int(Some(&Py::Int(-3)), 7), Ok(-3));
        assert_eq!(py_int(Some(&Py::Bool(true)), 7), Ok(1));
        assert_eq!(py_int(Some(&Py::Float(-4.5)), 7), Ok(-4));
        assert_eq!(py_int(Some(&Py::Str(" -8 ".into())), 7), Ok(-8));
        assert_eq!(py_int(Some(&Py::Str("+1_000".into())), 7), Ok(1000));
        for bad in ["3.5", "", "-", "_1", "1_", "1__0", "+_1"] {
            assert_eq!(
                py_int(Some(&Py::Str(bad.into())), 7),
                Err(format!("invalid literal for int() with base 10: '{bad}'"))
            );
        }
        for (value, message) in [
            (f64::NAN, "cannot convert float NaN to integer"),
            (
                f64::NEG_INFINITY,
                "cannot convert float infinity to integer",
            ),
        ] {
            assert_eq!(py_int(Some(&Py::Float(value)), 7), Err(message.into()));
        }
        let big = "9".repeat(40);
        for value in [
            Py::Str(format!(" {big} ")),
            Py::Str(format!("-{big}")),
            Py::Float(2f64.powi(127)),
            Py::Float(-1e40),
        ] {
            assert_eq!(
                py_int(Some(&value), 7),
                Err(format!("integer too large: {}", py::repr(&value)))
            );
        }
        assert_eq!(
            py_int(Some(&Py::Float(-(2f64.powi(127)))), 7),
            Ok(i128::MIN)
        );
        for (value, name) in [
            (Py::Null, "NoneType"),
            (Py::List(Vec::new()), "list"),
            (Py::dict([("a", Py::Int(1))]), "dict"),
        ] {
            assert_eq!(
                py_int(Some(&value), 7),
                Err(format!(
                    "int() argument must be a string, a bytes-like object or a real number, not '{name}'"
                ))
            );
        }
        for falsy in [Py::Null, Py::Str(String::new()), Py::List(Vec::new())] {
            assert_eq!(py_int_or_zero(Some(&falsy)), Ok(0));
        }
        assert_eq!(py_int_or_zero(None), Ok(0));
        assert_eq!(py_int_or_zero(Some(&Py::Str("12".into()))), Ok(12));
        assert!(py_int_or_zero(Some(&Py::Str("3.5".into()))).is_err());
        assert_eq!(py_float(Some(&Py::Int(-4)), 7.0), -4.0);
        assert_eq!(py_float(Some(&Py::Bool(false)), 7.0), 0.0);
        assert_eq!(py_float(Some(&Py::Bool(true)), 7.0), 1.0);
        assert_eq!(py_float(Some(&Py::Str(" 3.5 ".into())), 7.0), 3.5);
        assert_eq!(py_float(None, 7.0), 7.0);
        assert!(!super::bash().is_empty());
        let err =
            super::poll_child(|| Err(std::io::Error::other("boom")), None, "prog").unwrap_err();
        assert!(err.contains("failed while waiting for prog: boom"));
        let hints = [r"^Export complete$", r"^Report: (.*)$"];
        assert_eq!(
            extract_report_path(
                "Export complete\r\nReport:  reports/weekly summary.json  \r\n",
                &hints
            )
            .as_deref(),
            Some("reports/weekly summary.json")
        );
        assert_eq!(extract_report_path("Export complete\r\n", &hints), None);
    }

    #[test]
    fn run_process_captures_output_and_reports_missing_binary() {
        let missing = run_process(
            &["definitely-not-a-real-binary-xyz-123".to_string()],
            Path::new("."),
            Some(5),
        );
        assert!(missing.is_err());

        #[cfg(unix)]
        let res = run_process(
            &[
                "sh".to_string(),
                "-c".to_string(),
                "printf hi; exit 0".to_string(),
            ],
            Path::new("."),
            Some(5),
        )
        .unwrap();
        #[cfg(windows)]
        let res = run_process(
            &["cmd".to_string(), "/C".to_string(), "echo hi".to_string()],
            Path::new("."),
            Some(5),
        )
        .unwrap();
        assert!(res.ok);
        assert!(!res.timed_out);
        assert!(res.stdout.contains("hi"));
    }

    #[test]
    fn pipe_reader_retries_interrupted_and_propagates_errors() {
        struct FlakyReader {
            step: u8,
            fail: bool,
        }

        impl std::io::Read for FlakyReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.step += 1;
                match self.step {
                    1 => Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
                    2 => {
                        buf[..2].copy_from_slice(b"ok");
                        Ok(2)
                    }
                    _ if self.fail => Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
                    _ => Ok(0),
                }
            }
        }

        let captured = super::PipeReader::spawn(FlakyReader {
            step: 0,
            fail: false,
        })
        .finish_bounded(Some(super::POST_KILL_DRAIN_TIMEOUT), "stdout", "prog")
        .unwrap();
        assert_eq!(captured, b"ok");

        let err = super::PipeReader::spawn(FlakyReader {
            step: 0,
            fail: true,
        })
        .finish_bounded(Some(super::POST_KILL_DRAIN_TIMEOUT), "stdout", "prog")
        .unwrap_err();
        assert!(err.contains("failed reading stdout from prog:"));
    }

    #[test]
    fn pipe_reader_finish_bounded_returns_partial_output_without_blocking() {
        struct BlockingReader {
            sent: bool,
            written: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
        }

        impl std::io::Read for BlockingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.sent {
                    self.sent = true;
                    buf[..7].copy_from_slice(b"partial");
                    return Ok(7);
                }
                let _ = self.written.send(());
                let _ = self.release.recv_timeout(std::time::Duration::from_secs(2));
                Ok(0)
            }
        }

        let (written_tx, written_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let reader = super::PipeReader::spawn(BlockingReader {
            sent: false,
            written: written_tx,
            release: release_rx,
        });
        written_rx.recv().unwrap();

        let started = std::time::Instant::now();
        let captured = reader
            .finish_bounded(Some(std::time::Duration::from_millis(50)), "stdout", "prog")
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(captured, b"partial");
        drop(release_tx);
    }

    #[test]
    fn pipe_reader_finish_bounded_returns_err_on_thread_panic() {
        struct PanickingReader;

        impl std::io::Read for PanickingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                panic!("boom");
            }
        }

        let err = super::PipeReader::spawn(PanickingReader)
            .finish_bounded(Some(std::time::Duration::from_secs(1)), "stdout", "prog")
            .unwrap_err();
        assert_eq!(err, "stdout reader thread panicked for prog");
    }

    #[cfg(unix)]
    #[test]
    fn run_command_bounded_without_deadline_captures_delayed_descendant_output() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "(sleep 0.7; printf delayed) &"]);
        let (status, stdout, _stderr) =
            super::run_command_bounded(&mut cmd, None, "sh").expect("no-deadline run");
        assert!(status.is_some_and(|s| s.success()));
        assert_eq!(stdout, b"delayed");
    }

    #[cfg(unix)]
    #[test]
    fn kill_process_group_succeeds_for_live_group() {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        super::configure_process_group(&mut cmd);
        let mut child = cmd.spawn().expect("spawn sleep");
        assert!(super::kill_process_group(child.id()));
        let _ = child.wait();
    }
}
