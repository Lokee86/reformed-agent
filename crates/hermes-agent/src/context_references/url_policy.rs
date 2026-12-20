//! Strict public-only URL, IP, hostname, and redirect-authority policy for `@url`.

use std::error::Error as StdError;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::{Host, Url};

pub(super) const BLOCKED_URL_MSG: &str =
    "URL is invalid, could not be resolved, or targets a private or internal address";
pub(super) const BLOCKED_REDIRECT_MSG: &str =
    "redirect target is invalid, could not be resolved, or targets a private or internal address";

/// Secret-free error returned by `@url` fetching.
///
/// Never carries raw URLs, `Location` header values, credentials, response
/// bodies, or underlying transport error strings.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum UrlFetchError {
    Blocked(&'static str),
    InvalidRedirect(&'static str),
    TooManyRedirects,
    Timeout,
    HttpStatus(u16),
    ContentLengthExceeded { declared: u64, max_bytes: u64 },
    BodyLimitExceeded { received: u64, max_bytes: u64 },
    BodySizeOverflow,
    ClientBuildFailed,
    ConnectFailed,
    BodyReadFailed,
}

impl fmt::Display for UrlFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blocked(reason) => write!(f, "blocked: {reason}"),
            Self::InvalidRedirect(reason) => write!(f, "invalid redirect ({reason})"),
            Self::TooManyRedirects => write!(f, "too many redirects"),
            Self::Timeout => write!(f, "request timed out"),
            Self::HttpStatus(code) => write!(f, "HTTP {code}"),
            Self::ContentLengthExceeded {
                declared,
                max_bytes,
            } => write!(f, "Content-Length {declared} exceeds limit {max_bytes}"),
            Self::BodyLimitExceeded {
                received,
                max_bytes,
            } => write!(f, "response body {received} exceeds limit {max_bytes}"),
            Self::BodySizeOverflow => write!(f, "response body size overflow"),
            Self::ClientBuildFailed => write!(f, "failed to build HTTP client"),
            Self::ConnectFailed => write!(f, "connection failed"),
            Self::BodyReadFailed => write!(f, "body read failed"),
        }
    }
}

impl StdError for UrlFetchError {}

fn is_blocked_ipv4(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 0
        || o[0] == 10
        || (o[0] == 100 && (64..=127).contains(&o[1]))
        || o[0] == 127
        || o == [168, 63, 129, 16]
        || (o[0] == 169 && o[1] == 254)
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2))
        || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 198 && (18..=19).contains(&o[1]))
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || ip.is_multicast()
        || o[0] >= 240
}

fn embedded_ipv4(ip: &Ipv6Addr) -> Option<Ipv4Addr> {
    let o = ip.octets();
    match ip.segments() {
        // 6to4 (2002::/16) carries the IPv4 address in octets 2..6.
        [0x2002, ..] => Some(Ipv4Addr::new(o[2], o[3], o[4], o[5])),
        // NAT64 (64:ff9b::/96) and IPv4-translated (::ffff:0:0/96) in the last 4.
        [0x64, 0xff9b, 0, 0, 0, 0, ..] | [0, 0, 0, 0, 0xffff, 0, ..] => {
            Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]))
        }
        _ => ip.to_ipv4(),
    }
}

fn is_blocked_ipv6(ip: &Ipv6Addr) -> bool {
    if let Some(v4) = embedded_ipv4(ip) {
        return is_blocked_ipv4(&v4);
    }
    let s = ip.segments();
    (s[0] & 0xe000) != 0x2000
        || (s[0] == 0x2001 && s[1] < 0x0200)
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x3fff && (s[1] & 0xf000) == 0)
}

pub(super) fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

pub(super) fn is_blocked_hostname(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('.');
    trimmed.is_empty()
        || trimmed == "localhost"
        || trimmed.ends_with(".localhost")
        || trimmed == "local"
        || trimmed.ends_with(".local")
        || trimmed == "internal"
        || trimmed.ends_with(".internal")
        || trimmed == "metadata.goog"
        || trimmed.ends_with(".metadata.goog")
        || matches!(trimmed, "metadata" | "instance-data")
}

fn has_raw_whitespace_or_control(raw: &str) -> bool {
    raw.is_empty() || raw.trim() != raw || raw.chars().any(char::is_control)
}

fn validate_raw_port(port: &str) -> bool {
    !port.is_empty()
        && !port.starts_with('0')
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn validate_raw_netloc(netloc: &str) -> bool {
    if netloc.is_empty()
        || netloc.contains('\\')
        || netloc.contains('@')
        || netloc.contains('%')
        || netloc.chars().any(char::is_whitespace)
    {
        return false;
    }
    if let Some(rest) = netloc.strip_prefix('[') {
        let Some((inner, tail)) = rest.split_once(']') else {
            return false;
        };
        if inner.is_empty() {
            return false;
        }
        return tail.is_empty() || tail.strip_prefix(':').is_some_and(validate_raw_port);
    }
    if netloc.contains('[') || netloc.contains(']') {
        return false;
    }
    match netloc.split_once(':') {
        Some((host, port)) => !host.is_empty() && validate_raw_port(port),
        None => true,
    }
}

pub(super) fn validate_raw_http_url(raw: &str) -> bool {
    if has_raw_whitespace_or_control(raw) {
        return false;
    }
    let Some((scheme, after_colon)) = raw.split_once(':') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let Some(after_slashes) = after_colon.strip_prefix("//") else {
        return false;
    };
    let end = after_slashes
        .find(['/', '?', '#'])
        .unwrap_or(after_slashes.len());
    validate_raw_netloc(&after_slashes[..end])
}

fn is_blocked_url_host(host: Host<&str>) -> bool {
    match host {
        Host::Ipv4(v4) => is_blocked_ipv4(&v4),
        Host::Ipv6(v6) => is_blocked_ipv6(&v6),
        Host::Domain(domain) => is_blocked_hostname(domain),
    }
}

pub(super) fn validate_hop_url(raw: &str, is_redirect: bool) -> Result<Url, UrlFetchError> {
    let msg = if is_redirect {
        BLOCKED_REDIRECT_MSG
    } else {
        BLOCKED_URL_MSG
    };
    if !validate_raw_http_url(raw) {
        return Err(UrlFetchError::Blocked(msg));
    }
    let parsed = Url::parse(raw).map_err(|_| UrlFetchError::Blocked(msg))?;
    if parsed.host().is_none_or(is_blocked_url_host) {
        return Err(UrlFetchError::Blocked(msg));
    }
    Ok(parsed)
}

pub(super) fn raw_location_is_unsafe(loc: &str) -> bool {
    if has_raw_whitespace_or_control(loc)
        || loc.starts_with("//")
        || loc.starts_with('\\')
        || loc.starts_with("/\\")
        || loc.starts_with("\\/")
    {
        return true;
    }
    if let Some((prefix, _)) = loc.split_once(':') {
        let looks_like_scheme = !prefix.is_empty()
            && prefix.as_bytes()[0].is_ascii_alphabetic()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if looks_like_scheme {
            return !validate_raw_http_url(loc);
        }
    }
    false
}
