use std::ffi::{CStr, CString};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

use tokio::process::{Child, Command as TokioCommand};
use tokio::task::JoinHandle;

use super::process_tree::{self, ProcessTree};

mod eof;
#[cfg(test)]
use eof::{get_termios, send_silent_pty_eof_with_hook, set_termios};
use eof::{send_silent_pty_eof_cancellable, send_silent_pty_eof_fd};

const NO_LAST_BYTE: u16 = u16::MAX;

fn load_last_byte(slot: &AtomicU16) -> Option<u8> {
    u8::try_from(slot.load(Ordering::Acquire)).ok()
}

fn store_last_byte(slot: &AtomicU16, byte: u8) {
    slot.store(u16::from(byte), Ordering::Release);
}

struct CancelOnDrop(Option<OwnedFd>);

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.0.take();
    }

    fn cancel(&mut self) {
        if let Some(tx) = self.0.take() {
            let byte = [1_u8; 1];
            // SAFETY: `tx` is an open pipe write-end; best-effort wake-up byte,
            // and closing `tx` on drop also signals `POLLHUP`.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            let _ = unsafe { libc::write(tx.as_raw_fd(), byte.as_ptr().cast(), 1) };
        }
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn await_blocking_cancellable<T>(
    handle: &mut JoinHandle<T>,
    cancel_guard: &mut CancelOnDrop,
    cancel: Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<T, tokio::task::JoinError> {
    let Some(cancel) = cancel else {
        return handle.await;
    };
    tokio::select! {
        res = &mut *handle => res,
        _ = cancel => {
            // Signal the blocking worker via the cancel pipe, then await its
            // exit so callers keep `session.stdin` locked until the worker stops.
            cancel_guard.cancel();
            handle.await
        }
    }
}

pub(super) struct MacosPtyStdin {
    master: Arc<OwnedFd>,
    slave_path: CString,
    last_byte: Arc<AtomicU16>,
    #[cfg(test)]
    write_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    close_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl MacosPtyStdin {
    pub(super) fn new(master: Arc<OwnedFd>, slave_path: CString) -> Self {
        Self {
            master,
            slave_path,
            last_byte: Arc::new(AtomicU16::new(NO_LAST_BYTE)),
            #[cfg(test)]
            write_hook: None,
            #[cfg(test)]
            close_hook: None,
        }
    }

    pub(super) async fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_all_cancellable(data, None).await
    }

    pub(super) async fn write_all_cancellable(
        &mut self,
        data: &[u8],
        cancel: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let master = Arc::clone(&self.master);
        let last_byte = Arc::clone(&self.last_byte);
        let bytes = data.to_vec();
        let (cancel_rx, cancel_tx) = pipe_cloexec()?;
        let mut cancel_guard = CancelOnDrop(Some(cancel_tx));
        #[cfg(test)]
        let write_hook = self.write_hook.clone();
        let mut handle = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(hook) = write_hook {
                hook();
            }
            write_pty_cancellable(master.as_raw_fd(), &bytes, Some(&cancel_rx), |b| {
                store_last_byte(&last_byte, b);
            })
        });
        let result = await_blocking_cancellable(&mut handle, &mut cancel_guard, cancel).await;
        cancel_guard.disarm();
        result.map_err(|err| io::Error::other(format!("PTY stdin write task failed: {err}")))?
    }

    pub(super) async fn close(&self) -> io::Result<()> {
        self.close_cancellable(None).await
    }

    pub(super) async fn close_cancellable(
        &self,
        cancel: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> io::Result<()> {
        let master = Arc::clone(&self.master);
        let slave_path = self.slave_path.clone();
        let last_byte = load_last_byte(&self.last_byte);
        let (cancel_rx, cancel_tx) = pipe_cloexec()?;
        let mut cancel_guard = CancelOnDrop(Some(cancel_tx));
        #[cfg(test)]
        let close_hook = self.close_hook.clone();
        let mut handle = tokio::task::spawn_blocking(move || {
            if is_cancelled(Some(&cancel_rx))? {
                return Err(cancelled_io_error());
            }
            let slave = open_slave_nonblocking(&slave_path)?;
            #[cfg(test)]
            if let Some(hook) = close_hook {
                hook();
            }
            send_silent_pty_eof_cancellable(
                master.as_fd(),
                slave.as_raw_fd(),
                last_byte,
                Some(&cancel_rx),
                || {},
            )
        });
        let result = await_blocking_cancellable(&mut handle, &mut cancel_guard, cancel).await;
        cancel_guard.disarm();
        result.map_err(|err| io::Error::other(format!("PTY stdin close task failed: {err}")))?
    }
}

fn open_slave_nonblocking(slave_path: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `slave_path` is NUL-terminated; O_NOCTTY avoids acquiring
    // a controlling terminal, O_NONBLOCK avoids blocking if closed and
    // O_CLOEXEC prevents concurrent `fork`+`exec` children inheriting `sfd`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let sfd = unsafe {
        libc::open(
            slave_path.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if sfd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `sfd` is a newly opened descriptor owned by this scope.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    Ok(unsafe { OwnedFd::from_raw_fd(sfd) })
}

fn configure_pty_slave_stdio(
    cmd: &mut TokioCommand,
    slave: OwnedFd,
    piped_stdin: bool,
) -> io::Result<Option<OwnedFd>> {
    use std::os::unix::process::CommandExt;

    let slave_keepalive = if !piped_stdin {
        Some(slave.try_clone()?)
    } else {
        None
    };
    cmd.stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));

    // Attach the PTY slave as the child's controlling terminal in a new
    // session and foreground process group so `/dev/tty` opens cleanly.
    // `spawn_in_own_session` skips `.process_group(0)` so `setsid()` will not
    // fail with `EPERM` on an already group-leading child.
    // SAFETY: `setsid`, `ioctl(TIOCSCTTY)` and `tcsetpgrp` are async-signal-safe
    // on macOS and run between `fork` and `exec` after FD 0 is duped to `slave`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        cmd.as_std_mut().pre_exec(|| {
            let sid = libc::setsid();
            if sid == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as libc::c_ulong, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::tcsetpgrp(libc::STDIN_FILENO, sid) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(slave_keepalive)
}

fn spawn_reader_thread(
    reader_fd: OwnedFd,
    cancel_rx: OwnedFd,
    cancel_tx: OwnedFd,
    mut on_chunk: impl FnMut(&[u8]) + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let mut reader_file = std::fs::File::from(reader_fd);
    std::thread::Builder::new()
        .name("macos-pty-reader".into())
        .spawn(move || {
            read_pty_output(&mut reader_file, &cancel_rx, &mut on_chunk);
            drop(reader_file);
            drop(cancel_rx);
            let _ = done_tx.send(());
        })?;
    Ok(tokio::spawn(async move {
        let _cancel = cancel_tx;
        let _ = done_rx.await;
    }))
}

pub(super) fn spawn(
    cmd: &mut TokioCommand,
    piped_stdin: bool,
    on_chunk: impl FnMut(&[u8]) + Send + 'static,
) -> io::Result<(Child, ProcessTree, JoinHandle<()>, Option<MacosPtyStdin>)> {
    let (master, slave, slave_path) = openpty_cloexec()?;
    let (cancel_rx, cancel_tx) = pipe_cloexec()?;
    // Clone before spawning so an `EMFILE` failure cannot leak an unreaped
    // child; `OwnedFd::try_clone` sets `FD_CLOEXEC`.
    let reader_fd = master.try_clone()?;
    let slave_keepalive = configure_pty_slave_stdio(cmd, slave, piped_stdin)?;

    let spawned = process_tree::spawn_in_own_session(cmd);
    // Clear the parent's `Stdio::Fd(slave)` copies held on `cmd` so only the
    // child keeps the slave open once `spawn` returns.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let (mut child, tree) = spawned?;

    let pty_stdin = if let Some(keepalive) = slave_keepalive {
        if let Err(err) = send_silent_pty_eof_fd(master.as_fd(), keepalive.as_raw_fd(), None) {
            let _ = tree.kill();
            let _ = child.start_kill();
            return Err(err);
        }
        drop(keepalive);
        None
    } else {
        Some(MacosPtyStdin::new(Arc::clone(&master), slave_path))
    };

    let stdout_task = match spawn_reader_thread(reader_fd, cancel_rx, cancel_tx, on_chunk) {
        Ok(task) => task,
        Err(err) => {
            let _ = tree.kill();
            let _ = child.start_kill();
            return Err(err);
        }
    };

    Ok((child, tree, stdout_task, pty_stdin))
}

fn poll_pty_reader(reader_fd: RawFd, cancel_fd: RawFd) -> io::Result<Option<libc::c_short>> {
    loop {
        let mut fds = [
            libc::pollfd {
                fd: reader_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: cancel_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: valid two-element `pollfd` array with open descriptors.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let polled = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        if polled < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if fds[1].revents != 0 {
            return Ok(None);
        }
        if fds[0].revents != 0 {
            return Ok(Some(fds[0].revents));
        }
    }
}

fn read_pty_output(
    reader_file: &mut std::fs::File,
    cancel_rx: &OwnedFd,
    on_chunk: &mut impl FnMut(&[u8]),
) {
    let mut buf = [0_u8; 4096];
    while let Ok(Some(revents)) = poll_pty_reader(reader_file.as_raw_fd(), cancel_rx.as_raw_fd())
        .map_err(|err| on_chunk(format!("\n[stream read error: {err}]").as_bytes()))
    {
        match reader_file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => on_chunk(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                    && (revents & libc::POLLIN) == 0
                {
                    break;
                }
            }
            Err(err) if err.raw_os_error() == Some(libc::EIO) => break,
            Err(err) => {
                on_chunk(format!("\n[stream read error: {err}]").as_bytes());
                break;
            }
        }
    }
}

fn cancelled_io_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "PTY stdin operation cancelled")
}

fn is_cancelled(cancel_rx: Option<&OwnedFd>) -> io::Result<bool> {
    let Some(rx) = cancel_rx else {
        return Ok(false);
    };
    let mut pfd = libc::pollfd {
        fd: rx.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `pfd` references an open pipe descriptor with zero timeout.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let polled = unsafe { libc::poll(&mut pfd, 1, 0) };
        if polled < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(pfd.revents != 0);
    }
}

fn wait_master_writable(
    master_fd: RawFd,
    cancel_rx: Option<&OwnedFd>,
) -> io::Result<libc::c_short> {
    loop {
        let mut fds = [
            libc::pollfd {
                fd: master_fd,
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: cancel_rx.map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if cancel_rx.is_some() { 2 } else { 1 };
        // SAFETY: `fds` points to `nfds` initialized `pollfd` entries with open descriptors.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let polled = unsafe { libc::poll(fds.as_mut_ptr(), nfds, -1) };
        if polled < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if cancel_rx.is_some() && fds[1].revents != 0 {
            return Err(cancelled_io_error());
        }
        if fds[0].revents != 0 {
            return Ok(fds[0].revents);
        }
    }
}

fn write_pty_cancellable(
    master_fd: RawFd,
    data: &[u8],
    cancel_rx: Option<&OwnedFd>,
    mut on_written: impl FnMut(u8),
) -> io::Result<()> {
    if master_fd < 0 {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    let mut offset = 0;
    while offset < data.len() {
        let revents = wait_master_writable(master_fd, cancel_rx)?;
        let remaining = &data[offset..];
        // SAFETY: `remaining` is a non-empty slice of `data` and `master_fd >= 0`.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let written = unsafe { libc::write(master_fd, remaining.as_ptr().cast(), remaining.len()) };
        if written > 0 {
            offset += written as usize;
            on_written(data[offset - 1]);
            continue;
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer to PTY master",
            ));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == io::ErrorKind::WouldBlock
            && ((revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) == 0
                || (revents & libc::POLLOUT) != 0)
        {
            continue;
        }
        return Err(err);
    }
    Ok(())
}

fn openpty_cloexec() -> io::Result<(Arc<OwnedFd>, OwnedFd, CString)> {
    let _guard = process_tree::lock_fd_allocation();
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    let mut name_buf = [0 as libc::c_char; 128];
    // SAFETY: valid pointers and sized buffer for macOS `openpty(3)`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe {
        libc::openpty(
            &mut master_raw,
            &mut slave_raw,
            name_buf.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openpty` returned two new open file descriptors.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let master = Arc::new(unsafe { OwnedFd::from_raw_fd(master_raw) });
    // SAFETY: `slave_raw` is owned until dropped after child spawn.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    set_cloexec(master.as_raw_fd())?;
    set_nonblocking(master.as_raw_fd())?;
    set_cloexec(slave.as_raw_fd())?;
    name_buf[name_buf.len() - 1] = 0;
    // SAFETY: `name_buf` is NUL-terminated.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let slave_path = unsafe { CStr::from_ptr(name_buf.as_ptr()) }.to_owned();
    Ok((master, slave, slave_path))
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl(F_SETFD)` operates only on an open descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl(F_GETFL/F_SETFL)` operates only on an open descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: preserves existing file status flags whilst adding `O_NONBLOCK`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn pipe_cloexec() -> io::Result<(OwnedFd, OwnedFd)> {
    let _guard = process_tree::lock_fd_allocation();
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has space for two `c_int` descriptors.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe` returned two new open file descriptors.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `pipe` returned two new open file descriptors.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec(rx.as_raw_fd())?;
    set_cloexec(tx.as_raw_fd())?;
    Ok((rx, tx))
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_cancel;
#[cfg(test)]
mod tests_terminal;
