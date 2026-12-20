impl MatrixAdapter {
    /// Extract messages from joined room timelines in a `/sync` response.
    ///
    /// Handles `m.room.message`, `m.reaction`, and `m.room.encrypted` events.
    async fn parse_sync_events(
        &self,
        sync_response: &serde_json::Value,
    ) -> Vec<IncomingMatrixMessage> {
        let mut messages = Vec::new();

        let rooms = match sync_response.get("rooms").and_then(|r| r.get("join")) {
            Some(join) => join,
            None => return messages,
        };

        let rooms_map = match rooms.as_object() {
            Some(m) => m,
            None => return messages,
        };

        for (room_id, room_data) in rooms_map {
            let events = match room_data
                .get("timeline")
                .and_then(|t| t.get("events"))
                .and_then(|e| e.as_array())
            {
                Some(arr) => arr,
                None => continue,
            };

            for event in events {
                let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let event_id = event
                    .get("event_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let sender = event
                    .get("sender")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                match event_type {
                    "m.room.message" => {
                        if let Some(msg) =
                            self.parse_room_message(room_id, &event_id, &sender, event)
                        {
                            messages.push(msg);
                        }
                    }
                    "m.reaction" => {
                        if let Some(msg) = self.parse_reaction(room_id, &event_id, &sender, event) {
                            messages.push(msg);
                        }
                    }
                    "m.room.encryption" => {
                        self.e2ee.remember_encrypted_room(room_id);
                    }
                    "m.room.encrypted" => {
                        messages.push(
                            self.parse_encrypted_event(room_id, event_id, sender, event)
                                .await,
                        );
                    }
                    _ => {}
                }
            }
        }

        messages
    }

    async fn parse_encrypted_event(
        &self,
        room_id: &str,
        event_id: String,
        sender: String,
        event: &serde_json::Value,
    ) -> IncomingMatrixMessage {
        self.e2ee.remember_encrypted_room(room_id);

        match self.try_native_decrypt_event(room_id, event).await {
            Ok(Some(decrypted)) => {
                debug!(
                    event_id = %event_id,
                    room_id,
                    event_type = %decrypted.event_type,
                    "Decrypted Matrix encrypted event via native runtime"
                );
                return IncomingMatrixMessage {
                    room_id: room_id.to_string(),
                    event_id,
                    sender,
                    body: decrypted.body,
                    event_type: decrypted.event_type,
                    is_edit: decrypted.is_edit,
                    relates_to: decrypted.relates_to,
                };
            }
            Ok(None) => {}
            Err(err) => {
                warn!(
                    event_id = %event_id,
                    room_id,
                    error = %err,
                    "Matrix native decrypt failed; trying fallback paths"
                );
            }
        }

        if let Some(cfg) = &self.decrypt_ffi {
            match self.run_decrypt_ffi(room_id, &event_id, &sender, event, cfg) {
                Ok(decrypted) => {
                    debug!(
                        event_id = %event_id,
                        room_id,
                        event_type = %decrypted.event_type,
                        "Decrypted Matrix encrypted event via FFI"
                    );
                    return IncomingMatrixMessage {
                        room_id: room_id.to_string(),
                        event_id,
                        sender,
                        body: decrypted.body,
                        event_type: decrypted.event_type,
                        is_edit: decrypted.is_edit,
                        relates_to: decrypted.relates_to,
                    };
                }
                Err(err) => {
                    warn!(
                        event_id = %event_id,
                        room_id,
                        error = %err,
                        "Matrix decrypt FFI failed; forwarding encrypted metadata fallback"
                    );
                }
            }
        }

        let body = Self::render_encrypted_event_body(event);
        warn!(
            event_id = %event_id,
            room_id,
            "Received encrypted event — forwarding encrypted metadata"
        );
        IncomingMatrixMessage {
            room_id: room_id.to_string(),
            event_id,
            sender,
            body,
            event_type: "m.room.encrypted".to_string(),
            is_edit: false,
            relates_to: None,
        }
    }

    fn spawn_pipe_reader(mut pipe: impl std::io::Read + Send + 'static) -> PipeReaderHandle {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let out = Arc::clone(&buf);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            let result = loop {
                match std::io::Read::read(&mut pipe, &mut chunk) {
                    Ok(0) => break Ok(()),
                    Ok(n) => {
                        if let Ok(mut guard) = out.lock() {
                            guard.extend_from_slice(&chunk[..n]);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => break Err(e),
                }
            };
            let _ = done_tx.send(result);
        });
        (buf, done_rx, handle)
    }

    fn spawn_stdin_writer(
        mut pipe: impl std::io::Write + Send + 'static,
        payload_bytes: Vec<u8>,
    ) -> (
        std::sync::mpsc::Receiver<Result<(), String>>,
        thread::JoinHandle<()>,
    ) {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let result = pipe
                .write_all(&payload_bytes)
                .map_err(|e| format!("write stdin failed: {e}"))
                .and_then(|()| pipe.flush().map_err(|e| format!("flush stdin failed: {e}")));
            let _ = done_tx.send(result);
        });
        (done_rx, handle)
    }

    fn kill_process_tree(child: &mut std::process::Child) -> bool {
        let pid = child.id();
        #[cfg(unix)]
        let killed = Command::new("kill")
            .args(["-s", "KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        #[cfg(windows)]
        let killed = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .suppress_windows_console()
            .status()
            .is_ok_and(|s| s.success());
        #[cfg(not(any(unix, windows)))]
        let killed = false;
        let _ = child.kill();
        let _ = child.wait();
        killed
    }

    fn recv_io_result<E: std::fmt::Display>(
        rx: &std::sync::mpsc::Receiver<Result<(), E>>,
        label: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        match rx.recv_timeout(timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(format!("{label}: {err}")),
            Err(err) => Err(format!("{label} did not finish: {err}")),
        }
    }

    fn join_worker_bounded<T>(
        done_rx: &std::sync::mpsc::Receiver<T>,
        handle: thread::JoinHandle<()>,
        grace: Duration,
    ) -> bool {
        if matches!(
            done_rx.recv_timeout(grace),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            return false;
        }
        let _ = handle.join();
        true
    }

    fn run_decrypt_ffi(
        &self,
        room_id: &str,
        event_id: &str,
        sender: &str,
        event: &serde_json::Value,
        cfg: &MatrixDecryptFfiConfig,
    ) -> Result<MatrixDecryptFfiOutput, String> {
        const POST_KILL_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

        struct DecryptChildGuard {
            child: std::process::Child,
            stdin_done: std::sync::mpsc::Receiver<Result<(), String>>,
            stdout_done: std::sync::mpsc::Receiver<std::io::Result<()>>,
            stderr_done: std::sync::mpsc::Receiver<std::io::Result<()>>,
            workers: Option<[thread::JoinHandle<()>; 3]>,
        }
        impl DecryptChildGuard {
            fn join_workers(&mut self) {
                for handle in self.workers.take().into_iter().flatten() {
                    let _ = handle.join();
                }
            }
            fn terminate_and_join(&mut self) {
                MatrixAdapter::kill_process_tree(&mut self.child);
                if let Some([stdin_h, stdout_h, stderr_h]) = self.workers.take() {
                    let deadline = Instant::now() + POST_KILL_DRAIN_TIMEOUT;
                    MatrixAdapter::join_worker_bounded(
                        &self.stdin_done,
                        stdin_h,
                        deadline.saturating_duration_since(Instant::now()),
                    );
                    MatrixAdapter::join_worker_bounded(
                        &self.stdout_done,
                        stdout_h,
                        deadline.saturating_duration_since(Instant::now()),
                    );
                    MatrixAdapter::join_worker_bounded(
                        &self.stderr_done,
                        stderr_h,
                        deadline.saturating_duration_since(Instant::now()),
                    );
                }
            }
        }
        impl Drop for DecryptChildGuard {
            fn drop(&mut self) {
                if self.workers.is_some() {
                    self.terminate_and_join();
                }
            }
        }

        let payload = serde_json::json!({
            "room_id": room_id,
            "event_id": event_id,
            "sender": sender,
            "event": event,
        });
        let payload_bytes =
            serde_json::to_vec(&payload).map_err(|e| format!("serialize payload failed: {e}"))?;

        let started = Instant::now();
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .suppress_windows_console();
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn failed for '{}': {e}", cfg.command))?;

        let (stdout_buf, stdout_done, stdout_handle) =
            Self::spawn_pipe_reader(child.stdout.take().expect("piped stdout"));
        let (stderr_buf, stderr_done, stderr_handle) =
            Self::spawn_pipe_reader(child.stderr.take().expect("piped stderr"));
        let (stdin_done, stdin_handle) =
            Self::spawn_stdin_writer(child.stdin.take().expect("piped stdin"), payload_bytes);
        let mut guard = DecryptChildGuard {
            child,
            stdin_done,
            stdout_done,
            stderr_done,
            workers: Some([stdin_handle, stdout_handle, stderr_handle]),
        };

        let read_buf = |buf: &Arc<Mutex<Vec<u8>>>| -> Vec<u8> {
            buf.lock().map(|g| g.clone()).unwrap_or_default()
        };

        loop {
            if let Some(status) = guard
                .child
                .try_wait()
                .map_err(|e| format!("try_wait failed: {e}"))?
            {
                let remaining = || cfg.timeout.saturating_sub(started.elapsed());
                let stderr_res =
                    Self::recv_io_result(&guard.stderr_done, "read stderr", remaining());
                if !status.success() {
                    guard.terminate_and_join();
                    let stderr = String::from_utf8_lossy(&read_buf(&stderr_buf))
                        .trim()
                        .to_string();
                    return Err(if stderr.is_empty() {
                        format!("process exited with {status}")
                    } else {
                        format!("process exited with {status}: {stderr}")
                    });
                }
                Self::recv_io_result(&guard.stdin_done, "stdin", remaining())?;
                Self::recv_io_result(&guard.stdout_done, "read stdout", remaining())?;
                stderr_res?;
                guard.join_workers();
                let stdout = String::from_utf8(read_buf(&stdout_buf))
                    .map_err(|e| format!("stdout is not valid UTF-8: {e}"))?;
                return Self::parse_decrypt_ffi_output(stdout.trim());
            }
            if started.elapsed() >= cfg.timeout {
                guard.terminate_and_join();
                let stderr = String::from_utf8_lossy(&read_buf(&stderr_buf))
                    .trim()
                    .to_string();
                return Err(if stderr.is_empty() {
                    format!("process timed out after {}ms", cfg.timeout.as_millis())
                } else {
                    format!(
                        "process timed out after {}ms: {stderr}",
                        cfg.timeout.as_millis()
                    )
                });
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
