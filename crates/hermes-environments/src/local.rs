//! Local terminal backend – executes commands on the same host.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio::process::Command as TokioCommand;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use hermes_config::{TerminalConfig, TerminalHomeMode};
use hermes_core::{subprocess::CommandNoWindowExt, AgentError, CommandOutput, TerminalBackend};

#[cfg(target_os = "macos")]
mod macos_pty;
pub(crate) mod process_tree;
use process_tree::ProcessTree;

const PROCESS_OUTPUT_WINDOW_CHARS: usize = 200_000;
const PROCESS_PREVIEW_CHARS: usize = 1_000;
const PROCESS_WAIT_OUTPUT_CHARS: usize = 2_000;
const PROCESS_LOG_DEFAULT_LINES: usize = 200;
const READER_DRAIN_TIMEOUT_MS: u64 = 170;

/// Reaps a child whose exit could not be seen unreaped, checking with its
/// non-blocking `try_wait`, and returns the lock's guard once it has.
/// Each check runs under the lock, so the shell is never reaped whilst
/// `kill_process` signals its group, and the lock is never held whilst the
/// shell runs. A failed check returns `None` with the lock released: the
/// child's state is then unknown (`waitpid` gives ECHILD, for example), and
/// the caller's reap without the lock reopens the group-id reuse window on
/// that error path only.
#[cfg(unix)]
async fn reap_under_lock(
    lock: &Arc<AsyncMutex<()>>,
    mut try_wait: impl FnMut() -> std::io::Result<Option<std::process::ExitStatus>>,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    loop {
        let held = lock.clone().lock_owned().await;
        match try_wait() {
            Ok(Some(_)) => return Some(held),
            Err(_) => return None,
            Ok(None) => drop(held),
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[cfg(unix)]
async fn wait_for_reap_lock(
    pid: Option<u32>,
    signal_lock: &Arc<AsyncMutex<()>>,
    try_wait: impl FnMut() -> std::io::Result<Option<std::process::ExitStatus>>,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    match pid {
        Some(pid) if process_tree::wait_unreaped(pid).await => {
            Some(signal_lock.clone().lock_owned().await)
        }
        _ => reap_under_lock(signal_lock, try_wait).await,
    }
}

fn record_background_exit(
    waited: std::io::Result<std::process::ExitStatus>,
    status: &Mutex<ProcessStatus>,
    output: &Mutex<String>,
    max_output_chars: usize,
) {
    match waited {
        Ok(exit) => {
            let mut guard = status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.exited = true;
            guard.exit_code = exit.code();
        }
        Err(err) => {
            let mut guard = status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.exited = true;
            guard.exit_code = Some(-1);
            let note = format!("\n[wait error: {err}]");
            LocalBackend::append_output(output, &note, max_output_chars);
        }
    }
}
/// How long a process tree has to stop after SIGTERM before SIGKILL.
#[cfg(unix)]
const PROCESS_TREE_TERM_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

static NEXT_PROCESS_ID: AtomicU64 = AtomicU64::new(1);

enum ProcessStdin {
    Pipe(ChildStdin),
    #[cfg(target_os = "macos")]
    Pty(macos_pty::MacosPtyStdin),
}

struct SpawnedChild {
    child: tokio::process::Child,
    tree: ProcessTree,
    stdout_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
    stdin: Option<ProcessStdin>,
}

#[derive(Clone)]
struct ProcessSession {
    id: String,
    command: String,
    pid: Option<u32>,
    tree: Arc<ProcessTree>,
    /// Held whilst the tree is signalled; on Unix the waiter reaps the shell
    /// only under it, so the group id stays reserved until the last signal.
    signal_lock: Arc<AsyncMutex<()>>,
    #[cfg(test)]
    before_signal_lock: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    started_at: u64,
    status: Arc<Mutex<ProcessStatus>>,
    exited_tx: tokio::sync::watch::Sender<bool>,
    exited_rx: tokio::sync::watch::Receiver<bool>,
    readers_done: tokio::sync::watch::Receiver<bool>,
    output: Arc<Mutex<String>>,
    stdin: Arc<AsyncMutex<Option<ProcessStdin>>>,
}

#[derive(Clone, Default)]
struct ProcessStatus {
    exited: bool,
    exit_code: Option<i32>,
}

/// A [`TerminalBackend`] that runs commands on the local machine.
pub struct LocalBackend {
    /// Default timeout in seconds for command execution.
    default_timeout: u64,
    /// Maximum output size in bytes before truncation.
    max_output_size: usize,
    /// Explicit shell init files for local command prelude.
    shell_init_files: Vec<String>,
    /// Auto-source common shell startup files when no explicit list is set.
    auto_source_bashrc: bool,
    /// HOME policy for subprocesses.
    home_mode: TerminalHomeMode,
    /// Env-var names allowed through subprocess secret sanitizers.
    env_passthrough: Vec<String>,
    /// Background processes tracked by session id for lifecycle operations.
    background_processes: Arc<Mutex<HashMap<String, ProcessSession>>>,
}

impl LocalBackend {
    /// Create a new local backend with the given defaults.
    pub fn new(default_timeout: u64, max_output_size: usize) -> Self {
        let (shell_init_files, auto_source_bashrc, home_mode, env_passthrough) =
            terminal_config_from_env();
        Self::new_with_shell_init_and_home_mode(
            default_timeout,
            max_output_size,
            shell_init_files,
            auto_source_bashrc,
            home_mode,
            env_passthrough,
        )
    }

    /// Create a local backend directly from terminal configuration.
    pub fn from_terminal_config(config: &TerminalConfig) -> Self {
        Self::new_with_shell_init_and_home_mode(
            config.timeout,
            config.max_output_size,
            config.shell_init_files.clone(),
            config.auto_source_bashrc,
            config.home_mode,
            config.env_passthrough.clone(),
        )
    }

    pub fn new_with_shell_init(
        default_timeout: u64,
        max_output_size: usize,
        shell_init_files: Vec<String>,
        auto_source_bashrc: bool,
        env_passthrough: Vec<String>,
    ) -> Self {
        Self::new_with_shell_init_and_home_mode(
            default_timeout,
            max_output_size,
            shell_init_files,
            auto_source_bashrc,
            TerminalHomeMode::Auto,
            env_passthrough,
        )
    }

    pub fn new_with_shell_init_and_home_mode(
        default_timeout: u64,
        max_output_size: usize,
        shell_init_files: Vec<String>,
        auto_source_bashrc: bool,
        home_mode: TerminalHomeMode,
        env_passthrough: Vec<String>,
    ) -> Self {
        Self {
            default_timeout,
            max_output_size,
            shell_init_files,
            auto_source_bashrc,
            home_mode,
            env_passthrough,
            background_processes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn next_process_session_id() -> String {
        format!(
            "proc_{:012x}",
            NEXT_PROCESS_ID.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn now_unix_ts() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn max_process_output_chars(&self) -> usize {
        self.max_output_size.max(PROCESS_OUTPUT_WINDOW_CHARS)
    }

    fn slice_to_tail_chars(input: &str, keep: usize) -> String {
        if input.len() <= keep {
            return input.to_string();
        }
        let mut start = input.len() - keep;
        while start < input.len() && !input.is_char_boundary(start) {
            start += 1;
        }
        input[start..].to_string()
    }

    fn append_output(output: &Mutex<String>, text: &str, max_chars: usize) {
        let mut guard = output.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_str(text);
        if guard.len() > max_chars {
            *guard = Self::slice_to_tail_chars(&guard, max_chars);
        }
    }

    fn read_status_snapshot(session: &ProcessSession) -> ProcessStatus {
        session
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn read_output_snapshot(session: &ProcessSession) -> String {
        session
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn process_summary(session: &ProcessSession) -> Value {
        let status = Self::read_status_snapshot(session);
        let output = Self::read_output_snapshot(session);
        let uptime = Self::now_unix_ts().saturating_sub(session.started_at);
        let mut summary = json!({
            "session_id": session.id.clone(),
            "command": session.command.clone(),
            "pid": session.pid,
            "started_at": session.started_at,
            "uptime_seconds": uptime,
            "status": if status.exited { "exited" } else { "running" },
            "output_preview": Self::slice_to_tail_chars(&output, PROCESS_PREVIEW_CHARS),
        });
        if status.exited {
            summary["exit_code"] = json!(status.exit_code);
        }
        summary
    }

    fn get_session(&self, session_id: &str) -> Option<ProcessSession> {
        self.background_processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    async fn read_stream_to_buffer<R>(
        mut stream: R,
        output: Arc<Mutex<String>>,
        max_output_chars: usize,
    ) where
        R: AsyncRead + Unpin,
    {
        let mut chunk = [0_u8; 4096];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => {
                    let text = String::from_utf8_lossy(&chunk[..read]).to_string();
                    Self::append_output(&output, &text, max_output_chars);
                }
                Err(err) => {
                    let note = format!("\n[stream read error: {err}]");
                    Self::append_output(&output, &note, max_output_chars);
                    break;
                }
            }
        }
    }

    fn append_bytes(output: &Arc<Mutex<Vec<u8>>>, bytes: &[u8], max_bytes: usize) {
        let mut guard = output.lock().unwrap_or_else(|e| e.into_inner());
        let remaining = max_bytes.saturating_sub(guard.len());
        if remaining > 0 {
            guard.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        }
    }

    async fn read_stream_to_bytes<R>(
        mut stream: R,
        output: Arc<Mutex<Vec<u8>>>,
        max_output_bytes: usize,
    ) where
        R: AsyncRead + Unpin,
    {
        let mut chunk = [0_u8; 4096];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => Self::append_bytes(&output, &chunk[..read], max_output_bytes),
                Err(err) => {
                    let note = format!("\n[stream read error: {err}]");
                    Self::append_bytes(&output, note.as_bytes(), max_output_bytes);
                    break;
                }
            }
        }
    }

    fn decode_output(bytes: &Arc<Mutex<Vec<u8>>>) -> String {
        let guard = bytes.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&guard).to_string()
    }

    async fn finish_or_abort_reader(handle: Option<JoinHandle<()>>) {
        let Some(mut handle) = handle else {
            return;
        };
        if tokio::time::timeout(
            std::time::Duration::from_millis(READER_DRAIN_TIMEOUT_MS),
            &mut handle,
        )
        .await
        .is_err()
        {
            // A shell-backgrounded grandchild may still hold the pipe open
            // after the parent shell exits. Abort the reader instead of
            // waiting for EOF from an unmanaged descendant.
            handle.abort();
            let _ = handle.await;
        }
    }

    async fn await_reader(handle: Option<JoinHandle<()>>) {
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    async fn finish_or_abort_readers(
        stdout: Option<JoinHandle<()>>,
        stderr: Option<JoinHandle<()>>,
    ) {
        tokio::join!(
            Self::finish_or_abort_reader(stdout),
            Self::finish_or_abort_reader(stderr),
        );
    }

    async fn prepare_command(
        &self,
        command: &str,
        pty: bool,
        workdir: Option<&str>,
    ) -> Result<(String, TokioCommand, Option<tempfile::TempPath>, bool), AgentError> {
        let rewritten_command = rewrite_compound_background(command);
        let workdir = guard_command(&rewritten_command, workdir).await?;
        let subprocess_home = subprocess_home_for_mode(self.home_mode);
        let command_with_profiles = with_login_profile_sources(
            &rewritten_command,
            &self.shell_init_files,
            self.auto_source_bashrc,
            &self.env_passthrough,
            subprocess_home.as_deref(),
        );
        #[cfg(unix)]
        let (mut cmd, script_file, effective_pty) = if pty {
            (pty_command(&command_with_profiles)?, None, true)
        } else {
            let (cmd, script_file) = shell_command(&command_with_profiles)?;
            (cmd, script_file, false)
        };
        #[cfg(not(unix))]
        let (mut cmd, script_file, effective_pty) = {
            if pty {
                tracing::warn!(
                    "PTY mode is not supported on this platform; using standard shell execution"
                );
            }
            let (cmd, script_file) = shell_command(&command_with_profiles)?;
            (cmd, script_file, false)
        };
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        scrub_subprocess_env(&mut cmd, &self.env_passthrough);
        apply_subprocess_home_policy(&mut cmd, subprocess_home.as_ref());
        if let Some(dir) = workdir {
            cmd.current_dir(dir);
        }
        cmd.suppress_windows_console();
        Ok((rewritten_command, cmd, script_file, effective_pty))
    }

    fn take_child_pipes(
        child: &mut tokio::process::Child,
        stdout: &Arc<Mutex<Vec<u8>>>,
        stderr: &Arc<Mutex<Vec<u8>>>,
        max_bytes: usize,
    ) -> (
        Option<JoinHandle<()>>,
        Option<JoinHandle<()>>,
        Option<ChildStdin>,
    ) {
        let pipe_stdin = child.stdin.take();
        let stdout_task = child.stdout.take().map(|stream| {
            let stdout = stdout.clone();
            tokio::spawn(async move {
                Self::read_stream_to_bytes(stream, stdout, max_bytes).await;
            })
        });
        let stderr_task = child.stderr.take().map(|stream| {
            let stderr = stderr.clone();
            tokio::spawn(async move {
                Self::read_stream_to_bytes(stream, stderr, max_bytes).await;
            })
        });
        (stdout_task, stderr_task, pipe_stdin)
    }

    fn spawn_buffer_reader<R: AsyncRead + Unpin + Send + 'static>(
        stream: Option<R>,
        output: &Arc<Mutex<String>>,
        max_output_chars: usize,
    ) -> Option<JoinHandle<()>> {
        stream.map(|stream| {
            let output = output.clone();
            tokio::spawn(async move {
                Self::read_stream_to_buffer(stream, output, max_output_chars).await;
            })
        })
    }

    #[allow(unused_variables)]
    fn spawn_foreground_child(
        cmd: &mut TokioCommand,
        pty: bool,
        piped_stdin: bool,
        stdout: &Arc<Mutex<Vec<u8>>>,
        stderr: &Arc<Mutex<Vec<u8>>>,
        max_bytes: usize,
        spawn_label: &str,
    ) -> Result<SpawnedChild, AgentError> {
        #[cfg(target_os = "macos")]
        if pty {
            let stdout_sink = stdout.clone();
            let (child, tree, stdout_task, pty_stdin) =
                macos_pty::spawn(cmd, piped_stdin, move |chunk| {
                    Self::append_bytes(&stdout_sink, chunk, max_bytes);
                })
                .map_err(|e| AgentError::Io(format!("Failed to spawn {spawn_label}: {e}")))?;
            return Ok(SpawnedChild {
                child,
                tree,
                stdout_task: Some(stdout_task),
                stderr_task: None,
                stdin: pty_stdin.map(ProcessStdin::Pty),
            });
        }
        let (mut child, tree) = process_tree::spawn(cmd)
            .map_err(|e| AgentError::Io(format!("Failed to spawn {spawn_label}: {e}")))?;
        let (stdout_task, stderr_task, pipe_stdin) =
            Self::take_child_pipes(&mut child, stdout, stderr, max_bytes);
        Ok(SpawnedChild {
            child,
            tree,
            stdout_task,
            stderr_task,
            stdin: pipe_stdin.map(ProcessStdin::Pipe),
        })
    }

    #[allow(unused_variables)]
    fn spawn_background_child(
        cmd: &mut TokioCommand,
        pty: bool,
        output: &Arc<Mutex<String>>,
        max_output_chars: usize,
    ) -> Result<SpawnedChild, AgentError> {
        #[cfg(target_os = "macos")]
        if pty {
            let output_sink = output.clone();
            let (child, tree, stdout_task, pty_stdin) = macos_pty::spawn(cmd, true, move |chunk| {
                let text = String::from_utf8_lossy(chunk);
                Self::append_output(&output_sink, &text, max_output_chars);
            })
            .map_err(|e| AgentError::Io(format!("Failed to spawn command: {e}")))?;
            return Ok(SpawnedChild {
                child,
                tree,
                stdout_task: Some(stdout_task),
                stderr_task: None,
                stdin: pty_stdin.map(ProcessStdin::Pty),
            });
        }
        let (mut child, tree) = process_tree::spawn(cmd)
            .map_err(|e| AgentError::Io(format!("Failed to spawn command: {e}")))?;
        let stdin = child.stdin.take().map(ProcessStdin::Pipe);
        let stdout_task = Self::spawn_buffer_reader(child.stdout.take(), output, max_output_chars);
        let stderr_task = Self::spawn_buffer_reader(child.stderr.take(), output, max_output_chars);
        Ok(SpawnedChild {
            child,
            tree,
            stdout_task,
            stderr_task,
            stdin,
        })
    }

    async fn write_and_flush_pipe(
        stdin: &mut ChildStdin,
        bytes: &[u8],
        write_prefix: &str,
        flush_prefix: &str,
    ) -> Result<(), AgentError> {
        let write_err = |e| AgentError::Io(format!("{write_prefix}: {e}"));
        let flush_err = |e| AgentError::Io(format!("{flush_prefix}: {e}"));
        stdin.write_all(bytes).await.map_err(write_err)?;
        stdin.flush().await.map_err(flush_err)
    }

    fn spawn_stdin_write(
        mut stdin_guard: tokio::sync::OwnedMutexGuard<Option<ProcessStdin>>,
        write_id: String,
        bytes: Vec<u8>,
        cancel_rx: tokio::sync::oneshot::Receiver<()>,
    ) -> JoinHandle<Result<bool, AgentError>> {
        // Run the write transaction in a task that owns `stdin_guard` so
        // caller cancellation signals `cancel_rx` without releasing `session.stdin` mid-write.
        tokio::spawn(async move {
            let Some(stdin) = stdin_guard.as_mut() else {
                return Ok(false);
            };
            match stdin {
                ProcessStdin::Pipe(stdin) => {
                    let write_prefix = format!("Failed writing stdin for {write_id}");
                    let flush_prefix = format!("Failed flushing stdin for {write_id}");
                    tokio::select! {
                        biased;
                        _ = cancel_rx => return Ok(false),
                        res = Self::write_and_flush_pipe(
                            stdin,
                            &bytes,
                            &write_prefix,
                            &flush_prefix,
                        ) => res?,
                    }
                }
                #[cfg(target_os = "macos")]
                ProcessStdin::Pty(stdin) => {
                    stdin
                        .write_all_cancellable(&bytes, Some(cancel_rx))
                        .await
                        .map_err(|e| {
                            AgentError::Io(format!("Failed writing stdin for {write_id}: {e}"))
                        })?;
                }
            }
            Ok(true)
        })
    }

    async fn await_stdin_write(
        session_id: &str,
        writing: JoinHandle<Result<bool, AgentError>>,
        cancel_tx: tokio::sync::oneshot::Sender<()>,
    ) -> Result<bool, AgentError> {
        let res = writing.await;
        drop(cancel_tx);
        res.map_err(|e| AgentError::Io(format!("Failed writing stdin for {session_id}: {e}")))?
    }

    #[cfg(target_os = "macos")]
    async fn await_stdin_close(
        session_id: &str,
        closing: JoinHandle<std::io::Result<bool>>,
        cancel_tx: tokio::sync::oneshot::Sender<()>,
    ) -> Result<bool, AgentError> {
        let io_err = |err: &dyn std::fmt::Display| {
            AgentError::Io(format!("Failed to close stdin for {session_id}: {err}"))
        };
        let res = closing.await;
        drop(cancel_tx);
        res.map_err(|e| io_err(&e))?.map_err(|e| io_err(&e))
    }

    async fn deliver_foreground_stdin(
        stdin_payload: Option<Vec<u8>>,
        foreground_stdin: Option<ProcessStdin>,
    ) -> Result<(), AgentError> {
        let Some((payload, stdin)) = stdin_payload.zip(foreground_stdin) else {
            return Ok(());
        };
        match stdin {
            ProcessStdin::Pipe(mut stdin) => {
                Self::write_and_flush_pipe(
                    &mut stdin,
                    &payload,
                    "Failed to write stdin",
                    "Failed to flush stdin",
                )
                .await
            }
            #[cfg(target_os = "macos")]
            ProcessStdin::Pty(mut stdin) => {
                stdin
                    .write_all(&payload)
                    .await
                    .map_err(|e| AgentError::Io(format!("Failed to write stdin: {e}")))?;
                stdin
                    .close()
                    .await
                    .map_err(|e| AgentError::Io(format!("Failed to flush stdin: {e}")))
            }
        }
    }

    async fn run_foreground_to_exit(
        child_guard: &mut ForegroundChildGuard,
        stdin_payload: Option<Vec<u8>>,
        foreground_stdin: Option<ProcessStdin>,
        spawn_label: &str,
    ) -> Result<std::process::ExitStatus, AgentError> {
        Self::deliver_foreground_stdin(stdin_payload, foreground_stdin).await?;
        child_guard
            .child_mut()
            .wait()
            .await
            .map_err(|e| AgentError::Io(format!("Failed to wait for {spawn_label}: {e}")))
    }

    async fn finish_foreground_outcome(
        wait_result: Result<
            Result<std::process::ExitStatus, AgentError>,
            tokio::time::error::Elapsed,
        >,
        mut child_guard: ForegroundChildGuard,
        stdout: &Arc<Mutex<Vec<u8>>>,
        stderr: &Arc<Mutex<Vec<u8>>>,
        readers: (Option<JoinHandle<()>>, Option<JoinHandle<()>>),
        timeout_msg: String,
    ) -> Result<CommandOutput, AgentError> {
        let (stdout_task, stderr_task) = readers;
        let err = match wait_result {
            Ok(Ok(status)) => {
                Self::finish_or_abort_readers(stdout_task, stderr_task).await;
                child_guard.disarm();
                return Ok(CommandOutput {
                    exit_code: status.code().unwrap_or(-1),
                    stdout: Self::decode_output(stdout),
                    stderr: Self::decode_output(stderr),
                });
            }
            Ok(Err(err)) => err,
            Err(_) => AgentError::Timeout(timeout_msg),
        };
        child_guard.terminate().await;
        Self::finish_or_abort_readers(stdout_task, stderr_task).await;
        Err(err)
    }

    async fn collect_foreground_child(
        &self,
        mut cmd: TokioCommand,
        timeout_secs: u64,
        stdin_payload: Option<Vec<u8>>,
        pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        let (spawn_label, timeout_label) = if pty {
            ("PTY command", "PTY command")
        } else {
            ("command", "Command")
        };
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let spawned = Self::spawn_foreground_child(
            &mut cmd,
            pty,
            stdin_payload.is_some(),
            &stdout,
            &stderr,
            self.max_output_size,
            spawn_label,
        )?;
        let mut child_guard = ForegroundChildGuard::new(spawned.child, spawned.tree);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        let wait_result = tokio::time::timeout_at(
            deadline,
            Self::run_foreground_to_exit(
                &mut child_guard,
                stdin_payload,
                spawned.stdin,
                spawn_label,
            ),
        )
        .await;
        Self::finish_foreground_outcome(
            wait_result,
            child_guard,
            &stdout,
            &stderr,
            (spawned.stdout_task, spawned.stderr_task),
            format!("{timeout_label} timed out after {timeout_secs} seconds"),
        )
        .await
    }
}

include!("local/env_shell.rs");
impl Default for LocalBackend {
    fn default() -> Self {
        Self::new(120, 1_048_576)
    }
}

async fn write_resolved_file(
    requested: &str,
    resolved: &Path,
    content: &str,
) -> Result<(), AgentError> {
    hermes_config::tool_guard::check_write(resolved)
        .await
        .map_err(AgentError::ToolExecution)?;

    if let Some(parent) = resolved.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            AgentError::Io(format!(
                "Failed to create parent directory for '{requested}': {error}"
            ))
        })?;
    }

    let resolved_buf = resolved.to_path_buf();
    let content_bytes = content.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || {
        hermes_config::atomic_write_bytes_no_follow(&resolved_buf, &content_bytes, None)
    })
    .await
    .map_err(|error| AgentError::Io(format!("Failed to write file '{requested}': {error}")))?
    .map_err(|error| AgentError::Io(format!("Failed to write file '{requested}': {error}")))
}

/// `sh -c <script_body>` in a pseudo-terminal, as standard mode does: the
/// command is POSIX sh, whilst `$SHELL` may be fish. macOS runs `sh -c`
/// inside `macos_pty` so closing stdin sends silent `VEOF` with no `^D\x08\x08`
/// echo. util-linux `script` takes `-c`, runs it under `$SHELL` and exits 0
/// unless given `-e`, so `SHELL` names sh for `script` and the command gets
/// the caller's `SHELL` back.
#[cfg(unix)]
fn pty_command(script_body: &str) -> Result<TokioCommand, AgentError> {
    #[cfg(target_os = "macos")]
    {
        let (cmd, _script_file) = shell_command(script_body)?;
        Ok(cmd)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut cmd = TokioCommand::new("script");
        cmd.arg("-q").arg("/dev/null");
        let restore_shell = match std::env::var("SHELL") {
            Ok(shell) => format!("SHELL={}; ", shell_single_quote(&shell)),
            Err(_) => "unset SHELL; ".to_string(),
        };
        cmd.arg("-e")
            .arg("-c")
            .arg(format!("{restore_shell}{script_body}"))
            .env("SHELL", "/bin/sh");
        Ok(cmd)
    }
}

#[async_trait]
impl TerminalBackend for LocalBackend {
    fn is_local_backend(&self) -> bool {
        true
    }

    async fn execute_command(
        &self,
        command: &str,
        timeout: Option<u64>,
        workdir: Option<&str>,
        background: bool,
        pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        let timeout_secs = timeout.unwrap_or(self.default_timeout);
        let (rewritten_command, mut cmd, script_file, effective_pty) =
            self.prepare_command(command, pty, workdir).await?;
        cmd.stdin(if background {
            // In background mode, keep stdin pipe open for process(write/submit).
            Stdio::piped()
        } else {
            // Never hand a foreground command the agent's own stdin: under ACP
            // or `mcp serve` that is the JSON-RPC stream.
            Stdio::null()
        });

        if !background {
            let _script_file = script_file;
            return self
                .collect_foreground_child(cmd, timeout_secs, None, effective_pty)
                .await;
        }

        let result = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), async {
            let output = Arc::new(Mutex::new(String::new()));
            let max_output_chars = self.max_process_output_chars();

            let SpawnedChild {
                mut child,
                tree,
                stdout_task,
                stderr_task,
                stdin,
            } = Self::spawn_background_child(&mut cmd, effective_pty, &output, max_output_chars)?;

            let session_id = Self::next_process_session_id();
            let pid = child.id();
            let status = Arc::new(Mutex::new(ProcessStatus::default()));
            let (exited_tx, exited_rx) = tokio::sync::watch::channel(false);
            let (readers_done_tx, readers_done) = tokio::sync::watch::channel(false);
            let stdin = Arc::new(AsyncMutex::new(stdin));
            let stdin_ref = stdin.clone();
            let signal_lock = Arc::new(AsyncMutex::new(()));
            let session = ProcessSession {
                id: session_id.clone(),
                command: rewritten_command.clone(),
                pid,
                tree: Arc::new(tree),
                signal_lock: signal_lock.clone(),
                #[cfg(test)]
                before_signal_lock: Arc::new(Mutex::new(None)),
                started_at: Self::now_unix_ts(),
                status: status.clone(),
                exited_tx: exited_tx.clone(),
                exited_rx,
                readers_done,
                output: output.clone(),
                stdin,
            };
            self.background_processes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session_id.clone(), session);

            tokio::spawn(async move {
                let _script_file = script_file;
                // The shell is reaped only under the lock, which is never
                // held whilst waiting for a running shell.
                #[cfg(unix)]
                let _signalling = wait_for_reap_lock(pid, &signal_lock, || child.try_wait()).await;
                #[cfg(not(unix))]
                drop(signal_lock);
                let waited = child.wait().await;
                #[cfg(unix)]
                drop(_signalling);
                record_background_exit(waited, &status, &output, max_output_chars);
                let _ = exited_tx.send(true);
                tokio::join!(
                    Self::await_reader(stdout_task),
                    Self::await_reader(stderr_task),
                );
                let _ = stdin_ref.lock().await.take();
                let _ = readers_done_tx.send(true);
            });

            let started = json!({
                "output": "Background process started",
                "session_id": session_id,
                "pid": pid,
                "exit_code": 0,
                "error": Value::Null
            });
            Ok(CommandOutput {
                exit_code: 0,
                stdout: started.to_string(),
                stderr: String::new(),
            })
        })
        .await;

        match result {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(AgentError::Timeout(format!(
                "Command timed out after {} seconds",
                timeout_secs
            ))),
        }
    }

    async fn execute_command_with_stdin(
        &self,
        command: &str,
        timeout: Option<u64>,
        workdir: Option<&str>,
        background: bool,
        pty: bool,
        stdin_data: Option<&str>,
    ) -> Result<CommandOutput, AgentError> {
        let Some(stdin_data) = stdin_data else {
            return self
                .execute_command(command, timeout, workdir, background, pty)
                .await;
        };
        if background {
            let started = self
                .execute_command(command, timeout, workdir, true, pty)
                .await?;
            let session_id = serde_json::from_str::<Value>(&started.stdout)
                .ok()
                .and_then(|v| {
                    v.get("session_id")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                });
            if let Some(session_id) = session_id {
                let _ = self.write_process_stdin(&session_id, stdin_data).await?;
                let _ = self.close_process_stdin(&session_id).await?;
            }
            return Ok(started);
        }

        let timeout_secs = timeout.unwrap_or(self.default_timeout);
        let stdin_owned = stdin_data.to_string();
        let (_rewritten_command, mut cmd, _script_file, effective_pty) =
            self.prepare_command(command, pty, workdir).await?;
        cmd.stdin(Stdio::piped());

        self.collect_foreground_child(
            cmd,
            timeout_secs,
            Some(stdin_owned.into_bytes()),
            effective_pty,
        )
        .await
    }

    async fn read_file(
        &self,
        path: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, AgentError> {
        let resolved = resolve_path(path)?;
        let content = tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|e| AgentError::Io(format!("Failed to read file '{}': {}", path, e)))?;

        if offset.is_none() && limit.is_none() {
            return Ok(content);
        }

        let lines: Vec<&str> = content.lines().collect();

        // Apply offset (0-indexed line number to start from)
        let start = offset.unwrap_or(0) as usize;
        let start = start.min(lines.len());

        // Apply limit (max number of lines to return)
        let end = if let Some(lim) = limit {
            (start + lim as usize).min(lines.len())
        } else {
            lines.len()
        };

        let selected_lines = &lines[start..end];
        Ok(selected_lines.join("\n"))
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<(), AgentError> {
        let resolved = resolve_path(path)?;
        write_resolved_file(path, &resolved, content).await
    }

    async fn write_file_for_tool(&self, path: &str, content: &str) -> Result<(), AgentError> {
        let resolved = resolve_path(path)?;
        let edit_lock = hermes_core::file_edit::file_edit_lock(&resolved).await;
        let _turn = edit_lock.lock().await;
        write_resolved_file(path, &resolved, content).await
    }

    async fn file_exists(&self, path: &str) -> Result<bool, AgentError> {
        let resolved = resolve_path(path)?;
        match tokio::fs::metadata(&resolved).await {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(AgentError::Io(format!(
                "Failed to check file existence '{}': {}",
                path, e
            ))),
        }
    }

    async fn list_processes(&self) -> Result<Value, AgentError> {
        let sessions = self
            .background_processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect::<Vec<_>>();

        let mut entries = sessions
            .iter()
            .map(Self::process_summary)
            .collect::<Vec<Value>>();
        entries.sort_by_key(|v| {
            std::cmp::Reverse(v.get("started_at").and_then(Value::as_u64).unwrap_or(0))
        });

        Ok(json!({
            "status": "ok",
            "count": entries.len(),
            "sessions": entries
        }))
    }

    async fn poll_process(&self, session_id: &str) -> Result<Value, AgentError> {
        let Some(session) = self.get_session(session_id) else {
            return Ok(json!({
                "status": "not_found",
                "error": format!("No process with ID {session_id}")
            }));
        };
        Ok(Self::process_summary(&session))
    }

    async fn read_process_log(
        &self,
        session_id: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<Value, AgentError> {
        let Some(session) = self.get_session(session_id) else {
            return Ok(json!({
                "status": "not_found",
                "error": format!("No process with ID {session_id}")
            }));
        };
        let status = Self::read_status_snapshot(&session);
        let output = Self::read_output_snapshot(&session);
        let lines = output.lines().collect::<Vec<_>>();
        let total_lines = lines.len();
        let limit = limit
            .map(|v| v as usize)
            .unwrap_or(PROCESS_LOG_DEFAULT_LINES)
            .max(1);
        let selected = if offset.unwrap_or(0) == 0 {
            lines
                .get(total_lines.saturating_sub(limit)..total_lines)
                .unwrap_or(&[])
                .to_vec()
        } else {
            let start = (offset.unwrap_or(0) as usize).min(total_lines);
            let end = (start + limit).min(total_lines);
            lines.get(start..end).unwrap_or(&[]).to_vec()
        };

        Ok(json!({
            "session_id": session.id.clone(),
            "status": if status.exited { "exited" } else { "running" },
            "output": selected.join("\n"),
            "total_lines": total_lines,
            "showing": format!("{} lines", selected.len())
        }))
    }

    async fn wait_process(
        &self,
        session_id: &str,
        timeout: Option<u64>,
    ) -> Result<Value, AgentError> {
        let Some(session) = self.get_session(session_id) else {
            return Ok(json!({
                "status": "not_found",
                "error": format!("No process with ID {session_id}")
            }));
        };

        let max_timeout = self.default_timeout;
        let requested_timeout = timeout.unwrap_or(max_timeout);
        let effective_timeout = requested_timeout.min(max_timeout);
        let timeout_note = if requested_timeout > max_timeout {
            Some(format!(
                "Requested wait of {requested_timeout}s was clamped to configured limit of {max_timeout}s"
            ))
        } else {
            None
        };
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(effective_timeout);
        let mut exited_rx = session.exited_rx.clone();
        let mut readers_done = session.readers_done.clone();
        loop {
            let status = Self::read_status_snapshot(&session);
            if status.exited {
                let drain_limit = std::time::Duration::from_millis(READER_DRAIN_TIMEOUT_MS)
                    .min(deadline.saturating_duration_since(std::time::Instant::now()));
                if !*readers_done.borrow() && !drain_limit.is_zero() {
                    let _ = tokio::time::timeout(drain_limit, readers_done.wait_for(|done| *done))
                        .await;
                }
                let output = Self::read_output_snapshot(&session);
                let mut result = json!({
                    "status": "exited",
                    "exit_code": status.exit_code,
                    "output": Self::slice_to_tail_chars(&output, PROCESS_WAIT_OUTPUT_CHARS),
                });
                if let Some(note) = &timeout_note {
                    result["timeout_note"] = json!(note);
                }
                return Ok(result);
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                let output = Self::read_output_snapshot(&session);
                let mut result = json!({
                    "status": "timeout",
                    "output": Self::slice_to_tail_chars(&output, PROCESS_PREVIEW_CHARS),
                });
                if let Some(note) = timeout_note.clone() {
                    result["timeout_note"] = json!(note);
                } else {
                    result["timeout_note"] = json!(format!(
                        "Waited {effective_timeout}s, process still running"
                    ));
                }
                return Ok(result);
            }
            let _ = tokio::time::timeout(remaining, exited_rx.wait_for(|exited| *exited)).await;
        }
    }

    async fn kill_process(&self, session_id: &str) -> Result<Value, AgentError> {
        let Some(session) = self.get_session(session_id) else {
            return Ok(json!({
                "status": "not_found",
                "error": format!("No process with ID {session_id}")
            }));
        };
        let status = Self::read_status_snapshot(&session);
        if status.exited {
            return Ok(json!({
                "status": "already_exited",
                "exit_code": status.exit_code
            }));
        }
        // A task of its own, so a caller that gives up midway still has the
        // tree ended. A descendant that ignores SIGTERM is killed after the
        // grace.
        let ending = {
            let tree = session.tree.clone();
            let status = session.status.clone();
            let signal_lock = session.signal_lock.clone();
            #[cfg(test)]
            let before_signal_lock = session.before_signal_lock.clone();
            tokio::spawn(async move {
                #[cfg(test)]
                if let Some(tx) = before_signal_lock.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _signalling = signal_lock.lock().await;
                if status.lock().unwrap_or_else(|e| e.into_inner()).exited {
                    return Ok(false);
                }
                tree.terminate()?;
                #[cfg(unix)]
                {
                    tokio::time::sleep(PROCESS_TREE_TERM_GRACE).await;
                    let _ = tree.kill();
                    if !tree.has_ended().await {
                        return Err(std::io::Error::other(
                            "a process of the command may still be running: it refused the signal or could not be told from another process",
                        ));
                    }
                }
                Ok::<_, std::io::Error>(true)
            })
        };
        let signalled = ending
            .await
            .map_err(std::io::Error::other)
            .and_then(std::convert::identity)
            .map_err(|e| {
                AgentError::Io(format!("Failed to terminate process {session_id}: {e}"))
            })?;
        if !signalled {
            let status = Self::read_status_snapshot(&session);
            return Ok(json!({
                "status": "already_exited",
                "exit_code": status.exit_code
            }));
        }

        {
            let mut guard = session
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.exited = true;
            guard.exit_code = Some(-15);
        }
        let _ = session.exited_tx.send(true);
        let _ = session.stdin.lock().await.take();
        Ok(json!({
            "status": "killed",
            "session_id": session.id.clone()
        }))
    }

    async fn write_process_stdin(&self, session_id: &str, data: &str) -> Result<Value, AgentError> {
        let Some(session) = self.get_session(session_id) else {
            return Ok(json!({
                "status": "not_found",
                "error": format!("No process with ID {session_id}")
            }));
        };
        let status = Self::read_status_snapshot(&session);
        if status.exited {
            return Ok(json!({
                "status": "already_exited",
                "error": "Process has already finished"
            }));
        }
        let stdin_guard = Arc::clone(&session.stdin).lock_owned().await;
        let bytes = data.as_bytes().to_vec();
        let bytes_len = bytes.len();
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let writing =
            Self::spawn_stdin_write(stdin_guard, session_id.to_string(), bytes, cancel_rx);
        let wrote = Self::await_stdin_write(session_id, writing, cancel_tx).await?;
        if !wrote {
            return Ok(json!({
                "status": "error",
                "error": "Process stdin not available (stdin closed)"
            }));
        }
        Ok(json!({
            "status": "ok",
            "bytes_written": bytes_len
        }))
    }

    async fn submit_process_stdin(
        &self,
        session_id: &str,
        data: &str,
    ) -> Result<Value, AgentError> {
        self.write_process_stdin(session_id, &format!("{data}\n"))
            .await
    }

    async fn close_process_stdin(&self, session_id: &str) -> Result<Value, AgentError> {
        let Some(session) = self.get_session(session_id) else {
            return Ok(json!({
                "status": "not_found",
                "error": format!("No process with ID {session_id}")
            }));
        };
        let mut stdin_guard = Arc::clone(&session.stdin).lock_owned().await;
        let closed = match stdin_guard.as_ref() {
            None => false,
            Some(ProcessStdin::Pipe(_)) => {
                *stdin_guard = None;
                true
            }
            #[cfg(target_os = "macos")]
            Some(ProcessStdin::Pty(stdin)) => {
                let stdin = stdin.clone();
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
                // Run the close transaction in a task that owns `stdin_guard` so
                // caller cancellation signals `cancel_rx` without releasing `session.stdin` mid-close.
                let closing = tokio::spawn(async move {
                    stdin.close_cancellable(Some(cancel_rx)).await?;
                    let _ = stdin_guard.take();
                    Ok(true)
                });
                Self::await_stdin_close(session_id, closing, cancel_tx).await?
            }
        };
        Ok(json!({
            "status": "ok",
            "closed": closed
        }))
    }
}

#[cfg(test)]
mod tests;
