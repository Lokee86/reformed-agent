//! SQLite pre-open hardening and bounded subprocess execution guards for `/backup`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hermes_core::subprocess::CommandNoWindowExt;
use rusqlite::{Connection, OpenFlags};

/// SQLite sibling sidecars inspected before opening an untrusted snapshot database.
const SQLITE_SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Hardening PRAGMAs executed immediately after opening an untrusted snapshot DB.
pub(super) const UNTRUSTED_SQLITE_PRELUDE: &str =
    "PRAGMA trusted_schema = OFF; PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;";

/// Maximum captured bytes per output stream (stdout and stderr) for `/backup export|import`.
pub(super) const PROFILE_OUTPUT_CAP_BYTES: usize = 256 * 1024;

/// Maximum wall-clock runtime allowed for a `/backup export|import` subprocess.
pub(super) const PROFILE_EXEC_TIMEOUT: Duration = Duration::from_secs(30);

/// Grace period after process exit to receive already-buffered pipe output.
const STREAM_COLLECT_GRACE: Duration = Duration::from_secs(1);

/// Poll interval while waiting for a bounded subprocess to exit.
const WAIT_POLL_STEP: Duration = Duration::from_millis(10);

/// Notice appended when a subprocess stream exceeds `PROFILE_OUTPUT_CAP_BYTES`.
pub(super) const TRUNCATED_OUTPUT_NOTICE: &str = "\n[output truncated at 256 KiB per stream]";

/// Environment keys retained for `reformed profile export|import` subprocesses.
const PROFILE_ALLOWED_ENV_KEYS: &[&str] = &[
    "HERMES_HOME",
    "REFORMED_AGENT_HOME",
    "HERMES_AGENT_ULTRA_HOME",
    "HERMES_PROFILE",
    "HERMES_LANG",
    "NO_COLOR",
    "RUST_LOG",
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TZ",
    "TERM",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "OS",
    "USERNAME",
    "USERDOMAIN",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryPresence {
    Required,
    Optional,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct CapturedStream {
    pub(super) bytes: Vec<u8>,
    pub(super) truncated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct BoundedCommandOutput {
    pub(super) stdout: CapturedStream,
    pub(super) stderr: CapturedStream,
}

/// Returns explicit read-only SQLite open flags (never URI, never create).
pub(super) fn untrusted_sqlite_open_flags() -> OpenFlags {
    OpenFlags::SQLITE_OPEN_READ_ONLY.union(OpenFlags::SQLITE_OPEN_NO_MUTEX)
}

/// Builds the sibling SQLite sidecar path (`-wal`, `-shm`, or `-journal`) for `db_path`.
pub(super) fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut raw = db_path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

/// Refuses anything but a regular file. `meta` comes from `symlink_metadata`, so a symbolic link
/// (or, on Windows, a junction) is not a file; other Windows reparse points, such as cloud-sync
/// placeholders, deduplicated or compressed files, are files and pass.
fn validate_sqlite_metadata(path: &Path, meta: &fs::Metadata, label: &str) -> Result<(), String> {
    if !meta.file_type().is_file() {
        return Err(format!(
            "refused link or non-regular file for {label}: {}",
            path.display()
        ));
    }
    Ok(())
}

fn inspect_sqlite_entry(path: &Path, presence: EntryPresence, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => validate_sqlite_metadata(path, &meta, label),
        Err(err)
            if presence == EntryPresence::Optional && err.kind() == io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(err) => Err(format!("cannot inspect {label} {}: {err}", path.display())),
    }
}

/// Refuses links and non-regular files on `path` and its sibling
/// `-wal`, `-shm`, and `-journal` sidecars before SQLite opens the database.
pub(super) fn validate_sqlite_file_and_sidecars(path: &Path) -> Result<(), String> {
    inspect_sqlite_entry(path, EntryPresence::Required, "database file")?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let sidecar = sqlite_sidecar_path(path, suffix);
        inspect_sqlite_entry(&sidecar, EntryPresence::Optional, "database sidecar")?;
    }
    Ok(())
}

/// Opens an untrusted SQLite file with explicit read-only flags and defensive PRAGMAs applied
/// immediately before any schema inspection or query runs.
pub(super) fn open_hardened_sqlite(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, untrusted_sqlite_open_flags())?;
    db.execute_batch(UNTRUSTED_SQLITE_PRELUDE)?;
    Ok(db)
}

/// Validates an untrusted snapshot SQLite database and its sidecars, opens it read-only with
/// `trusted_schema = OFF` and `query_only = ON`, and verifies `PRAGMA quick_check`.
pub(super) fn verify_untrusted_sqlite_db(path: &Path) -> Result<(), String> {
    validate_sqlite_file_and_sidecars(path)?;
    let verdict = open_hardened_sqlite(path)
        .and_then(|db| db.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0)))
        .map_err(|err| err.to_string())?;
    (verdict == "ok").then_some(()).ok_or(verdict)
}

fn is_allowed_profile_env_key(key: &str) -> bool {
    PROFILE_ALLOWED_ENV_KEYS
        .iter()
        .any(|allowed| key.eq_ignore_ascii_case(allowed))
}

fn filter_profile_env(env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.into_iter()
        .filter(|(key, _)| is_allowed_profile_env_key(key))
        .collect()
}

/// Filters `vars` to the minimal profile, path, and system variables required by
/// `reformed profile export|import`, scrubbing unrelated parent API keys and tokens.
#[cfg(test)]
pub(super) fn scrubbed_profile_env_from<I, K, V>(vars: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    filter_profile_env(hermes_core::subprocess_env::hermes_subprocess_env_from(
        vars, false,
    ))
}

fn scrubbed_profile_env() -> BTreeMap<String, String> {
    filter_profile_env(hermes_core::subprocess_env::hermes_subprocess_env(false))
}

/// Kills and reaps the child when dropped; once the child has been reaped, `kill` sends nothing.
struct ChildKillGuard(Child);

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Reads from `reader`, retaining at most `max_bytes` and draining any excess until EOF so the
/// writer never blocks on a full pipe.
pub(super) fn read_capped_stream<R: Read>(mut reader: R, max_bytes: usize) -> CapturedStream {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut chunk = [0_u8; 4096];
    while let Ok(read_len) = reader.read(&mut chunk) {
        if read_len == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(bytes.len());
        let take = remaining.min(read_len);
        bytes.extend_from_slice(&chunk[..take]);
        if take < read_len {
            truncated = true;
        }
    }
    CapturedStream { bytes, truncated }
}

fn spawn_stream_reader<R>(reader: R, max_bytes: usize) -> mpsc::Receiver<CapturedStream>
where
    R: Read + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_capped_stream(reader, max_bytes));
    });
    rx
}

fn collect_stream(
    rx: Option<mpsc::Receiver<CapturedStream>>,
    wait_limit: Duration,
) -> CapturedStream {
    rx.and_then(|channel| channel.recv_timeout(wait_limit).ok())
        .unwrap_or_default()
}

/// Waits for the child until `timeout`; on expiry returns `TimedOut` and the caller's guard
/// kills the child.
fn wait_until_deadline(child: &mut Child, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    while child.try_wait()?.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("command timed out after {timeout:?}"),
            ));
        }
        std::thread::sleep(WAIT_POLL_STEP.min(left));
    }
    Ok(())
}

/// Builds a hardened subprocess command with Windows console suppression, null stdin, piped
/// stdout/stderr, and a scrubbed environment.
pub(super) fn build_profile_command(exe: &Path, argv: &[String]) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(scrubbed_profile_env())
        .suppress_windows_console();
    cmd
}

/// Runs `cmd` with a wall-clock timeout (the child is killed on expiry or any early return) and caps
/// stdout and stderr independently at `max_stream_bytes` each.
pub(super) fn run_bounded_command(
    mut cmd: Command,
    timeout: Duration,
    max_stream_bytes: usize,
) -> io::Result<BoundedCommandOutput> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .suppress_windows_console();
    let mut child = cmd.spawn()?;
    let stdout_rx = child
        .stdout
        .take()
        .map(|pipe| spawn_stream_reader(pipe, max_stream_bytes));
    let stderr_rx = child
        .stderr
        .take()
        .map(|pipe| spawn_stream_reader(pipe, max_stream_bytes));
    let mut guard = ChildKillGuard(child);
    wait_until_deadline(&mut guard.0, timeout)?;
    let stdout = collect_stream(stdout_rx, STREAM_COLLECT_GRACE);
    let stderr = collect_stream(stderr_rx, STREAM_COLLECT_GRACE);
    Ok(BoundedCommandOutput { stdout, stderr })
}

/// Executes `reformed profile export|import` with env scrubbing, console suppression, bounded
/// timeout, and 256 KiB per-stream output cap.
pub(super) fn run_profile_command(exe: &Path, argv: &[String]) -> io::Result<BoundedCommandOutput> {
    let cmd = build_profile_command(exe, argv);
    run_bounded_command(cmd, PROFILE_EXEC_TIMEOUT, PROFILE_OUTPUT_CAP_BYTES)
}

/// Formats bounded subprocess output for `/backup export|import`, appending a truncation notice
/// when either stream exceeded the per-stream cap.
pub(super) fn format_profile_output(out: &BoundedCommandOutput) -> String {
    let mut text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout.bytes),
        String::from_utf8_lossy(&out.stderr.bytes)
    )
    .trim()
    .to_string();
    if out.stdout.truncated || out.stderr.truncated {
        text.push_str(TRUNCATED_OUTPUT_NOTICE);
    }
    text
}
