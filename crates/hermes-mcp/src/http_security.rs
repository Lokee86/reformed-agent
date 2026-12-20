//! Shared HTTP endpoint validation, redirect policies, SSRF public-IP pinning,
//! and bounded body readers for `hermes-mcp`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, Response, Url};
use tokio::time::Instant;

use crate::McpError;

pub(crate) const OAUTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const OAUTH_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const OAUTH_TOKEN_MAX_BYTES: usize = 64 * 1024;

pub(crate) const RESOURCE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const RESOURCE_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const RESOURCE_MAX_BYTES: usize = 1024 * 1024;

pub(crate) const DEFAULT_RESOURCE_FETCH_CONFIG: ResourceFetchConfig = ResourceFetchConfig {
    connect_timeout: RESOURCE_CONNECT_TIMEOUT,
    total_timeout: RESOURCE_TOTAL_TIMEOUT,
    max_bytes: RESOURCE_MAX_BYTES,
};

pub(crate) const ERROR_BODY_MAX_BYTES: usize = 64 * 1024;
const MAX_SAME_ORIGIN_REDIRECTS: usize = 10;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceFetchConfig {
    pub(crate) connect_timeout: Duration,
    pub(crate) total_timeout: Duration,
    pub(crate) max_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceReadLimits {
    pub(crate) deadline: Instant,
    pub(crate) max_bytes: usize,
}

#[derive(Debug)]
pub(crate) enum BodyReadError {
    TooLarge { attempted: usize, limit: usize },
    Timeout,
    Transport(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PublicTarget {
    Ip(SocketAddr),
    Domain { host: String, port: u16 },
}

pub(crate) fn authority_has_userinfo(raw: &str, url: &Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return true;
    }
    let trimmed = raw.trim();
    if trimmed.bytes().any(|b| b.is_ascii_control() || b == b'\\') {
        return true;
    }
    let rest = match trimmed.split_once(':') {
        Some((scheme, after)) if !scheme.contains(['/', '?', '#']) => {
            let Some(after) = after.strip_prefix("//") else {
                return true;
            };
            Some(after)
        }
        _ => trimmed.strip_prefix("//"),
    };
    let Some(rest) = rest else {
        return false;
    };
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    authority.is_empty() || authority.contains('@')
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    if let Some(bracketed) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return bracketed
            .parse::<Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Validates a trusted administrator-configured HTTP endpoint (transport or OAuth;
/// not untrusted remote input): requires HTTPS, or HTTP solely for exact `localhost`
/// or loopback IPs (`127/8`, `::1`), and rejects embedded URL credentials.
pub(crate) fn validate_configured_http_url(raw: &str, context: &str) -> Result<Url, McpError> {
    let url = Url::parse(raw).map_err(|_| McpError::Config(format!("Invalid {context} URL")))?;
    let Some(host) = url.host_str() else {
        return Err(McpError::Config(format!(
            "{context} URL must include a host"
        )));
    };
    let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && is_loopback_host(host));
    if !scheme_ok || authority_has_userinfo(raw, &url) {
        return Err(McpError::Config(format!(
            "{context} requires HTTPS or loopback HTTP without URL credentials"
        )));
    }
    Ok(url)
}

/// Dual HTTP client for administrator-configured endpoints (`HttpTransport`,
/// `HttpSseTransport`, `ModernHttp`, and `OAuthConfig`).
///
/// Both clients disable automatic redirects (`Policy::none()`) and Referer
/// headers (`.referer(false)`). All `http://` targets and loopback `https://`
/// targets (`localhost`, `127/8`, `[::1]`) use `loopback`, which disables
/// environment proxies (preventing `HTTP_PROXY`/`HTTPS_PROXY` from
/// intercepting loopback bearer tokens or OAuth client secrets) and pins
/// `"localhost"` to loopback (`127.0.0.1`, `::1`).
/// Non-loopback `https://` targets use `https`, preserving HTTPS proxy support.
#[derive(Clone)]
pub(crate) struct ConfiguredHttpClient {
    https: Client,
    loopback: Client,
}

impl ConfiguredHttpClient {
    pub(crate) fn new(connect_timeout: Duration) -> Self {
        let https = Client::builder()
            .redirect(Policy::none())
            .referer(false)
            .connect_timeout(connect_timeout)
            .build()
            .expect("HTTP client builds as Client::new() does");
        let loopback_addrs = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
        ];
        let loopback = Client::builder()
            .redirect(Policy::none())
            .referer(false)
            .no_proxy()
            .resolve_to_addrs("localhost", &loopback_addrs)
            .connect_timeout(connect_timeout)
            .build()
            .expect("HTTP client builds as Client::new() does");
        Self { https, loopback }
    }

    pub(crate) fn for_url(&self, url: &Url) -> &Client {
        if url.scheme() == "http" || url.host_str().is_some_and(is_loopback_host) {
            &self.loopback
        } else {
            &self.https
        }
    }
}

pub(crate) struct RedirectRequest {
    pub(crate) url: Url,
    pub(crate) method: reqwest::Method,
    pub(crate) body: Option<Vec<u8>>,
    pub(crate) deadline: Instant,
}

fn next_same_origin_hop(initial: &Url, current: &Url, resp: &Response) -> Option<Url> {
    if !matches!(resp.status().as_u16(), 301..=303 | 307 | 308) {
        return None;
    }
    let raw_loc = resp
        .headers()
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()?;
    let resolved = current.join(raw_loc.trim()).ok()?;
    if resolved.origin() != initial.origin() || authority_has_userinfo(raw_loc, &resolved) {
        return None;
    }
    Some(resolved)
}

/// Sends an HTTP request under `deadline`, manually following up to 10 redirects
/// strictly within the initial origin and rejecting raw `Location` headers with
/// embedded credentials (including bare `@`, scheme-relative, or empty-authority userinfo).
pub(crate) async fn send_same_origin_request<F>(
    mut req: RedirectRequest,
    mut build: F,
) -> Result<Response, McpError>
where
    F: FnMut(reqwest::Method, &Url, Option<&[u8]>) -> reqwest::RequestBuilder,
{
    let initial = req.url.clone();
    let mut hops = 0usize;
    loop {
        let _ = remaining_timeout(req.deadline)?;
        let builder = build(req.method.clone(), &req.url, req.body.as_deref());
        let resp = tokio::time::timeout_at(req.deadline, builder.send())
            .await
            .map_err(|_| McpError::ConnectionError("HTTP request timed out".to_string()))?
            .map_err(|e| McpError::ConnectionError(format!("HTTP send failed: {e}")))?;
        let _ = remaining_timeout(req.deadline)?;
        if hops == MAX_SAME_ORIGIN_REDIRECTS {
            return Ok(resp);
        }
        let Some(next_url) = next_same_origin_hop(&initial, &req.url, &resp) else {
            return Ok(resp);
        };
        if matches!(resp.status().as_u16(), 301..=303) {
            req.method = reqwest::Method::GET;
            req.body = None;
        }
        req.url = next_url;
        hops += 1;
    }
}

pub(crate) fn is_http_or_https_uri(uri: &str) -> bool {
    uri.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

pub(crate) fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let non_public = o[0] == 0
        || o[0] == 10
        || (o[0] == 100 && (64..=127).contains(&o[1]))
        || o[0] == 127
        || (o[0] == 169 && o[1] == 254)
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2))
        || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 198 && (18..=19).contains(&o[1]))
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || o[0] >= 224;
    !non_public
}

pub(crate) fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let seg = ip.segments();
    if (seg[0] & 0xe000) != 0x2000 {
        return false;
    }
    let special = (seg[0] == 0x2001 && (seg[1] < 0x0200 || seg[1] == 0x0db8))
        || seg[0] == 0x2002
        || (seg[0] == 0x3fff && seg[1] < 0x1000);
    !special
}

pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_forbidden_domain(domain: &str) -> bool {
    let bare = domain.trim_end_matches('.').to_ascii_lowercase();
    bare.is_empty()
        || bare == "localhost"
        || bare.ends_with(".localhost")
        || bare.ends_with(".local")
        || bare.ends_with(".internal")
        || bare == "metadata.goog"
}

/// Validates a dynamic web resource URI: strictly requires public HTTPS
/// without embedded credentials and rejects local, metadata, or non-public
/// IP literals before any DNS resolution.
pub(crate) fn validate_public_https_url(raw: &str) -> Result<(Url, PublicTarget), McpError> {
    let url =
        Url::parse(raw).map_err(|_| McpError::Forbidden("Invalid dynamic resource URL".into()))?;
    if url.scheme() != "https" || authority_has_userinfo(raw, &url) {
        return Err(McpError::Forbidden(
            "Dynamic web resources require public HTTPS without URL credentials".into(),
        ));
    }
    let raw_host = url.host_str().unwrap_or("");
    let port = url.port_or_known_default().unwrap_or(443);
    let host_unbracketed = raw_host.trim_matches(['[', ']']);
    let target = if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(McpError::Forbidden(
                "Dynamic web resource target IP is not public".into(),
            ));
        }
        PublicTarget::Ip(SocketAddr::new(ip, port))
    } else {
        if is_forbidden_domain(raw_host) {
            return Err(McpError::Forbidden(
                "Dynamic web resource host is not public".into(),
            ));
        }
        PublicTarget::Domain {
            host: raw_host.to_string(),
            port,
        }
    };
    Ok((url, target))
}

pub(crate) fn vet_public_socket_addrs(addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, McpError> {
    if addrs.is_empty() {
        return Err(McpError::Forbidden(
            "Dynamic web resource host resolved to no addresses".into(),
        ));
    }
    if addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
        return Err(McpError::Forbidden(
            "Dynamic web resource host resolved to a non-public address".into(),
        ));
    }
    Ok(addrs)
}

pub(crate) fn remaining_timeout(deadline: Instant) -> Result<Duration, McpError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(McpError::ConnectionError(
            "HTTP request timed out before completion".into(),
        ));
    }
    Ok(deadline.saturating_duration_since(now))
}

pub(crate) async fn system_lookup_host(
    host: String,
    port: u16,
) -> std::io::Result<Vec<SocketAddr>> {
    Ok(tokio::net::lookup_host((host.as_str(), port))
        .await?
        .collect())
}

pub(crate) async fn resolve_public_addrs<F, Fut>(
    host: &str,
    port: u16,
    deadline: Instant,
    resolver: F,
) -> Result<Vec<SocketAddr>, McpError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    let remaining = remaining_timeout(deadline)?;
    let addrs = tokio::time::timeout(remaining, resolver(host.to_string(), port))
        .await
        .map_err(|_| McpError::ConnectionError("Dynamic resource DNS resolution timed out".into()))?
        .map_err(|e| {
            McpError::ConnectionError(format!("Dynamic resource DNS lookup failed: {e}"))
        })?;
    vet_public_socket_addrs(addrs)
}

pub(crate) fn build_pinned_resource_client_builder(
    pin_domain: Option<(&str, &[SocketAddr])>,
    connect_timeout: Duration,
) -> reqwest::ClientBuilder {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .connect_timeout(connect_timeout);
    if let Some((domain, addrs)) = pin_domain {
        builder = builder.resolve_to_addrs(domain, addrs);
    }
    builder
}

#[cfg(test)]
pub(crate) fn build_pinned_resource_client(
    pin_domain: Option<(&str, &[SocketAddr])>,
    connect_timeout: Duration,
) -> Client {
    build_pinned_resource_client_builder(pin_domain, connect_timeout)
        .build()
        .expect("HTTP client builds as Client::new() does")
}

pub(crate) async fn prepare_resource_builder_with<F, Fut>(
    raw_uri: &str,
    config: ResourceFetchConfig,
    deadline: Instant,
    resolve_and_vet: F,
) -> Result<(Url, reqwest::ClientBuilder), McpError>
where
    F: FnOnce(String, u16, Instant) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<SocketAddr>, McpError>>,
{
    let (url, target) = validate_public_https_url(raw_uri)?;
    let pinned = match target {
        PublicTarget::Ip(_) => None,
        PublicTarget::Domain { host, port } => {
            let addrs = resolve_and_vet(host.clone(), port, deadline).await?;
            Some((host, addrs))
        }
    };
    let pin_ref = pinned.as_ref().map(|(h, a)| (h.as_str(), a.as_slice()));
    Ok((
        url,
        build_pinned_resource_client_builder(pin_ref, config.connect_timeout),
    ))
}

pub(crate) async fn prepare_public_resource_client<F, Fut>(
    raw_uri: &str,
    config: ResourceFetchConfig,
    deadline: Instant,
    resolver: F,
) -> Result<(Url, Client), McpError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    let (url, builder) =
        prepare_resource_builder_with(raw_uri, config, deadline, |host, port, dl| async move {
            resolve_public_addrs(&host, port, dl, resolver).await
        })
        .await?;
    let client = builder
        .build()
        .expect("HTTP client builds as Client::new() does");
    Ok((url, client))
}

fn check_body_deadline(deadline: Instant) -> Result<(), BodyReadError> {
    if Instant::now() >= deadline {
        Err(BodyReadError::Timeout)
    } else {
        Ok(())
    }
}

/// Streams a response body chunk-by-chunk under a shared total deadline,
/// checking decoded byte counts before appending any chunk and enforcing
/// `deadline` both before and after each await.
pub(crate) async fn read_bounded_body(
    response: &mut Response,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<u8>, BodyReadError> {
    let mut bytes = Vec::new();
    loop {
        check_body_deadline(deadline)?;
        let chunk = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| BodyReadError::Timeout)?
            .map_err(|e| BodyReadError::Transport(e.to_string()))?;
        check_body_deadline(deadline)?;
        let Some(chunk) = chunk else {
            return Ok(bytes);
        };
        let attempted = bytes.len().saturating_add(chunk.len());
        if attempted > max_bytes {
            return Err(BodyReadError::TooLarge {
                attempted,
                limit: max_bytes,
            });
        }
        bytes.extend_from_slice(&chunk);
    }
}

#[cfg(test)]
#[path = "http_security_loopback_tests.rs"]
mod loopback_tests;
