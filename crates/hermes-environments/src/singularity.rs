//! Singularity terminal backend – executes commands inside Singularity/Apptainer containers.

use async_trait::async_trait;
use tokio::process::Command as TokioCommand;

use crate::shell::{bounded, output_with_stdin, quote_path, read_command, write_command};
use hermes_core::{subprocess::CommandNoWindowExt, AgentError, CommandOutput, TerminalBackend};

/// A [`TerminalBackend`] that runs commands inside a Singularity (Apptainer) container.
///
/// This backend is well-suited for HPC environments where Docker is not
/// available but Singularity/Apptainer is the container runtime of choice.
pub struct SingularityBackend {
    /// Path to the Singularity image file (.sif, .simg) or a URI (e.g. docker://ubuntu).
    image_path: Option<String>,
    /// Path to the singularity binary (default: "singularity" or "apptainer").
    binary_path: Option<String>,
    /// Default timeout in seconds.
    default_timeout: u64,
    /// Maximum output size in bytes.
    max_output_size: usize,
    /// Whether to use the Apptainer compatibility layer.
    use_apptainer: bool,
    /// Additional bind mount paths (host:container pairs).
    bind_paths: Vec<String>,
}

impl SingularityBackend {
    /// Create a new Singularity backend.
    ///
    /// - `image_path`: If None, falls back to the `SINGULARITY_IMAGE` env var.
    /// - `binary_path`: If None, auto-detects "apptainer" or "singularity".
    pub fn new(
        image_path: Option<String>,
        binary_path: Option<String>,
        default_timeout: u64,
        max_output_size: usize,
    ) -> Self {
        let image_path = image_path.or_else(|| std::env::var("SINGULARITY_IMAGE").ok());

        // Auto-detect the binary
        let binary_path = binary_path.or_else(|| {
            // Prefer apptainer if available (newer name for Singularity)
            std::env::var("SINGULARITY_BINARY").ok()
        });

        let use_apptainer = binary_path
            .as_deref()
            .map(|p| p.contains("apptainer"))
            .unwrap_or(false);

        Self {
            image_path,
            binary_path,
            default_timeout,
            max_output_size,
            use_apptainer,
            bind_paths: Vec::new(),
        }
    }

    /// Add a bind mount path (host_path:container_path).
    pub fn with_bind(mut self, bind: &str) -> Self {
        self.bind_paths.push(bind.to_string());
        self
    }

    /// Get the Singularity/Apptainer binary name.
    fn binary(&self) -> &str {
        self.binary_path
            .as_deref()
            .unwrap_or(if self.use_apptainer {
                "apptainer"
            } else {
                "singularity"
            })
    }

    /// Get the image path, returning an error if not configured.
    fn image_path(&self) -> Result<&str, AgentError> {
        self.image_path
            .as_deref()
            .ok_or_else(|| AgentError::Config("Singularity image path not configured".into()))
    }

    fn truncate_output(&self, s: String) -> String {
        if s.len() > self.max_output_size {
            s[..s.floor_char_boundary(self.max_output_size)].to_string()
        } else {
            s
        }
    }

    /// Build the common singularity exec arguments, up to and including the
    /// image, followed by `sh -c <script>`.
    fn build_exec_args(&self, workdir: Option<&str>) -> Result<Vec<String>, AgentError> {
        let mut args = vec!["exec".to_string()];

        // Add bind mounts
        for bind in &self.bind_paths {
            args.push("--bind".to_string());
            args.push(bind.clone());
        }

        // Add working directory
        if let Some(dir) = workdir {
            args.push("--pwd".to_string());
            args.push(dir.to_string());
        }

        // Add the image; `--` keeps one that begins with `-` from being read as an option.
        args.push("--".to_string());
        args.push(self.image_path()?.to_string());

        Ok(args)
    }

    /// The runtime running `script` with `sh -c` in the image, killed when
    /// dropped, as a timeout drops it.
    fn sh_command(&self, workdir: Option<&str>, script: &str) -> Result<TokioCommand, AgentError> {
        let mut command = TokioCommand::new(self.binary());
        command
            .args(self.build_exec_args(workdir)?)
            .args(["sh", "-c", script])
            .kill_on_drop(true)
            .suppress_windows_console();
        Ok(command)
    }
}

#[async_trait]
impl TerminalBackend for SingularityBackend {
    async fn execute_command(
        &self,
        command: &str,
        timeout: Option<u64>,
        workdir: Option<&str>,
        background: bool,
        _pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        let timeout_secs = timeout.unwrap_or(self.default_timeout);
        let mut cmd = self.sh_command(workdir, command)?;
        if background {
            cmd.stdin(std::process::Stdio::null());
        }

        bounded(timeout_secs, "Singularity command", async {
            let output = cmd.output().await.map_err(|e| {
                AgentError::Io(format!("Failed to execute singularity command: {}", e))
            })?;

            let stdout = self.truncate_output(String::from_utf8_lossy(&output.stdout).to_string());
            let stderr = self.truncate_output(String::from_utf8_lossy(&output.stderr).to_string());

            Ok(CommandOutput {
                exit_code: output.status.code().unwrap_or(-1),
                stdout,
                stderr,
            })
        })
        .await
    }

    async fn read_file(
        &self,
        path: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, AgentError> {
        let mut command = self.sh_command(None, &read_command(path, offset, limit))?;

        bounded(self.default_timeout, "Singularity read_file", async {
            let output = command.output().await.map_err(|e| {
                AgentError::Io(format!("Failed to read file via singularity: {}", e))
            })?;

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
        // Ensure parent directory exists inside the container
        let parent_dir = std::path::Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut mkdir = (!parent_dir.is_empty())
            .then(|| self.sh_command(None, &format!("mkdir -p {}", quote_path(&parent_dir))))
            .transpose()?;
        // Send the content on stdin, so the shell in the container never parses it.
        let mut write = self.sh_command(None, &write_command(path, content.len()))?;

        bounded(self.default_timeout, "Singularity write_file", async {
            if let Some(mkdir) = mkdir.as_mut() {
                let mkdir_output = mkdir.output().await.map_err(|e| {
                    AgentError::Io(format!(
                        "Failed to create parent dir via singularity: {}",
                        e
                    ))
                })?;

                if !mkdir_output.status.success() {
                    let stderr = String::from_utf8_lossy(&mkdir_output.stderr);
                    return Err(AgentError::Io(format!(
                        "Failed to create parent directory '{}': {}",
                        parent_dir, stderr
                    )));
                }
            }

            let output = output_with_stdin(&mut write, content.as_bytes())
                .await
                .map_err(|e| {
                    AgentError::Io(format!("Failed to write file via singularity: {}", e))
                })?;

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
        let mut command = self.sh_command(None, &format!("test -e {}", quote_path(path)))?;

        bounded(self.default_timeout, "Singularity file_exists", async {
            let output = command.output().await.map_err(|e| {
                AgentError::Io(format!("Failed to check file via singularity: {}", e))
            })?;
            Ok(output.status.success())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend whose runtime stand-in runs its last argument, the `sh -c`
    /// command, with a real `/bin/sh` in the returned folder. Standard input
    /// passes through, as with `singularity exec`.
    #[cfg(unix)]
    fn stand_in_backend() -> (tempfile::TempDir, SingularityBackend) {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        std::fs::write(
            &runtime,
            r#"#!/bin/sh
for argument do command=$argument; done
cd "${0%/*}" || exit 90
case $command in
    # Only the first 3 bytes arrive, as when the connection drops.
    *cut-short.txt*) /usr/bin/head -c 3 | /bin/sh -c "$command"; exit ;;
    *stalled*) /bin/sleep 2; : > survived; exit 0 ;;
esac
exec /bin/sh -c "$command"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let backend = SingularityBackend::new(
            Some("image.sif".to_owned()),
            Some(runtime.to_str().unwrap().to_owned()),
            5,
            1 << 20,
        );
        (root, backend)
    }

    #[test]
    fn test_singularity_backend_default() {
        let backend = SingularityBackend::new(Some("ubuntu.sif".to_string()), None, 120, 1_048_576);
        assert_eq!(backend.image_path().unwrap(), "ubuntu.sif");
    }

    #[test]
    fn test_singularity_backend_with_binds() {
        let backend = SingularityBackend::new(
            Some("ubuntu.sif".to_string()),
            Some("apptainer".to_string()),
            120,
            1_048_576,
        )
        .with_bind("/data:/data")
        .with_bind("/home:/home");

        assert!(backend.use_apptainer);
        assert_eq!(backend.binary(), "apptainer");
        assert_eq!(backend.bind_paths.len(), 2);
        // `--` keeps an image that begins with `-` from being read as an option.
        assert_eq!(
            backend.build_exec_args(Some("/w")).unwrap(),
            [
                "exec",
                "--bind",
                "/data:/data",
                "--bind",
                "/home:/home",
                "--pwd",
                "/w",
                "--",
                "ubuntu.sif"
            ]
        );
    }

    #[tokio::test]
    async fn a_missing_runtime_fails_each_operation_with_its_message() {
        let backend = SingularityBackend::new(
            Some("image.sif".to_owned()),
            Some("/nonexistent/hermes-runtime".to_owned()),
            5,
            1 << 20,
        );
        let (command, read, write, exists) = tokio::join!(
            backend.execute_command("true", None, None, false, false),
            backend.read_file("f", None, None),
            backend.write_file("f", "x"),
            backend.file_exists("f"),
        );
        for (prefix, result) in [
            ("Failed to execute singularity command: ", command.map(drop)),
            ("Failed to read file via singularity: ", read.map(drop)),
            ("Failed to write file via singularity: ", write),
            ("Failed to check file via singularity: ", exists.map(drop)),
        ] {
            assert!(
                matches!(&result, Err(AgentError::Io(message)) if message.starts_with(prefix)),
                "{prefix}{result:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cut_write_leaves_the_old_file_whole() {
        use std::os::unix::fs::PermissionsExt;

        let (root, backend) = stand_in_backend();
        let cut = root.path().join("cut-short.txt");
        std::fs::write(&cut, "old").unwrap();
        let failure = backend
            .write_file("cut-short.txt", "new content")
            .await
            .unwrap_err();
        assert!(
            matches!(&failure, AgentError::Io(message) if message == "Failed to write file 'cut-short.txt': only part of the content arrived\n"),
            "{failure}"
        );
        assert_eq!(std::fs::read(&cut).unwrap(), b"old");
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains(".hermes-tmp."))
            .collect();
        assert!(left.is_empty(), "{left:?}");

        // A replaced file keeps its mode.
        let script = root.path().join("script.sh");
        std::fs::write(&script, "old").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o751)).unwrap();
        backend.write_file("script.sh", "new").await.unwrap();
        assert_eq!(std::fs::read(&script).unwrap(), b"new");
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o751);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn each_operation_stops_at_the_timeout_and_kills_the_runtime() {
        let (root, backend) = stand_in_backend();
        let backend = SingularityBackend {
            default_timeout: 1,
            ..backend
        };
        let (command, read, write, write_in_folder, exists) = tokio::join!(
            backend.execute_command("stalled", None, None, false, false),
            backend.read_file("stalled.txt", None, None),
            backend.write_file("stalled.txt", "x"),
            backend.write_file("stalled/x.txt", "x"),
            backend.file_exists("stalled.txt"),
        );
        for (what, result) in [
            ("Singularity command", command.map(drop)),
            ("Singularity read_file", read.map(drop)),
            ("Singularity write_file", write),
            ("Singularity write_file", write_in_folder),
            ("Singularity file_exists", exists.map(drop)),
        ] {
            assert!(
                matches!(&result, Err(AgentError::Timeout(message)) if *message == format!("{what} timed out after 1 seconds")),
                "{what}: {result:?}"
            );
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(!root.path().join("survived").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_characters_in_a_path_stay_one_argument() {
        let (root, backend) = stand_in_backend();
        std::fs::write(root.path().join("a;b"), "").unwrap();
        let exists = backend.file_exists("a;>pwned").await.unwrap();
        assert!(
            !root.path().join("pwned").exists(),
            "`a;>pwned` ran a redirection"
        );
        assert!(!exists);
        assert!(backend.file_exists("a;b").await.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_file_sends_content_byte_for_byte() {
        let (root, backend) = stand_in_backend();
        for (path, content) in [
            ("marker.txt", "x\nHERMES_EOF\ntouch pwned"),
            ("apostrophe.txt", "it's"),
            ("empty.txt", ""),
            ("newline.txt", "line\n"),
            ("dir (1);x/it's & more.txt", "nested"),
            ("-d/option.txt", "not an option"),
        ] {
            let written = backend.write_file(path, content).await;
            assert!(
                !root.path().join("pwned").exists(),
                "{path}: a content line ran as a command"
            );
            written.unwrap();
            assert_eq!(
                std::fs::read(root.path().join(path)).unwrap(),
                content.as_bytes(),
                "{path}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_returns_the_requested_lines() {
        let (root, backend) = stand_in_backend();
        for path in ["lines.txt", "-n;touch pwned"] {
            std::fs::write(root.path().join(path), "a\nb\nc\n").unwrap();
            for (offset, limit, expected) in [
                (None, None, "a\nb\nc\n"),
                (Some(1), None, "b\nc\n"),
                (None, Some(2), "a\nb\n"),
                (Some(1), Some(1), "b\n"),
                (None, Some(0), ""),
            ] {
                assert_eq!(
                    backend.read_file(path, offset, limit).await.unwrap(),
                    expected,
                    "{path} {offset:?} {limit:?}"
                );
            }
        }
        assert!(!root.path().join("pwned").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn singularity_reports_failed_parent_directory_creation() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let binary = fixture.path().join("singularity");
        std::fs::write(
            &binary,
            r#"#!/bin/sh
for argument in "$@"; do
    if [ "$argument" = 'mkdir -p /work' ]; then
        printf 'directory unavailable' >&2
        exit 1
    fi
done
exit 2
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let backend = SingularityBackend::new(
            Some("fixture.sif".to_string()),
            Some(binary.into_os_string().into_string().unwrap()),
            5,
            1024,
        );

        let result = backend.write_file("/work/notes.txt", "fixture").await;
        assert!(matches!(
            result,
            Err(AgentError::Io(message))
                if message == "Failed to create parent directory '/work': directory unavailable"
        ));

        let missing = SingularityBackend::new(
            Some("fixture.sif".to_string()),
            Some(
                fixture
                    .path()
                    .join("missing-singularity")
                    .into_os_string()
                    .into_string()
                    .unwrap(),
            ),
            5,
            1024,
        );
        let spawn_err = missing.write_file("/work/notes.txt", "fixture").await;
        assert!(matches!(
            spawn_err,
            Err(AgentError::Io(message))
                if message.starts_with("Failed to create parent dir via singularity:")
        ));
    }
}
