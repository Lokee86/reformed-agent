//! Raw pre-trim validation for Vertex project/region, metadata authorities, and OAuth endpoints.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::Value;
use url::{Host, Url};

use super::{EnvLookup, VERTEX_DEFAULT_REGION};

const MAX_PROJECT_ID_LEN: usize = 128;
const METADATA_LINK_LOCAL_IP: Ipv4Addr = Ipv4Addr::new(169, 254, 169, 254);
const MAX_CACHED_TOKEN_TTL_SECS: u64 = 24 * 60 * 60;
const KNOWN_OAUTH_ERROR_CODES: [&str; 10] = [
    "invalid_request",
    "invalid_client",
    "invalid_grant",
    "unauthorized_client",
    "unsupported_grant_type",
    "invalid_scope",
    "access_denied",
    "server_error",
    "temporarily_unavailable",
    "internal_failure",
];

/// Short-lived OAuth2 access token. `expires_at` is `None` when the token
/// endpoint omitted `expires_in` or supplied an overflowing/non-positive TTL;
/// such tokens are never cached for reuse across calls.
pub(super) struct AccessToken {
    pub(super) value: String,
    pub(super) expires_at: Option<Instant>,
}

#[derive(Clone)]
pub(super) struct ValidatedEndpoint {
    pub(super) url: Url,
    pub(super) is_loopback: bool,
    pub(super) is_localhost_domain: bool,
    pub(super) port: u16,
}

pub(super) fn raw_env_value(env: &EnvLookup, key: &str) -> Option<String> {
    env(key).filter(|value| !value.is_empty())
}

pub(super) fn trimmed_env_value(env: &EnvLookup, key: &str) -> Option<String> {
    env(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(super) fn validate_region(region: &str) -> Result<(), String> {
    if region.is_empty()
        || region.len() > 63 - "-aiplatform".len()
        || region.starts_with('-')
        || region.ends_with('-')
        || !region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err("invalid Vertex region; expected a Google Cloud location name".to_string());
    }
    Ok(())
}

pub(super) fn validate_project_id(project_id: &str) -> Result<(), String> {
    if project_id.is_empty()
        || project_id.len() > MAX_PROJECT_ID_LEN
        || matches!(project_id, "." | "..")
        || project_id.contains("..")
        || project_id.starts_with(['.', ':'])
        || project_id.ends_with(['.', ':'])
        || !project_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b':'))
    {
        return Err("invalid Vertex project ID or project number".to_string());
    }
    Ok(())
}

pub(super) fn build_vertex_base_url(project_id: &str, region: &str) -> Result<String, String> {
    let origin = if region == VERTEX_DEFAULT_REGION {
        "https://aiplatform.googleapis.com".to_string()
    } else {
        format!("https://{region}-aiplatform.googleapis.com")
    };
    build_base_url_for_origin(&origin, project_id, region)
}

pub(super) fn build_base_url_for_origin(
    origin: &str,
    project_id: &str,
    region: &str,
) -> Result<String, String> {
    validate_region(region)?;
    validate_project_id(project_id)?;
    Ok(format!(
        "{origin}/v1beta1/projects/{project_id}/locations/{region}/endpoints/openapi"
    ))
}

fn validate_raw_port(port_str: &str, label: &str) -> Result<u16, String> {
    if port_str.is_empty()
        || port_str.starts_with('0')
        || !port_str.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("invalid {label} authority"));
    }
    port_str
        .parse::<u16>()
        .map_err(|_| format!("invalid {label} authority"))
}

fn split_raw_authority<'a>(raw: &'a str, label: &str) -> Result<(&'a str, Option<u16>), String> {
    if raw.is_empty()
        || raw.contains(['/', '?', '#', '\\', '@', '%'])
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(format!("invalid {label} authority"));
    }
    if raw.starts_with('[') {
        let close = raw
            .find(']')
            .ok_or_else(|| format!("invalid {label} authority"))?;
        let host = &raw[..=close];
        let tail = &raw[close + 1..];
        if tail.is_empty() {
            return Ok((host, None));
        }
        let port_str = tail
            .strip_prefix(':')
            .ok_or_else(|| format!("invalid {label} authority"))?;
        return Ok((host, Some(validate_raw_port(port_str, label)?)));
    }
    if let Some((host, port_str)) = raw.split_once(':') {
        return Ok((host, Some(validate_raw_port(port_str, label)?)));
    }
    Ok((raw, None))
}

/// Independently restricts `GCE_METADATA_IP` to the GCE link-local IP or explicit loopback IPs.
pub(super) fn validate_metadata_ip_authority(raw: &str) -> Result<ValidatedEndpoint, String> {
    let (host, port_opt) = split_raw_authority(raw, "GCE_METADATA_IP")?;
    let is_loopback = host == "127.0.0.1" || host == "[::1]";
    let is_gce_ip = host == "169.254.169.254";
    if !is_loopback && !is_gce_ip {
        return Err("invalid GCE_METADATA_IP authority".to_string());
    }
    let url = Url::parse(&format!("http://{raw}/")).expect("validated metadata IP authority");
    debug_assert!(
        matches!(
            url.host(),
            Some(Host::Ipv4(ip)) if ip == METADATA_LINK_LOCAL_IP || ip == Ipv4Addr::LOCALHOST
        ) || matches!(url.host(), Some(Host::Ipv6(ip)) if ip == Ipv6Addr::LOCALHOST)
    );
    Ok(ValidatedEndpoint {
        url,
        is_loopback,
        is_localhost_domain: false,
        port: port_opt.unwrap_or(80),
    })
}

/// Independently restricts `GCE_METADATA_HOST` / `GCE_METADATA_ROOT` to Google's metadata host,
/// the GCE link-local IP, or explicit loopback authorities.
pub(super) fn validate_metadata_host_authority(
    raw: &str,
    label: &str,
) -> Result<ValidatedEndpoint, String> {
    let (host, port_opt) = split_raw_authority(raw, label)?;
    let is_ipv4_loopback = host == "127.0.0.1";
    let is_ipv6_loopback = host == "[::1]";
    let is_localhost_domain = host.eq_ignore_ascii_case("localhost");
    let is_gce_host =
        host == "169.254.169.254" || host.eq_ignore_ascii_case("metadata.google.internal");
    let is_loopback = is_ipv4_loopback || is_ipv6_loopback || is_localhost_domain;
    if !is_loopback && !is_gce_host {
        return Err(format!("invalid {label} authority"));
    }
    let url = Url::parse(&format!("http://{raw}/computeMetadata/v1/"))
        .expect("validated metadata host authority");
    Ok(ValidatedEndpoint {
        url,
        is_loopback,
        is_localhost_domain,
        port: port_opt.unwrap_or(80),
    })
}

pub(super) fn validate_oauth_endpoint_url(raw: &str) -> Result<ValidatedEndpoint, String> {
    if raw.is_empty()
        || raw.contains('\\')
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("invalid Vertex OAuth token endpoint URL".to_string());
    }
    let (scheme, rest) = raw
        .split_once("://")
        .filter(|(scheme, rest)| matches!(*scheme, "http" | "https") && !rest.starts_with('/'))
        .ok_or_else(|| "invalid Vertex OAuth token endpoint URL".to_string())?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (raw_host, raw_port) = split_raw_authority(&rest[..end], "Vertex OAuth token endpoint")?;
    let url = Url::parse(raw).map_err(|_| "invalid Vertex OAuth token endpoint URL".to_string())?;
    if url.fragment().is_some() || url.query().is_some() {
        return Err("invalid Vertex OAuth token endpoint URL".to_string());
    }
    let is_localhost_domain = raw_host.eq_ignore_ascii_case("localhost");
    let is_canonical_loopback =
        raw_host == "127.0.0.1" || raw_host == "[::1]" || is_localhost_domain;
    let parsed_is_loopback = matches!(url.host(), Some(Host::Ipv4(ip)) if ip.is_loopback())
        || matches!(
            url.host(),
            Some(Host::Ipv6(ip))
                if ip.is_loopback() || ip.to_ipv4().is_some_and(|v4| v4.is_loopback())
        )
        || matches!(
            url.host(),
            Some(Host::Domain(d))
                if d.eq_ignore_ascii_case("localhost") || d.eq_ignore_ascii_case("localhost.")
        );
    if parsed_is_loopback && !is_canonical_loopback {
        return Err("invalid Vertex OAuth token endpoint URL".to_string());
    }
    if scheme != "https" && !parsed_is_loopback {
        return Err("Vertex OAuth token endpoint must use HTTPS or loopback HTTP".to_string());
    }
    Ok(ValidatedEndpoint {
        url,
        is_loopback: parsed_is_loopback,
        is_localhost_domain,
        port: raw_port.unwrap_or(if scheme == "http" { 80 } else { 443 }),
    })
}

pub(super) fn check_metadata_mtls_mode(env: &EnvLookup) -> Result<(), String> {
    let Some(mode) = raw_env_value(env, "GCE_METADATA_MTLS_MODE") else {
        return Ok(());
    };
    if mode.eq_ignore_ascii_case("none") {
        return Ok(());
    }
    Err(
        "GCE_METADATA_MTLS_MODE requires mutual TLS to the metadata server, \
         which this Rust port does not implement."
            .to_string(),
    )
}

pub(super) fn known_oauth_error_code(body: &Value) -> Option<&'static str> {
    let raw = body.get("error").and_then(Value::as_str)?;
    KNOWN_OAUTH_ERROR_CODES
        .iter()
        .copied()
        .find(|&code| code == raw)
}

pub(super) fn format_token_endpoint_error(
    status: StatusCode,
    code: Option<&'static str>,
) -> String {
    match code {
        Some(known) => format!(
            "token endpoint rejected the request (HTTP {}): {known}",
            status.as_u16()
        ),
        None => format!("token endpoint returned HTTP {}", status.as_u16()),
    }
}

#[cfg(test)]
pub(super) fn token_endpoint_error(status: StatusCode, body: &Value) -> String {
    format_token_endpoint_error(status, known_oauth_error_code(body))
}

pub(super) fn parse_access_token(body: &Value) -> Result<AccessToken, String> {
    let value = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "No access token in response.".to_string())?
        .to_string();
    let expires_in = parse_expires_in_secs(body.get("expires_in"))?;
    let expires_at = expires_in
        .filter(|&secs| secs > 0 && secs <= MAX_CACHED_TOKEN_TTL_SECS)
        .and_then(|secs| Instant::now().checked_add(Duration::from_secs(secs)));
    Ok(AccessToken { value, expires_at })
}

fn parse_expires_in_string(raw: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim();
    let invalid = || "the token response has an invalid expires_in".to_string();
    let (neg, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    if neg {
        return Ok(None);
    }
    Ok(digits
        .parse::<u64>()
        .ok()
        .filter(|&secs| secs > 0 && secs <= MAX_CACHED_TOKEN_TTL_SECS))
}

fn parse_expires_in_secs(raw: Option<&Value>) -> Result<Option<u64>, String> {
    let invalid = || "the token response has an invalid expires_in".to_string();
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(num)) => {
            if let Some(secs) = num.as_u64() {
                Ok((secs > 0 && secs <= MAX_CACHED_TOKEN_TTL_SECS).then_some(secs))
            } else if num.as_i64().is_some() {
                Ok(None)
            } else {
                let secs = num.as_f64().unwrap_or(f64::NAN);
                if !secs.is_finite() || secs <= 0.0 || secs > MAX_CACHED_TOKEN_TTL_SECS as f64 {
                    Ok(None)
                } else {
                    Ok(Some(secs as u64))
                }
            }
        }
        Some(Value::String(s)) => parse_expires_in_string(s),
        Some(_) => Err(invalid()),
    }
}
