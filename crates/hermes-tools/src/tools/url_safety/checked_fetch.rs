//! Shared checked HTTP GET with manual redirects, single monotonic deadline,
//! bounded body streaming, and secret-free diagnostics.

use std::error::Error as StdError;
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;

use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, LOCATION};
use reqwest::{Response, StatusCode};
use tokio::time::Instant;
use url::Url;

use super::dns_resolver::{
    is_ip_allowed_for_policy, BlockedDnsError, CheckedFetchPolicy, SafeFetchClient,
};
use super::{authority_ambiguity, ip_literal, is_metadata_hostname};

/// Maximum number of manual redirects followed by [`checked_get`].
pub const MAX_CHECKED_REDIRECTS: usize = 5;

/// Options governing a checked GET request and its body download.
///
/// The IP/DNS policy is permanently bound to [`SafeFetchClient`] so literal
/// checks and connect-time DNS resolution can never diverge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedGetOptions {
    pub total_timeout: Duration,
    /// Redirect cap; values above [`MAX_CHECKED_REDIRECTS`] are clamped.
    pub max_redirects: usize,
    /// Inclusive response-byte limit (`0` = unlimited for callers that allow it).
    pub max_bytes: u64,
    pub enforce_website_policy: bool,
}

impl CheckedGetOptions {
    pub fn new(total_timeout: Duration, max_bytes: u64) -> Self {
        Self {
            total_timeout,
            max_redirects: MAX_CHECKED_REDIRECTS,
            max_bytes,
            enforce_website_policy: true,
        }
    }
}

/// Secret-free error returned by checked URL fetching.
///
/// Never includes raw URLs, `Location` header values, response bodies,
/// credentials, or raw transport causes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckedFetchError {
    Blocked(&'static str),
    InvalidRedirect(&'static str),
    TooManyRedirects,
    Timeout,
    HttpStatus(StatusCode),
    ContentLengthExceeded { declared: u64, max_bytes: u64 },
    BodyLimitExceeded { received: u64, max_bytes: u64 },
    BodySizeOverflow,
    ClientBuildFailed,
    Transport(&'static str),
}

impl fmt::Display for CheckedFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blocked(reason) => write!(f, "Blocked: {reason}"),
            Self::InvalidRedirect(reason) => {
                write!(f, "Blocked: redirect target is invalid ({reason})")
            }
            Self::TooManyRedirects => write!(f, "Failed to download resource: too many redirects"),
            Self::Timeout => write!(f, "Failed to download resource: request timed out"),
            Self::HttpStatus(status) => write!(f, "HTTP {status}"),
            Self::ContentLengthExceeded {
                declared,
                max_bytes,
            } => write!(f, "Content-Length {declared} exceeds limit {max_bytes}"),
            Self::BodyLimitExceeded {
                received,
                max_bytes,
            } => write!(f, "downloaded body {received} exceeds limit {max_bytes}"),
            Self::BodySizeOverflow => write!(f, "downloaded body size overflow"),
            Self::ClientBuildFailed => write!(f, "Failed to build HTTP client"),
            Self::Transport(reason) => write!(f, "Failed to download resource: {reason}"),
        }
    }
}

impl StdError for CheckedFetchError {}

fn raw_authority_has_invalid_port(raw: &str) -> bool {
    let Some((_, after_scheme)) = raw.split_once("://") else {
        return true;
    };
    let netloc = &after_scheme[..after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len())];
    let after_host = match netloc.strip_prefix('[') {
        Some(bracketed) => bracketed.split_once(']').map_or("", |(_, tail)| tail),
        None => netloc,
    };
    let Some((_, port)) = after_host.split_once(':') else {
        return false;
    };
    port.is_empty()
        || port.starts_with('0')
        || !port.bytes().all(|b| b.is_ascii_digit())
        || port.parse::<u16>().is_err()
}

fn has_raw_whitespace_or_control(raw: &str) -> bool {
    raw.is_empty() || raw.trim() != raw || raw.chars().any(|c| c < ' ' || c == '\x7f')
}

fn check_hop_website_policy(url: &str, is_redirect: bool) -> Result<(), CheckedFetchError> {
    match crate::website_policy::check_website_policy(url, None) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(CheckedFetchError::Blocked(if is_redirect {
            "redirect target matches website access policy"
        } else {
            "URL matches website access policy"
        })),
        Err(_) => Err(CheckedFetchError::Blocked(
            "website policy could not be read",
        )),
    }
}

/// Validate an initial URL against `client.policy()`, raw authority, scheme,
/// metadata, IP-literal, and website policy rules without sync DNS preflight.
pub fn validate_checked_url(
    client: &SafeFetchClient,
    raw: &str,
    options: CheckedGetOptions,
) -> Result<Url, CheckedFetchError> {
    validate_hop_url(client.policy(), raw, options, false)
}

fn validate_hop_url(
    policy: CheckedFetchPolicy,
    raw: &str,
    options: CheckedGetOptions,
    is_redirect: bool,
) -> Result<Url, CheckedFetchError> {
    let blocked_msg = if is_redirect {
        "redirect target is invalid, could not be resolved, or targets a private or internal address"
    } else {
        "URL is invalid, could not be resolved, or targets a private or internal address"
    };
    if has_raw_whitespace_or_control(raw)
        || authority_ambiguity(raw, false).is_some()
        || raw_authority_has_invalid_port(raw)
    {
        return Err(CheckedFetchError::Blocked(blocked_msg));
    }
    let parsed = Url::parse(raw).map_err(|_| CheckedFetchError::Blocked(blocked_msg))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CheckedFetchError::Blocked(blocked_msg));
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if is_metadata_hostname(&host) {
        return Err(CheckedFetchError::Blocked(blocked_msg));
    }
    if let Ok(ip) = IpAddr::from_str(ip_literal(&host)) {
        if !is_ip_allowed_for_policy(&ip, policy) {
            return Err(CheckedFetchError::Blocked(blocked_msg));
        }
    }
    if options.enforce_website_policy {
        check_hop_website_policy(parsed.as_str(), is_redirect)?;
    }
    Ok(parsed)
}

fn raw_location_has_unsafe_authority(current: &Url, loc: &str) -> bool {
    if has_raw_whitespace_or_control(loc) || loc.starts_with('\\') || loc.starts_with("/\\") {
        return true;
    }
    if loc.starts_with("//") {
        let candidate = format!("{}:{loc}", current.scheme());
        return authority_ambiguity(&candidate, false).is_some()
            || raw_authority_has_invalid_port(&candidate);
    }
    if let Some((prefix, _)) = loc.split_once(':') {
        let looks_like_scheme = !prefix.is_empty()
            && prefix.as_bytes()[0].is_ascii_alphabetic()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if looks_like_scheme {
            return authority_ambiguity(loc, false).is_some()
                || raw_authority_has_invalid_port(loc);
        }
    }
    false
}

fn resolve_redirect_hop(
    policy: CheckedFetchPolicy,
    current: &Url,
    headers: &reqwest::header::HeaderMap,
    options: CheckedGetOptions,
) -> Result<Url, CheckedFetchError> {
    let mut locations = headers.get_all(LOCATION).iter();
    let Some(first) = locations.next() else {
        return Err(CheckedFetchError::InvalidRedirect(
            "missing Location header",
        ));
    };
    if locations.next().is_some() {
        return Err(CheckedFetchError::InvalidRedirect(
            "multiple Location headers",
        ));
    }
    let loc = std::str::from_utf8(first.as_bytes())
        .map_err(|_| CheckedFetchError::InvalidRedirect("non-UTF-8 Location header"))?;
    if raw_location_has_unsafe_authority(current, loc) {
        return Err(CheckedFetchError::InvalidRedirect(
            "unsafe redirect authority",
        ));
    }
    let next = current
        .join(loc)
        .map_err(|_| CheckedFetchError::InvalidRedirect("malformed Location header"))?;
    if current.scheme() == "https" && next.scheme() != "https" {
        return Err(CheckedFetchError::Blocked(
            "redirect protocol downgrade is not allowed",
        ));
    }
    validate_hop_url(policy, next.as_str(), options, true)
}

fn deadline_after(timeout: Duration) -> Result<Instant, CheckedFetchError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or(CheckedFetchError::Timeout)
}

fn remaining_budget(deadline: Instant) -> Result<Duration, CheckedFetchError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(CheckedFetchError::Timeout);
    }
    Ok(deadline.saturating_duration_since(now))
}

fn error_has_blocked_dns(err: &(dyn StdError + 'static)) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(source) = current {
        if source.downcast_ref::<BlockedDnsError>().is_some() {
            return true;
        }
        current = source.source();
    }
    false
}

fn classify_send_error(err: &reqwest::Error, is_redirect: bool) -> CheckedFetchError {
    if err.is_timeout() {
        return CheckedFetchError::Timeout;
    }
    if error_has_blocked_dns(err) {
        let msg = if is_redirect {
            "redirect target is invalid, could not be resolved, or targets a private or internal address"
        } else {
            "URL is invalid, could not be resolved, or targets a private or internal address"
        };
        return CheckedFetchError::Blocked(msg);
    }
    CheckedFetchError::Transport("connection failed")
}

fn advance_body_len(
    total: u64,
    chunk_len: usize,
    max_bytes: u64,
) -> Result<u64, CheckedFetchError> {
    let next_total = total
        .checked_add(chunk_len as u64)
        .ok_or(CheckedFetchError::BodySizeOverflow)?;
    if max_bytes > 0 && next_total > max_bytes {
        return Err(CheckedFetchError::BodyLimitExceeded {
            received: next_total,
            max_bytes,
        });
    }
    Ok(next_total)
}

fn verify_complete_body(expected_len: Option<u64>, received: u64) -> Result<(), CheckedFetchError> {
    if expected_len.is_some_and(|expected| received < expected) {
        return Err(CheckedFetchError::Transport("truncated response body"));
    }
    Ok(())
}

/// Validated 2xx HTTP response bound to the caller's monotonic deadline and cap.
pub struct CheckedResponse {
    response: Response,
    deadline: Instant,
    max_bytes: u64,
    expected_len: Option<u64>,
    received: u64,
    terminal_error: Option<CheckedFetchError>,
}

impl CheckedResponse {
    fn new(response: Response, deadline: Instant, max_bytes: u64) -> Self {
        let expected_len = response
            .headers()
            .get(CONTENT_ENCODING)
            .is_none()
            .then(|| response.content_length())
            .flatten();
        Self {
            response,
            deadline,
            max_bytes,
            expected_len,
            received: 0,
            terminal_error: None,
        }
    }

    pub fn content_type(&self) -> Option<String> {
        self.response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }

    async fn read_next_chunk_inner(&mut self) -> Result<Option<Vec<u8>>, CheckedFetchError> {
        let _ = remaining_budget(self.deadline)?;
        let next_res = tokio::time::timeout_at(self.deadline, self.response.chunk())
            .await
            .map_err(|_| CheckedFetchError::Timeout)?;
        let _ = remaining_budget(self.deadline)?;
        let next = next_res.map_err(|_| CheckedFetchError::Transport("body read failed"))?;
        match next {
            Some(chunk) => {
                self.received = advance_body_len(self.received, chunk.len(), self.max_bytes)?;
                Ok(Some(chunk.to_vec()))
            }
            None => {
                verify_complete_body(self.expected_len, self.received)?;
                Ok(None)
            }
        }
    }

    /// Read the next decoded chunk while enforcing the single monotonic
    /// deadline, inclusive byte cap, overflow checks, and EOF truncation check.
    /// Once an error occurs, subsequent calls return the latched error.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, CheckedFetchError> {
        if let Some(err) = &self.terminal_error {
            return Err(err.clone());
        }
        match self.read_next_chunk_inner().await {
            Ok(chunk) => Ok(chunk),
            Err(err) => {
                self.terminal_error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Buffer the entire bounded response body into memory.
    pub async fn read_bytes(mut self) -> Result<Vec<u8>, CheckedFetchError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

/// Perform a checked GET with manual redirect handling (clamped to
/// [`MAX_CHECKED_REDIRECTS`]), single monotonic deadline, and early
/// `Content-Length` enforcement.
pub async fn checked_get(
    client: &SafeFetchClient,
    url: &str,
    options: CheckedGetOptions,
) -> Result<CheckedResponse, CheckedFetchError> {
    let deadline = deadline_after(options.total_timeout)?;
    let policy = client.policy();
    let max_redirects = options.max_redirects.min(MAX_CHECKED_REDIRECTS);
    let mut current = validate_hop_url(policy, url, options, false)?;

    for hop in 0..=max_redirects {
        let _ = remaining_budget(deadline)?;
        let send_res =
            tokio::time::timeout_at(deadline, client.inner().get(current.as_str()).send())
                .await
                .map_err(|_| CheckedFetchError::Timeout)?;
        let _ = remaining_budget(deadline)?;
        let resp = send_res.map_err(|e| classify_send_error(&e, hop > 0))?;

        let status = resp.status();
        if matches!(status.as_u16(), 301..=303 | 307 | 308) {
            if hop < max_redirects {
                current = resolve_redirect_hop(policy, &current, resp.headers(), options)?;
            }
            continue;
        }
        if !status.is_success() {
            return Err(CheckedFetchError::HttpStatus(status));
        }
        if let Some(declared) = resp
            .content_length()
            .filter(|&d| options.max_bytes > 0 && d > options.max_bytes)
        {
            return Err(CheckedFetchError::ContentLengthExceeded {
                declared,
                max_bytes: options.max_bytes,
            });
        }
        return Ok(CheckedResponse::new(resp, deadline, options.max_bytes));
    }
    Err(CheckedFetchError::TooManyRedirects)
}

/// Perform a checked GET and return `(body_bytes, content_type)`.
pub async fn checked_get_bytes(
    client: &SafeFetchClient,
    url: &str,
    options: CheckedGetOptions,
) -> Result<(Vec<u8>, Option<String>), CheckedFetchError> {
    let response = checked_get(client, url, options).await?;
    let content_type = response.content_type();
    let bytes = response.read_bytes().await?;
    Ok((bytes, content_type))
}

#[cfg(test)]
#[path = "checked_fetch_deadline_tests.rs"]
mod deadline_tests;
#[cfg(test)]
#[path = "checked_fetch_tests.rs"]
mod tests;
