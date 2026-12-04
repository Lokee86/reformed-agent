//! SSH terminal backend – executes commands on a remote host via SSH.

use async_trait::async_trait;
use std::process::Stdio;
use tokio::process::Command as TokioCommand;

use crate::shell::{bounded, output_with_stdin, quote, quote_path, read_command, write_command};
use hermes_core::{subprocess::CommandNoWindowExt, AgentError, CommandOutput, TerminalBackend};

/// Exit status of a background launch whose `$SHELL` cannot run `-c`.
const BACKGROUND_SHELL_MISSING: i32 = 127;

/// Runs before a background launch. The job is not waited for, so a `$SHELL`
/// that is unset, missing or not a shell would otherwise leave nothing running
/// and the call would still exit 0.
const BACKGROUND_SHELL_CHECK: &str = "\"$SHELL\" -c : >/dev/null 2>&1 || { echo \"remote \\$SHELL is unset or cannot run commands with -c\" >&2; exit 127; }; ";

/// A [`TerminalBackend`] that runs commands on a remote machine via SSH.
pub struct SshBackend {
    /// Remote hostname or IP address.
    host: String,
    /// SSH port (default: 22).
    port: u16,
    /// Username for SSH authentication.
    username: Option<String>,
    /// Path to the private key file.
    key_path: Option<String>,
    /// Default timeout in seconds.
    default_timeout: u64,
    /// Maximum output size in bytes.
    max_output_size: usize,
}

impl SshBackend {
    /// Create a new SSH backend.
    pub fn new(
        host: String,
        port: u16,
        username: Option<String>,
        key_path: Option<String>,
        default_timeout: u64,
        max_output_size: usize,
    ) -> Self {
        Self {
            host,
            port,
            username,
            key_path,
            default_timeout,
            max_output_size,
        }
    }

    /// Build the base SSH command arguments (host, port, identity, etc.).
    fn build_ssh_args(&self) -> Vec<String> {
        let mut args = vec![
            "-o".to_string(),
            // Trust a new host on first contact; refuse a changed key of a type already recorded.
            "StrictHostKeyChecking=accept-new".to_string(),
            "-o".to_string(),
            "BatchMode=yes".to_string(), // Non-interactive
            "-o".to_string(),
            "ConnectTimeout=10".to_string(),
        ];

        if self.port != 22 {
            args.push("-p".to_string());
            args.push(self.port.to_string());
        }

        if let Some(ref key) = self.key_path {
            args.push("-i".to_string());
            args.push(key.clone());
        }

        // Build the destination string
        let destination = if let Some(ref user) = self.username {
            format!("{}@{}", user, self.host)
        } else {
            self.host.clone()
        };
        args.push("--".to_string());
        args.push(destination);

        args
    }

    fn truncate_output(&self, s: String) -> String {
        if s.len() > self.max_output_size {
            s[..s.floor_char_boundary(self.max_output_size)].to_string()
        } else {
            s
        }
    }

    fn ssh_command(&self, args: &[String]) -> TokioCommand {
        let mut command = TokioCommand::new("ssh");
        // A timeout drops the future; the local `ssh` must not outlive it.
        command.args(args).stdin(Stdio::null()).kill_on_drop(true);
        command.suppress_windows_console();
        command
    }
}

#[async_trait]
impl TerminalBackend for SshBackend {
    async fn execute_command(
        &self,
        command: &str,
        timeout: Option<u64>,
        workdir: Option<&str>,
        background: bool,
        pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        let timeout_secs = timeout.unwrap_or(self.default_timeout);

        let mut ssh_args = self.build_ssh_args();

        // Build the remote command
        let mut remote_command = String::new();
        if let Some(dir) = workdir {
            remote_command.push_str(&format!("cd {} && ", quote_path(dir)));
        }

        if background {
            // `-c` makes the whole command, not only its last part, the background
            // job; `$SHELL`, which sshd sets, keeps the login shell's syntax.
            remote_command.insert_str(0, BACKGROUND_SHELL_CHECK);
            remote_command.push_str(&format!(
                "nohup \"$SHELL\" -c {} >/dev/null 2>&1 &",
                quote(command)
            ));
        } else {
            remote_command.push_str(command);
        }

        ssh_args.push(remote_command);

        if pty {
            // Insert -t flag for PTY allocation
            ssh_args.insert(0, "-t".to_string());
        }

        let result = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), async {
            let output = self
                .ssh_command(&ssh_args)
                .output()
                .await
                .map_err(|e| AgentError::Io(format!("Failed to execute SSH command: {}", e)))?;

            let stdout = self.truncate_output(String::from_utf8_lossy(&output.stdout).to_string());
            let stderr = self.truncate_output(String::from_utf8_lossy(&output.stderr).to_string());

            if background && output.status.code() == Some(BACKGROUND_SHELL_MISSING) {
                return Err(AgentError::Io(format!(
                    "SSH background launch failed: {}",
                    stderr.trim()
                )));
            }

            Ok(CommandOutput {
                exit_code: output.status.code().unwrap_or(-1),
                stdout,
                stderr,
            })
        })
        .await;

        match result {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(AgentError::Timeout(format!(
                "SSH command timed out after {} seconds",
                timeout_secs
            ))),
        }
    }

    async fn read_file(
        &self,
        path: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, AgentError> {
        let mut ssh_args = self.build_ssh_args();
        ssh_args.push(read_command(path, offset, limit));

        let timeout_secs = self.default_timeout;
        let result = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), async {
            let output = self
                .ssh_command(&ssh_args)
                .output()
                .await
                .map_err(|e| AgentError::Io(format!("Failed to read file via SSH: {}", e)))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AgentError::Io(format!(
                    "Failed to read file '{}': {}",
                    path, stderr
                )));
            }

            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        })
        .await;

        match result {
            Ok(Ok(content)) => Ok(content),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(AgentError::Timeout(format!(
                "SSH read_file timed out after {} seconds",
                timeout_secs
            ))),
        }
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<(), AgentError> {
        bounded(self.default_timeout, "SSH write_file", async {
            // Ensure parent directory exists
            let parent_dir = std::path::Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            if !parent_dir.is_empty() {
                let mkdir_cmd = format!("mkdir -p {}", quote_path(&parent_dir));
                let mut ssh_args = self.build_ssh_args();
                ssh_args.push(mkdir_cmd);

                let mkdir_output = self.ssh_command(&ssh_args).output().await.map_err(|e| {
                    AgentError::Io(format!("Failed to create parent dir via SSH: {}", e))
                })?;

                if !mkdir_output.status.success() {
                    let stderr = String::from_utf8_lossy(&mkdir_output.stderr);
                    return Err(AgentError::Io(format!(
                        "Failed to create parent directory '{}': {}",
                        parent_dir, stderr
                    )));
                }
            }

            // Send the content on stdin, so the remote shell never parses it;
            // `sh` runs the script whatever the login shell is.
            let mut ssh_args = self.build_ssh_args();
            ssh_args.push(format!(
                "sh -c {}",
                quote(&write_command(path, content.len()))
            ));

            let output = output_with_stdin(&mut self.ssh_command(&ssh_args), content.as_bytes())
                .await
                .map_err(|e| AgentError::Io(format!("Failed to write file via SSH: {e}")))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stderr = stderr.trim_end();
                return Err(AgentError::Io(format!(
                    "Failed to write file '{path}': {stderr}"
                )));
            }

            Ok(())
        })
        .await
    }

    async fn file_exists(&self, path: &str) -> Result<bool, AgentError> {
        let test_cmd = format!("test -e {}", quote_path(path));
        let mut ssh_args = self.build_ssh_args();
        ssh_args.push(test_cmd);

        bounded(self.default_timeout, "SSH file_exists", async {
            let output = self
                .ssh_command(&ssh_args)
                .output()
                .await
                .map_err(|e| AgentError::Io(format!("Failed to check file via SSH: {}", e)))?;
            Ok(output.status.success())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ssh_args_construction() {
        let backend = SshBackend::new(
            "example.com".to_string(),
            22,
            Some("user".to_string()),
            Some("/home/user/.ssh/id_rsa".to_string()),
            120,
            1_048_576,
        );

        let args = backend.build_ssh_args();
        assert!(args.contains(&"-i".to_string()));
        assert!(args.contains(&"/home/user/.ssh/id_rsa".to_string()));
        assert!(args.contains(&"user@example.com".to_string()));
        // `--` keeps a host that begins with `-` from being read as an option.
        assert_eq!(args[args.len() - 2..], ["--", "user@example.com"]);
        // A changed host key of a type already recorded is refused; a host or key type never seen is trusted.
        let checking: Vec<_> = args
            .iter()
            .filter(|arg| arg.starts_with("StrictHostKeyChecking="))
            .collect();
        assert_eq!(checking, ["StrictHostKeyChecking=accept-new"]);
    }

    #[test]
    fn test_ssh_args_custom_port() {
        let backend = SshBackend::new("example.com".to_string(), 2222, None, None, 120, 1_048_576);

        let args = backend.build_ssh_args();
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"2222".to_string()));
        assert!(args.contains(&"example.com".to_string()));
    }

    /// Re-runs libtest `test` in a child whose cleared environment has `HOME`,
    /// `PATH` and the working directory set to a temporary folder holding
    /// `ssh_script` as `ssh`. Returns `None` in the parent once the child has
    /// passed, and the folder in the child.
    #[cfg(unix)]
    async fn isolated_ssh_fixture(test: &str, ssh_script: &str) -> Option<std::path::PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        const CHILD: &str = "HERMES_SSH_BACKEND_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let directory = std::env::current_dir().unwrap();
            assert_eq!(
                std::env::var_os("PATH").as_deref(),
                Some(directory.as_os_str())
            );
            return Some(directory);
        }
        let root = tempfile::tempdir().unwrap();
        let fixture = root.path().canonicalize().unwrap();
        let ssh = fixture.join("ssh");
        std::fs::write(&ssh, ssh_script).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut child = TokioCommand::new(std::env::current_exe().unwrap()); // nosemgrep: rust.lang.security.current-exe.current-exe
        child
            .env_clear()
            .env("HOME", &fixture)
            .env("PATH", &fixture)
            .env(CHILD, "1")
            .current_dir(&fixture)
            .kill_on_drop(true)
            .args(["--exact", test, "--color", "never"]);
        if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
            // The child runs in the fixture folder, which is deleted afterwards.
            child.env("LLVM_PROFILE_FILE", std::path::absolute(path).unwrap());
        }
        let output = tokio::time::timeout(Duration::from_secs(12), child.output())
            .await
            .expect("isolated SSH fixture deadline")
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated SSH fixture exited {}\n{stdout}\n{stderr}",
            output.status
        );
        None
    }

    /// An `ssh` that runs the remote command with a real `/bin/sh` in
    /// `$HOME/remote`, as sshd hands it to a POSIX login shell, with `SHELL`
    /// set to that shell, as sshd sets it.
    #[cfg(unix)]
    const REMOTE_SHELL_SSH: &str = r#"#!/bin/sh
for argument do command=$argument; done
case $command in
    *early-exit.txt*) exit 0 ;;
    *stalled.txt*) /bin/sleep 2; : > "$HOME/survived"; exit 0 ;;
esac
cd "$HOME/remote" || exit 90
case $command in
    # Only the first 3 bytes arrive, as when the connection drops.
    *cut-short.txt*)
        /usr/bin/head -c 3 | SHELL=/bin/sh PATH=/usr/bin:/bin /bin/sh -c "$command"
        exit
        ;;
esac
SHELL=/bin/sh PATH=/usr/bin:/bin exec /bin/sh -c "$command"
"#;

    #[cfg(unix)]
    async fn remote_shell_backend(test: &str) -> Option<(SshBackend, std::path::PathBuf)> {
        let remote = isolated_ssh_fixture(test, REMOTE_SHELL_SSH)
            .await?
            .join("remote");
        std::fs::create_dir(&remote).unwrap();
        let backend = SshBackend::new("fixture.invalid".to_owned(), 22, None, None, 5, 1 << 20);
        Some((backend, remote))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_file_sends_content_byte_for_byte() {
        let Some((backend, remote)) =
            remote_shell_backend("ssh::tests::write_file_sends_content_byte_for_byte").await
        else {
            return;
        };
        for (path, content) in [
            ("apostrophe.txt", "it's"),
            ("marker.txt", "x\nHERMES_EOF\ntouch pwned"),
            ("empty.txt", ""),
            ("newline.txt", "line\n"),
            ("dir (1);x/it's & more.txt", "nested"),
            ("-d/option.txt", "not an option"),
        ] {
            backend.write_file(path, content).await.unwrap();
            assert_eq!(
                std::fs::read(remote.join(path)).unwrap(),
                content.as_bytes()
            );
        }
        assert!(!remote.join("pwned").exists());

        // A parent folder that cannot be made is reported before any content is sent.
        std::fs::write(remote.join("blocker"), "").unwrap();
        let failure = backend.write_file("blocker/x.txt", "x").await.unwrap_err();
        assert!(
            matches!(&failure, AgentError::Io(message) if message.starts_with("Failed to create parent directory 'blocker': ")),
            "{failure}"
        );
        let failure = backend.write_file("a\0b/c.txt", "x").await.unwrap_err();
        assert!(
            matches!(&failure, AgentError::Io(message) if message.starts_with("Failed to create parent dir via SSH: ")),
            "{failure}"
        );

        // A remote that cannot write exits non-zero and its stderr is reported.
        std::fs::create_dir(remote.join("occupied")).unwrap();
        let failure = backend.write_file("occupied", "x").await.unwrap_err();
        assert!(
            matches!(&failure, AgentError::Io(message) if message.len() > "Failed to write file 'occupied': ".len() && message.starts_with("Failed to write file 'occupied': ")),
            "{failure}"
        );
        assert!(remote.join("occupied").is_dir());

        // A remote that exits 0 before taking all the content has not written it.
        let failure = backend
            .write_file("early-exit.txt", &"x".repeat(4 << 20))
            .await
            .unwrap_err();
        assert!(
            matches!(&failure, AgentError::Io(message) if message.starts_with("Failed to write file via SSH: ") && message.contains("Broken pipe")),
            "{failure}"
        );

        // A cut connection leaves the old file whole and no temporary file.
        std::fs::write(remote.join("cut-short.txt"), "old").unwrap();
        let failure = backend
            .write_file("cut-short.txt", "new content")
            .await
            .unwrap_err();
        assert!(
            matches!(&failure, AgentError::Io(message) if message == "Failed to write file 'cut-short.txt': only part of the content arrived"),
            "{failure}"
        );
        assert_eq!(std::fs::read(remote.join("cut-short.txt")).unwrap(), b"old");
        let left: Vec<_> = std::fs::read_dir(&remote)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains(".hermes-tmp."))
            .collect();
        assert!(left.is_empty(), "{left:?}");

        // A replaced file keeps its mode.
        use std::os::unix::fs::PermissionsExt;
        let script = remote.join("script.sh");
        std::fs::write(&script, "old").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o751)).unwrap();
        backend.write_file("script.sh", "new").await.unwrap();
        assert_eq!(std::fs::read(&script).unwrap(), b"new");
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o751);

        // A remote that neither reads nor exits is stopped at the default
        // timeout, and the local `ssh` with it.
        let impatient = SshBackend::new("fixture.invalid".to_owned(), 22, None, None, 1, 1 << 20);
        let failure = impatient.write_file("stalled.txt", "x").await.unwrap_err();
        assert!(
            matches!(&failure, AgentError::Timeout(message) if message == "SSH write_file timed out after 1 seconds"),
            "{failure}"
        );
        let failure = impatient.file_exists("stalled.txt").await.unwrap_err();
        assert!(
            matches!(&failure, AgentError::Timeout(message) if message == "SSH file_exists timed out after 1 seconds"),
            "{failure}"
        );
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(!remote.join("../survived").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_command_discards_output_under_posix_sh() {
        let Some((backend, remote)) =
            remote_shell_backend("ssh::tests::background_command_discards_output_under_posix_sh")
                .await
        else {
            return;
        };
        let output = backend
            .execute_command(
                "sh -c 'echo leaked; echo leaked >&2'",
                None,
                None,
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            (
                output.exit_code,
                output.stdout.as_str(),
                output.stderr.as_str()
            ),
            (0, "", "")
        );

        // The whole compound command goes to the background, not only its last part.
        let output = backend
            .execute_command("sleep 100; echo done", None, None, true, false)
            .await
            .unwrap();
        assert_eq!(
            (
                output.exit_code,
                output.stdout.as_str(),
                output.stderr.as_str()
            ),
            (0, "", "")
        );

        // The command actually runs: empty output is also what a command that never starts gives.
        let output = backend
            .execute_command("echo ran > ran.txt", None, None, true, false)
            .await
            .unwrap();
        assert_eq!(
            (
                output.exit_code,
                output.stdout.as_str(),
                output.stderr.as_str()
            ),
            (0, "", "")
        );
        let ran = remote.join("ran.txt");
        let mut content = String::new();
        for _ in 0..50 {
            content = std::fs::read_to_string(&ran).unwrap_or_default();
            if content == "ran\n" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(
            content,
            "ran\n",
            "the background command did not write {} within 5 s",
            ran.display()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_paths_with_shell_characters_stay_one_argument() {
        let Some((backend, remote)) = remote_shell_backend(
            "ssh::tests::remote_paths_with_shell_characters_stay_one_argument",
        )
        .await
        else {
            return;
        };
        std::fs::write(remote.join("notes(1).txt"), "kept").unwrap();
        std::fs::write(remote.join("a;b"), "").unwrap();
        assert_eq!(
            backend.read_file("notes(1).txt", None, None).await.unwrap(),
            "kept"
        );
        assert!(backend.file_exists("a;b").await.unwrap());
        assert!(!backend.file_exists("a;touch pwned").await.unwrap());
        assert!(!remote.join("pwned").exists());

        // A path that begins with `-` is a file, never an option.
        std::fs::write(remote.join("1,5p"), "x").unwrap();
        std::fs::write(remote.join("-e1e touch pwned"), "line\n").unwrap();
        assert_eq!(
            backend
                .read_file("-e1e touch pwned", Some(0), Some(5))
                .await
                .unwrap(),
            "line\n"
        );
        assert!(!remote.join("pwned").exists());
        std::fs::write(remote.join("victim"), "keep").unwrap();
        std::fs::create_dir(remote.join("-e1w.")).unwrap();
        std::fs::write(remote.join("-e1w./victim"), "w\n").unwrap();
        assert_eq!(
            backend
                .read_file("-e1w./victim", Some(0), Some(7))
                .await
                .unwrap(),
            "w\n"
        );
        assert_eq!(std::fs::read(remote.join("victim")).unwrap(), b"keep");
        std::fs::write(remote.join("-"), "dash").unwrap();
        assert_eq!(backend.read_file("-", None, None).await.unwrap(), "dash");
        std::fs::create_dir(remote.join("-P")).unwrap();
        let output = backend
            .execute_command("pwd", None, Some("-P"), false, false)
            .await
            .unwrap();
        assert_eq!(output.stdout, format!("{}\n", remote.join("-P").display()));

        // An offset with no limit reads to the last line.
        std::fs::write(remote.join("lines.txt"), "a\nb\nc\n").unwrap();
        assert_eq!(
            backend.read_file("lines.txt", Some(1), None).await.unwrap(),
            "b\nc\n"
        );

        // A leading `~` or `~/` is the remote home folder; `~user` and `a~b` stay literal.
        let home = remote.parent().unwrap();
        std::fs::write(home.join("notes.txt"), "home").unwrap();
        std::fs::create_dir(home.join("project")).unwrap();
        assert_eq!(
            backend.read_file("~/notes.txt", None, None).await.unwrap(),
            "home"
        );
        for (workdir, expected) in [
            ("~", home.to_path_buf()),
            ("~/project", home.join("project")),
        ] {
            let output = backend
                .execute_command("pwd", None, Some(workdir), false, false)
                .await
                .unwrap();
            assert_eq!(
                output.stdout,
                format!("{}\n", expected.display()),
                "{workdir}"
            );
        }
        std::fs::create_dir(remote.join("~user")).unwrap();
        std::fs::write(remote.join("~user/x"), "literal").unwrap();
        std::fs::write(remote.join("a~b"), "tilde").unwrap();
        assert_eq!(
            backend.read_file("~user/x", None, None).await.unwrap(),
            "literal"
        );
        assert_eq!(backend.read_file("a~b", None, None).await.unwrap(), "tilde");

        // A path holding NUL cannot reach the remote shell at all.
        assert!(backend
            .read_file("a\0;touch pwned", None, None)
            .await
            .is_err());
        assert!(!remote.join("pwned").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_backend_reports_command_and_file_results() {
        let Some(directory) = isolated_ssh_fixture(
            "ssh::tests::ssh_backend_reports_command_and_file_results",
            r#"#!/bin/sh
pty=$1
for argument do command=$argument; done
case "$command" in
    *"cd '/fixture work' && nohup \"\$SHELL\" -c fixture-command >/dev/null 2>&1 &")
        [ "$pty" = '-t' ] || exit 80
        printf 'café and more'
        printf 'warning' >&2
        exit 3
        ;;
    *"nohup \"\$SHELL\" -c 'echo \"it'\\''s\"; echo done' >/dev/null 2>&1 &") ;;
    "sed -n '2,3p' docs/notes.txt") printf 'second\nthird\n' ;;
    "cat missing.txt") printf 'fixture path missing' >&2; exit 1 ;;
    "mkdir -p docs") : > "$HOME/fixture-directory" ;;
    "sh -c "*docs/notes.txt*)
        [ -f "$HOME/fixture-directory" ] || exit 82
        /bin/mkdir -p "$HOME/docs"
        cd "$HOME" && PATH=/usr/bin:/bin exec /bin/sh -c "$command"
        ;;
    "test -e docs/notes.txt") [ -f "$HOME/docs/notes.txt" ] ;;
    "test -e missing.txt") : > "$HOME/fixture-missing-check"; exit 1 ;;
    *) printf 'Unexpected arguments: %s\n' "$*" >&2; exit 81 ;;
esac
"#,
        )
        .await
        else {
            return;
        };
        assert!(directory.join("ssh").is_file());
        let backend = SshBackend::new("fixture.invalid".to_owned(), 22, None, None, 2, 4);
        let output = backend
            .execute_command("fixture-command", None, Some("/fixture work"), true, true)
            .await
            .unwrap();
        assert_eq!(
            (
                output.exit_code,
                output.stdout.as_str(),
                output.stderr.as_str()
            ),
            (3, "caf", "warn")
        );
        // A quote and a `;` stay inside the one argument the login shell runs.
        let output = backend
            .execute_command("echo \"it's\"; echo done", None, None, true, false)
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        assert_eq!(
            backend
                .read_file("docs/notes.txt", Some(1), Some(2))
                .await
                .unwrap(),
            "second\nthird\n"
        );
        let failure = backend
            .read_file("missing.txt", None, None)
            .await
            .unwrap_err();
        assert!(
            matches!(failure, AgentError::Io(message) if message == "Failed to read file 'missing.txt': fixture path missing")
        );
        backend
            .write_file("docs/notes.txt", "Night heron")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(directory.join("docs/notes.txt")).unwrap(),
            b"Night heron"
        );
        assert!(backend.file_exists("docs/notes.txt").await.unwrap());
        assert!(!backend.file_exists("missing.txt").await.unwrap());
        assert!(directory.join("fixture-missing-check").is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_launch_fails_when_the_remote_shell_cannot_run_it() {
        let Some(directory) = isolated_ssh_fixture(
            "ssh::tests::background_launch_fails_when_the_remote_shell_cannot_run_it",
            r#"#!/bin/sh
for argument do command=$argument; done
case $command in
    # An empty `SHELL` stands for an unset one: bash, as `/bin/sh`, sets that.
    *empty-shell*) SHELL= PATH=/usr/bin:/bin exec /bin/sh -c "$command" ;;
    *bad-shell*) SHELL=/nonexistent PATH=/usr/bin:/bin exec /bin/sh -c "$command" ;;
    *) SHELL=/bin/sh PATH=/usr/bin:/bin exec /bin/sh -c "$command" ;;
esac
"#,
        )
        .await
        else {
            return;
        };
        let backend = SshBackend::new("fixture.invalid".to_owned(), 22, None, None, 5, 1 << 20);
        for marker in ["empty-shell", "bad-shell"] {
            let failure = backend
                .execute_command(&format!("touch {marker}"), None, None, true, false)
                .await
                .unwrap_err();
            assert!(
                matches!(&failure, AgentError::Io(message) if message.starts_with("SSH background launch failed: ") && message.contains("$SHELL")),
                "{marker}: {failure}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert!(!directory.join(marker).exists(), "{marker} ran");
        }

        // A working remote shell still starts the job and reports success.
        let output = backend
            .execute_command("touch started", None, None, true, false)
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        for _ in 0..50 {
            if directory.join("started").exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the background job never ran");
    }
}
