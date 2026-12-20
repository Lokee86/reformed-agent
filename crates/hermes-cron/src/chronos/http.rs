//! Hardened HTTP client construction, configured-endpoint validation, monotonic
//! deadline enforcement, and bounded response reading for Chronos.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::OnceLock;
use std::time::Duration;

use jsonwebtoken::jwk::JwkSet;
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, RequestBuilder, Response, StatusCode, Url};
use tokio::time::Instant;

use crate::scheduler::CronError;

pub(crate) const PORTAL_CONNECT_CAP: Duration = Duration::from_secs(5);
pub(crate) const PORTAL_LIST_MAX_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const JWKS_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const JWKS_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const JWKS_MAX_BYTES: usize = 256 * 1024;
const PREALLOC_CAP_BYTES: usize = 64 * 1024;

const LOOPBACK_ADDRS: [SocketAddr; 2] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
];

static JWKS_CLIENTS: OnceLock<Result<ChronosHttpClients, &'static str>> = OnceLock::new();

#[derive(Clone)]
pub(crate) struct ChronosHttpClients {
    https: Client,
    loopback: Client,
}

impl fmt::Debug for ChronosHttpClients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChronosHttpClients").finish_non_exhaustive()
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

impl ChronosHttpClients {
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
    clients: &'a Result<ChronosHttpClients, &'static str>,
    op_failed: &str,
) -> Result<&'a ChronosHttpClients, CronError> {
    clients
        .as_ref()
        .map_err(|reason| CronError::Scheduler(format!("{op_failed}: {reason}")))
}

pub(crate) fn looks_like_http_url(raw: &str) -> bool {
    raw.trim().split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn invalid_url(op_failed: &str) -> CronError {
    CronError::Scheduler(format!("{op_failed}: invalid endpoint URL"))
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

pub(crate) fn validate_configured_url(
    raw: &str,
    op_failed: &str,
) -> Result<ValidatedEndpoint, CronError> {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(invalid_url(op_failed));
    }
    let Some((is_https, after_scheme)) = parse_http_scheme(raw) else {
        return Err(invalid_url(op_failed));
    };
    if after_scheme.contains(['?', '#']) {
        return Err(invalid_url(op_failed));
    }
    let (authority, raw_path) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, ""),
    };
    let Some((raw_host, is_bracketed_v6)) = split_raw_authority(authority) else {
        return Err(invalid_url(op_failed));
    };
    let raw_is_loopback = is_raw_canonical_loopback(raw_host, is_bracketed_v6);
    if (!is_https && !raw_is_loopback) || !validate_raw_path(raw_path) {
        return Err(invalid_url(op_failed));
    }
    let url = Url::parse(raw).map_err(|_| invalid_url(op_failed))?;
    let parsed_host = url.host_str().unwrap_or("");
    if parsed_host_is_loopback(parsed_host) != raw_is_loopback {
        return Err(invalid_url(op_failed));
    }
    Ok(ValidatedEndpoint {
        url,
        is_loopback: raw_is_loopback,
    })
}

pub(crate) fn verify_built_endpoint(
    base: &Url,
    final_url: &Url,
    expected_path: &str,
    op_failed: &str,
) -> Result<(), CronError> {
    let same_origin = final_url.origin() == base.origin();
    let clean_parts = final_url.username().is_empty()
        && final_url.password().is_none()
        && final_url.query().is_none()
        && final_url.fragment().is_none();
    if !same_origin || !clean_parts || final_url.path() != expected_path {
        return Err(invalid_url(op_failed));
    }
    Ok(())
}

pub(crate) fn build_portal_endpoint(
    base_raw: &str,
    segments: &[&str],
    op_failed: &str,
) -> Result<ValidatedEndpoint, CronError> {
    let base = validate_configured_url(base_raw, op_failed)?;
    let base_prefix = base.url.path().trim_end_matches('/');
    let expected_path = format!("{base_prefix}/{}", segments.join("/"));
    let mut url = base.url.clone();
    {
        let mut path = url
            .path_segments_mut()
            .expect("validated HTTP URL supports path segments");
        path.pop_if_empty();
        path.extend(segments.iter().copied());
    }
    verify_built_endpoint(&base.url, &url, &expected_path, op_failed)?;
    Ok(ValidatedEndpoint {
        url,
        is_loopback: base.is_loopback,
    })
}

pub(crate) fn compute_deadline(timeout: Duration, op_failed: &str) -> Result<Instant, CronError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| CronError::Scheduler(format!("{op_failed}: invalid timeout configuration")))
}

pub(crate) fn remaining_budget(deadline: Instant, op_failed: &str) -> Result<Duration, CronError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(CronError::Scheduler(format!(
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
) -> Result<Response, CronError> {
    let _ = remaining_budget(deadline, op_failed)?;
    tokio::time::timeout_at(deadline, request.send())
        .await
        .map_err(|_| CronError::Scheduler(format!("{op_failed}: request timed out")))?
        .map_err(|err| {
            CronError::Scheduler(format!("{op_failed}: {}", classify_transport_error(&err)))
        })
}

pub(crate) fn ensure_2xx(status: StatusCode, op_rejected: &str) -> Result<(), CronError> {
    if status.is_success() {
        return Ok(());
    }
    let code = status.as_u16();
    if status.is_redirection() {
        return Err(CronError::Scheduler(format!(
            "{op_rejected}: unexpected redirect status {code}"
        )));
    }
    Err(CronError::Scheduler(format!("{op_rejected}: HTTP {code}")))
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
) -> Result<Vec<u8>, CronError> {
    let declared = response.content_length();
    if declared.is_some_and(|len| len > max_bytes as u64) {
        return Err(CronError::Scheduler(format!(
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
            .map_err(|_| CronError::Scheduler(format!("{op_failed}: request timed out")))?
            .map_err(|_| CronError::Scheduler(format!("{op_failed}: response body truncated")))?;
        let Some(chunk) = next else {
            let _ = remaining_budget(deadline, op_failed)?;
            return Ok(body);
        };
        if checked_next_body_len(body.len(), chunk.len(), max_bytes).is_none() {
            return Err(CronError::Scheduler(format!(
                "{op_failed}: response exceeds size limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
}

pub(crate) async fn fetch_jwks_with_limits(
    raw_url: &str,
    clients: &Result<ChronosHttpClients, &'static str>,
    total_timeout: Duration,
    max_bytes: usize,
) -> Result<JwkSet, CronError> {
    let op_failed = "Chronos JWKS fetch failed";
    let deadline = compute_deadline(total_timeout, op_failed)?;
    let endpoint = validate_configured_url(raw_url, op_failed)?;
    let clients = require_clients(clients, op_failed)?;
    let request = clients.for_endpoint(&endpoint).get(endpoint.url);
    let response = send_under_deadline(request, deadline, op_failed).await?;
    ensure_2xx(response.status(), "Chronos JWKS rejected")?;
    let body = read_bounded_body(response, max_bytes, deadline, op_failed).await?;
    serde_json::from_slice(&body)
        .map_err(|_| CronError::Scheduler("Chronos JWKS parse failed: invalid JSON".to_string()))
}

pub(crate) async fn fetch_jwks(raw_url: &str) -> Result<JwkSet, CronError> {
    let clients = JWKS_CLIENTS.get_or_init(|| ChronosHttpClients::new(JWKS_CONNECT_TIMEOUT));
    fetch_jwks_with_limits(raw_url, clients, JWKS_TOTAL_TIMEOUT, JWKS_MAX_BYTES).await
}
