use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};

use super::{cancelled_io_error, is_cancelled, write_pty_cancellable};

pub(super) fn get_termios(slave_fd: RawFd) -> io::Result<libc::termios> {
    // SAFETY: zeroed `termios` is immediately populated by `tcgetattr`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut attrs: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `slave_fd` is an open PTY slave descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::tcgetattr(slave_fd, &mut attrs) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(attrs)
}

pub(super) fn set_termios(slave_fd: RawFd, attrs: &libc::termios) -> io::Result<()> {
    // SAFETY: `slave_fd` and `attrs` are valid; `TCSANOW` leaves queued bytes intact.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::tcsetattr(slave_fd, libc::TCSANOW, attrs) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Restores `cleared_echo` (`ECHO` / `ECHONL`) onto the live slave termios
/// after writing `VEOF`, preserving transitions out of canonical mode (`stty
/// -icanon -echo`) and non-`ECHO` child edits (`stty -echoe`, `VINTR`,
/// `OPOST`, `ISIG`).
///
/// Best-effort POSIX `termios` contract: because `ECHO | ECHONL` must be
/// cleared briefly across the `VEOF` write window on the shared canonical PTY
/// slave (`[ -t 0 ]`) to avoid echoing `^D\x08\x08`, `tcgetattr` cannot
/// distinguish `ECHO` still being suppressed by us from a concurrent
/// canonical `stty -echo` inside that brief `VEOF` write window.
fn restore_echo_preserving_child_termios(
    slave_fd: RawFd,
    cleared_echo: libc::tcflag_t,
) -> io::Result<()> {
    let mut live = get_termios(slave_fd)?;
    if (live.c_lflag & libc::ICANON) == 0 || (live.c_lflag & cleared_echo) == cleared_echo {
        return Ok(());
    }
    live.c_lflag |= cleared_echo;
    set_termios(slave_fd, &live)
}

/// Sends canonical `VEOF` to `master` whilst briefly suppressing `ECHO | ECHONL`
/// on `slave_fd` so `^D\x08\x08` is not echoed, then restores echo under the
/// best-effort POSIX `termios` contract in
/// [`restore_echo_preserving_child_termios`].
pub(super) fn send_silent_pty_eof_fd(
    master: BorrowedFd<'_>,
    slave_fd: RawFd,
    last_byte: Option<u8>,
) -> io::Result<()> {
    send_silent_pty_eof_cancellable(master, slave_fd, last_byte, None, || {})
}

#[cfg(test)]
pub(super) fn send_silent_pty_eof_with_hook(
    master: BorrowedFd<'_>,
    slave_fd: RawFd,
    last_byte: Option<u8>,
    between_eof_and_restore: impl FnOnce(),
) -> io::Result<()> {
    send_silent_pty_eof_cancellable(master, slave_fd, last_byte, None, between_eof_and_restore)
}

pub(super) fn send_silent_pty_eof_cancellable(
    master: BorrowedFd<'_>,
    slave_fd: RawFd,
    last_byte: Option<u8>,
    cancel_rx: Option<&OwnedFd>,
    between_eof_and_restore: impl FnOnce(),
) -> io::Result<()> {
    if is_cancelled(cancel_rx)? {
        return Err(cancelled_io_error());
    }
    let orig = get_termios(slave_fd)?;
    let disabled = libc::_POSIX_VDISABLE as libc::cc_t;
    let veof = orig.c_cc[libc::VEOF];
    if (orig.c_lflag & libc::ICANON) == 0 || veof == disabled {
        return Ok(());
    }
    let echo_mask = libc::ECHO | libc::ECHONL;
    let cleared_echo = orig.c_lflag & echo_mask;
    if cleared_echo != 0 {
        let mut silent = orig;
        silent.c_lflag &= !echo_mask;
        set_termios(slave_fd, &silent)?;
    }
    let write_result = (|| -> io::Result<()> {
        // Canonical mode treats one VEOF after a partial line as flush-only; send
        // a second VEOF when the last stdin byte did not terminate the line.
        let double_eof = last_byte.is_some_and(|b| !matches!(b, b'\n' | b'\r') && b != veof);
        let count = if double_eof { 2 } else { 1 };
        let eof_bytes = [veof; 2];
        write_pty_cancellable(master.as_raw_fd(), &eof_bytes[..count], cancel_rx, |_| {})
    })();
    between_eof_and_restore();
    let restore_result = if cleared_echo != 0 {
        restore_echo_preserving_child_termios(slave_fd, cleared_echo)
    } else {
        Ok(())
    };
    write_result?;
    restore_result
}
