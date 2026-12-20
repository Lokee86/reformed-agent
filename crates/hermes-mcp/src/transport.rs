//! MCP Transport Layer
//!
//! Provides transport abstraction for MCP communication:
//! - **StdioTransport**: Communicates via stdin/stdout with a child process (JSON-RPC)
//! - **HttpTransport**: Communicates via HTTP/SSE with a remote MCP server
//!
//! The transport layer handles:
//! - Newline-delimited JSON and legacy Content-Length stdio framing
//! - Connection lifecycle (start, send, receive, close)
//! - Error handling and connection lifecycle

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdout, Command};
use tracing::{error, info, trace};

use hermes_core::subprocess::CommandNoWindowExt;

use crate::http_security::{
    authority_has_userinfo, read_bounded_body, remaining_timeout, send_same_origin_request,
    validate_configured_http_url, BodyReadError, ConfiguredHttpClient, RedirectRequest,
    ERROR_BODY_MAX_BYTES,
};
use crate::McpError;

mod modern_http;
use modern_http::ModernHttp;

pub(crate) fn valid_modern_response_envelope(reply: &Value) -> bool {
    reply["jsonrpc"] == "2.0"
        && reply.get("method").is_none()
        && match (reply.get("result"), reply.get("error")) {
            (Some(_), None) => true,
            (None, Some(error)) => error["code"].is_i64() && error["message"].is_string(),
            _ => false,
        }
}

const MCP_PROTOCOL_VERSION_HEADER: &str = "MCP-Protocol-Version";
const DEFAULT_MCP_MAX_MESSAGE_BYTES_STRICT: usize = 1024 * 1024;
const DEFAULT_MCP_MAX_MESSAGE_BYTES_BALANCED: usize = 2 * 1024 * 1024;
const DEFAULT_MCP_MAX_MESSAGE_BYTES_RELAXED: usize = 8 * 1024 * 1024;
const DEFAULT_MCP_SSE_READ_TIMEOUT_SECS: u64 = 300;
const DEFAULT_MCP_SSE_CONNECT_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpSandboxProfile {
    Strict,
    Balanced,
    Relaxed,
}

impl McpSandboxProfile {
    fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Balanced => "balanced",
            Self::Relaxed => "relaxed",
        }
    }
}

fn parse_sandbox_profile(raw: &str) -> McpSandboxProfile {
    match raw.trim().to_ascii_lowercase().as_str() {
        "strict" => McpSandboxProfile::Strict,
        "relaxed" => McpSandboxProfile::Relaxed,
        _ => McpSandboxProfile::Balanced,
    }
}

fn sandbox_profile_from_env() -> McpSandboxProfile {
    parse_sandbox_profile(
        &std::env::var("HERMES_MCP_SANDBOX_PROFILE").unwrap_or_else(|_| "balanced".to_string()),
    )
}

fn mcp_max_message_bytes(profile: McpSandboxProfile) -> usize {
    std::env::var("HERMES_MCP_MAX_MESSAGE_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(match profile {
            McpSandboxProfile::Strict => DEFAULT_MCP_MAX_MESSAGE_BYTES_STRICT,
            McpSandboxProfile::Balanced => DEFAULT_MCP_MAX_MESSAGE_BYTES_BALANCED,
            McpSandboxProfile::Relaxed => DEFAULT_MCP_MAX_MESSAGE_BYTES_RELAXED,
        })
}

pub(crate) fn max_message_bytes_from_env() -> usize {
    mcp_max_message_bytes(sandbox_profile_from_env())
}

fn mcp_sse_read_timeout() -> Duration {
    Duration::from_secs(
        std::env::var("HERMES_MCP_SSE_READ_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MCP_SSE_READ_TIMEOUT_SECS),
    )
}

fn mcp_sse_connect_timeout() -> Duration {
    Duration::from_secs(
        std::env::var("HERMES_MCP_SSE_CONNECT_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MCP_SSE_CONNECT_TIMEOUT_SECS),
    )
}

fn parse_allowlist(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn command_basename(command: &str) -> String {
    std::path::Path::new(command)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| command.to_string())
        .to_ascii_lowercase()
}

fn command_allowed_by_profile(
    profile: McpSandboxProfile,
    command: &str,
    allowlist: &[String],
) -> bool {
    if matches!(profile, McpSandboxProfile::Relaxed) {
        return true;
    }
    let base = command_basename(command);
    let name = program_name(command);
    if allowlist
        .iter()
        .any(|entry| entry == &base || name.as_deref() == Some(entry.as_str()))
    {
        return true;
    }

    matches!(profile, McpSandboxProfile::Balanced) && !is_direct_shell(name.as_deref())
}

/// Shells, and launchers that start one, the balanced profile refuses to
/// launch directly.
const DIRECT_SHELLS: &[&str] = &[
    "sh",
    "bash",
    "rbash",
    "zsh",
    "fish",
    "dash",
    "ash",
    "ksh",
    "mksh",
    "yash",
    "csh",
    "tcsh",
    "nu",
    "elvish",
    "xonsh",
    "busybox",
    "toybox",
    "cmd",
    "powershell",
    "pwsh",
    "wsl",
];

#[cfg(windows)]
fn raw_program_name(command: &str) -> Option<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for part in command.split(['/', '\\']) {
        // Windows only treats exact "." and ".." as dot-components before
        // stripping trailing spaces and dots from the final component.
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let last = parts.last()?.trim_end_matches(['.', ' ']);
    // A drive-relative name (`C:cmd.exe`) runs the file after the drive.
    let last = match last.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => last[2..].trim_end_matches(['.', ' ']),
        _ => last,
    };
    (!last.is_empty()).then_some(last)
}

#[cfg(not(windows))]
fn raw_program_name(command: &str) -> Option<&str> {
    // Native Unix basename: backslash is a filename byte and `...` is a valid directory.
    let last = std::path::Path::new(command).file_name()?.to_str()?;
    (!last.is_empty()).then_some(last)
}

/// The name of the program `command` runs, using Windows path normalisation
/// on Windows and the native basename on Unix, folded to lower case (Unicode,
/// as a case-insensitive file system folds it) with `.exe` stripped. None when
/// no name is left.
fn program_name(command: &str) -> Option<String> {
    let last = raw_program_name(command)?;
    let name: String = last
        .chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect();
    Some(
        name.strip_suffix(".exe")
            .map(str::to_string)
            .unwrap_or(name),
    )
}

/// Whether `name` runs a listed shell (see [`program_name`]). A command that
/// leaves no name, or on Windows has an 8.3 short name (`POWERS~1.EXE`),
/// is refused too. A shell copied or linked under another name is not detected.
fn is_direct_shell(name: Option<&str>) -> bool {
    let Some(name) = name else {
        return true;
    };
    let short_name = cfg!(windows)
        && name
            .split_once('~')
            .is_some_and(|(_, rest)| rest.starts_with(|c: char| c.is_ascii_digit()));
    short_name || DIRECT_SHELLS.contains(&name)
}

fn default_allowlist() -> Vec<String> {
    parse_allowlist(
        &std::env::var("HERMES_MCP_SANDBOX_ALLOWED_COMMANDS")
            .unwrap_or_else(|_| "node,npx,python,python3,uv,uvx,deno".to_string()),
    )
}

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("API_KEY")
        || upper.contains("TOKEN")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.contains("AUTH")
        || upper.contains("COOKIE")
        || upper.contains("SESSION")
}

/// Variables a stdio server inherits from Hermes, as upstream's
/// `_build_safe_env` passes them; none holds a secret.
const INHERITED_ENV_KEYS: &[&str] = &[
    "PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "SHELL", "TMPDIR",
];

/// Windows process and location variables, matched case-insensitively.
/// A Windows server often fails without them: `cmd.exe` needs `PATHEXT` to
/// run a bare `node`, and networking fails without `SYSTEMROOT`.
const INHERITED_WINDOWS_ENV_KEYS: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "COMPUTERNAME",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];

const INHERITED_XDG_ENV_KEYS: &[&str] = &[
    "XDG_CACHE_HOME",
    "XDG_CONFIG_DIRS",
    "XDG_CONFIG_HOME",
    "XDG_DATA_DIRS",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
];

fn is_windows_env_key(key: &str) -> bool {
    INHERITED_WINDOWS_ENV_KEYS.contains(&key.to_ascii_uppercase().as_str())
}

fn is_inherited_env_key(key: &str) -> bool {
    // Windows variable names are case-insensitive, and `Path` is the usual
    // spelling there. Only explicitly allowlisted operational and XDG
    // directory variables are inherited; custom XDG_* or secret vars are never
    // passed through.
    let upper = key.to_ascii_uppercase();
    let name = if cfg!(windows) { upper.as_str() } else { key };
    !is_sensitive_env_key(key)
        && (INHERITED_ENV_KEYS.contains(&name)
            || is_windows_env_key(key)
            || INHERITED_XDG_ENV_KEYS.contains(&name))
}

/// A server's environment before sanitising: the inherited variables, then
/// its configured `env`, which wins.
fn child_env_with_inherited(configured: &HashMap<String, String>) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(key, _)| is_inherited_env_key(key))
        .collect();
    for (key, value) in configured {
        if cfg!(windows) {
            env.retain(|inherited, _| !inherited.eq_ignore_ascii_case(key));
        }
        env.insert(key.clone(), value.clone());
    }
    env
}

/// The program to start for `command`. On Windows, Rust's `Command` finds
/// only `.exe` files for a bare name, so `npx` would miss `npx.cmd`. A bare
/// name is looked up on the server's own `PATH` through its `PATHEXT`,
/// keeping only the kinds `Command` can start (not `.js` or `.vbs`) and only
/// absolute entries, so a file planted in the working folder cannot run. A
/// bare name not found that way is refused: `Command`'s own search would take
/// an `.exe` from the parent's `PATH` or the folder Hermes runs from.
fn program_for(command: &str, env: &HashMap<String, String>) -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    {
        if command.contains(['/', '\\']) {
            return Ok(PathBuf::from(command));
        }
        const STARTABLE: [&str; 4] = ["com", "exe", "bat", "cmd"];
        let startable = |ext: &str| STARTABLE.iter().any(|s| s.eq_ignore_ascii_case(ext));
        let var = |name: &str| {
            env.iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let named_extension = std::path::Path::new(command)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(startable);
        let candidates: Vec<String> = if named_extension {
            vec![command.to_string()]
        } else {
            var("PATHEXT")
                .filter(|exts| !exts.is_empty())
                .unwrap_or(".COM;.EXE;.BAT;.CMD")
                .split(';')
                .filter_map(|ext| ext.strip_prefix('.'))
                .filter(|ext| startable(ext))
                .map(|ext| format!("{command}.{ext}"))
                .collect()
        };
        let dirs = std::env::split_paths(var("PATH").unwrap_or_default());
        for dir in dirs.filter(|dir| dir.is_absolute()) {
            for candidate in &candidates {
                let path = dir.join(candidate);
                if path.is_file() {
                    return Ok(path);
                }
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "not found on the server's PATH with an extension from its PATHEXT",
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = env;
        Ok(PathBuf::from(command))
    }
}

fn sanitize_child_env(
    env: &HashMap<String, String>,
    profile: McpSandboxProfile,
) -> HashMap<String, String> {
    if matches!(profile, McpSandboxProfile::Relaxed) {
        return env.clone();
    }

    let mut out = HashMap::new();
    for (k, v) in env {
        let key_upper = k.to_ascii_uppercase();
        if is_sensitive_env_key(k) {
            continue;
        }
        if matches!(profile, McpSandboxProfile::Strict) {
            let allowed_strict = key_upper == "PATH"
                || key_upper == "HOME"
                || key_upper == "USER"
                || key_upper == "SHELL"
                || key_upper == "TMPDIR"
                || key_upper == "TEMP"
                || key_upper == "TZ"
                || key_upper == "LANG"
                || key_upper == "TERM"
                || key_upper.starts_with("LC_")
                || key_upper.starts_with("MCP_")
                || key_upper.starts_with("HERMES_MCP_")
                || is_windows_env_key(k);
            if !allowed_strict {
                continue;
            }
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

fn sandbox_cwd_from(profile: McpSandboxProfile, override_cwd: Option<&str>) -> Option<PathBuf> {
    if let Some(trimmed) = override_cwd.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(trimmed));
    }
    if matches!(profile, McpSandboxProfile::Strict) {
        return Some(hermes_config::hermes_home());
    }
    None
}

fn sandbox_cwd(profile: McpSandboxProfile) -> Option<PathBuf> {
    let raw = std::env::var("HERMES_MCP_SANDBOX_CWD").ok();
    sandbox_cwd_from(profile, raw.as_deref())
}

/// Stderr for a stdio MCP server: `logs/mcp-stderr.log`, opened for append
/// with a start banner, or discarded if the log cannot be opened.
///
/// The child writes the log itself. Draining a pipe through tokio instead
/// parks a read on the blocking pool on Windows, and runtime shutdown waits
/// for that read until the server exits.
fn mcp_stderr_log_at(path: &std::path::Path, command: &str) -> Stdio {
    use std::io::Write;

    let log = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        });
    let Ok(mut log) = log else {
        return Stdio::null();
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = writeln!(
        log,
        "\n===== [ts={ts}] starting MCP stdio server '{command}' ====="
    );
    Stdio::from(log)
}

fn mcp_stderr_log(command: &str) -> Stdio {
    let path = hermes_config::hermes_home()
        .join("logs")
        .join("mcp-stderr.log");
    mcp_stderr_log_at(&path, command)
}

fn classify_http_status_error(status: reqwest::StatusCode, body: &str) -> McpError {
    let msg = format!("HTTP error {}: {}", status, body);
    match status.as_u16() {
        401 => McpError::Auth(msg),
        403 => McpError::Forbidden(msg),
        404 => McpError::ResourceNotFound(msg),
        400 | 422 => McpError::InvalidParams(msg),
        501 | 503 => McpError::NotConfigured(msg),
        _ => McpError::ConnectionError(msg),
    }
}

fn enforce_message_size(content_length: usize, max_message_bytes: usize) -> Result<(), McpError> {
    if content_length > max_message_bytes {
        return Err(McpError::Protocol {
            code: -32600,
            message: format!(
                "MCP message exceeds limit: {} bytes > {} bytes",
                content_length, max_message_bytes
            ),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// McpTransport trait
// ---------------------------------------------------------------------------

/// Transport trait for MCP communication.
///
/// Implementations handle the low-level details of sending and receiving
/// JSON-RPC messages over different transport mechanisms.
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Start the transport connection.
    async fn start(&mut self) -> Result<(), McpError>;

    /// Set the protocol version selected during initialize for transports
    /// that send it on subsequent requests.
    fn set_negotiated_protocol_version(&mut self, _version: &'static str) {}

    /// Probe an opted-in HTTP endpoint before starting the legacy handshake.
    async fn probe_modern_http(&mut self, _message: Value) -> Result<Option<Value>, McpError> {
        Ok(None)
    }

    /// Send a JSON-RPC message.
    async fn send(&mut self, message: Value) -> Result<(), McpError>;

    /// Receive a JSON-RPC message.
    async fn receive(&mut self) -> Result<Value, McpError>;

    /// Close the transport connection.
    async fn close(&mut self) -> Result<(), McpError>;
}

// ---------------------------------------------------------------------------
// StdioTransport
// ---------------------------------------------------------------------------

/// Transport that communicates via stdin/stdout with a child process.
///
/// Frames one JSON message per line, as the MCP specification's stdio
/// transport does, unless built for Hermes' older Content-Length framing.
pub struct StdioTransport {
    /// The command to execute.
    command: String,
    /// Arguments for the command.
    args: Vec<String>,
    /// Environment variables for the child process.
    env: HashMap<String, String>,
    /// The child process.
    child: Option<Child>,
    standard_framing: bool,
    stdout: Option<BufReader<ChildStdout>>,
    pending_line: Vec<u8>,
    /// Background discovery should not let OAuth helpers prompt on stdin.
    suppress_interactive_oauth: bool,
    /// Whether the transport has been started.
    started: bool,
}

impl StdioTransport {
    /// Create a new stdio transport for the given command.
    pub fn new(
        command: impl Into<String>,
        args: &[String],
        env: &HashMap<String, String>,
        suppress_interactive_oauth: bool,
    ) -> Self {
        Self {
            command: command.into(),
            args: args.to_vec(),
            env: env.clone(),
            child: None,
            standard_framing: false,
            stdout: None,
            pending_line: Vec::new(),
            suppress_interactive_oauth,
            started: false,
        }
    }

    pub(crate) fn with_standard_framing(mut self) -> Self {
        self.standard_framing = true;
        self
    }

    fn effective_child_env(&self, profile: McpSandboxProfile) -> HashMap<String, String> {
        let mut env = sanitize_child_env(&child_env_with_inherited(&self.env), profile);
        if self.suppress_interactive_oauth {
            env.insert(
                "HERMES_MCP_BACKGROUND_DISCOVERY".to_string(),
                "1".to_string(),
            );
            env.insert(
                "HERMES_MCP_SUPPRESS_INTERACTIVE_OAUTH".to_string(),
                "1".to_string(),
            );
            env.insert("MCP_NONINTERACTIVE".to_string(), "1".to_string());
        }
        env
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn start(&mut self) -> Result<(), McpError> {
        if self.started {
            return Err(McpError::ConnectionError(
                "Transport already started".to_string(),
            ));
        }

        let sandbox_profile = sandbox_profile_from_env();
        let allowlist = default_allowlist();
        if !command_allowed_by_profile(sandbox_profile, &self.command, &allowlist) {
            return Err(McpError::Forbidden(format!(
                "MCP command '{}' blocked by sandbox profile '{}' (allowlist: {})",
                self.command,
                sandbox_profile.as_str(),
                if allowlist.is_empty() {
                    "(none)".to_string()
                } else {
                    allowlist.join(",")
                }
            )));
        }
        let sanitized_env = self.effective_child_env(sandbox_profile);

        info!(
            "Starting MCP stdio transport: {} {:?}",
            self.command, self.args
        );

        let program = program_for(&self.command, &sanitized_env).map_err(|e| {
            McpError::ConnectionError(format!("Failed to spawn process '{}': {}", self.command, e))
        })?;
        let mut cmd = Command::new(program);
        cmd.args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(mcp_stderr_log(&self.command))
            // A server dropped mid-handshake (startup timeout, failed
            // reconnect) may never read stdin to see EOF.
            .kill_on_drop(true);

        if let Some(cwd) = sandbox_cwd(sandbox_profile) {
            cmd.current_dir(cwd);
        }

        cmd.env_clear();
        // Set environment variables
        for (key, value) in &sanitized_env {
            cmd.env(key, value);
        }
        cmd.suppress_windows_console();

        let mut child = cmd.spawn().map_err(|e| {
            McpError::ConnectionError(format!("Failed to spawn process '{}': {}", self.command, e))
        })?;

        self.stdout = child.stdout.take().map(BufReader::new);
        self.child = Some(child);
        self.started = true;

        Ok(())
    }

    async fn send(&mut self, message: Value) -> Result<(), McpError> {
        let child = self
            .child
            .as_mut()
            .ok_or(McpError::ConnectionError("Process not started".to_string()))?;

        let stdin = child
            .stdin
            .as_mut()
            .ok_or(McpError::ConnectionError("stdin not available".to_string()))?;

        let body = message.to_string();
        let max_message_bytes = max_message_bytes_from_env();
        enforce_message_size(body.len(), max_message_bytes)?;
        trace!("Sending MCP message: {} bytes", body.len());

        // A failed write or flush leaves the frame without its final byte, so the server cannot
        // have read the request; the client may then resend it.
        let frame = if self.standard_framing {
            format!("{body}\n")
        } else {
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        };
        write_framed_message(stdin, frame.as_bytes()).await
    }

    async fn receive(&mut self) -> Result<Value, McpError> {
        let limit = max_message_bytes_from_env();
        let stdout = self
            .stdout
            .as_mut()
            .ok_or(McpError::ConnectionError("Process not started".to_string()))?;
        if self.standard_framing {
            read_stdio_line(stdout, &mut self.pending_line, limit).await
        } else {
            read_content_length_message(stdout, limit).await
        }
    }

    async fn close(&mut self) -> Result<(), McpError> {
        if let Some(mut child) = self.child.take() {
            info!("Shutting down MCP stdio process");
            // Try graceful shutdown first
            match child.kill().await {
                Ok(()) => {
                    // Wait for the process to exit
                    let _ = child.wait().await;
                }
                Err(e) => {
                    error!("Failed to kill MCP process: {}", e);
                }
            }
        }
        self.stdout = None;
        self.pending_line.clear();
        self.started = false;
        Ok(())
    }
}

/// Longest header line, and most header lines, a Content-Length message
/// may carry.
const MAX_HEADER_LINE_BYTES: u64 = 1024;
const MAX_HEADER_LINES: usize = 32;

/// Reads one Content-Length framed message from a reader kept across calls,
/// so bytes read past this message stay for the next.
async fn read_content_length_message(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    limit: usize,
) -> Result<Value, McpError> {
    // Read header lines up to the empty line that ends them.
    let mut content_length: usize = 0;
    let mut header_lines = 0;
    loop {
        let mut line = Vec::new();
        (&mut *reader)
            .take(MAX_HEADER_LINE_BYTES)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| McpError::ConnectionError(format!("Read header failed: {}", e)))?;
        if !line.ends_with(b"\n") {
            if line.len() as u64 >= MAX_HEADER_LINE_BYTES {
                return Err(McpError::Protocol {
                    code: -32700,
                    message: format!("MCP header line longer than {MAX_HEADER_LINE_BYTES} bytes"),
                });
            }
            return Err(McpError::ConnectionClosed);
        }

        let line = String::from_utf8_lossy(&line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            return Err(McpError::Protocol {
                code: -32700,
                message: "the server sent newline-delimited JSON, not Content-Length headers; remove stdio_mode: legacy_framed for it".to_string(),
            });
        }
        header_lines += 1;
        if header_lines > MAX_HEADER_LINES {
            return Err(McpError::Protocol {
                code: -32700,
                message: format!("more than {MAX_HEADER_LINES} MCP header lines"),
            });
        }
        if let Some((_, value)) = trimmed
            .split_once(':')
            .filter(|(name, _)| name.trim().eq_ignore_ascii_case("Content-Length"))
        {
            content_length = value
                .trim()
                .parse::<usize>()
                .map_err(|e| McpError::Protocol {
                    code: -32700,
                    message: format!("Invalid Content-Length: {}", e),
                })?;
        }
    }

    if content_length == 0 {
        return Err(McpError::Protocol {
            code: -32700,
            message: "Missing Content-Length header".to_string(),
        });
    }
    enforce_message_size(content_length, limit)?;

    // Read the JSON body
    let mut body_buf = vec![0u8; content_length];
    reader
        .read_exact(&mut body_buf)
        .await
        .map_err(|e| McpError::ConnectionError(format!("Read body failed: {}", e)))?;

    trace!("Received MCP message: {} bytes", body_buf.len());

    serde_json::from_slice(&body_buf).map_err(|e| McpError::Protocol {
        code: -32700,
        message: format!("JSON parse error: {}", e),
    })
}

async fn read_stdio_line(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    pending: &mut Vec<u8>,
    limit: usize,
) -> Result<Value, McpError> {
    loop {
        // Keep partial bytes across an interrupted discovery read. The extra two
        // bytes accommodate CRLF without counting the delimiter against the limit.
        let remaining = limit.saturating_add(2).saturating_sub(pending.len());
        (&mut *reader)
            .take(remaining as u64)
            .read_until(b'\n', pending)
            .await
            .map_err(|e| McpError::ConnectionError(format!("Read message failed: {e}")))?;
        let bytes = std::mem::take(pending);
        let Some(body) = bytes.strip_suffix(b"\n") else {
            enforce_message_size(bytes.len(), limit)?;
            return Err(McpError::ConnectionClosed);
        };
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        // A blank line carries no message; Content-Length framing skipped them.
        if body.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        enforce_message_size(body.len(), limit)?;
        if body
            .get(..15)
            .is_some_and(|start| start.eq_ignore_ascii_case(b"Content-Length:"))
        {
            return Err(McpError::Protocol {
                code: -32700,
                message: "the server sent a Content-Length header, not one JSON message per line; set stdio_mode: legacy_framed for it".to_string(),
            });
        }
        return serde_json::from_slice(body).map_err(|e| McpError::Protocol {
            code: -32700,
            message: format!("JSON parse error: {e}"),
        });
    }
}

mod server;
pub use server::ServerStdioTransport;

/// Skips leading whitespace and reports whether the next message is
/// Content-Length framed (it does not open with a JSON brace or bracket).
/// `None` at end of input. Consumes nothing past the whitespace.
async fn sniff_content_length_framing(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
) -> Result<Option<bool>, McpError> {
    loop {
        let buf = reader
            .fill_buf()
            .await
            .map_err(|e| McpError::ConnectionError(format!("Read message failed: {e}")))?;
        if buf.is_empty() {
            return Ok(None);
        }
        if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
            reader.consume(3);
            continue;
        }
        let blank = buf.iter().take_while(|b| b.is_ascii_whitespace()).count();
        if let Some(&first) = buf.get(blank) {
            reader.consume(blank);
            return Ok(Some(!matches!(first, b'{' | b'[')));
        }
        reader.consume(blank);
    }
}

async fn write_framed_message(
    writer: &mut (impl AsyncWriteExt + Unpin),
    frame: &[u8],
) -> Result<(), McpError> {
    writer
        .write_all(frame)
        .await
        .map_err(|e| McpError::ConnectionError(format!("Write message failed: {}", e)))?;
    writer
        .flush()
        .await
        .map_err(|e| McpError::ConnectionError(format!("Flush failed: {}", e)))
}

// ---------------------------------------------------------------------------
// HttpTransport
// ---------------------------------------------------------------------------

/// Transport that communicates via HTTP with a remote MCP server.
///
/// Uses HTTP POST for sending JSON-RPC messages and receives responses
/// directly. For servers supporting SSE (Server-Sent Events), this
/// transport can also handle streaming responses.
pub struct HttpTransport {
    /// The base URL of the MCP server.
    url: String,
    /// Optional bearer token for authentication.
    auth_token: Option<String>,
    /// HTTP client pair (disables proxies and pins localhost on loopback HTTP).
    pub(crate) client: ConfiguredHttpClient,
    /// Connect/probe timeout for reachability checks.
    pub(crate) connect_timeout: Duration,
    /// Total RPC request/response timeout.
    pub(crate) call_timeout: Duration,
    /// Optional explicit max response size override (defaults to env setting).
    pub(crate) max_message_bytes: Option<usize>,
    /// Whether the transport has been started.
    started: bool,
    /// Pending response from the server.
    pending_response: Option<Value>,
    /// Protocol version agreed with the server.
    protocol_version: Option<&'static str>,
}

impl HttpTransport {
    /// Create a new HTTP transport for the given URL.
    pub fn new(url: &str, auth_token: Option<String>) -> Self {
        let connect_timeout = mcp_sse_connect_timeout();
        Self {
            url: url.to_string(),
            auth_token,
            client: ConfiguredHttpClient::new(connect_timeout),
            connect_timeout,
            call_timeout: crate::client::mcp_call_timeout_duration(),
            max_message_bytes: None,
            started: false,
            pending_response: None,
            protocol_version: None,
        }
    }

    /// Build the full URL for an MCP endpoint.
    fn endpoint_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// Build a request with optional authentication and body.
    fn build_request(
        &self,
        method: reqwest::Method,
        url: &reqwest::Url,
        body: Option<&[u8]>,
    ) -> reqwest::RequestBuilder {
        let mut builder = self.client.for_url(url).request(method, url.clone());
        if let Some(payload) = body {
            builder = builder
                .header("Content-Type", "application/json")
                .body(payload.to_vec());
        }
        if let Some(version) = self.protocol_version {
            builder = builder.header(MCP_PROTOCOL_VERSION_HEADER, version);
        }
        if let Some(ref token) = self.auth_token {
            builder = builder.header("Authorization", format!("Bearer {}", token));
        }
        builder
    }

    async fn probe_url(&self, raw_url: &str) -> Result<reqwest::Response, McpError> {
        let url = validate_configured_http_url(raw_url, "MCP HTTP endpoint")?;
        let deadline = tokio::time::Instant::now() + self.connect_timeout;
        send_same_origin_request(
            RedirectRequest {
                url,
                method: reqwest::Method::GET,
                body: None,
                deadline,
            },
            |method, u, _| self.client.for_url(u).request(method, u.clone()),
        )
        .await
    }
}

fn check_probe_response(resp: reqwest::Response) -> Result<(), McpError> {
    if resp.status().is_redirection() {
        return Err(McpError::ConnectionError(format!(
            "MCP HTTP probe rejected redirect ({})",
            resp.status()
        )));
    }
    Ok(())
}

async fn read_non_success_body(
    response: &mut reqwest::Response,
    max_bytes: usize,
    deadline: tokio::time::Instant,
) -> Result<String, McpError> {
    if response.status().is_redirection() {
        return Ok("redirect blocked".to_string());
    }
    match read_bounded_body(response, max_bytes, deadline).await {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(BodyReadError::Timeout) => Err(McpError::ConnectionError(
            "HTTP response timed out".to_string(),
        )),
        Err(BodyReadError::TooLarge { .. } | BodyReadError::Transport(_)) => {
            Ok("unknown error".to_string())
        }
    }
}

fn map_bounded_rpc_body(result: Result<Vec<u8>, BodyReadError>) -> Result<Vec<u8>, McpError> {
    result.map_err(|err| match err {
        BodyReadError::TooLarge { attempted, limit } => {
            enforce_message_size(attempted, limit).unwrap_err()
        }
        BodyReadError::Timeout => McpError::ConnectionError("HTTP response timed out".to_string()),
        BodyReadError::Transport(e) => {
            McpError::ConnectionError(format!("Failed to read response: {e}"))
        }
    })
}

fn check_sse_response_deadline(deadline: tokio::time::Instant) -> Result<(), McpError> {
    if tokio::time::Instant::now() >= deadline {
        return Err(McpError::ConnectionError(
            "HTTP response timed out".to_string(),
        ));
    }
    Ok(())
}

pub(crate) async fn read_http_sse_post_body(
    response: &mut reqwest::Response,
    is_sse: bool,
    max_message_bytes: usize,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, McpError> {
    if !is_sse {
        return map_bounded_rpc_body(
            read_bounded_body(response, max_message_bytes, deadline).await,
        );
    }
    let mut bytes = Vec::new();
    let mut finder = SseResponseFinder::default();
    loop {
        check_sse_response_deadline(deadline)?;
        let chunk = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| McpError::ConnectionError("HTTP response timed out".to_string()))?
            .map_err(|e| McpError::ConnectionError(format!("Failed to read response: {}", e)))?;
        check_sse_response_deadline(deadline)?;
        let Some(chunk) = chunk else {
            return Ok(bytes);
        };
        let remaining = max_message_bytes.saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if let Some(end) = finder.find(&bytes)? {
            bytes.truncate(end);
            enforce_message_size(bytes.len(), max_message_bytes)?;
            return Ok(bytes);
        }
        enforce_message_size(
            bytes
                .len()
                .saturating_add(chunk.len().saturating_sub(remaining)),
            max_message_bytes,
        )?;
    }
}

#[async_trait]
impl McpTransport for HttpTransport {
    fn set_negotiated_protocol_version(&mut self, version: &'static str) {
        self.protocol_version = Some(version);
    }

    async fn start(&mut self) -> Result<(), McpError> {
        if self.started {
            return Err(McpError::ConnectionError(
                "Transport already started".to_string(),
            ));
        }
        validate_configured_http_url(&self.url, "MCP HTTP endpoint")?;
        let health_url = self.endpoint_url("/health");
        validate_configured_http_url(&health_url, "MCP HTTP health endpoint")?;

        match self.probe_url(&health_url).await {
            Ok(resp) => {
                check_probe_response(resp)?;
                info!("MCP HTTP transport connected to: {}", self.url);
                self.started = true;
                Ok(())
            }
            Err(_) => {
                let resp = self.probe_url(&self.url).await.map_err(|e| {
                    McpError::ConnectionError(format!(
                        "Failed to connect to MCP server at {}: {}",
                        self.url, e
                    ))
                })?;
                check_probe_response(resp)?;
                info!("MCP HTTP transport connected to: {}", self.url);
                self.started = true;
                Ok(())
            }
        }
    }

    async fn send(&mut self, message: Value) -> Result<(), McpError> {
        validate_configured_http_url(&self.url, "MCP HTTP endpoint")?;
        let url = validate_configured_http_url(
            &self.endpoint_url("/message"),
            "MCP HTTP message endpoint",
        )?;

        let deadline = tokio::time::Instant::now() + self.call_timeout;
        let max_message_bytes = self
            .max_message_bytes
            .unwrap_or_else(max_message_bytes_from_env);
        let payload = serde_json::to_vec(&message)?;
        let mut response = send_same_origin_request(
            RedirectRequest {
                url,
                method: reqwest::Method::POST,
                body: Some(payload),
                deadline,
            },
            |method, u, b| self.build_request(method, u, b),
        )
        .await?;

        let status = response.status();
        if !status.is_success() {
            let body = read_non_success_body(
                &mut response,
                max_message_bytes.min(ERROR_BODY_MAX_BYTES),
                deadline,
            )
            .await?;
            return Err(classify_http_status_error(status, &body));
        }

        let body = map_bounded_rpc_body(
            read_bounded_body(&mut response, max_message_bytes, deadline).await,
        )?;
        let value: Value = serde_json::from_slice(&body).map_err(|e| McpError::Protocol {
            code: -32700,
            message: format!("Invalid JSON response: {}", e),
        })?;

        self.pending_response = Some(value);
        Ok(())
    }

    async fn receive(&mut self) -> Result<Value, McpError> {
        // For HTTP transport, the response is already stored from send()
        match self.pending_response.take() {
            Some(value) => Ok(value),
            None => Err(McpError::ConnectionError(
                "No pending response. Call send() first.".to_string(),
            )),
        }
    }

    async fn close(&mut self) -> Result<(), McpError> {
        info!("Closing MCP HTTP transport");
        self.started = false;
        self.pending_response = None;
        self.protocol_version = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// HttpSseTransport
// ---------------------------------------------------------------------------

/// Transport for remote MCP servers over HTTP.
///
/// It speaks Streamable HTTP, the transport the MCP specification defines
/// since 2025-03-26: each JSON-RPC message is POSTed to the server's URL with
/// `Accept: application/json, text/event-stream`; the reply is a JSON body,
/// an SSE stream of messages or `202 Accepted` for a notification; and the
/// `Mcp-Session-Id` the server assigns at `initialize` goes back on every
/// later request.
///
/// As the specification's backwards-compatibility section advises, the first
/// POST goes to the URL; only when it fails with a 4xx other than 401 or 403
/// and `<url>/sse` answers is the server treated as the older HTTP+SSE kind this
/// transport spoke before: messages are then POSTed to the endpoint its
/// `mcp-message-endpoint` header or first `endpoint` event names (within the
/// server's origin), else `<url>/message`. That GET's event stream is held
/// open, as such a server may answer a POST with `202 Accepted` and send the
/// reply as a `message` event there.
pub struct HttpSseTransport {
    /// The base URL of the MCP server.
    url: String,
    /// Optional bearer token for authentication.
    auth_token: Option<String>,
    /// Extra headers sent with every request, such as a hosted server's API
    /// key header.
    headers: Vec<(String, String)>,
    /// HTTP client pair (disables proxies and pins localhost on loopback HTTP).
    client: ConfiguredHttpClient,
    /// Whether the transport has been started.
    started: bool,
    /// Messages from the last POST not yet received, oldest first.
    pending: VecDeque<Value>,
    modern_http: Option<ModernHttp>,
    /// Whether the server is the older HTTP+SSE kind.
    legacy_sse: bool,
    /// Whether a POST has succeeded, settling which kind the server is.
    kind_known: bool,
    /// The message endpoint the older kind's SSE response named.
    message_endpoint: Option<String>,
    /// The older kind's held GET event stream, its bytes not yet taken as
    /// events, and where the next event starts in them.
    legacy_stream: Option<reqwest::Response>,
    pub(crate) legacy_bytes: Vec<u8>,
    legacy_events: SseResponseFinder,
    /// The session id a Streamable HTTP server assigned.
    session_id: Option<String>,
    /// Protocol version agreed with the server.
    protocol_version: Option<&'static str>,
    /// Read timeout for SSE and POST responses; never below the tool call
    /// timeout, so a long call is not cut off by its own HTTP request.
    pub(crate) sse_read_timeout: Duration,
    /// Connect timeout used for initial SSE handshake.
    connect_timeout: Duration,
    /// The largest message a reply or event may hold.
    pub(crate) max_message_bytes: usize,
}

impl HttpSseTransport {
    /// Create a new HTTP transport for the given URL.
    pub fn new(url: &str, auth_token: Option<String>) -> Self {
        let connect_timeout = mcp_sse_connect_timeout();
        Self {
            url: url.to_string(),
            auth_token,
            headers: Vec::new(),
            // Redirects are handled manually via `send_same_origin_request` so
            // credentials and raw `Location` headers never leave the origin.
            client: ConfiguredHttpClient::new(connect_timeout),
            started: false,
            pending: VecDeque::new(),
            modern_http: None,
            legacy_sse: false,
            kind_known: false,
            message_endpoint: None,
            legacy_stream: None,
            legacy_bytes: Vec::new(),
            legacy_events: SseResponseFinder::default(),
            session_id: None,
            protocol_version: None,
            sse_read_timeout: mcp_sse_read_timeout()
                .max(crate::client::mcp_call_timeout_duration()),
            connect_timeout,
            max_message_bytes: max_message_bytes_from_env(),
        }
    }

    /// Send these headers with every request.
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.headers = headers.into_iter().collect();
        self
    }

    pub(crate) fn with_modern_http(mut self, enabled: bool) -> Result<Self, McpError> {
        self.modern_http = enabled.then(|| ModernHttp::new(&self)).transpose()?;
        Ok(self)
    }

    /// Build the full URL for an MCP endpoint.
    fn endpoint_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// The URL used for POSTing JSON-RPC messages.
    fn post_url(&self) -> String {
        match (&self.message_endpoint, self.legacy_sse) {
            (Some(ep), _) => ep.clone(),
            (None, true) => self.endpoint_url("/message"),
            (None, false) => self.url.clone(),
        }
    }

    /// Add the authentication, configured, session and protocol headers.
    fn with_auth(&self, mut builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        for (name, value) in &self.headers {
            if !name.eq_ignore_ascii_case(MCP_PROTOCOL_VERSION_HEADER) {
                builder = builder.header(name.as_str(), value.as_str());
            }
        }
        if let Some(ref token) = self.auth_token {
            builder = builder.header("Authorization", format!("Bearer {}", token));
        }
        if let Some(ref session_id) = self.session_id {
            builder = builder.header("Mcp-Session-Id", session_id.as_str());
        }
        if let Some(version) = self.protocol_version {
            builder = builder.header(MCP_PROTOCOL_VERSION_HEADER, version);
        }
        builder
    }

    /// Build a request with optional authentication and body.
    fn build_request(
        &self,
        method: reqwest::Method,
        url: &reqwest::Url,
        body: Option<&[u8]>,
    ) -> reqwest::RequestBuilder {
        let mut builder = self.client.for_url(url).request(method, url.clone());
        if let Some(payload) = body {
            builder = builder
                .header("Content-Type", "application/json")
                .body(payload.to_vec());
        }
        builder = builder.header("Accept", "application/json, text/event-stream");
        self.with_auth(builder)
    }

    async fn post(
        &self,
        message: &Value,
        deadline: tokio::time::Instant,
    ) -> Result<reqwest::Response, McpError> {
        let post_url = validate_configured_http_url(&self.post_url(), "MCP HTTP endpoint")?;
        let payload = serde_json::to_vec(message)?;
        send_same_origin_request(
            RedirectRequest {
                url: post_url,
                method: reqwest::Method::POST,
                body: Some(payload),
                deadline,
            },
            |method, u, b| self.build_request(method, u, b),
        )
        .await
    }

    /// Whether the server is the older HTTP+SSE kind: `<url>/sse` answers.
    /// A message endpoint it names on another origin is refused, as the
    /// credentials would go there.
    async fn switch_to_legacy(&mut self, deadline: tokio::time::Instant) -> Result<bool, McpError> {
        let _ = remaining_timeout(deadline)?;
        let sse_url = validate_configured_http_url(&self.endpoint_url("/sse"), "MCP SSE endpoint")?;
        let sse_deadline = (tokio::time::Instant::now() + self.connect_timeout).min(deadline);
        let resp = match send_same_origin_request(
            RedirectRequest {
                url: sse_url,
                method: reqwest::Method::GET,
                body: None,
                deadline: sse_deadline,
            },
            |method, u, _| {
                self.with_auth(self.client.for_url(u).request(method, u.clone()))
                    .header("Accept", "text/event-stream")
            },
        )
        .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let _ = remaining_timeout(deadline)?;
                let _ = err;
                return Ok(false);
            }
        };
        if !resp.status().is_success() {
            return Ok(false);
        }
        if let Some(ep) = resp
            .headers()
            .get("mcp-message-endpoint")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            self.message_endpoint = Some(self.same_origin_endpoint(ep)?);
        }
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(is_event_stream);
        self.legacy_sse = true;
        if is_sse {
            self.legacy_stream = Some(resp);
            // The specification's server names its endpoint in its first event.
            if self.message_endpoint.is_none() {
                let ev_deadline =
                    (tokio::time::Instant::now() + self.connect_timeout).min(deadline);
                if let Some((name, data)) = self.next_legacy_event(ev_deadline).await? {
                    match name.as_str() {
                        "endpoint" => {
                            self.message_endpoint = Some(self.same_origin_endpoint(data.trim())?);
                        }
                        "message" => self.queue_legacy_message(&data)?,
                        _ => {}
                    }
                }
            }
        }
        info!("MCP HTTP+SSE transport connected to: {}", self.url);
        Ok(true)
    }

    fn reset_legacy_stream(&mut self) {
        self.legacy_stream = None;
        self.legacy_bytes.clear();
        self.legacy_events = SseResponseFinder::default();
    }

    /// The name and data of the next event with data on the older kind's
    /// held stream, or `None` once it has ended or `deadline` has passed.
    /// Comments and other events do not extend the deadline.
    pub(crate) async fn next_legacy_event(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<Option<(String, String)>, McpError> {
        loop {
            if let Some(event) = self.legacy_events.next_event(&self.legacy_bytes) {
                // Each event is held to the limit on its own, however the
                // server grouped events into chunks.
                if let Err(err) = enforce_message_size(event.len(), self.max_message_bytes) {
                    self.reset_legacy_stream();
                    return Err(err);
                }
                let text = String::from_utf8(self.legacy_bytes.drain(..event.end).collect())
                    .map_err(|e| McpError::Protocol {
                        code: -32700,
                        message: format!("Invalid UTF-8 in event stream: {}", e),
                    })?;
                self.legacy_events.consume(event.end);
                if let Some(fields) = sse_event_fields(&text) {
                    return Ok(Some(fields));
                }
                continue;
            }
            // What is left is part of one event.
            if let Err(err) = enforce_message_size(self.legacy_bytes.len(), self.max_message_bytes)
            {
                self.reset_legacy_stream();
                return Err(err);
            }
            let Some(stream) = self.legacy_stream.as_mut() else {
                return Ok(None);
            };
            let Ok(chunk) = tokio::time::timeout_at(deadline, stream.chunk()).await else {
                return Ok(None);
            };
            match chunk.map_err(|e| {
                McpError::ConnectionError(format!("Failed to read event stream: {}", e))
            })? {
                Some(chunk) => self.legacy_bytes.extend_from_slice(&chunk),
                None => {
                    self.legacy_stream = None;
                    return Ok(None);
                }
            }
        }
    }

    /// Queue the JSON-RPC message (or batch) an event carried.
    fn queue_legacy_message(&mut self, data: &str) -> Result<(), McpError> {
        let message: Value = serde_json::from_str(data).map_err(|e| McpError::Protocol {
            code: -32700,
            message: format!("Invalid JSON in event stream: {}", e),
        })?;
        match message {
            Value::Array(items) => self.pending.extend(items),
            value => self.pending.push_back(value),
        }
        Ok(())
    }

    async fn post_with_legacy_fallback(
        &mut self,
        message: &Value,
        deadline: tokio::time::Instant,
    ) -> Result<reqwest::Response, McpError> {
        let error_cap = self.max_message_bytes.min(ERROR_BODY_MAX_BYTES);
        let mut response = self.post(message, deadline).await?;
        let status = response.status();
        if !status.is_success() {
            let body = read_non_success_body(&mut response, error_cap, deadline).await?;
            let fallback = !self.kind_known
                && status.is_client_error()
                && !matches!(status.as_u16(), 401 | 403);
            if !(fallback && self.switch_to_legacy(deadline).await?) {
                return Err(classify_http_status_error(status, &body));
            }
            response = self.post(message, deadline).await?;
            let status = response.status();
            if !status.is_success() {
                let body = read_non_success_body(&mut response, error_cap, deadline).await?;
                return Err(classify_http_status_error(status, &body));
            }
        }
        Ok(response)
    }

    /// `endpoint`, resolved against the server URL, if it keeps its origin.
    pub(crate) fn same_origin_endpoint(&self, endpoint: &str) -> Result<String, McpError> {
        let base = reqwest::Url::parse(&self.url)
            .map_err(|e| McpError::ConnectionError(format!("Invalid MCP server URL: {e}")))?;
        let resolved = base
            .join(endpoint)
            .map_err(|e| McpError::ConnectionError(format!("Invalid MCP message endpoint: {e}")))?;
        if resolved.origin() != base.origin() || authority_has_userinfo(endpoint, &resolved) {
            return Err(McpError::ConnectionError(format!(
                "The MCP server named a message endpoint on another origin ({}); it is not used.",
                resolved.origin().ascii_serialization()
            )));
        }
        Ok(resolved.into())
    }
}

/// Finds, as an SSE reply's bytes arrive, the end of the first event that
/// holds a JSON-RPC response. Each byte is looked at once and each complete
/// event decoded once. A line ends in CRLF, LF or CR; the LF of a CRLF split
/// across chunks is not taken for another line end.
#[derive(Default)]
struct SseResponseFinder {
    /// The next byte to look at.
    pos: usize,
    /// Where the current line starts.
    line_start: usize,
    /// The last byte looked at was a CR.
    after_cr: bool,
    /// Where the event after the last complete one starts.
    event_start: usize,
}

impl SseResponseFinder {
    /// The end of the response's event, once `body` (which only grows
    /// between calls) holds it in full.
    fn find(&mut self, body: &[u8]) -> Result<Option<usize>, McpError> {
        while let Some(event) = self.next_event(body) {
            let end = event.end;
            let event = std::str::from_utf8(&body[event]).map_err(|e| McpError::Protocol {
                code: -32700,
                message: format!("Invalid UTF-8 in response: {}", e),
            })?;
            if http_reply_messages(event, true)?.iter().any(is_response) {
                return Ok(Some(end));
            }
        }
        Ok(None)
    }

    /// The bytes of the next complete event, once `body` (which only grows
    /// between calls, but for what `consume` removes) holds it.
    fn next_event(&mut self, body: &[u8]) -> Option<std::ops::Range<usize>> {
        while self.pos < body.len() {
            let byte = body[self.pos];
            self.pos += 1;
            if std::mem::take(&mut self.after_cr) && byte == b'\n' {
                self.line_start = self.pos;
                continue;
            }
            if byte != b'\r' && byte != b'\n' {
                continue;
            }
            self.after_cr = byte == b'\r';
            let blank = self.pos - 1 == self.line_start;
            self.line_start = self.pos;
            if blank {
                let start = std::mem::replace(&mut self.event_start, self.pos);
                return Some(start..self.pos);
            }
        }
        None
    }

    /// The caller removed the first `n` bytes, all of them already taken
    /// as events, from the body.
    fn consume(&mut self, n: usize) {
        self.pos -= n;
        self.line_start -= n;
        self.event_start -= n;
    }
}

/// Whether a Content-Type value names an event stream, whatever the case
/// of its media type and whatever parameters follow it.
fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// The name (`message` by default) and data of one SSE event, or `None`
/// for an event with no data, such as a comment.
fn sse_event_fields(event: &str) -> Option<(String, String)> {
    let event = event.replace("\r\n", "\n").replace('\r', "\n");
    let mut name = None;
    let mut data: Vec<&str> = Vec::new();
    for line in event.split('\n') {
        let field = |prefix: &str| {
            line.strip_prefix(prefix)
                .map(|value| value.strip_prefix(' ').unwrap_or(value))
        };
        if let Some(value) = field("event:") {
            name = Some(value.to_string());
        } else if let Some(value) = field("data:") {
            data.push(value);
        }
    }
    if data.is_empty() {
        return None;
    }
    Some((
        name.unwrap_or_else(|| "message".to_string()),
        data.join("\n"),
    ))
}

/// Whether `message` is a JSON-RPC response (a result or error for an id).
fn is_response(message: &Value) -> bool {
    message.get("id").is_some() && message.get("method").is_none()
}

/// The JSON-RPC messages in a POST reply: each SSE event's data, or the JSON
/// body (an object, or an array of them).
fn http_reply_messages(body: &str, is_sse: bool) -> Result<Vec<Value>, McpError> {
    let invalid = |e: serde_json::Error| McpError::Protocol {
        code: -32700,
        message: format!("Invalid JSON response: {}", e),
    };
    if !is_sse {
        return Ok(match serde_json::from_str(body).map_err(invalid)? {
            Value::Array(items) => items,
            value => vec![value],
        });
    }
    let body = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut messages = Vec::new();
    let mut data: Vec<&str> = Vec::new();
    for line in body.split('\n').chain(std::iter::once("")) {
        if line.is_empty() {
            if !data.is_empty() {
                messages.push(serde_json::from_str(&data.join("\n")).map_err(invalid)?);
                data.clear();
            }
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    Ok(messages)
}

#[async_trait]
impl McpTransport for HttpSseTransport {
    fn set_negotiated_protocol_version(&mut self, version: &'static str) {
        self.protocol_version = Some(version);
    }

    async fn probe_modern_http(&mut self, message: Value) -> Result<Option<Value>, McpError> {
        let Some(modern) = self.modern_http.as_mut() else {
            return Ok(None);
        };
        let reply = modern.exchange(&message, true).await?;
        if reply.is_none() {
            self.modern_http = None;
        }
        Ok(reply)
    }

    async fn start(&mut self) -> Result<(), McpError> {
        if self.started {
            return Err(McpError::ConnectionError(
                "Transport already started".to_string(),
            ));
        }

        if self.modern_http.is_some() {
            self.started = true;
            return Ok(());
        }
        let url = validate_configured_http_url(&self.url, "MCP HTTP endpoint")?;

        // Reachability only: a Streamable HTTP server need not answer a GET,
        // and the first POST settles which kind the server is.
        let deadline = tokio::time::Instant::now() + self.connect_timeout;
        let resp = send_same_origin_request(
            RedirectRequest {
                url,
                method: reqwest::Method::GET,
                body: None,
                deadline,
            },
            |method, u, _| self.with_auth(self.client.for_url(u).request(method, u.clone())),
        )
        .await
        .map_err(|e| {
            McpError::ConnectionError(format!(
                "Failed to connect to MCP server at {}: {}",
                self.url, e
            ))
        })?;
        check_probe_response(resp)?;
        info!("MCP HTTP transport connected to: {}", self.url);

        self.started = true;
        Ok(())
    }

    async fn send(&mut self, message: Value) -> Result<(), McpError> {
        if let Some(modern) = &mut self.modern_http {
            self.pending.extend(modern.exchange(&message, false).await?);
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + self.sse_read_timeout;
        let mut response = self.post_with_legacy_fallback(&message, deadline).await?;
        self.kind_known = true;
        if let Some(session_id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            self.session_id = Some(session_id.to_string());
        }
        if response.status() == reqwest::StatusCode::ACCEPTED {
            // No reply here, whatever the body says (an older server writes
            // "Accepted"); one may follow on the held stream.
            return Ok(());
        }
        let is_sse = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));

        let bytes =
            read_http_sse_post_body(&mut response, is_sse, self.max_message_bytes, deadline)
                .await?;
        let body = String::from_utf8(bytes).map_err(|e| McpError::Protocol {
            code: -32700,
            message: format!("Invalid UTF-8 in response: {}", e),
        })?;
        if body.trim().is_empty() {
            // 202 Accepted for a notification or a response: nothing to read.
            return Ok(());
        }
        // An older server may send SSE framing without the content type.
        let is_sse = is_sse || body.lines().any(|line| line.starts_with("data:"));
        self.pending.extend(http_reply_messages(&body, is_sse)?);
        Ok(())
    }

    async fn receive(&mut self) -> Result<Value, McpError> {
        // As long as a reply in a POST body may take.
        let deadline = tokio::time::Instant::now() + self.sse_read_timeout;
        loop {
            if let Some(value) = self.pending.pop_front() {
                return Ok(value);
            }
            // The older kind may send its replies on the held stream instead.
            match self.next_legacy_event(deadline).await? {
                Some((name, data)) if name == "message" => self.queue_legacy_message(&data)?,
                Some(_) => {}
                None if self.legacy_stream.is_some() => {
                    return Err(McpError::ConnectionError(format!(
                        "MCP server sent no message on its event stream within {}s",
                        self.sse_read_timeout.as_secs()
                    )))
                }
                None => {
                    return Err(McpError::ConnectionError(
                        "No pending response. Call send() first.".to_string(),
                    ))
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), McpError> {
        info!("Closing MCP HTTP transport");
        self.started = false;
        self.pending.clear();
        self.legacy_sse = false;
        self.kind_known = false;
        self.message_endpoint = None;
        self.legacy_stream = None;
        self.legacy_bytes.clear();
        self.legacy_events = SseResponseFinder::default();
        self.session_id = None;
        self.protocol_version = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(super) mod tests;

#[cfg(test)]
mod framing_tests;
