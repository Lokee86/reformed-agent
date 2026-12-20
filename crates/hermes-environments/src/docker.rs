//! Docker terminal backend – executes commands inside Docker containers.

use std::path::Path;

use async_trait::async_trait;
use tokio::process::Command as TokioCommand;
use tokio::sync::Mutex;

use crate::shell::{bounded, output_with_stdin, quote_path, read_command, write_command};
use hermes_core::{subprocess::CommandNoWindowExt, AgentError, CommandOutput, TerminalBackend};

const LAUNCH_TIMEOUT_SECS: u64 = 120;
const CLEANUP_TIMEOUT_SECS: u64 = 10;
const MOUNT_INSPECT_TIMEOUT_SECS: u64 = 10;

mod mount_guard;

struct ContainerSlot {
    id: String,
    mounts_verified: bool,
}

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
    /// Active container ID (or name) and whether its mounts passed reuse inspection.
    container_id: Mutex<Option<ContainerSlot>>,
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
            container_id: Mutex::new(container_id.map(|id| ContainerSlot {
                id,
                mounts_verified: false,
            })),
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

    fn append_cwd_mount_args(&self, args: &mut Vec<String>) {
        if self.mount_cwd_to_workspace {
            if let Ok(cwd) = std::env::current_dir() {
                self.append_cwd_mount_args_for(&cwd, args);
            }
        }
    }

    fn append_cwd_mount_args_for(&self, cwd: &std::path::Path, args: &mut Vec<String>) {
        let Some(cwd_str) = cwd.to_str() else {
            let msg = format!(
                "Refusing to bind non-UTF-8 host cwd {} to /workspace; container will keep its own /workspace",
                cwd.display()
            );
            tracing::warn!("{msg}");
            return;
        };
        if let Some(reason) = mount_guard::host_cwd_mount_refusal(cwd) {
            let msg = format!(
                "Refusing to bind host cwd {cwd_str} to /workspace ({reason}); container will keep its own /workspace"
            );
            tracing::warn!("{msg}");
        } else {
            args.push("-v".to_string());
            args.push(format!("{cwd_str}:/workspace"));
            args.push("-w".to_string());
            args.push("/workspace".to_string());
        }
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
        self.append_cwd_mount_args(&mut args);
        args.push("--".to_string());
        args.push(image.to_string());
        args.push("tail".to_string());
        args.push("-f".to_string());
        args.push("/dev/null".to_string());
        args
    }

    async fn inspect_container_mounts_with(
        cmd: &mut TokioCommand,
        timeout: std::time::Duration,
    ) -> Option<String> {
        let Ok(Ok(output)) = tokio::time::timeout(timeout, cmd.output()).await else {
            return None;
        };
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn verify_reuse_container(&self, container_ref: &str) -> Result<String, String> {
        let mut cmd = docker([
            "inspect",
            "--format",
            r#"{"Id":{{json .Id}},"Mounts":{{json .Mounts}}}"#,
            "--",
            container_ref,
        ]);
        let inspect_json = Self::inspect_container_mounts_with(
            &mut cmd,
            std::time::Duration::from_secs(MOUNT_INSPECT_TIMEOUT_SECS),
        )
        .await;
        let requested = mount_guard::requested_volumes_map(&self.docker_volumes);
        mount_guard::inspect_reuse_result(inspect_json.as_deref(), &requested)
    }

    /// Ensure we have a running container. Pre-existing containers are inspected
    /// before reuse and pinned by full 64-hex container ID; one whose cwd binds fail
    /// the mount guard (or cannot be read) is left in place and a fresh container is
    /// started instead.
    async fn ensure_container(&self) -> Result<String, AgentError> {
        let mut cached_id = self.container_id.lock().await;
        if let Some(slot) = cached_id.as_mut() {
            if slot.mounts_verified {
                return Ok(slot.id.clone());
            }
            match self.verify_reuse_container(&slot.id).await {
                Ok(full_id) => {
                    slot.id = full_id;
                    slot.mounts_verified = true;
                    return Ok(slot.id.clone());
                }
                Err(reason) => {
                    let short_id: String = slot.id.chars().take(12).collect();
                    let msg = format!(
                        "Existing Docker container {short_id} is not reused ({reason}) — left in place"
                    );
                    tracing::warn!("{msg}");
                    *cached_id = None;
                }
            }
        }

        let image = self
            .image
            .as_ref()
            .ok_or_else(|| AgentError::Config("No Docker image specified".into()))?;

        tracing::info!("Creating Docker container from image: {}", image);

        let id = self.launch_container(image, LAUNCH_TIMEOUT_SECS).await?;
        tracing::info!("Created container: {}", id);
        *cached_id = Some(ContainerSlot {
            id: id.clone(),
            mounts_verified: true,
        });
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
        Self::container_is_gone_with(
            &mut docker([
                "container",
                "inspect",
                "--format",
                "{{.State.Running}}",
                "--",
                container_id,
            ]),
            std::time::Duration::from_secs(timeout_secs),
        )
        .await
    }

    async fn container_is_gone_with(cmd: &mut TokioCommand, timeout: std::time::Duration) -> bool {
        let Ok(Ok(output)) = tokio::time::timeout(timeout, cmd.output()).await else {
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
                if cached_id
                    .as_ref()
                    .is_some_and(|slot| slot.id == container_id)
                {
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
#[path = "docker/docker_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "docker/mount_guard_tests.rs"]
mod mount_guard_tests;

#[cfg(test)]
#[path = "docker/mount_guard_hardening_tests.rs"]
mod mount_guard_hardening_tests;

#[cfg(test)]
mod quote_tests {
    use super::mount_guard_tests::SavedEnv;
    use super::*;

    #[test]
    fn build_run_args_include_terminal_config_env_and_resource_flags() {
        let _lock = hermes_config::managed_gateway::test_lock::lock();
        let _env = SavedEnv::set(&[("HERMES_DOCKER_FORWARD_TEST", Some(Path::new("forwarded")))]);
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
