//! Compute Engine metadata probing/fetching and bounded `gcloud` project lookup.

use std::time::Duration;

use hermes_core::subprocess::CommandNoWindowExt;
use reqwest::StatusCode;
use tokio::io::AsyncReadExt;

use super::http_client::{
    attempt_deadline, build_client, compute_deadline, send_bounded_response, send_headers_only,
    sleep_bounded_backoff, BoundedHttpError, VertexHttpPolicy,
};
use super::validate::{
    check_metadata_mtls_mode, raw_env_value, trimmed_env_value, validate_metadata_host_authority,
    validate_metadata_ip_authority, validate_project_id, ValidatedEndpoint,
};
use super::EnvLookup;

const METADATA_DEFAULT_HOST: &str = "metadata.google.internal";
const METADATA_DEFAULT_IP: &str = "169.254.169.254";
const METADATA_FLAVOR_HEADER: &str = "metadata-flavor";
const METADATA_FLAVOR_VALUE: &str = "Google";
const METADATA_GET_ATTEMPTS: u32 = 5;
const MIN_METADATA_TIMEOUT_SECS: u64 = 1;
const MAX_METADATA_TIMEOUT_SECS: u64 = 30;
const MIN_METADATA_DETECT_RETRIES: u32 = 1;
const MAX_METADATA_DETECT_RETRIES: u32 = 5;
const MAX_GCLOUD_STDOUT_BYTES: usize = 4096;
const GCLOUD_REAP_TIMEOUT: Duration = Duration::from_millis(250);
const RETRYABLE_STATUS_CODES: [u16; 5] = [500, 503, 504, 408, 429];
const GCE_PRODUCT_NAME_FILE: &str = "/sys/class/dmi/id/product_name";

pub(super) fn gcloud_program(is_windows: bool) -> &'static str {
    if is_windows {
        "gcloud.cmd"
    } else {
        "gcloud"
    }
}

pub(super) async fn gcloud_config_project(timeout: Duration) -> Option<String> {
    gcloud_config_project_with(
        gcloud_program(cfg!(windows)),
        &["config", "get", "project"],
        timeout,
    )
    .await
}

fn strip_line_terminator(raw: &str) -> &str {
    raw.strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw)
}

async fn kill_and_reap_bounded(child: &mut tokio::process::Child) {
    let _ = tokio::time::timeout(GCLOUD_REAP_TIMEOUT, async {
        let _ = child.start_kill();
        let _ = child.wait().await;
    })
    .await;
}

pub(super) async fn gcloud_config_project_with(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args);
    gcloud_config_project_cmd(cmd, timeout).await
}

pub(super) fn spawn_gcloud_child(
    cmd: &mut tokio::process::Command,
) -> Option<(tokio::process::Child, tokio::process::ChildStdout)> {
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .suppress_windows_console()
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    Some((child, stdout))
}

pub(super) async fn await_gcloud_project_until(
    mut child: tokio::process::Child,
    mut stdout: tokio::process::ChildStdout,
    deadline: tokio::time::Instant,
) -> Option<String> {
    let mut raw = Vec::new();
    let wait_res = tokio::time::timeout_at(deadline, async {
        let mut reader = (&mut stdout).take((MAX_GCLOUD_STDOUT_BYTES + 1) as u64);
        reader.read_to_end(&mut raw).await.ok()?;
        if raw.len() > MAX_GCLOUD_STDOUT_BYTES {
            return None;
        }
        child.wait().await.ok()
    })
    .await;
    let Some(status) = wait_res.ok().flatten() else {
        drop(stdout);
        kill_and_reap_bounded(&mut child).await;
        return None;
    };
    if !status.success() {
        return None;
    }
    let text = std::str::from_utf8(&raw).ok()?;
    let project = strip_line_terminator(text);
    validate_project_id(project)
        .ok()
        .map(|()| project.to_string())
}

pub(super) async fn gcloud_config_project_cmd(
    mut cmd: tokio::process::Command,
    timeout: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now().checked_add(timeout)?;
    let (child, stdout) = spawn_gcloud_child(&mut cmd)?;
    await_gcloud_project_until(child, stdout, deadline).await
}

pub(super) fn resolved_metadata_root(env: &EnvLookup) -> Result<ValidatedEndpoint, String> {
    if let Some(host) = raw_env_value(env, "GCE_METADATA_HOST") {
        return validate_metadata_host_authority(&host, "GCE_METADATA_HOST");
    }
    if let Some(root) = raw_env_value(env, "GCE_METADATA_ROOT") {
        return validate_metadata_host_authority(&root, "GCE_METADATA_ROOT");
    }
    validate_metadata_host_authority(METADATA_DEFAULT_HOST, "GCE_METADATA_HOST")
}

pub(super) fn metadata_timeout(env: &EnvLookup) -> Duration {
    let secs = trimmed_env_value(env, "GCE_METADATA_TIMEOUT")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(3)
        .clamp(MIN_METADATA_TIMEOUT_SECS, MAX_METADATA_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

pub(super) fn resolved_metadata_probe(env: &EnvLookup) -> Result<(ValidatedEndpoint, u32), String> {
    let probe = match raw_env_value(env, "GCE_METADATA_IP") {
        Some(raw) => validate_metadata_ip_authority(&raw)?,
        None => validate_metadata_ip_authority(METADATA_DEFAULT_IP)?,
    };
    let attempts = trimmed_env_value(env, "GCE_METADATA_DETECT_RETRIES")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(3)
        .clamp(MIN_METADATA_DETECT_RETRIES, MAX_METADATA_DETECT_RETRIES);
    Ok((probe, attempts))
}

#[tracing::instrument(skip_all)]
pub(super) async fn metadata_server_available(
    env: &EnvLookup,
    policy: &VertexHttpPolicy,
) -> Result<Option<ValidatedEndpoint>, String> {
    if env("NO_GCE_CHECK").as_deref() == Some("true") {
        return Ok(None);
    }
    check_metadata_mtls_mode(env)?;
    let root = resolved_metadata_root(env)?;
    let (probe_endpoint, attempts) = resolved_metadata_probe(env)?;
    let per_attempt = metadata_timeout(env);
    let total = per_attempt
        .saturating_mul(attempts)
        .min(policy.metadata_detect_cap);
    let deadline = compute_deadline(total)?;
    let client = build_client(&probe_endpoint, true, policy, deadline)?;
    for attempt in 1..=attempts {
        let step_deadline = attempt_deadline(deadline, per_attempt);
        let req = client
            .get(probe_endpoint.url.clone())
            .header(METADATA_FLAVOR_HEADER, METADATA_FLAVOR_VALUE);
        match send_headers_only(req, policy, step_deadline).await {
            Ok((status, headers)) => {
                let flavor_ok = headers
                    .get(METADATA_FLAVOR_HEADER)
                    .and_then(|value| value.to_str().ok())
                    == Some(METADATA_FLAVOR_VALUE);
                return Ok((status == StatusCode::OK && flavor_ok).then_some(root));
            }
            Err(_) => {
                tracing::debug!(
                    "Compute Engine metadata server unavailable on attempt {attempt} of {attempts}"
                );
                if attempt >= attempts || !sleep_bounded_backoff(attempt, policy, deadline).await {
                    break;
                }
            }
        }
    }
    Ok(is_gce_product_name(policy).then_some(root))
}

fn is_gce_product_name(#[allow(unused_variables)] policy: &VertexHttpPolicy) -> bool {
    #[cfg(test)]
    if let Some(flag) = policy.gce_product_name_override {
        return flag;
    }
    gce_product_name()
}

pub(super) fn gce_product_name() -> bool {
    cfg!(target_os = "linux")
        && std::fs::read_to_string(GCE_PRODUCT_NAME_FILE)
            .is_ok_and(|name| name.trim().starts_with("Google"))
}

pub(super) async fn metadata_project_id(
    root: &ValidatedEndpoint,
    timeout: Duration,
    policy: &VertexHttpPolicy,
) -> Option<String> {
    let mut endpoint = root.clone();
    endpoint
        .url
        .set_path("/computeMetadata/v1/project/project-id");
    match metadata_get(&endpoint, timeout, policy).await {
        Ok((StatusCode::OK, text)) => {
            let project = strip_line_terminator(&text);
            validate_project_id(project)
                .ok()
                .map(|()| project.to_string())
        }
        _ => None,
    }
}

enum MetadataAttempt {
    Done(Result<(StatusCode, String), String>),
    Retry(String),
}

fn classify_metadata_attempt(
    result: Result<super::http_client::BoundedHttpResponse, BoundedHttpError>,
) -> MetadataAttempt {
    match result {
        Ok(resp) if !RETRYABLE_STATUS_CODES.contains(&resp.status.as_u16()) => {
            MetadataAttempt::Done(finish_metadata_response(
                resp.status,
                &resp.headers,
                resp.body,
            ))
        }
        Ok(resp) => MetadataAttempt::Retry(format!("HTTP {}", resp.status.as_u16())),
        Err(BoundedHttpError::BodyTooLarge) => MetadataAttempt::Done(Err(
            "the Compute Engine metadata response exceeded size limit".to_string(),
        )),
        Err(BoundedHttpError::BodyRead) => MetadataAttempt::Done(Err(
            "could not read the Compute Engine metadata response".to_string(),
        )),
        Err(BoundedHttpError::TimedOut) => MetadataAttempt::Retry("timed out".to_string()),
        Err(BoundedHttpError::Transport) => MetadataAttempt::Retry("transport error".to_string()),
    }
}

#[tracing::instrument(skip_all)]
pub(super) async fn metadata_get(
    endpoint: &ValidatedEndpoint,
    timeout: Duration,
    policy: &VertexHttpPolicy,
) -> Result<(StatusCode, String), String> {
    let total = timeout
        .saturating_mul(METADATA_GET_ATTEMPTS)
        .min(policy.metadata_get_cap);
    let deadline = compute_deadline(total)?;
    let client = build_client(endpoint, true, policy, deadline)?;
    let mut attempt = 1;
    loop {
        let step_deadline = attempt_deadline(deadline, timeout);
        let req = client
            .get(endpoint.url.clone())
            .header(METADATA_FLAVOR_HEADER, METADATA_FLAVOR_VALUE);
        let retry_reason = match classify_metadata_attempt(
            send_bounded_response(req, policy.max_metadata_bytes, policy, step_deadline).await,
        ) {
            MetadataAttempt::Done(outcome) => return outcome,
            MetadataAttempt::Retry(reason) => reason,
        };
        if attempt >= METADATA_GET_ATTEMPTS
            || !sleep_bounded_backoff(attempt, policy, deadline).await
        {
            return Err(format!(
                "the Compute Engine metadata server is unavailable ({retry_reason})"
            ));
        }
        attempt += 1;
    }
}

fn finish_metadata_response(
    status: StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: Vec<u8>,
) -> Result<(StatusCode, String), String> {
    if status == StatusCode::OK
        && headers
            .get(METADATA_FLAVOR_HEADER)
            .and_then(|value| value.to_str().ok())
            != Some(METADATA_FLAVOR_VALUE)
    {
        return Err(
            "the Compute Engine metadata response omitted Metadata-Flavor: Google".to_string(),
        );
    }
    let text = String::from_utf8(body)
        .map_err(|_| "could not read the Compute Engine metadata response".to_string())?;
    Ok((status, text))
}
