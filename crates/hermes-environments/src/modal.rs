//! Modal terminal backend – executes commands via the Modal API.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Method, RequestBuilder, StatusCode};

use crate::modal_http::{
    self, build_request, parse_json, read_error_body, send_request, ModalHttpClient,
    ModalRequestSpec, MODAL_API_ROOT,
};
use hermes_core::{AgentError, CommandOutput, TerminalBackend};

/// GPU environment selection for Modal backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuType {
    /// No GPU – CPU only.
    None,
    /// NVIDIA T4 GPU.
    T4,
    /// NVIDIA A10G GPU.
    A10G,
    /// NVIDIA A100 GPU.
    A100,
    /// NVIDIA H100 GPU.
    H100,
}

impl std::fmt::Display for GpuType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GpuType::None => write!(f, "cpu"),
            GpuType::T4 => write!(f, "T4"),
            GpuType::A10G => write!(f, "A10G"),
            GpuType::A100 => write!(f, "A100"),
            GpuType::H100 => write!(f, "H100"),
        }
    }
}

/// A [`TerminalBackend`] that runs commands on Modal via its REST API.
pub struct ModalBackend {
    /// Modal API root URL.
    api_root: String,
    /// Modal app name.
    app_name: Option<String>,
    /// API token for Modal authentication.
    api_token: Option<String>,
    /// GPU type for the environment.
    gpu: GpuType,
    /// Default timeout in seconds.
    default_timeout: u64,
    /// Maximum output size in bytes.
    max_output_size: usize,
    /// HTTP client.
    client: ModalHttpClient,
    #[cfg(test)]
    test_request_timeout: Option<Duration>,
}

impl ModalBackend {
    /// Create a new Modal backend.
    ///
    /// - `app_name`: If None, falls back to `MODAL_APP_NAME` env var or "hermes-agent".
    /// - `api_token`: If None, falls back to `MODAL_API_TOKEN` env var.
    pub fn new(
        app_name: Option<String>,
        api_token: Option<String>,
        default_timeout: u64,
        max_output_size: usize,
    ) -> Self {
        let api_token = api_token.or_else(|| std::env::var("MODAL_API_TOKEN").ok());

        Self {
            api_root: MODAL_API_ROOT.to_string(),
            app_name,
            api_token,
            gpu: GpuType::None,
            default_timeout,
            max_output_size,
            client: ModalHttpClient::new(),
            #[cfg(test)]
            test_request_timeout: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_api_root_for_test(mut self, root: impl Into<String>) -> Self {
        self.api_root = root.into();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_request_timeout_for_test(mut self, timeout: Duration) -> Self {
        self.test_request_timeout = Some(timeout);
        self
    }

    /// Set the GPU type for this backend.
    pub fn with_gpu(mut self, gpu: GpuType) -> Self {
        self.gpu = gpu;
        self
    }

    /// Get the app name, falling back to a default.
    fn app_name(&self) -> String {
        self.app_name
            .clone()
            .or_else(|| std::env::var("MODAL_APP_NAME").ok())
            .unwrap_or_else(|| "hermes-agent".to_string())
    }

    fn effective_timeout(&self, base_secs: u64) -> Duration {
        #[cfg(test)]
        if let Some(timeout) = self.test_request_timeout {
            return timeout;
        }
        modal_http::request_timeout(base_secs)
    }

    /// Build a validated, authenticated request builder.
    fn request(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<RequestBuilder, AgentError> {
        let spec = ModalRequestSpec {
            method,
            root: &self.api_root,
            segments,
            query,
            bearer: self.api_token.as_deref(),
            timeout,
        };
        build_request(&self.client, &spec)
    }

    fn truncate_output(&self, s: String) -> String {
        if s.len() > self.max_output_size {
            s[..s.floor_char_boundary(self.max_output_size)].to_string()
        } else {
            s
        }
    }
}

/// Request body for executing a command via Modal.
#[derive(serde::Serialize)]
struct ModalExecuteRequest {
    command: String,
    app_name: String,
    gpu: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    workdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<u64>,
}

/// Response body from Modal command execution.
#[derive(serde::Deserialize)]
struct ModalExecuteResponse {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

/// Response body for file operations.
#[derive(serde::Deserialize)]
struct ModalFileResponse {
    content: Option<String>,
    exists: Option<bool>,
}

#[async_trait]
impl TerminalBackend for ModalBackend {
    async fn execute_command(
        &self,
        command: &str,
        timeout: Option<u64>,
        workdir: Option<&str>,
        _background: bool,
        _pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        let timeout_secs = timeout.unwrap_or(self.default_timeout);
        let body = ModalExecuteRequest {
            command: command.to_string(),
            app_name: self.app_name(),
            gpu: self.gpu.to_string(),
            workdir: workdir.map(|s| s.to_string()),
            timeout: Some(timeout_secs),
        };
        let req = self
            .request(
                Method::POST,
                &["v1", "execute"],
                &[],
                self.effective_timeout(timeout_secs),
            )?
            .json(&body);
        let resp = send_request(req, "Modal API request").await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = read_error_body(resp, "Modal API request").await?;
            return Err(AgentError::Io(format!(
                "Modal API returned status {status}: {text}"
            )));
        }

        let data: ModalExecuteResponse = parse_json(resp, "Modal execute response").await?;

        Ok(CommandOutput {
            exit_code: data.exit_code,
            stdout: self.truncate_output(data.stdout),
            stderr: self.truncate_output(data.stderr),
        })
    }

    async fn read_file(
        &self,
        path: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, AgentError> {
        let app_name = self.app_name();
        let offset = offset.unwrap_or(0).to_string();
        let limit = limit.unwrap_or(0).to_string();
        let req = self.request(
            Method::GET,
            &["v1", "file"],
            &[
                ("app_name", app_name.as_str()),
                ("path", path),
                ("offset", offset.as_str()),
                ("limit", limit.as_str()),
            ],
            self.effective_timeout(self.default_timeout),
        )?;
        let resp = send_request(req, "Modal read_file request").await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = read_error_body(resp, "Modal read_file request").await?;
            return Err(AgentError::Io(format!(
                "Modal read_file returned status {status}: {text}"
            )));
        }

        let data: ModalFileResponse = parse_json(resp, "Modal read_file response").await?;

        Ok(data.content.unwrap_or_default())
    }

    async fn write_file(&self, path: &str, content: &str) -> Result<(), AgentError> {
        let app_name = self.app_name();
        let req = self
            .request(
                Method::PUT,
                &["v1", "file"],
                &[("app_name", app_name.as_str()), ("path", path)],
                self.effective_timeout(self.default_timeout),
            )?
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({ "content": content }));
        let resp = send_request(req, "Modal write_file request").await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = read_error_body(resp, "Modal write_file request").await?;
            return Err(AgentError::Io(format!(
                "Modal write_file returned status {status}: {text}"
            )));
        }

        Ok(())
    }

    async fn file_exists(&self, path: &str) -> Result<bool, AgentError> {
        let app_name = self.app_name();
        let req = self.request(
            Method::GET,
            &["v1", "file", "exists"],
            &[("app_name", app_name.as_str()), ("path", path)],
            self.effective_timeout(self.default_timeout),
        )?;
        let resp = send_request(req, "Modal file_exists request").await?;

        if !resp.status().is_success() {
            if resp.status() == StatusCode::NOT_FOUND {
                return Ok(false);
            }
            let status = resp.status();
            let text = read_error_body(resp, "Modal file_exists request").await?;
            return Err(AgentError::Io(format!(
                "Modal file_exists returned status {status}: {text}"
            )));
        }

        let data: ModalFileResponse = parse_json(resp, "Modal file_exists response").await?;

        Ok(data.exists.unwrap_or(false))
    }
}
