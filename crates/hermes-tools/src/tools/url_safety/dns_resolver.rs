//! Connect-time DNS-pinning `reqwest::dns::Resolve` and opaque safe client.
//!
//! Resolves each hostname once per new connection inside [`SafePublicDnsResolver`],
//! collects every returned IP, and rejects errors, empty answers, metadata hosts,
//! or any disallowed address before any socket connects.

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, ClientBuilder};

use super::checked_fetch::CheckedFetchError;
use super::{global_allow_private_urls, is_always_blocked_ip, is_blocked_ip, is_metadata_hostname};

/// Default per-connection connect timeout (capped by remaining total budget).
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(super) struct BlockedDnsError;

impl fmt::Display for BlockedDnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("blocked DNS resolution")
    }
}

impl StdError for BlockedDnsError {}

type LookupFuture = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;
type LookupFn = Arc<dyn Fn(String) -> LookupFuture + Send + Sync>;

/// Policy controlling whether private/loopback addresses are ever permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckedFetchPolicy {
    /// Strict public-only mode: disables `HERMES_ALLOW_PRIVATE_URLS` and QQ
    /// benchmark exceptions unconditionally.
    StrictPublic,
    /// Gateway media mode: honors explicit `HERMES_ALLOW_PRIVATE_URLS` while
    /// always blocking metadata/cloud-IMDS/WireServer/NAT64-local/Teredo
    /// addresses and disabling QQ benchmark exceptions during DNS resolution.
    HonorPrivateUrlsConfig,
}

/// Approved connection-pool limits for [`SafeFetchClient::with_pool_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafeFetchPoolLimits {
    pub pool_idle_timeout: Duration,
    pub pool_max_idle_per_host: usize,
}

fn is_strict_non_public_ipv4(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2))
        || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || o[0] >= 240
}

fn is_strict_non_public_ipv6(ip: &Ipv6Addr) -> bool {
    let s = ip.segments();
    if (s[0] & 0xe000) != 0x2000
        || (s[0] == 0x2001 && s[1] < 0x0200)
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x3fff && (s[1] & 0xf000) == 0)
    {
        return true;
    }
    if let [0x2002, hi, lo, ..] = s {
        let v4 = IpAddr::V4(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)));
        return !is_ip_allowed_for_policy(&v4, CheckedFetchPolicy::StrictPublic);
    }
    false
}

fn is_strict_non_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_strict_non_public_ipv4(v4),
        IpAddr::V6(v6) => is_strict_non_public_ipv6(v6),
    }
}

pub(crate) fn is_ip_allowed_for_policy(ip: &IpAddr, policy: CheckedFetchPolicy) -> bool {
    if is_always_blocked_ip(ip) {
        return false;
    }
    match policy {
        CheckedFetchPolicy::StrictPublic => !is_blocked_ip(ip) && !is_strict_non_public_ip(ip),
        CheckedFetchPolicy::HonorPrivateUrlsConfig => {
            global_allow_private_urls() || !is_blocked_ip(ip)
        }
    }
}

fn default_lookup(host: String) -> LookupFuture {
    // Dropping a timed-out `lookup_host` future stops awaiting immediately,
    // though underlying OS `getaddrinfo` work on Tokio's blocking pool cannot
    // be forcibly cancelled.
    Box::pin(async move {
        let iter = tokio::net::lookup_host((host.as_str(), 0)).await?;
        Ok(iter.collect())
    })
}

fn blocked_dns_err() -> Box<dyn StdError + Send + Sync> {
    Box::new(BlockedDnsError)
}

/// Connect-time `reqwest::dns::Resolve` implementation that validates every
/// resolved IP against [`CheckedFetchPolicy`] before returning any socket.
pub struct SafePublicDnsResolver {
    policy: CheckedFetchPolicy,
    lookup: LookupFn,
}

impl SafePublicDnsResolver {
    pub fn new(policy: CheckedFetchPolicy) -> Self {
        Self {
            policy,
            lookup: Arc::new(default_lookup),
        }
    }

    pub fn strict() -> Self {
        Self::new(CheckedFetchPolicy::StrictPublic)
    }

    #[cfg(test)]
    pub(crate) fn with_lookup<F, Fut>(policy: CheckedFetchPolicy, lookup: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'static,
    {
        Self {
            policy,
            lookup: Arc::new(move |host| Box::pin(lookup(host))),
        }
    }

    pub(crate) async fn resolve_host(
        &self,
        host: &str,
    ) -> Result<Vec<SocketAddr>, Box<dyn StdError + Send + Sync>> {
        let host = host.to_ascii_lowercase();
        if is_metadata_hostname(&host) {
            return Err(blocked_dns_err());
        }
        let addrs = (self.lookup)(host).await.map_err(|_| blocked_dns_err())?;
        if addrs.is_empty()
            || !addrs
                .iter()
                .all(|addr| is_ip_allowed_for_policy(&addr.ip(), self.policy))
        {
            return Err(blocked_dns_err());
        }
        Ok(addrs)
    }
}

impl Resolve for SafePublicDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let resolver = Self {
            policy: self.policy,
            lookup: Arc::clone(&self.lookup),
        };
        Box::pin(async move {
            let addrs = resolver.resolve_host(&host).await?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Opaque HTTP client bound to its [`CheckedFetchPolicy`].
///
/// Constructed exclusively from approved settings so callers cannot attach
/// `.resolve(...)` DNS overrides, proxies, auto-redirects, or mismatched DNS
/// policies.
#[derive(Clone)]
pub struct SafeFetchClient {
    client: Client,
    policy: CheckedFetchPolicy,
}

impl fmt::Debug for SafeFetchClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SafeFetchClient")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl SafeFetchClient {
    /// Build a safe fetch client for `policy` with `.no_proxy()`,
    /// `Policy::none()`, `.referer(false)`, bounded connect timeout, and
    /// connect-time DNS pinning.
    pub fn new(
        policy: CheckedFetchPolicy,
        connect_timeout: Duration,
    ) -> Result<Self, CheckedFetchError> {
        Self::build_internal(
            Client::builder(),
            policy,
            Arc::new(SafePublicDnsResolver::new(policy)),
            connect_timeout,
        )
    }

    /// Build a strict public-only safe fetch client.
    pub fn strict(connect_timeout: Duration) -> Result<Self, CheckedFetchError> {
        Self::new(CheckedFetchPolicy::StrictPublic, connect_timeout)
    }

    /// Build a safe fetch client with explicit connection-pool limits.
    pub fn with_pool_limits(
        policy: CheckedFetchPolicy,
        connect_timeout: Duration,
        pool: SafeFetchPoolLimits,
    ) -> Result<Self, CheckedFetchError> {
        let builder = Client::builder()
            .pool_idle_timeout(pool.pool_idle_timeout)
            .pool_max_idle_per_host(pool.pool_max_idle_per_host);
        Self::build_internal(
            builder,
            policy,
            Arc::new(SafePublicDnsResolver::new(policy)),
            connect_timeout,
        )
    }

    /// The [`CheckedFetchPolicy`] permanently bound to this client's resolver.
    pub fn policy(&self) -> CheckedFetchPolicy {
        self.policy
    }

    pub(super) fn inner(&self) -> &Client {
        &self.client
    }

    #[cfg(test)]
    pub(crate) fn with_test_resolver<R: Resolve + 'static>(
        policy: CheckedFetchPolicy,
        resolver: Arc<R>,
        connect_timeout: Duration,
    ) -> Result<Self, CheckedFetchError> {
        Self::build_internal(Client::builder(), policy, resolver, connect_timeout)
    }

    #[cfg(test)]
    pub(crate) fn from_test_builder(
        builder: ClientBuilder,
        policy: CheckedFetchPolicy,
        connect_timeout: Duration,
    ) -> Result<Self, CheckedFetchError> {
        Self::build_internal(
            builder,
            policy,
            Arc::new(SafePublicDnsResolver::new(policy)),
            connect_timeout,
        )
    }

    fn build_internal<R: Resolve + 'static>(
        builder: ClientBuilder,
        policy: CheckedFetchPolicy,
        resolver: Arc<R>,
        connect_timeout: Duration,
    ) -> Result<Self, CheckedFetchError> {
        let client = builder
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .connect_timeout(connect_timeout)
            .dns_resolver(resolver)
            .build()
            .map_err(|_| CheckedFetchError::ClientBuildFailed)?;
        Ok(Self { client, policy })
    }
}

#[cfg(test)]
#[path = "dns_resolver_tests.rs"]
mod tests;
