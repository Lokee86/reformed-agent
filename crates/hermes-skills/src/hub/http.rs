//! Hardened HTTP client construction, configured-endpoint validation, monotonic
//! deadline enforcement, and bounded response reading for the Skills Hub client.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, RequestBuilder, Response, StatusCode, Url};
use tokio::time::Instant;

use crate::skill::SkillError;

pub(crate) const HUB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const HUB_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const HUB_SEARCH_MAX_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const HUB_DOWNLOAD_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const HUB_UPLOAD_MAX_BYTES: usize = 64 * 1024;
const PREALLOC_CAP_BYTES: usize = 64 * 1024;

const LOOPBACK_ADDRS: [SocketAddr; 2] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
];

#[derive(Clone)]
pub(crate) struct HubHttpClients {
    https: Client,
    loopback: Client,
}

impl fmt::Debug for HubHttpClients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubHttpClients").finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub(crate) struct ValidatedEndpoint {
    pub(crate) url: Url,
    pub(crate) is_loopback: bool,
}

impl fmt::Debug for ValidatedEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedEndpoint")
            .field("is_loopback", &self.is_loopback)
            .finish_non_exhaustive()
    }
}

pub(crate) fn https_client_builder(connect_timeout: Duration) -> ClientBuilder {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(connect_timeout)
}

pub(crate) fn loopback_client_builder(connect_timeout: Duration) -> ClientBuilder {
    Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .resolve_to_addrs("localhost", &LOOPBACK_ADDRS)
        .connect_timeout(connect_timeout)
}

impl HubHttpClients {
    pub(crate) fn new(connect_timeout: Duration) -> Result<Self, &'static str> {
        Self::from_builders(
            https_client_builder(connect_timeout),
            loopback_client_builder(connect_timeout),
        )
    }

    pub(crate) fn from_builders(
        https: ClientBuilder,
        loopback: ClientBuilder,
    ) -> Result<Self, &'static str> {
        let https = https.build().map_err(|_| "HTTP client unavailable")?;
        let loopback = loopback.build().map_err(|_| "HTTP client unavailable")?;
        Ok(Self { https, loopback })
    }

    pub(crate) fn for_endpoint(&self, endpoint: &ValidatedEndpoint) -> &Client {
        if endpoint.is_loopback {
            &self.loopback
        } else {
            &self.https
        }
    }
}

pub(crate) fn require_clients<'a>(
    clients: &'a Result<HubHttpClients, &'static str>,
    op_failed: &str,
) -> Result<&'a HubHttpClients, SkillError> {
    clients
        .as_ref()
        .map_err(|reason| SkillError::HubError(format!("{op_failed}: {reason}")))
}

fn invalid_hub_url() -> SkillError {
    SkillError::HubError("Invalid hub URL".to_string())
}

pub(crate) fn validate_skill_id(skill_id: &str) -> Result<(), SkillError> {
    if matches!(skill_id, "" | "." | "..")
        || skill_id
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%'))
    {
        return Err(SkillError::HubError("Invalid skill id".to_string()));
    }
    Ok(())
}

fn is_valid_raw_port(port: &str) -> bool {
    !port.is_empty()
        && !port.starts_with('0')
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn split_raw_authority(authority: &str) -> Option<(&str, bool)> {
    if authority.is_empty() || authority.contains(['@', '%']) {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if host.is_empty() || host.contains(['[', ']']) {
            return None;
        }
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            if !is_valid_raw_port(port) {
                return None;
            }
        }
        return Some((host, true));
    }
    if authority.contains(['[', ']']) {
        return None;
    }
    if let Some((host, port)) = authority.split_once(':') {
        if host.is_empty() || !is_valid_raw_port(port) {
            return None;
        }
        return Some((host, false));
    }
    Some((authority, false))
}

fn is_canonical_loopback_v4(host: &str) -> bool {
    let mut parts = host.split('.');
    let mut octets = [0u8; 4];
    for slot in &mut octets {
        let Some(part) = parts.next() else {
            return false;
        };
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        let Ok(value) = part.parse::<u8>() else {
            return false;
        };
        *slot = value;
    }
    parts.next().is_none() && octets[0] == 127
}

fn is_raw_canonical_loopback(raw_host: &str, is_bracketed_v6: bool) -> bool {
    if is_bracketed_v6 {
        raw_host == "::1"
    } else {
        raw_host.eq_ignore_ascii_case("localhost") || is_canonical_loopback_v4(raw_host)
    }
}

fn parsed_host_is_loopback(host: &str) -> bool {
    let bare = host.trim_end_matches('.');
    if bare.eq_ignore_ascii_case("localhost") || bare.ends_with(".localhost") {
        return true;
    }
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    match unbracketed.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => v6.is_loopback() || v6.to_ipv4().is_some_and(|v4| v4.is_loopback()),
        Err(_) => false,
    }
}

fn decode_hex_pair(high: u8, low: u8) -> Option<u8> {
    let hi = (high as char).to_digit(16)? as u8;
    let lo = (low as char).to_digit(16)? as u8;
    Some((hi << 4) | lo)
}

fn is_valid_path_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return false;
            }
            let Some(byte) = decode_hex_pair(bytes[idx + 1], bytes[idx + 2]) else {
                return false;
            };
            if byte.is_ascii_control() || matches!(byte, b'/' | b'\\' | b'?' | b'#' | b'%') {
                return false;
            }
            decoded.push(byte);
            idx += 3;
        } else {
            decoded.push(bytes[idx]);
            idx += 1;
        }
    }
    !matches!(decoded.as_slice(), b"." | b"..")
}

fn validate_raw_path(raw_path: &str) -> bool {
    !raw_path.contains("//") && raw_path.split('/').all(is_valid_path_segment)
}

fn parse_http_scheme(raw: &str) -> Option<(bool, &str)> {
    let (scheme, after_scheme) = raw.split_once("://")?;
    if scheme.eq_ignore_ascii_case("https") {
        Some((true, after_scheme))
    } else if scheme.eq_ignore_ascii_case("http") {
        Some((false, after_scheme))
    } else {
        None
    }
}

pub(crate) fn validate_configured_url(raw: &str) -> Result<ValidatedEndpoint, SkillError> {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(invalid_hub_url());
    }
    let Some((is_https, after_scheme)) = parse_http_scheme(raw) else {
        return Err(invalid_hub_url());
    };
    if after_scheme.contains(['?', '#']) {
        return Err(invalid_hub_url());
    }
    let (authority, raw_path) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, ""),
    };
    let Some((raw_host, is_bracketed_v6)) = split_raw_authority(authority) else {
        return Err(invalid_hub_url());
    };
    let raw_is_loopback = is_raw_canonical_loopback(raw_host, is_bracketed_v6);
    if (!is_https && !raw_is_loopback) || !validate_raw_path(raw_path) {
        return Err(invalid_hub_url());
    }
    let url = Url::parse(raw).map_err(|_| invalid_hub_url())?;
    let parsed_host = url.host_str().unwrap_or("");
    if parsed_host_is_loopback(parsed_host) != raw_is_loopback {
        return Err(invalid_hub_url());
    }
    Ok(ValidatedEndpoint {
        url,
        is_loopback: raw_is_loopback,
    })
}

pub(crate) fn percent_decode_utf8(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return None;
            }
            out.push(decode_hex_pair(bytes[idx + 1], bytes[idx + 2])?);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub(crate) fn verify_built_endpoint(
    base: &Url,
    final_url: &Url,
    appended_segments: &[&str],
) -> Result<(), SkillError> {
    let same_origin = final_url.origin() == base.origin();
    let clean_parts = final_url.username().is_empty()
        && final_url.password().is_none()
        && final_url.query().is_none()
        && final_url.fragment().is_none();
    if !same_origin || !clean_parts {
        return Err(invalid_hub_url());
    }
    let prefix = format!("{}/", base.path().trim_end_matches('/'));
    let Some(tail) = final_url.path().strip_prefix(&prefix) else {
        return Err(invalid_hub_url());
    };
    let actual: Vec<&str> = tail.split('/').collect();
    if actual.len() != appended_segments.len() {
        return Err(invalid_hub_url());
    }
    for (encoded, expected) in actual.iter().zip(appended_segments.iter()) {
        if percent_decode_utf8(encoded).as_deref() != Some(*expected) {
            return Err(invalid_hub_url());
        }
    }
    Ok(())
}

pub(crate) fn build_hub_endpoint(
    base_raw: &str,
    segments: &[&str],
) -> Result<ValidatedEndpoint, SkillError> {
    let base = validate_configured_url(base_raw)?;
    let mut url = base.url.clone();
    {
        let mut path = url
            .path_segments_mut()
            .expect("validated HTTP URL supports path segments");
        path.pop_if_empty();
        path.extend(segments.iter().copied());
    }
    verify_built_endpoint(&base.url, &url, segments)?;
    Ok(ValidatedEndpoint {
        url,
        is_loopback: base.is_loopback,
    })
}

pub(crate) fn compute_deadline(timeout: Duration, op_failed: &str) -> Result<Instant, SkillError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| SkillError::HubError(format!("{op_failed}: invalid timeout configuration")))
}

pub(crate) fn remaining_budget(deadline: Instant, op_failed: &str) -> Result<Duration, SkillError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(SkillError::HubError(format!(
            "{op_failed}: request timed out"
        )));
    }
    Ok(deadline.saturating_duration_since(now))
}

fn classify_transport_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "request timed out"
    } else if err.is_connect() {
        "connection failed"
    } else {
        "transport error"
    }
}

pub(crate) async fn send_under_deadline(
    request: RequestBuilder,
    deadline: Instant,
    op_failed: &str,
) -> Result<Response, SkillError> {
    let _ = remaining_budget(deadline, op_failed)?;
    tokio::time::timeout_at(deadline, request.send())
        .await
        .map_err(|_| SkillError::HubError(format!("{op_failed}: request timed out")))?
        .map_err(|err| {
            SkillError::HubError(format!("{op_failed}: {}", classify_transport_error(&err)))
        })
}

pub(crate) fn ensure_2xx(status: StatusCode, op_rejected: &str) -> Result<(), SkillError> {
    if status.is_success() {
        return Ok(());
    }
    if status.is_redirection() {
        return Err(SkillError::HubError(format!(
            "{op_rejected} ({status}): unexpected redirect"
        )));
    }
    Err(SkillError::HubError(format!("{op_rejected} ({status})")))
}

pub(crate) fn checked_next_body_len(
    current: usize,
    chunk_len: usize,
    max_bytes: usize,
) -> Option<usize> {
    current
        .checked_add(chunk_len)
        .filter(|&total| total <= max_bytes)
}

pub(crate) async fn read_bounded_body(
    mut response: Response,
    max_bytes: usize,
    deadline: Instant,
    op_failed: &str,
) -> Result<Vec<u8>, SkillError> {
    let declared = response.content_length();
    if declared.is_some_and(|len| len > max_bytes as u64) {
        return Err(SkillError::HubError(format!(
            "{op_failed}: response exceeds size limit"
        )));
    }
    let initial_cap = declared
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes).min(PREALLOC_CAP_BYTES));
    let mut body = Vec::with_capacity(initial_cap);
    loop {
        let _ = remaining_budget(deadline, op_failed)?;
        let next = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| SkillError::HubError(format!("{op_failed}: request timed out")))?
            .map_err(|_| SkillError::HubError(format!("{op_failed}: response body truncated")))?;
        let Some(chunk) = next else {
            let _ = remaining_budget(deadline, op_failed)?;
            return Ok(body);
        };
        if checked_next_body_len(body.len(), chunk.len(), max_bytes).is_none() {
            return Err(SkillError::HubError(format!(
                "{op_failed}: response exceeds size limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
}
