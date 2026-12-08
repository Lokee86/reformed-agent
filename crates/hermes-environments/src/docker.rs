//! Docker terminal backend – executes commands inside Docker containers.

use std::path::Path;

use async_trait::async_trait;
use tokio::process::Command as TokioCommand;
use tokio::sync::Mutex;

use crate::shell::{bounded, output_with_stdin, quote_path, read_command, write_command};
use hermes_core::{subprocess::CommandNoWindowExt, AgentError, CommandOutput, TerminalBackend};

const LAUNCH_TIMEOUT_SECS: u64 = 120;
const CLEANUP_TIMEOUT_SECS: u64 = 10;

/// A `docker` command with `args`, killed when dropped, as a timeout drops it.
fn docker<S: AsRef<std::ffi::OsStr>>(args: impl IntoIterator<Item = S>) -> TokioCommand {
    let mut command = TokioCommand::new("docker");
    command
        .args(args)
        .kill_on_drop(true)
        .suppress_windows_console();
    command
}

/// A [`TerminalBackend`] that runs commands inside a Docker container.
pub struct DockerBackend {
    /// Active container ID (or name).
    container_id: Mutex<Option<String>>,
    /// Docker image to use if creating a new container.
    image: Option<String>,
    /// Mount the host cwd at /workspace when creating a container.
    mount_cwd_to_workspace: bool,
    /// Run the container as the host uid/gid when supported.
    run_as_host_user: bool,
    /// CPU limit for newly-created containers.
    container_cpu: Option<u32>,
    /// Memory limit in MiB for newly-created containers.
    container_memory: Option<u64>,
    /// Disk limit in MiB for newly-created containers.
    container_disk: Option<u64>,
    /// Keep container after it stops.
    container_persistent: bool,
    /// Extra env vars to pass to Docker as KEY=VALUE entries.
    docker_env: Option<String>,
    /// Host env-var names to forward.
    docker_forward_env: Vec<String>,
    /// Extra Docker volume specs.
    docker_volumes: Vec<String>,
    /// Default timeout in seconds.
    default_timeout: u64,
    /// Maximum output size in bytes.
    max_output_size: usize,
}

impl DockerBackend {
    /// Create a new Docker backend.
    ///
    /// - `container_id`: If Some, use an existing container. If None, one will
    ///   be created on first command execution using the specified `image`.
    /// - `image`: Docker image name (e.g. `"ubuntu:22.04"`). Used only when
    ///   `container_id` is None.
    #[allow(clippy::too_many_arguments)] // One argument per `terminal.docker_*` and container setting.
    pub fn new(
        container_id: Option<String>,
        image: Option<String>,
        mount_cwd_to_workspace: bool,
        run_as_host_user: bool,
        container_cpu: Option<u32>,
        container_memory: Option<u64>,
        container_disk: Option<u64>,
        container_persistent: bool,
        docker_env: Option<String>,
        docker_forward_env: Vec<String>,
        docker_volumes: Vec<String>,
        default_timeout: u64,
        max_output_size: usize,
    ) -> Self {
        Self {
            container_id: Mutex::new(container_id),
            image: image.or_else(|| Some("ubuntu:22.04".to_string())),
            mount_cwd_to_workspace,
            run_as_host_user,
            container_cpu,
            container_memory,
            container_disk,
            container_persistent,
            docker_env,
            docker_forward_env,
            docker_volumes,
            default_timeout,
            max_output_size,
        }
    }

    fn docker_env_pairs(&self) -> Vec<String> {
        self.docker_env
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty() && entry.contains('='))
            .map(ToString::to_string)
            .collect()
    }

    fn build_run_args(&self, image: &str) -> Vec<String> {
        let mut args = vec!["-d".to_string(), "--tty".to_string()];
        if !self.container_persistent {
            args.push("--rm".to_string());
        }
        if self.run_as_host_user {
            #[cfg(unix)]
            {
                let uid = unsafe { libc::getuid() };
                let gid = unsafe { libc::getgid() };
                args.push("--user".to_string());
                args.push(format!("{uid}:{gid}"));
            }
        }
        if let Some(cpu) = self.container_cpu {
            args.push("--cpus".to_string());
            args.push(cpu.to_string());
        }
        if let Some(memory) = self.container_memory {
            args.push("--memory".to_string());
            args.push(format!("{memory}m"));
        }
        if let Some(disk) = self.container_disk {
            args.push("--storage-opt".to_string());
            args.push(format!("size={disk}m"));
        }
        for env_pair in self.docker_env_pairs() {
            args.push("-e".to_string());
            args.push(env_pair);
        }
        for env_name in &self.docker_forward_env {
            if let Ok(value) = std::env::var(env_name) {
                args.push("-e".to_string());
                args.push(format!("{env_name}={value}"));
            }
        }
        for volume in &self.docker_volumes {
            args.push("-v".to_string());
            args.push(volume.clone());
        }
        if self.mount_cwd_to_workspace {
            if let Ok(cwd) = std::env::current_dir() {
                args.push("-v".to_string());
                args.push(format!("{}:/workspace", cwd.display()));
                args.push("-w".to_string());
                args.push("/workspace".to_string());
            }
        }
        args.push("--".to_string());
        args.push(image.to_string());
        args.push("tail".to_string());
        args.push("-f".to_string());
        args.push("/dev/null".to_string());
        args
    }

    /// Ensure we have a running container. If `container_id` is None,
    /// create one from the configured image.
    async fn ensure_container(&self) -> Result<String, AgentError> {
        let mut cached_id = self.container_id.lock().await;
        if let Some(id) = cached_id.as_ref() {
            return Ok(id.clone());
        }

        let image = self
            .image
            .as_ref()
            .ok_or_else(|| AgentError::Config("No Docker image specified".into()))?;

        tracing::info!("Creating Docker container from image: {}", image);

        let id = self.launch_container(image, LAUNCH_TIMEOUT_SECS).await?;
        tracing::info!("Created container: {}", id);
        *cached_id = Some(id.clone());
        Ok(id)
    }

    async fn launch_container(&self, image: &str, timeout_secs: u64) -> Result<String, AgentError> {
        self.launch_container_in(&std::env::temp_dir(), image, timeout_secs)
            .await
    }

    async fn launch_container_in(
        &self,
        base_dir: &Path,
        image: &str,
        timeout_secs: u64,
    ) -> Result<String, AgentError> {
        // Docker writes the ID before attempting to start the new container.
        let launch_dir = tempfile::tempdir_in(base_dir).map_err(|error| {
            AgentError::Io(format!(
                "Failed to prepare Docker container ID file: {error}"
            ))
        })?;
        let cid_file = launch_dir.path().join("container-id");
        let result = bounded(timeout_secs, "Docker container launch", async {
            let output = docker(["run", "--cidfile"])
                .arg(&cid_file)
                .args(self.build_run_args(image))
                .output()
                .await
                .map_err(|error| {
                    AgentError::Io(format!("Failed to create Docker container: {error}"))
                })?;
            if !output.status.success() {
                return Err(AgentError::Io(format!(
                    "Failed to create Docker container: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
            let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if id.is_empty() {
                return Err(AgentError::Io(
                    "Docker did not return a container ID after launch".into(),
                ));
            }
            Ok(id)
        })
        .await;
        if result.is_err() {
            Self::cleanup_failed_launch(&cid_file).await;
        }
        result
    }

    async fn cleanup_failed_launch(cid_file: &Path) {
        let Ok(container_id) = tokio::fs::read_to_string(cid_file).await else {
            return;
        };
        let container_id = container_id.trim();
        if container_id.len() != 64 || !container_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return;
        }
        let result = bounded(
            CLEANUP_TIMEOUT_SECS,
            "Docker failed-launch cleanup",
            async {
                let output = docker(["rm", "--force", "--volumes", "--", container_id])
                    .output()
                    .await
                    .map_err(|error| AgentError::Io(error.to_string()))?;
                let stderr = String::from_utf8_lossy(&output.stderr);
                if output.status.success() || container_gone_message(&stderr) {
                    Ok(())
                } else {
                    Err(AgentError::Io(stderr.into_owned()))
                }
            },
        )
        .await;
        if let Err(error) = result {
            tracing::warn!(container_id, %error, "Could not remove Docker container after failed launch");
        }
    }

    fn truncate_output(&self, s: String) -> String {
        if s.len() > self.max_output_size {
            s[..s.floor_char_boundary(self.max_output_size)].to_string()
        } else {
            s
        }
    }

    fn should_recreate_after_exec_output(&self, output: &CommandOutput) -> bool {
        self.container_persistent && output_indicates_container_gone(output)
    }

    async fn container_is_gone(container_id: &str, timeout_secs: u64) -> bool {
        let Ok(Ok(output)) = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            docker([
                "container",
                "inspect",
                "--format",
                "{{.State.Running}}",
                "--",
                container_id,
            ])
            .output(),
        )
        .await
        else {
            return false;
        };
        if output.status.success() {
            String::from_utf8_lossy(&output.stdout).trim() == "false"
        } else {
            container_gone_message(&String::from_utf8_lossy(&output.stderr))
        }
    }

    async fn execute_in_container(
        container_id: &str,
        command: &str,
        timeout_secs: u64,
        workdir: Option<&str>,
        background: bool,
        pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        let mut args = vec!["exec".to_string()];

        if pty {
            args.push("-it".to_string());
        }

        if let Some(dir) = workdir {
            args.push("-w".to_string());
            args.push(dir.to_string());
        }

        args.push("--".to_string());
        args.push(container_id.to_string());
        args.push("sh".to_string());
        args.push("-c".to_string());
        args.push(command.to_string());

        if background {
            // For background mode, we still run docker exec but detach.
            // Insert -d flag before the container id.
            args.insert(1, "-d".to_string());
        }

        bounded(timeout_secs, "Docker command", async {
            let output = docker(&args)
                .output()
                .await
                .map_err(|e| AgentError::Io(format!("Failed to execute docker command: {}", e)))?;

            Ok(CommandOutput {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
        .await
    }
}

fn container_gone_message(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("no such container")
        || lower.contains("no such object")
        || lower.contains("is not running")
}

fn output_indicates_container_gone(output: &CommandOutput) -> bool {
    output.exit_code != 0
        && (container_gone_message(&output.stderr) || container_gone_message(&output.stdout))
}

#[async_trait]
impl TerminalBackend for DockerBackend {
    async fn execute_command(
        &self,
        command: &str,
        timeout: Option<u64>,
        workdir: Option<&str>,
        background: bool,
        pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        let timeout_secs = timeout.unwrap_or(self.default_timeout);
        let mut container_id = self.ensure_container().await?;
        let mut output = Self::execute_in_container(
            &container_id,
            command,
            timeout_secs,
            workdir,
            background,
            pty,
        )
        .await?;

        if self.should_recreate_after_exec_output(&output)
            && Self::container_is_gone(&container_id, timeout_secs).await
        {
            tracing::warn!(
                container_id = container_id,
                "Docker persistent container disappeared; recreating and retrying command once"
            );
            {
                let mut cached_id = self.container_id.lock().await;
                if cached_id.as_deref() == Some(container_id.as_str()) {
                    *cached_id = None;
                }
            }
            container_id = self.ensure_container().await?;
            output = Self::execute_in_container(
                &container_id,
                command,
                timeout_secs,
                workdir,
                background,
                pty,
            )
            .await?;
        }

        output.stdout = self.truncate_output(output.stdout);
        output.stderr = self.truncate_output(output.stderr);
        Ok(output)
    }

    async fn read_file(
        &self,
        path: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, AgentError> {
        let container_id = self.ensure_container().await?;

        let cat_cmd = read_command(path, offset, limit);
        bounded(self.default_timeout, "Docker read_file", async {
            let output = docker(["exec", "--", container_id.as_str(), "sh", "-c", &cat_cmd])
                .output()
                .await
                .map_err(|e| AgentError::Io(format!("Failed to read file via docker: {}", e)))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AgentError::Io(format!(
                    "Failed to read file '{}': {}",
                    path, stderr
                )));
            }

            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        })
        .await
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<(), AgentError> {
        let container_id = self.ensure_container().await?;

        bounded(self.default_timeout, "Docker write_file", async {
            // Use docker exec to write the file. We pipe the content through stdin.
            // First ensure the parent directory exists.
            let parent_dir = std::path::Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            if !parent_dir.is_empty() {
                let mkdir_cmd = format!("mkdir -p {}", quote_path(&parent_dir));
                let mkdir_output =
                    docker(["exec", "--", container_id.as_str(), "sh", "-c", &mkdir_cmd])
                        .output()
                        .await
                        .map_err(|e| {
                            AgentError::Io(format!("Failed to create parent dir via docker: {}", e))
                        })?;

                if !mkdir_output.status.success() {
                    let stderr = String::from_utf8_lossy(&mkdir_output.stderr);
                    return Err(AgentError::Io(format!(
                        "Failed to create parent directory '{}': {}",
                        parent_dir, stderr
                    )));
                }
            }

            let write_cmd = write_command(path, content.len());
            let mut command = docker([
                "exec",
                "-i",
                "--",
                container_id.as_str(),
                "sh",
                "-c",
                &write_cmd,
            ]);
            let output = output_with_stdin(&mut command, content.as_bytes())
                .await
                .map_err(|e| AgentError::Io(format!("Failed to write file via docker: {}", e)))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AgentError::Io(format!(
                    "Failed to write file '{}': {}",
                    path, stderr
                )));
            }

            Ok(())
        })
        .await
    }

    async fn file_exists(&self, path: &str) -> Result<bool, AgentError> {
        let container_id = self.ensure_container().await?;

        bounded(self.default_timeout, "Docker file_exists", async {
            let output = docker(["exec", "--", container_id.as_str(), "test", "-e", path])
                .output()
                .await
                .map_err(|e| AgentError::Io(format!("Failed to check file via docker: {}", e)))?;

            // test -e returns 0 if file exists, 1 otherwise
            Ok(output.status.success())
        })
        .await
    }
}

#[cfg(all(test, unix))]
#[path = "docker/tests/backend_lifecycle.rs"]
mod backend_lifecycle;

#[cfg(test)]
mod quote_tests {
    use super::*;

    struct EnvGuard {
        key: &'static str,
        old: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(old) = &self.old {
                std::env::set_var(self.key, old);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    #[test]
    fn build_run_args_include_terminal_config_env_and_resource_flags() {
        let _forward = EnvGuard::set("HERMES_DOCKER_FORWARD_TEST", "forwarded");
        let backend = DockerBackend::new(
            None,
            Some("rust:1.90".to_string()),
            true,
            true,
            Some(2),
            Some(4096),
            Some(51200),
            true,
            Some("FOO=bar,BAZ=qux".to_string()),
            vec!["HERMES_DOCKER_FORWARD_TEST".to_string()],
            vec!["/host/cache:/cache".to_string()],
            120,
            1_048_576,
        );

        let args = backend.build_run_args("rust:1.90");
        assert!(args.windows(2).any(|w| w == ["--cpus", "2"]));
        assert!(args.windows(2).any(|w| w == ["--memory", "4096m"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--storage-opt", "size=51200m"]));
        assert!(args.windows(2).any(|w| w == ["-e", "FOO=bar"]));
        assert!(args.windows(2).any(|w| w == ["-e", "BAZ=qux"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-e", "HERMES_DOCKER_FORWARD_TEST=forwarded"]));
        assert!(args.windows(2).any(|w| w == ["-v", "/host/cache:/cache"]));
        let cwd = std::env::current_dir().unwrap();
        let workspace_mount = format!("{}:/workspace", cwd.display());
        let image_index = args.iter().position(|arg| arg == "rust:1.90").unwrap();
        let options = &args[..image_index];
        assert!(options
            .windows(2)
            .any(|w| w == ["-v", workspace_mount.as_str()]));
        assert!(options.windows(2).any(|w| w == ["-w", "/workspace"]));
        assert!(!args.iter().any(|arg| arg == "--rm"));
        #[cfg(unix)]
        assert!(args.iter().any(|arg| arg == "--user"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_docker_container_removed_or_stopped_messages() {
        let missing = CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Error response from daemon: No such container: abc".to_string(),
        };
        assert!(output_indicates_container_gone(&missing));

        let stopped = CommandOutput {
            exit_code: 1,
            stdout: "Container abc is not running".to_string(),
            stderr: String::new(),
        };
        assert!(output_indicates_container_gone(&stopped));

        let normal_failure = CommandOutput {
            exit_code: 2,
            stdout: String::new(),
            stderr: "command not found".to_string(),
        };
        assert!(!output_indicates_container_gone(&normal_failure));

        let successful_text_match = CommandOutput {
            exit_code: 0,
            stdout: "No such container appeared in command output".to_string(),
            stderr: String::new(),
        };
        assert!(!output_indicates_container_gone(&successful_text_match));
    }

    #[test]
    fn retry_after_missing_container_is_persistent_only() {
        let gone = CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "No such object: abc".to_string(),
        };
        let persistent = DockerBackend::new(
            None,
            Some("ubuntu:22.04".to_string()),
            false,
            false,
            None,
            None,
            None,
            true,
            None,
            Vec::new(),
            Vec::new(),
            30,
            1024,
        );
        assert!(persistent.should_recreate_after_exec_output(&gone));

        let ephemeral = DockerBackend::new(
            None,
            Some("ubuntu:22.04".to_string()),
            false,
            false,
            None,
            None,
            None,
            false,
            None,
            Vec::new(),
            Vec::new(),
            30,
            1024,
        );
        assert!(!ephemeral.should_recreate_after_exec_output(&gone));
    }
}
