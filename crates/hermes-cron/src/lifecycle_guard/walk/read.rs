//! Bounded script reads: device, cloud and SQLite paths refused unopened, a size cap, a time
//! limit and binary detection.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

#[cfg(unix)]
use super::REASON_SQLITE;
use super::{REASON_SIZE, REASON_SPECIAL};

/// How long one referenced-script read may take; a read that does not finish fails closed.
pub(in crate::lifecycle_guard) const READ_TIME_LIMIT: Duration = Duration::from_secs(5);

/// Database suffixes and the sidecars SQLite keeps beside them. Opening and closing one of the
/// gateway's own in-process would drop this process's POSIX locks on a live database, so an existing
/// one under the gateway's home is refused unread.
#[cfg(unix)]
const SQLITE_SUFFIXES: [&str; 4] = ["db", "db3", "sqlite", "sqlite3"];
#[cfg(unix)]
const SQLITE_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Directory names directly under `Library` that mark a FileProvider-backed subtree.
const CLOUD_PLACEHOLDER_MARKERS: [&str; 2] = ["Mobile Documents", "CloudStorage"];

const BINARY_MAGICS: [&[u8]; 11] = [
    b"SQLite format 3\0",
    b"\x7fELF",
    b"\xfe\xed\xfa\xce",
    b"\xfe\xed\xfa\xcf",
    b"\xce\xfa\xed\xfe",
    b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe",
    b"MZ",
    b"!<arch>",
    b"\x1f\x8b",
    b"PK\x03\x04",
];

/// The outcome of reading one referenced script.
pub(in crate::lifecycle_guard) enum ScriptRead {
    Text(String),
    Nothing,
    Unsafe(String),
    /// The read did not finish in time; its thread is left behind.
    Stalled(String),
}

fn cloud_parts(path: &Path) -> bool {
    let parts: Vec<_> = path.iter().collect();
    parts
        .windows(2)
        .any(|pair| pair[0] == "Library" && CLOUD_PLACEHOLDER_MARKERS.iter().any(|m| pair[1] == *m))
}

/// A path inside a macOS FileProvider subtree, lexically or after resolving links: opening an
/// evicted placeholder can wait indefinitely for hydration.
pub(in crate::lifecycle_guard) fn on_cloud_path(path: &Path) -> bool {
    cloud_parts(path) || cloud_parts(&resolve_lenient(path))
}

pub(in crate::lifecycle_guard) fn resolve_lenient(path: &Path) -> PathBuf {
    // Resolving opens the path on Windows, which connects to a named pipe.
    if is_device_path(path) {
        return path.to_path_buf();
    }
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // `canonicalize` gives `\\?\C:\x` on Windows, where `.` and `/` in a joined relative path
    // are not resolved; `C:\x` names the same directory.
    #[cfg(windows)]
    if let Some(rest) = resolved
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .filter(|rest| has_drive_letter(rest))
    {
        return PathBuf::from(rest);
    }
    resolved
}

/// `C:…`: a drive letter and colon lead the path.
fn has_drive_letter(path: &str) -> bool {
    path.as_bytes().get(1) == Some(&b':')
}

fn has_binary_magic(data: &[u8]) -> bool {
    !data.starts_with(b"#!") && BINARY_MAGICS.iter().any(|magic| data.starts_with(magic))
}

/// A Windows device-namespace path (`\\.\pipe\x`, `//./pipe/x`, `\\?\` without a drive or
/// `UNC\`): a pipe or device the file APIs report as a file, whose open can wait or connect to a
/// server. Verbatim drive and network-share paths are ordinary files.
pub(in crate::lifecycle_guard) fn is_device_path(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    text.starts_with(r"\\.\")
        || text.strip_prefix(r"\\?\").is_some_and(|rest| {
            !has_drive_letter(rest)
                && !rest
                    .get(..4)
                    .is_some_and(|share| share.eq_ignore_ascii_case(r"UNC\"))
        })
}

/// A SQLite database or sidecar, by name.
#[cfg(unix)]
fn is_sqlite_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let main = SQLITE_SIDECARS
        .iter()
        .find_map(|sidecar| name.strip_suffix(sidecar))
        .unwrap_or(&name);
    Path::new(main)
        .extension()
        .is_some_and(|ext| SQLITE_SUFFIXES.iter().any(|suffix| ext == *suffix))
}

/// An existing SQLite file under `home` (by name, here or after resolving links), which the
/// gateway may hold open. Anywhere else, or missing, it is read like any file.
#[cfg(unix)]
fn is_home_sqlite(path: &Path, home: &Path) -> bool {
    let resolved = resolve_lenient(path);
    (is_sqlite_path(path) || is_sqlite_path(&resolved))
        && (path.starts_with(home) || resolved.starts_with(resolve_lenient(home)))
        && resolved.is_file()
}

/// Read `path` for scanning, at most `limit` bytes, within [`READ_TIME_LIMIT`]. Device paths and,
/// on Unix, SQLite files under `home` are refused without being opened. Missing or unreadable
/// paths, directories and compiled binaries (databases included) are nothing to scan; special files
/// and oversized files are refused with a reason, and a read that does not finish in time stalls.
/// NUL bytes are dropped (a shell runs a text script past them). Callers refuse cloud paths first.
pub(in crate::lifecycle_guard) fn read_script(
    path: &Path,
    limit: usize,
    #[cfg_attr(not(unix), allow(unused_variables))] home: &Path,
) -> ScriptRead {
    if is_device_path(path) {
        return unsafe_read(path, REASON_SPECIAL);
    }
    let owned = path.to_path_buf();
    #[cfg(unix)]
    let home = home.to_path_buf();
    read_within(path, READ_TIME_LIMIT, move || {
        #[cfg(unix)]
        if is_home_sqlite(&owned, &home) {
            return unsafe_read(&owned, REASON_SQLITE);
        }
        read_file(&owned, limit)
    })
}

fn unsafe_read(path: &Path, reason: &str) -> ScriptRead {
    ScriptRead::Unsafe(format!("`{}` {reason}", path.display()))
}

/// Run `read` on its own thread and wait at most `time_limit`. A stalled read is left behind
/// (a thread cannot be cancelled) and the walk fails closed.
pub(in crate::lifecycle_guard) fn read_within(
    path: &Path,
    time_limit: Duration,
    read: impl FnOnce() -> ScriptRead + Send + 'static,
) -> ScriptRead {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || sender.send(read()));
    receiver.recv_timeout(time_limit).unwrap_or_else(|_| {
        let limit = READ_TIME_LIMIT.as_secs();
        ScriptRead::Stalled(format!(
            "`{}` could not be read within the {limit} s scan time limit",
            path.display()
        ))
    })
}

fn read_file(path: &Path, limit: usize) -> ScriptRead {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => return ScriptRead::Nothing,
        // Checked before opening: opening a FIFO would wait for a writer.
        Ok(meta) if !meta.is_file() => return unsafe_read(path, REASON_SPECIAL),
        _ => {}
    }
    let mut data = Vec::new();
    let read = std::fs::File::open(path)
        .and_then(|file| file.take(limit as u64 + 1).read_to_end(&mut data));
    if read.is_err() || has_binary_magic(&data) {
        return ScriptRead::Nothing;
    }
    if data.len() > limit {
        return unsafe_read(path, REASON_SIZE);
    }
    data.retain(|&byte| byte != 0);
    ScriptRead::Text(String::from_utf8_lossy(&data).into_owned())
}
