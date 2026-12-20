//! Private connect-time DNS-pinning HTTP GET client for `@url` context references.

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, CONTENT_ENCODING, LOCATION};
use reqwest::{Client, ClientBuilder, Response};
use tokio::time::Instant;
use url::Url;

use super::url_policy::{
    is_blocked_hostname, is_blocked_ip, raw_location_is_unsafe, validate_hop_url, UrlFetchError,
    BLOCKED_REDIRECT_MSG, BLOCKED_URL_MSG,
};

pub(super) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const MAX_REDIRECTS: usize = 5;

#[cfg(test)]
tokio::task_local! {
    pub(super) static CHUNK_RECEIVED_NOTIFY: Arc<tokio::sync::Notify>;
}

#[derive(Debug)]
struct BlockedDnsError;

impl fmt::Display for BlockedDnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("blocked DNS resolution")
    }
}

impl StdError for BlockedDnsError {}

type LookupFuture = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;
type LookupFn = Arc<dyn Fn(String) -> LookupFuture + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UrlFetchOptions {
    pub(super) max_redirects: usize,
    pub(super) max_bytes: u64,
}

impl UrlFetchOptions {
    pub(super) fn new(max_bytes: u64) -> Self {
        Self {
            max_redirects: MAX_REDIRECTS,
            max_bytes,
        }
    }
}

fn default_lookup(host: String) -> LookupFuture {
    Box::pin(async move {
        let iter = tokio::net::lookup_host((host.as_str(), 0)).await?;
        Ok(iter.collect())
    })
}

fn blocked_dns_err() -> Box<dyn StdError + Send + Sync> {
    Box::new(BlockedDnsError)
}

pub(super) struct PublicOnlyDnsResolver {
    lookup: LookupFn,
}

impl fmt::Debug for PublicOnlyDnsResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicOnlyDnsResolver")
            .finish_non_exhaustive()
    }
}

impl PublicOnlyDnsResolver {
    pub(super) fn new() -> Self {
        Self {
            lookup: Arc::new(default_lookup),
        }
    }

    #[cfg(test)]
    pub(super) fn with_lookup<F, Fut>(lookup: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'static,
    {
        Self {
            lookup: Arc::new(move |host| Box::pin(lookup(host))),
        }
    }

    pub(super) async fn resolve_host(
        &self,
        host: &str,
    ) -> Result<Vec<SocketAddr>, Box<dyn StdError + Send + Sync>> {
        if is_blocked_hostname(host) {
            return Err(blocked_dns_err());
        }
        let addrs = (self.lookup)(host.to_ascii_lowercase())
            .await
            .map_err(|_| blocked_dns_err())?;
        if addrs.is_empty() || !addrs.iter().all(|addr| !is_blocked_ip(&addr.ip())) {
            return Err(blocked_dns_err());
        }
        Ok(addrs)
    }
}

impl Resolve for PublicOnlyDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let resolver = Self {
            lookup: Arc::clone(&self.lookup),
        };
        Box::pin(async move {
            let addrs = resolver.resolve_host(&host).await?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Opaque strict public-only HTTP client for `@url` context references.
#[derive(Clone)]
pub(super) struct UrlFetchClient {
    client: Client,
}

impl fmt::Debug for UrlFetchClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UrlFetchClient").finish_non_exhaustive()
    }
}

impl UrlFetchClient {
    pub(super) fn new(connect_timeout: Duration) -> Result<Self, UrlFetchError> {
        Self::build_internal(
            Client::builder(),
            Arc::new(PublicOnlyDnsResolver::new()),
            connect_timeout,
        )
    }

    #[cfg(test)]
    pub(super) fn with_test_resolver<R: Resolve + 'static>(
        resolver: Arc<R>,
        connect_timeout: Duration,
    ) -> Result<Self, UrlFetchError> {
        Self::build_internal(Client::builder(), resolver, connect_timeout)
    }

    #[cfg(test)]
    pub(super) fn from_test_builder(
        builder: ClientBuilder,
        connect_timeout: Duration,
    ) -> Result<Self, UrlFetchError> {
        Self::build_internal(
            builder,
            Arc::new(PublicOnlyDnsResolver::new()),
            connect_timeout,
        )
    }

    fn build_internal<R: Resolve + 'static>(
        builder: ClientBuilder,
        resolver: Arc<R>,
        connect_timeout: Duration,
    ) -> Result<Self, UrlFetchError> {
        let client = builder
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .connect_timeout(connect_timeout)
            .dns_resolver(resolver)
            .build()
            .map_err(|_| UrlFetchError::ClientBuildFailed)?;
        Ok(Self { client })
    }
}

#[cfg(test)]
pub(super) fn deadline_after(timeout: Duration) -> Result<Instant, UrlFetchError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or(UrlFetchError::Timeout)
}

pub(super) fn remaining_budget(deadline: Instant) -> Result<Duration, UrlFetchError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(UrlFetchError::Timeout);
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

fn classify_send_error(err: &reqwest::Error, is_redirect: bool) -> UrlFetchError {
    if err.is_timeout() {
        return UrlFetchError::Timeout;
    }
    if error_has_blocked_dns(err) {
        return UrlFetchError::Blocked(if is_redirect {
            BLOCKED_REDIRECT_MSG
        } else {
            BLOCKED_URL_MSG
        });
    }
    UrlFetchError::ConnectFailed
}

pub(super) fn resolve_redirect_hop(
    current: &Url,
    headers: &HeaderMap,
) -> Result<Url, UrlFetchError> {
    let mut locations = headers.get_all(LOCATION).iter();
    let Some(first) = locations.next() else {
        return Err(UrlFetchError::InvalidRedirect("missing Location header"));
    };
    if locations.next().is_some() {
        return Err(UrlFetchError::InvalidRedirect("multiple Location headers"));
    }
    let loc = std::str::from_utf8(first.as_bytes())
        .map_err(|_| UrlFetchError::InvalidRedirect("non-UTF-8 Location header"))?;
    if raw_location_is_unsafe(loc) {
        return Err(UrlFetchError::InvalidRedirect("unsafe redirect authority"));
    }
    let next = current
        .join(loc)
        .map_err(|_| UrlFetchError::InvalidRedirect("malformed Location header"))?;
    if current.scheme() == "https" && next.scheme() != "https" {
        return Err(UrlFetchError::Blocked(
            "redirect protocol downgrade is not allowed",
        ));
    }
    validate_hop_url(next.as_str(), true)
}

pub(super) fn advance_body_len(
    total: u64,
    chunk_len: usize,
    max_bytes: u64,
) -> Result<u64, UrlFetchError> {
    let next = total
        .checked_add(chunk_len as u64)
        .ok_or(UrlFetchError::BodySizeOverflow)?;
    if max_bytes > 0 && next > max_bytes {
        return Err(UrlFetchError::BodyLimitExceeded {
            received: next,
            max_bytes,
        });
    }
    Ok(next)
}

pub(super) fn verify_complete_body(
    expected_len: Option<u64>,
    received: u64,
) -> Result<(), UrlFetchError> {
    if expected_len.is_some_and(|expected| received < expected) {
        return Err(UrlFetchError::BodyReadFailed);
    }
    Ok(())
}

async fn read_bounded_body(
    mut response: Response,
    deadline: Instant,
    max_bytes: u64,
) -> Result<Vec<u8>, UrlFetchError> {
    let expected_len = response
        .headers()
        .get(CONTENT_ENCODING)
        .is_none()
        .then(|| response.content_length())
        .flatten();
    let mut out = Vec::new();
    let mut received = 0u64;
    loop {
        let _ = remaining_budget(deadline)?;
        let next_res = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| UrlFetchError::Timeout)?;
        let _ = remaining_budget(deadline)?;
        let next = next_res.map_err(|_| UrlFetchError::BodyReadFailed)?;
        match next {
            Some(chunk) => {
                received = advance_body_len(received, chunk.len(), max_bytes)?;
                out.extend_from_slice(&chunk);
                #[cfg(test)]
                let _ = CHUNK_RECEIVED_NOTIFY.try_with(|notify| notify.notify_one());
            }
            None => {
                verify_complete_body(expected_len, received)?;
                return Ok(out);
            }
        }
    }
}

#[cfg(test)]
pub(super) async fn fetch_url_bytes(
    client: &UrlFetchClient,
    raw_url: &str,
    options: UrlFetchOptions,
    timeout: Duration,
) -> Result<Vec<u8>, UrlFetchError> {
    let deadline = deadline_after(timeout)?;
    fetch_url_bytes_until(client, raw_url, options, deadline).await
}

pub(super) async fn fetch_url_bytes_until(
    client: &UrlFetchClient,
    raw_url: &str,
    options: UrlFetchOptions,
    deadline: Instant,
) -> Result<Vec<u8>, UrlFetchError> {
    let max_redirects = options.max_redirects.min(MAX_REDIRECTS);
    let mut current = validate_hop_url(raw_url, false)?;

    for hop in 0..=max_redirects {
        let _ = remaining_budget(deadline)?;
        let send_res =
            tokio::time::timeout_at(deadline, client.client.get(current.as_str()).send())
                .await
                .map_err(|_| UrlFetchError::Timeout)?;
        let _ = remaining_budget(deadline)?;
        let resp = send_res.map_err(|e| classify_send_error(&e, hop > 0))?;

        let status = resp.status();
        if matches!(status.as_u16(), 301..=303 | 307 | 308) {
            if hop < max_redirects {
                current = resolve_redirect_hop(&current, resp.headers())?;
            }
            continue;
        }
        if !status.is_success() {
            return Err(UrlFetchError::HttpStatus(status.as_u16()));
        }
        if let Some(declared) = resp
            .content_length()
            .filter(|&declared| options.max_bytes > 0 && declared > options.max_bytes)
        {
            return Err(UrlFetchError::ContentLengthExceeded {
                declared,
                max_bytes: options.max_bytes,
            });
        }
        return read_bounded_body(resp, deadline, options.max_bytes).await;
    }
    Err(UrlFetchError::TooManyRedirects)
}
