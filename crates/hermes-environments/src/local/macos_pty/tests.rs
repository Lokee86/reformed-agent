use super::*;
use crate::local::tests::{
    assert_wait_exited, block_on, child_passed, child_test_command, clean_test_backend,
    started_session_id, wait_for_process_log,
};
use hermes_core::{AgentError, TerminalBackend};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[test]
fn openpty_and_pipe_set_cloexec_under_concurrent_spawn() {
    if std::env::var_os("REFORMED_TEST_CHILD").is_none() {
        assert!(child_passed(child_test_command(
            "local::macos_pty::tests::openpty_and_pipe_set_cloexec_under_concurrent_spawn",
            &[],
        )));
        return;
    }

    block_on(async {
        let (master, slave, _) = openpty_cloexec().unwrap();
        let (rx, tx) = pipe_cloexec().unwrap();
        for fd in [
            master.as_raw_fd(),
            slave.as_raw_fd(),
            rx.as_raw_fd(),
            tx.as_raw_fd(),
        ] {
            // SAFETY: descriptor is open for this test scope.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_ne!(flags, -1, "{}", io::Error::last_os_error());
            assert_ne!(flags & libc::FD_CLOEXEC, 0, "fd {fd} lacked FD_CLOEXEC");
        }

        struct WorkerGuard {
            stop: Arc<AtomicBool>,
            handle: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for WorkerGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
        }

        let rt = tokio::runtime::Handle::current();
        let stop = Arc::new(AtomicBool::new(false));
        let spawned_count = Arc::new(AtomicUsize::new(0));
        let worker_stop = Arc::clone(&stop);
        let worker_count = Arc::clone(&spawned_count);
        let mut guard = WorkerGuard {
            stop: Arc::clone(&stop),
            handle: Some(std::thread::spawn(move || {
                let _enter = rt.enter();
                let mut children = Vec::new();
                while !worker_stop.load(Ordering::Relaxed) {
                    let mut cmd = TokioCommand::new("sh");
                    cmd.args(["-c", "sleep 0.4"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    if let Ok((child, tree)) = process_tree::spawn(&mut cmd) {
                        worker_count.fetch_add(1, Ordering::Relaxed);
                        children.push((child, tree));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                for (mut child, tree) in children {
                    let _ = tree.kill();
                    let _ = child.start_kill();
                    for _ in 0..20 {
                        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            })),
        };

        let start_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while spawned_count.load(Ordering::Relaxed) == 0 {
            assert!(
                std::time::Instant::now() < start_deadline,
                "PTY spawn worker failed to start within 5s"
            );
            tokio::task::yield_now().await;
        }

        let backend = clean_test_backend();
        let start = std::time::Instant::now();
        for _ in 0..10 {
            let out = backend
                .execute_command("echo pty-cloexec-ok", Some(5), None, false, true)
                .await
                .unwrap();
            assert_eq!(out.exit_code, 0, "{out:?}");
            assert!(out.stdout.contains("pty-cloexec-ok"), "{out:?}");
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "PTY commands stalled on inherited descriptors: {:?}",
            start.elapsed()
        );

        guard.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = guard.handle.take() {
            handle.join().unwrap();
        }
    });
}

#[tokio::test]
async fn send_silent_pty_eof_and_close_propagate_errors() {
    let (master, slave, _) = openpty_cloexec().unwrap();
    assert!(send_silent_pty_eof_fd(master.as_fd(), -1, None).is_err());

    let dev_null_c = CString::new("/dev/null").unwrap();
    // SAFETY: NUL-terminated path with O_RDONLY | O_CLOEXEC.
    let ro_raw = unsafe { libc::open(dev_null_c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    assert!(ro_raw >= 0, "{}", io::Error::last_os_error());
    // SAFETY: `ro_raw` is newly opened.
    let ro_master = unsafe { OwnedFd::from_raw_fd(ro_raw) };
    assert!(send_silent_pty_eof_fd(ro_master.as_fd(), slave.as_raw_fd(), None).is_err());
    let attrs = get_termios(slave.as_raw_fd()).unwrap();
    assert_ne!(
        attrs.c_lflag & libc::ECHO,
        0,
        "ECHO was left disabled after write failure"
    );

    let bad_stdin = MacosPtyStdin::new(
        master,
        CString::new("/nonexistent/hermes/pty-slave").unwrap(),
    );
    assert!(bad_stdin.close().await.is_err());
}

#[test]
fn close_process_stdin_propagates_emfile_error() {
    if std::env::var_os("REFORMED_TEST_CHILD").is_some() {
        block_on(async {
            let _ = tokio::task::spawn_blocking(|| {}).await;
            let backend = clean_test_backend();
            let started = backend
                .execute_command("echo ready; cat", Some(10), None, true, true)
                .await
                .unwrap();
            let session_id = started_session_id(&started);
            wait_for_process_log(&backend, &session_id, "ready", "cat ready").await;

            let max_fd = std::fs::read_dir("/dev/fd")
                .expect("/dev/fd")
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().to_str()?.parse::<libc::rlim_t>().ok())
                .max()
                .unwrap_or(16);
            let mut orig_limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: valid `rlimit` pointer.
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut orig_limit) },
                0
            );
            let tight_limit = libc::rlimit {
                rlim_cur: (max_fd + 4).min(orig_limit.rlim_max),
                rlim_max: orig_limit.rlim_max,
            };
            // SAFETY: lowering `rlim_cur` below `rlim_max`.
            assert_eq!(
                unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &tight_limit) },
                0
            );

            let mut fillers = Vec::new();
            while let Ok(file) = std::fs::File::open("/dev/null") {
                fillers.push(file);
            }

            let err = backend.close_process_stdin(&session_id).await;
            drop(fillers);
            // SAFETY: restores original soft FD limit.
            let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &orig_limit) };

            assert!(
                matches!(err, Err(AgentError::Io(_))),
                "close_process_stdin did not return Io error under EMFILE: {err:?}"
            );

            let retried = backend.close_process_stdin(&session_id).await.unwrap();
            assert_eq!(retried["status"], "ok", "{retried}");
            assert_eq!(retried["closed"], true, "{retried}");
            assert_wait_exited(&backend, &session_id, 10).await;
        });
        return;
    }

    assert!(child_passed(child_test_command(
        "local::macos_pty::tests::close_process_stdin_propagates_emfile_error",
        &[],
    )));
}

pub(super) async fn wait_until_last_byte(slot: &AtomicU16, expected: u8) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while load_last_byte(slot) != Some(expected) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for PTY stdin last_byte {expected:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn macos_pty_stdin_write_all_tracks_last_byte_on_partial_error() {
    // Non-blocking pipe saturates deterministically past macOS's 64 KiB pipe
    // capacity to exercise `write_pty_cancellable`'s partial-write + EPIPE path.
    let (rx, tx) = pipe_cloexec().unwrap();
    set_nonblocking(tx.as_raw_fd()).unwrap();
    let mut stdin = MacosPtyStdin::new(Arc::new(tx), CString::new("/dev/null").unwrap());
    let last_byte = Arc::clone(&stdin.last_byte);
    let dropper = tokio::spawn(async move {
        wait_until_last_byte(&last_byte, b'b').await;
        drop(rx);
    });
    let payload = vec![b'b'; 512 * 1024];
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), stdin.write_all(&payload))
        .await
        .expect("non-blocking write timed out after read-end close");
    dropper.await.unwrap();
    assert!(
        result.is_err(),
        "expected EPIPE error after closing read-end"
    );
    assert_eq!(load_last_byte(&stdin.last_byte), Some(b'b'));
}

#[test]
fn macos_pty_stdin_write_all_cancellation_updates_last_byte_and_frees_pool() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        // Saturate a 64 KiB non-blocking pipe so `write_all` blocks in `poll(POLLOUT)`
        // until dropped, verifying `CancelOnDrop` releases the blocking worker.
        let (_rx, tx) = pipe_cloexec().unwrap();
        set_nonblocking(tx.as_raw_fd()).unwrap();
        let mut stdin = MacosPtyStdin::new(Arc::new(tx), CString::new("/dev/null").unwrap());
        let last_byte = Arc::clone(&stdin.last_byte);
        let payload = vec![b'c'; 512 * 1024];
        let mut write_fut = Box::pin(stdin.write_all(&payload));
        tokio::select! {
            res = &mut write_fut => panic!("512 KiB non-blocking write finished without reader: {res:?}"),
            _ = wait_until_last_byte(&last_byte, b'c') => {}
        }
        drop(write_fut);
        assert_eq!(load_last_byte(&stdin.last_byte), Some(b'c'));
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::task::spawn_blocking(|| {}),
        )
        .await
        .expect("cancelled write leaked tokio blocking worker")
        .unwrap();
    });
}

#[test]
fn macos_pty_reader_does_not_starve_tokio_blocking_pool() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let backend = clean_test_backend();
        let started1 = backend
            .execute_command("echo ready1; cat", Some(10), None, true, true)
            .await
            .unwrap();
        let id1 = started_session_id(&started1);
        let started2 = backend
            .execute_command("echo ready2; cat", Some(10), None, true, true)
            .await
            .unwrap();
        let id2 = started_session_id(&started2);

        wait_for_process_log(&backend, &id1, "ready1", "pty1 ready").await;
        wait_for_process_log(&backend, &id2, "ready2", "pty2 ready").await;

        for (id, text) in [(&id1, "pool-one\n"), (&id2, "pool-two\n")] {
            let write = backend.write_process_stdin(id, text).await.unwrap();
            assert_eq!(write["status"], "ok", "{write}");
            let close = backend.close_process_stdin(id).await.unwrap();
            assert_eq!(close["status"], "ok", "{close}");
            assert_eq!(close["closed"], true, "{close}");
        }

        let w1 = assert_wait_exited(&backend, &id1, 10).await;
        let w2 = assert_wait_exited(&backend, &id2, 10).await;
        assert!(
            w1["output"]
                .as_str()
                .unwrap_or_default()
                .contains("pool-one"),
            "{w1}"
        );
        assert!(
            w2["output"]
                .as_str()
                .unwrap_or_default()
                .contains("pool-two"),
            "{w2}"
        );
    });
}

#[test]
fn attach_controlling_tty_in_child_succeeds_once_then_fails_as_session_leader() {
    if std::env::var_os("REFORMED_TEST_CHILD").is_none() {
        let (_master, slave, _) = openpty_cloexec().unwrap();
        let mut cmd = child_test_command(
            "local::macos_pty::tests::attach_controlling_tty_in_child_succeeds_once_then_fails_as_session_leader",
            &[],
        );
        cmd.stdin(Stdio::from(slave));
        assert!(child_passed(cmd));
        return;
    }

    attach_controlling_tty_in_child().unwrap();
    assert!(attach_controlling_tty_in_child().is_err());
}

#[tokio::test]
async fn macos_pty_low_level_helpers_and_eof_modes() {
    let mut attempts = 0;
    let val = retry_on_eintr(|| {
        attempts += 1;
        if attempts == 1 {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        } else {
            Ok(42)
        }
    })
    .unwrap();
    assert_eq!(val, 42);
    assert!(retry_on_eintr(|| Err::<(), _>(io::Error::other("err"))).is_err());

    // On macOS, negative poll() timeouts behave as INFTIM (wait forever) rather than EINVAL.
    poll_retrying(&mut [], 0).unwrap();
    assert!(set_cloexec(-1).is_err());
    assert!(set_nonblocking(-1).is_err());

    let (rx, tx) = pipe_cloexec().unwrap();
    let (cancel_rx, cancel_tx) = pipe_cloexec().unwrap();
    drop(cancel_tx);
    assert_eq!(
        poll_pty_reader(rx.as_raw_fd(), cancel_rx.as_raw_fd()).unwrap(),
        None
    );
    drop(tx);

    let mut seen = Vec::new();
    let mut on_chunk = |b: &[u8]| seen.extend_from_slice(b);
    assert!(!handle_pty_read_result(
        Ok(0),
        libc::POLLIN,
        b"abc",
        &mut on_chunk
    ));
    assert!(handle_pty_read_result(
        Ok(3),
        libc::POLLIN,
        b"abc",
        &mut on_chunk
    ));
    assert!(handle_pty_read_result(
        Err(io::Error::from(io::ErrorKind::WouldBlock)),
        libc::POLLIN,
        b"",
        &mut on_chunk
    ));
    assert!(!handle_pty_read_result(
        Err(io::Error::from(io::ErrorKind::WouldBlock)),
        libc::POLLHUP,
        b"",
        &mut on_chunk
    ));
    assert!(!handle_pty_read_result(
        Err(io::Error::from_raw_os_error(libc::EIO)),
        0,
        b"",
        &mut on_chunk
    ));
    assert!(!handle_pty_read_result(
        Err(io::Error::other("read fail")),
        0,
        b"",
        &mut on_chunk
    ));
    assert!(String::from_utf8_lossy(&seen).contains("[stream read error: read fail]"));

    assert_eq!(
        classify_pty_write(Ok(0), libc::POLLOUT).unwrap_err().kind(),
        io::ErrorKind::WriteZero
    );
    assert_eq!(classify_pty_write(Ok(4), libc::POLLOUT).unwrap(), 4);
    assert_eq!(
        classify_pty_write(
            Err(io::Error::from(io::ErrorKind::WouldBlock)),
            libc::POLLOUT
        )
        .unwrap(),
        0
    );
    assert!(classify_pty_write(
        Err(io::Error::from(io::ErrorKind::WouldBlock)),
        libc::POLLHUP
    )
    .is_err());
    assert!(classify_pty_write(Err(io::Error::other("write fail")), 0).is_err());

    assert_eq!(
        write_pty_cancellable(-1, b"x", None, std::mem::drop)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EBADF)
    );

    let (master, slave, _) = openpty_cloexec().unwrap();
    let orig = get_termios(slave.as_raw_fd()).unwrap();
    assert!(set_termios(-1, &orig).is_err());
    let mut raw = orig;
    raw.c_lflag &= !libc::ICANON;
    set_termios(slave.as_raw_fd(), &raw).unwrap();
    send_silent_pty_eof_fd(master.as_fd(), slave.as_raw_fd(), None).unwrap();

    let mut no_echo = orig;
    no_echo.c_lflag |= libc::ICANON;
    no_echo.c_lflag &= !(libc::ECHO | libc::ECHONL);
    set_termios(slave.as_raw_fd(), &no_echo).unwrap();
    send_silent_pty_eof_fd(master.as_fd(), slave.as_raw_fd(), None).unwrap();

    let mut cmd = TokioCommand::new("sleep");
    cmd.arg("30");
    let (mut child, tree) = process_tree::spawn_in_own_session(&mut cmd).unwrap();
    assert!(finish_spawn::<()>(&mut child, &tree, Err(io::Error::other("boom"))).is_err());
    let _ = child.wait().await;
}

#[test]
fn close_cancellable_aborts_before_opening_slave_when_already_cancelled() {
    struct GateRelease(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for GateRelease {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            cv.notify_all();
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (master, _slave, slave_path) = openpty_cloexec().unwrap();
        let stdin = MacosPtyStdin::new(master, slave_path);
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release = GateRelease(Arc::clone(&gate));
        let entered = Arc::new(tokio::sync::Semaphore::new(0));
        let blocker = tokio::task::spawn_blocking({
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            move || {
                entered.add_permits(1);
                let (lock, cv) = &*gate;
                let guard = lock.lock().unwrap();
                let _ = cv
                    .wait_timeout_while(guard, std::time::Duration::from_secs(5), |ready| !*ready);
            }
        });
        entered.acquire().await.unwrap().forget();

        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        cancel_tx.send(()).unwrap();
        let mut close_fut = Box::pin(stdin.close_cancellable(Some(cancel_rx)));
        // Poll once so `await_blocking_cancellable` sees `cancel_rx` and writes to `cancel_tx`.
        let _ = tokio::time::timeout(std::time::Duration::from_millis(20), &mut close_fut).await;
        drop(release);
        blocker.await.unwrap();
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), close_fut)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    });
}

#[test]
fn interrupted_pty_io_repolls_cancellation_descriptor() {
    use std::io::Write;

    let (rx, tx) = pipe_cloexec().unwrap();
    let mut tx_file = std::fs::File::from(tx);
    tx_file.write_all(b"x").unwrap();
    let (cancel_rx, cancel_tx) = pipe_cloexec().unwrap();
    let mut cancel_tx = Some(cancel_tx);
    let mut read_attempts = 0;
    let mut chunks = Vec::new();
    read_pty_output_with(
        rx.as_raw_fd(),
        cancel_rx.as_raw_fd(),
        |buf| {
            read_attempts += 1;
            if read_attempts == 1 {
                buf[0] = b'a';
                Ok(1)
            } else {
                cancel_tx.take();
                Err(io::Error::from(io::ErrorKind::Interrupted))
            }
        },
        &mut |chunk| chunks.extend_from_slice(chunk),
    );
    assert_eq!(read_attempts, 2);
    assert_eq!(chunks, b"a");

    let (_write_rx, write_tx) = pipe_cloexec().unwrap();
    let (cancel_rx, cancel_tx) = pipe_cloexec().unwrap();
    let mut cancel_tx = Some(cancel_tx);
    let mut write_attempts = 0;
    let mut written_bytes = Vec::new();
    let err = write_pty_cancellable_with(
        write_tx.as_raw_fd(),
        b"abc",
        Some(&cancel_rx),
        |_| {
            write_attempts += 1;
            if write_attempts == 1 {
                Ok(1)
            } else {
                cancel_tx.take();
                Err(io::Error::from(io::ErrorKind::Interrupted))
            }
        },
        |b| written_bytes.push(b),
    )
    .unwrap_err();
    assert_eq!(write_attempts, 2);
    assert_eq!(written_bytes, vec![b'a']);
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
}
