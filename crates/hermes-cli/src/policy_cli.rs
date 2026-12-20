//! CLI inspection and validation for machine-level managed policy (`T3C-3` / PR 03).
//!
//! Exposes `reformed policy [status | effective | validate --file <path>] [--json]`
//! backed directly by `hermes_config::managed_policy` with fail-closed semantics.

use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};

use hermes_config::managed_policy::{
    apply_managed_policy, default_managed_policy_path, is_provider_allowed,
    load_managed_policy_with, parse_managed_policy_json, remote_access_allowed, telemetry_allowed,
    ManagedPolicy, ManagedPolicyError, PolicyFs, SystemPolicyFs, MAX_POLICY_BYTES,
};
use hermes_core::authority::{
    ApprovalPolicy, ExecutionAttendance, ExecutionAuthority, ExecutionOrigin, NetworkPolicy,
    PermissionMode, PrincipalId, PrincipalKind, ProfileId,
};
use hermes_core::AgentError;
use serde::Serialize;

#[cfg(test)]
#[path = "policy_cli_tests.rs"]
mod tests;

/// Options accepted by `reformed policy`.
#[derive(Debug, Clone, Default)]
pub struct PolicyCliOptions {
    /// Action: `status` (default when `None`), `effective`, or `validate`.
    pub action: Option<String>,
    /// Literal policy file path for `validate --file <path>`.
    pub file: Option<PathBuf>,
    /// Optional requested permission mode for `effective --mode <mode>` (defaults to `full_access`).
    pub mode: Option<String>,
    /// Optional provider name (from global `--provider`) to check in `effective`.
    pub provider: Option<String>,
    /// Emit machine-readable JSON.
    pub json: bool,
}

/// Structured output emitted by `reformed policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PolicyCliReport {
    pub action: String,
    pub path: String,
    /// Whether a machine-level managed policy is active (`None` for standalone `validate`).
    pub active: Option<bool>,
    /// Whether the validated candidate file conforms to the managed policy schema (`Some(true)` for `validate`).
    pub schema_valid: Option<bool>,
    pub schema_version: Option<u32>,
    pub max_permission_mode: Option<PermissionMode>,
    pub effective_permission_mode: Option<PermissionMode>,
    pub allowed_providers: Option<Vec<String>>,
    pub provider_checked: Option<String>,
    pub provider_allowed: Option<bool>,
    pub remote_access_allowed: Option<bool>,
    pub telemetry_allowed: Option<bool>,
}

/// Runs `reformed policy` against the OS-trusted managed policy path (or candidate file) and prints output.
pub fn handle_cli_policy(options: PolicyCliOptions) -> Result<(), AgentError> {
    let is_validate = options
        .action
        .as_deref()
        .is_some_and(|a| a.trim() == "validate");
    let default_path = if is_validate {
        PathBuf::new()
    } else {
        default_managed_policy_path().map_err(|err| AgentError::Config(err.to_string()))?
    };
    let rendered =
        render_policy_cli(&options, &default_path, &SystemPolicyFs).map_err(AgentError::Config)?;
    println!("{rendered}");
    Ok(())
}

/// Evaluates `reformed policy` using an injectable [`PolicyFs`] and renders either JSON or text.
pub fn render_policy_cli(
    options: &PolicyCliOptions,
    default_path: &Path,
    fs: &dyn PolicyFs,
) -> Result<String, String> {
    let report = evaluate_policy_cli(options, default_path, fs)?;
    if options.json {
        Ok(serde_json::to_string_pretty(&report)
            .expect("PolicyCliReport JSON serialisation is infallible"))
    } else {
        Ok(format_policy_report(&report))
    }
}

/// Evaluates `reformed policy` into a typed [`PolicyCliReport`] without printing.
pub fn evaluate_policy_cli(
    options: &PolicyCliOptions,
    default_path: &Path,
    fs: &dyn PolicyFs,
) -> Result<PolicyCliReport, String> {
    let action = match options.action.as_deref() {
        None => "status",
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(
                    "policy action cannot be empty; expected status, effective or validate"
                        .to_owned(),
                );
            }
            trimmed
        }
    };

    match action {
        "status" => {
            reject_inapplicable_flags(
                "status",
                options.file.is_some(),
                options.mode.is_some(),
                options.provider.is_some(),
            )?;
            let policy = load_managed_policy_with(default_path, fs).map_err(|e| e.to_string())?;
            Ok(build_status_report(default_path, policy.as_ref()))
        }
        "effective" => {
            reject_inapplicable_flags("effective", options.file.is_some(), false, false)?;
            let requested = match options.mode.as_deref() {
                Some(raw) => PermissionMode::parse(raw).ok_or_else(|| {
                    format!(
                        "invalid permission mode '{raw}'; expected supervised, auto_accept_edits, auto or full_access"
                    )
                })?,
                None => PermissionMode::FullAccess,
            };
            let provider = match options.provider.as_deref() {
                Some(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Err("--provider cannot be empty".to_owned());
                    }
                    Some(trimmed)
                }
                None => None,
            };
            let policy = load_managed_policy_with(default_path, fs).map_err(|e| e.to_string())?;
            Ok(build_effective_report(
                default_path,
                policy.as_ref(),
                requested,
                provider,
            ))
        }
        "validate" => {
            reject_inapplicable_flags(
                "validate",
                false,
                options.mode.is_some(),
                options.provider.is_some(),
            )?;
            let path = options
                .file
                .as_deref()
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| "policy validate requires --file <path>".to_owned())?;
            let policy = validate_policy_file(path).map_err(|e| e.to_string())?;
            Ok(build_validate_report(path, &policy))
        }
        other => Err(format!(
            "unknown policy action '{other}'; expected status, effective or validate"
        )),
    }
}

fn reject_inapplicable_flags(
    action: &str,
    has_file: bool,
    has_mode: bool,
    has_provider: bool,
) -> Result<(), String> {
    if has_file {
        return Err(format!("--file is not valid with 'policy {action}'"));
    }
    if has_mode {
        return Err(format!("--mode is not valid with 'policy {action}'"));
    }
    if has_provider {
        return Err(format!("--provider is not valid with 'policy {action}'"));
    }
    Ok(())
}

fn build_status_report(path: &Path, policy: Option<&ManagedPolicy>) -> PolicyCliReport {
    PolicyCliReport {
        action: "status".to_owned(),
        path: path.display().to_string(),
        active: Some(policy.is_some()),
        schema_valid: None,
        schema_version: policy.map(|p| p.schema_version),
        max_permission_mode: policy.and_then(|p| p.limits.max_permission_mode),
        effective_permission_mode: None,
        allowed_providers: policy.and_then(|p| p.limits.allowed_providers.clone()),
        provider_checked: None,
        provider_allowed: None,
        remote_access_allowed: policy.map(|p| remote_access_allowed(Some(p), true)),
        telemetry_allowed: policy.map(|p| telemetry_allowed(Some(p), true)),
    }
}

fn build_effective_report(
    path: &Path,
    policy: Option<&ManagedPolicy>,
    requested_mode: PermissionMode,
    provider: Option<&str>,
) -> PolicyCliReport {
    let authority = ExecutionAuthority::try_new_with_permissions(
        ExecutionOrigin::Cli,
        PrincipalId::opaque(PrincipalKind::Cli, "policy-cli"),
        ProfileId::default_profile(),
        ExecutionAttendance::Interactive,
        ApprovalPolicy::Strict,
        NetworkPolicy::Full,
        hermes_core::authority::PermissionEnvelope::from_mode(requested_mode),
    )
    .expect("interactive CLI authority with explicit permission mode is valid");
    let effective = match policy {
        Some(p) => apply_managed_policy(&authority, p),
        None => authority,
    };
    let provider_checked = provider.map(str::to_owned);
    let provider_allowed = provider.map(|name| is_provider_allowed(policy, name));

    PolicyCliReport {
        action: "effective".to_owned(),
        path: path.display().to_string(),
        active: Some(policy.is_some()),
        schema_valid: None,
        schema_version: policy.map(|p| p.schema_version),
        max_permission_mode: policy.and_then(|p| p.limits.max_permission_mode),
        effective_permission_mode: Some(effective.permission_envelope().effective_mode()),
        allowed_providers: policy.and_then(|p| p.limits.allowed_providers.clone()),
        provider_checked,
        provider_allowed,
        remote_access_allowed: Some(remote_access_allowed(policy, true)),
        telemetry_allowed: Some(telemetry_allowed(policy, true)),
    }
}

fn build_validate_report(path: &Path, policy: &ManagedPolicy) -> PolicyCliReport {
    PolicyCliReport {
        action: "validate".to_owned(),
        path: path.display().to_string(),
        active: None,
        schema_valid: Some(true),
        schema_version: Some(policy.schema_version),
        max_permission_mode: policy.limits.max_permission_mode,
        effective_permission_mode: None,
        allowed_providers: policy.limits.allowed_providers.clone(),
        provider_checked: None,
        provider_allowed: None,
        remote_access_allowed: Some(remote_access_allowed(Some(policy), true)),
        telemetry_allowed: Some(telemetry_allowed(Some(policy), true)),
    }
}

/// Opens `path` without following symlinks/reparse points and without blocking on FIFOs,
/// verifies the opened handle is a regular file (TOCTOU-safe), and reads up to `MAX_POLICY_BYTES + 1`.
#[cfg(unix)]
fn read_regular_policy_bytes(path: &Path) -> Result<Vec<u8>, ManagedPolicyError> {
    use std::os::unix::fs::OpenOptionsExt;

    let unreadable =
        |err: std::io::Error| ManagedPolicyError::Unreadable(format!("{}: {err}", path.display()));
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                ManagedPolicyError::UnsafeFileType(format!("{} is a symlink", path.display()))
            } else {
                unreadable(err)
            }
        })?;
    let meta = file.metadata().map_err(unreadable)?;
    if !meta.file_type().is_file() {
        return Err(ManagedPolicyError::UnsafeFileType(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut buf = Vec::new();
    file.take(MAX_POLICY_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(unreadable)?;
    Ok(buf)
}

/// Opens `path` without following reparse points, verifies the opened handle is a regular file,
/// and reads up to `MAX_POLICY_BYTES + 1`.
#[cfg(windows)]
fn read_regular_policy_bytes(path: &Path) -> Result<Vec<u8>, ManagedPolicyError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let unreadable =
        |err: std::io::Error| ManagedPolicyError::Unreadable(format!("{}: {err}", path.display()));
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(unreadable)?;
    let meta = file.metadata().map_err(unreadable)?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !meta.file_type().is_file() {
        return Err(ManagedPolicyError::UnsafeFileType(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut buf = Vec::new();
    file.take(MAX_POLICY_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(unreadable)?;
    Ok(buf)
}

/// Reads up to [`MAX_POLICY_BYTES`] from a regular file at `path` and validates its JSON schema fail-closed.
pub fn validate_policy_file(path: &Path) -> Result<ManagedPolicy, ManagedPolicyError> {
    let buf = read_regular_policy_bytes(path)?;
    if buf.len() as u64 > MAX_POLICY_BYTES {
        return Err(ManagedPolicyError::TooLarge {
            bytes: buf.len() as u64,
            limit: MAX_POLICY_BYTES,
        });
    }
    let raw = String::from_utf8(buf)
        .map_err(|_| ManagedPolicyError::InvalidJson("policy file is not valid UTF-8".into()))?;
    parse_managed_policy_json(&raw)
}

fn format_policy_report(report: &PolicyCliReport) -> String {
    let mut lines = vec![
        format!("Policy action: {}", report.action),
        format!("Policy path: {}", report.path),
    ];
    if let Some(active) = report.active {
        lines.push(format!(
            "Managed policy: {}",
            if active { "active" } else { "absent" }
        ));
    }
    if let Some(valid) = report.schema_valid {
        lines.push(format!("Schema valid: {valid}"));
    }
    if let Some(version) = report.schema_version {
        lines.push(format!("Schema version: {version}"));
    }
    if let Some(max_mode) = report.max_permission_mode {
        lines.push(format!("Max permission mode: {max_mode:?}"));
    }
    if let Some(eff_mode) = report.effective_permission_mode {
        lines.push(format!("Effective permission mode: {eff_mode:?}"));
    }
    if let Some(ref providers) = report.allowed_providers {
        lines.push(format!("Allowed providers: {}", providers.join(", ")));
    }
    if let (Some(ref name), Some(allowed)) = (&report.provider_checked, report.provider_allowed) {
        lines.push(format!(
            "Provider '{name}': {}",
            if allowed { "allowed" } else { "denied" }
        ));
    }
    if let Some(remote) = report.remote_access_allowed {
        lines.push(format!("Remote access allowed: {remote}"));
    }
    if let Some(telemetry) = report.telemetry_allowed {
        lines.push(format!("Telemetry allowed: {telemetry}"));
    }
    lines.join("\n")
}
