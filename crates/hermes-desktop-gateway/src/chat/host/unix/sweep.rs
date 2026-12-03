use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

pub(super) fn sweep_session_passes(
    leader: i32,
    mut sweep: impl FnMut(i32) -> Result<usize, String>,
) -> Result<(), String> {
    for _ in 0..10 {
        if sweep(leader)? == 0 {
            return Ok(());
        }
    }
    Err(format!("session cleanup for {leader} exceeded 10 passes"))
}

/// Kills every live process in `leader`'s session but the leader; returns how many.
pub(super) fn sweep_session(leader: i32) -> Result<usize, String> {
    sweep_proc_dir(Path::new("/proc"), leader, kill_if_in_session)
}

pub(super) fn next_dir_entry(
    entry: std::io::Result<std::fs::DirEntry>,
    dir: &Path,
) -> Result<std::fs::DirEntry, String> {
    entry.map_err(|err| format!("read {}: {err}", dir.display()))
}

fn sweep_entry(
    entry: std::io::Result<std::fs::DirEntry>,
    proc_root: &Path,
    leader: i32,
    session: &[u8],
    kill_pid: &mut impl FnMut(i32, &[u8]) -> Result<bool, String>,
) -> Result<bool, String> {
    let entry = next_dir_entry(entry, proc_root)?;
    let Some(pid) = entry
        .file_name()
        .to_str()
        .and_then(|n| n.parse::<i32>().ok())
        .filter(|pid| *pid > 1 && *pid != leader)
    else {
        return Ok(false);
    };
    if pid_live_in_session_at(&entry.path(), session)? {
        kill_pid(pid, session)
    } else {
        Ok(false)
    }
}

pub(super) fn sweep_proc_dir(
    proc_root: &Path,
    leader: i32,
    mut kill_pid: impl FnMut(i32, &[u8]) -> Result<bool, String>,
) -> Result<usize, String> {
    let session = leader.to_string();
    let session = session.as_bytes();
    let entries = std::fs::read_dir(proc_root)
        .map_err(|err| format!("read {}: {err}", proc_root.display()))?;
    let mut killed = 0;
    let mut errors = Vec::new();
    for entry in entries {
        match sweep_entry(entry, proc_root, leader, session, &mut kill_pid) {
            Ok(true) => killed += 1,
            Ok(false) => {}
            Err(err) => errors.push(err),
        }
    }
    if errors.is_empty() {
        Ok(killed)
    } else {
        Err(errors.join("; "))
    }
}

fn stat_fields(stat: &[u8]) -> Option<(&[u8], &[u8])> {
    let close = stat.iter().rposition(|&b| b == b')')?;
    let mut fields = stat[close + 1..]
        .split(u8::is_ascii_whitespace)
        .filter(|f| !f.is_empty());
    let state = fields.next()?;
    let _ppid = fields.next()?;
    let _pgrp = fields.next()?;
    let session = fields.next()?;
    Some((state, session))
}

/// True when `/proc/<pid>/stat` shows a live (non-zombie) process in `session`.
fn in_session(stat: &[u8], session: &[u8]) -> bool {
    stat_fields(stat).is_some_and(|(state, sess)| state != b"Z" && sess == session)
}

fn is_proc_gone(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH)
}

fn read_proc_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if is_proc_gone(&err) => Ok(None),
        Err(err) => Err(format!("read {}: {err}", path.display())),
    }
}

pub(super) fn pid_live_in_session_at(proc_pid_dir: &Path, session: &[u8]) -> Result<bool, String> {
    let Some(stat) = read_proc_optional(&proc_pid_dir.join("stat"))? else {
        return Ok(false);
    };
    let Some((state, proc_session)) = stat_fields(&stat) else {
        return Ok(false);
    };
    if proc_session != session {
        return Ok(false);
    }
    if state != b"Z" {
        return Ok(true);
    }
    any_live_task_in_session(&proc_pid_dir.join("task"), session)
}

fn task_live_in_session(
    entry: std::io::Result<std::fs::DirEntry>,
    task_dir: &Path,
    session: &[u8],
) -> Result<bool, String> {
    let entry = next_dir_entry(entry, task_dir)?;
    let Some(stat) = read_proc_optional(&entry.path().join("stat"))? else {
        return Ok(false);
    };
    Ok(in_session(&stat, session))
}

fn any_live_task_in_session(task_dir: &Path, session: &[u8]) -> Result<bool, String> {
    let entries = match std::fs::read_dir(task_dir) {
        Ok(entries) => entries,
        Err(err) if is_proc_gone(&err) => return Ok(false),
        Err(err) => return Err(format!("read {}: {err}", task_dir.display())),
    };
    let mut errors = Vec::new();
    for entry in entries {
        match task_live_in_session(entry, task_dir, session) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(err) => errors.push(err),
        }
    }
    if errors.is_empty() {
        Ok(false)
    } else {
        Err(errors.join("; "))
    }
}

/// Pins `pid` with a Linux pidfd (`OwnedFd`), or `Ok(None)` if it exited (`ESRCH`).
pub(super) fn open_pidfd(pid: i32) -> std::io::Result<Option<OwnedFd>> {
    if pid <= 0 {
        return Ok(None);
    }
    // SAFETY: pidfd_open takes plain integers (pid, flags=0) and returns a new fd or -1.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) };
    pidfd_open_result(fd, std::io::Error::last_os_error())
}

pub(super) fn pidfd_open_result(
    fd: libc::c_long,
    err: std::io::Error,
) -> std::io::Result<Option<OwnedFd>> {
    if fd < 0 {
        return match err.raw_os_error() {
            Some(libc::ESRCH) => Ok(None),
            _ => Err(err),
        };
    }
    // SAFETY: `fd` is a newly opened, non-negative descriptor owned exclusively by us.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) }))
}

/// Sends `SIGKILL` to the process pinned by `pidfd`; returns `Ok(false)` only on `ESRCH`.
pub(super) fn kill_pidfd(pidfd: &OwnedFd) -> std::io::Result<bool> {
    // SAFETY: pidfd_send_signal takes a valid owned fd, signal number, null siginfo and 0.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        _ => Err(err),
    }
}

/// Pins `pid` via pidfd, re-verifies `/proc/<pid>/stat` (and tasks if zombie) after pinning
/// so a PID reused before `pidfd_open` is never signalled, and sends `SIGKILL` via pidfd.
fn kill_if_in_session(pid: i32, session: &[u8]) -> Result<bool, String> {
    kill_pinned_if_in_session(
        pid,
        session,
        open_pidfd,
        |p, sess| pid_live_in_session_at(Path::new(&format!("/proc/{p}")), sess),
        kill_pidfd,
    )
}

pub(super) fn kill_pinned_if_in_session(
    pid: i32,
    session: &[u8],
    pin: impl FnOnce(i32) -> std::io::Result<Option<OwnedFd>>,
    is_live: impl FnOnce(i32, &[u8]) -> Result<bool, String>,
    signal: impl FnOnce(&OwnedFd) -> std::io::Result<bool>,
) -> Result<bool, String> {
    let Some(pidfd) = pin(pid).map_err(|err| format!("pidfd_open({pid}): {err}"))? else {
        return Ok(false);
    };
    if !is_live(pid, session)? {
        return Ok(false);
    }
    signal(&pidfd).map_err(|err| format!("pidfd_send_signal({pid}): {err}"))
}
