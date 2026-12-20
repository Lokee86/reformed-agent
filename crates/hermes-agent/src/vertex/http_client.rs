//! Owned hardened async HTTP transport for Vertex OAuth2 and GCE metadata calls.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::StatusCode;
use tokio::time::Instant;

use super::validate::ValidatedEndpoint;

pub(super) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const DEFAULT_TOKEN_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_METADATA_DETECT_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const MAX_METADATA_GET_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const DEFAULT_GCLOUD_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const MAX_TOKEN_RESPONSE_BYTES: usize = 256 * 1024;
pub(super) const MAX_METADATA_BODY_BYTES: usize = 64 * 1024;
const MAX_BACKOFF_SHIFT: u32 = 3;

#[cfg(test)]
struct SharedDnsResolver(std::sync::Arc<dyn reqwest::dns::Resolve>);

#[cfg(test)]
impl reqwest::dns::Resolve for SharedDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        self.0.resolve(name)
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum TestPause {
    AfterSend(Duration),
    AfterEof(Duration),
}

pub(super) struct VertexHttpPolicy {
    pub(super) connect_timeout: Duration,
    pub(super) token_total_timeout: Duration,
    pub(super) metadata_detect_cap: Duration,
    pub(super) metadata_get_cap: Duration,
    pub(super) gcloud_timeout: Duration,
    pub(super) max_token_bytes: usize,
    pub(super) max_metadata_bytes: usize,
    pub(super) backoff_base: Duration,
    #[cfg(test)]
    pub(super) dns_resolver: Option<std::sync::Arc<dyn reqwest::dns::Resolve>>,
    #[cfg(test)]
    pub(super) force_no_proxy: bool,
    #[cfg(test)]
    pub(super) test_pause: Option<TestPause>,
    #[cfg(test)]
    pub(super) gce_product_name_override: Option<bool>,
    #[cfg(test)]
    pub(super) waiter_registered: Option<std::sync::Arc<tokio::sync::Notify>>,
}

impl Default for VertexHttpPolicy {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            token_total_timeout: DEFAULT_TOKEN_TOTAL_TIMEOUT,
            metadata_detect_cap: MAX_METADATA_DETECT_TOTAL_TIMEOUT,
            metadata_get_cap: MAX_METADATA_GET_TOTAL_TIMEOUT,
            gcloud_timeout: DEFAULT_GCLOUD_TIMEOUT,
            max_token_bytes: MAX_TOKEN_RESPONSE_BYTES,
            max_metadata_bytes: MAX_METADATA_BODY_BYTES,
            backoff_base: Duration::from_secs(1),
            #[cfg(test)]
            dns_resolver: None,
            #[cfg(test)]
            force_no_proxy: false,
            #[cfg(test)]
            test_pause: None,
            #[cfg(test)]
            gce_product_name_override: None,
            #[cfg(test)]
            waiter_registered: None,
        }
    }
}

pub(super) enum BoundedHttpError {
    TimedOut,
    Transport,
    BodyRead,
    BodyTooLarge,
}

pub(super) struct BoundedHttpResponse {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: Vec<u8>,
}

pub(super) fn compute_deadline(timeout: Duration) -> Result<Instant, String> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| "Vertex HTTP request deadline overflow".to_string())
}

pub(super) fn attempt_deadline(overall: Instant, per_attempt: Duration) -> Instant {
    Instant::now()
        .checked_add(per_attempt)
        .map_or(overall, |limit| overall.min(limit))
}

pub(super) fn remaining_budget(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    (!remaining.is_zero()).then_some(remaining)
}

pub(super) fn client_build_error(_: reqwest::Error) -> String {
    "Vertex HTTP client initialization failed".to_string()
}

pub(super) fn build_client(
    endpoint: &ValidatedEndpoint,
    always_no_proxy: bool,
    policy: &VertexHttpPolicy,
    deadline: Instant,
) -> Result<reqwest::Client, String> {
    let remaining =
        remaining_budget(deadline).ok_or_else(|| "Vertex HTTP request timed out".to_string())?;
    let connect_limit = policy.connect_timeout.min(remaining);
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .connect_timeout(connect_limit);
    if always_no_proxy || endpoint.is_loopback {
        builder = builder.no_proxy();
    }
    if endpoint.is_localhost_domain {
        let addrs = [
            SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.port)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, endpoint.port)),
        ];
        builder = builder.resolve_to_addrs("localhost", &addrs);
    }
    #[cfg(test)]
    {
        if policy.force_no_proxy {
            builder = builder.no_proxy();
        }
        if let Some(resolver) = policy.dns_resolver.as_ref() {
            builder = builder.dns_resolver(std::sync::Arc::new(SharedDnsResolver(
                std::sync::Arc::clone(resolver),
            )));
        }
    }
    builder.build().map_err(client_build_error)
}

fn classify_send_error(err: &reqwest::Error) -> BoundedHttpError {
    if err.is_timeout() {
        BoundedHttpError::TimedOut
    } else {
        BoundedHttpError::Transport
    }
}

pub(super) async fn send_headers_only(
    request: reqwest::RequestBuilder,
    #[allow(unused_variables)] policy: &VertexHttpPolicy,
    deadline: Instant,
) -> Result<(StatusCode, HeaderMap), BoundedHttpError> {
    let result = tokio::time::timeout_at(deadline, request.send())
        .await
        .map_err(|_| BoundedHttpError::TimedOut)?;
    #[cfg(test)]
    if let Some(TestPause::AfterSend(pause)) = policy.test_pause {
        tokio::time::sleep(pause).await;
    }
    if remaining_budget(deadline).is_none() {
        return Err(BoundedHttpError::TimedOut);
    }
    let response = result.map_err(|err| classify_send_error(&err))?;
    Ok((response.status(), response.headers().clone()))
}

pub(super) async fn send_bounded_response(
    request: reqwest::RequestBuilder,
    max_bytes: usize,
    #[allow(unused_variables)] policy: &VertexHttpPolicy,
    deadline: Instant,
) -> Result<BoundedHttpResponse, BoundedHttpError> {
    let result = tokio::time::timeout_at(deadline, request.send())
        .await
        .map_err(|_| BoundedHttpError::TimedOut)?;
    #[cfg(test)]
    if let Some(TestPause::AfterSend(pause)) = policy.test_pause {
        tokio::time::sleep(pause).await;
    }
    if remaining_budget(deadline).is_none() {
        return Err(BoundedHttpError::TimedOut);
    }
    let mut response = result.map_err(|err| classify_send_error(&err))?;
    let status = response.status();
    let headers = response.headers().clone();
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(BoundedHttpError::BodyTooLarge);
    }
    let body = read_bounded_chunks(&mut response, max_bytes, policy, deadline).await?;
    Ok(BoundedHttpResponse {
        status,
        headers,
        body,
    })
}

async fn read_bounded_chunks(
    response: &mut reqwest::Response,
    max_bytes: usize,
    #[allow(unused_variables)] policy: &VertexHttpPolicy,
    deadline: Instant,
) -> Result<Vec<u8>, BoundedHttpError> {
    let mut body = Vec::new();
    let mut total: usize = 0;
    loop {
        let result = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| BoundedHttpError::TimedOut)?;
        #[cfg(test)]
        if matches!(&result, Ok(None)) {
            if let Some(TestPause::AfterEof(pause)) = policy.test_pause {
                tokio::time::sleep(pause).await;
            }
        }
        if remaining_budget(deadline).is_none() {
            return Err(BoundedHttpError::TimedOut);
        }
        let Some(chunk) = result.map_err(|_| BoundedHttpError::BodyRead)? else {
            return Ok(body);
        };
        let next = total
            .checked_add(chunk.len())
            .filter(|&len| len <= max_bytes)
            .ok_or(BoundedHttpError::BodyTooLarge)?;
        body.extend_from_slice(&chunk);
        total = next;
    }
}

/// Bounded exponential backoff that never sleeps past `deadline`.
pub(super) async fn sleep_bounded_backoff(
    attempt: u32,
    policy: &VertexHttpPolicy,
    deadline: Instant,
) -> bool {
    let Some(remaining) = remaining_budget(deadline) else {
        return false;
    };
    let factor = 1u32 << attempt.saturating_sub(1).min(MAX_BACKOFF_SHIFT);
    let delay = policy.backoff_base.saturating_mul(factor);
    if delay >= remaining {
        return false;
    }
    tokio::time::sleep(delay).await;
    remaining_budget(deadline).is_some()
}
