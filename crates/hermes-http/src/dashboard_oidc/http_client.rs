//! Owned hardened async HTTP transport for dashboard OIDC requests.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use serde::de::DeserializeOwned;
use tokio::time::Instant;

use super::validate::ValidatedEndpoint;

pub(super) const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const MAX_DISCOVERY_BODY_BYTES: usize = 256 * 1024;
pub(super) const MAX_TOKEN_BODY_BYTES: usize = 256 * 1024;
pub(super) const MAX_JWKS_BODY_BYTES: usize = 512 * 1024;

#[cfg(test)]
struct SharedDnsResolver(std::sync::Arc<dyn reqwest::dns::Resolve>);

#[cfg(test)]
impl reqwest::dns::Resolve for SharedDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        self.0.resolve(name)
    }
}

pub(super) struct OidcHttpPolicy {
    pub(super) total_timeout: Duration,
    pub(super) connect_timeout: Duration,
    pub(super) max_discovery_bytes: usize,
    pub(super) max_token_bytes: usize,
    pub(super) max_jwks_bytes: usize,
    #[cfg(test)]
    pub(super) dns_resolver: Option<std::sync::Arc<dyn reqwest::dns::Resolve>>,
    #[cfg(test)]
    pub(super) force_no_proxy: bool,
    #[cfg(test)]
    pub(super) post_eof_pause: Option<Duration>,
    #[cfg(test)]
    pub(super) first_chunk_seen: Option<std::sync::Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    pub(super) eof_reached: Option<std::sync::Arc<tokio::sync::Notify>>,
}

impl Default for OidcHttpPolicy {
    fn default() -> Self {
        Self {
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_discovery_bytes: MAX_DISCOVERY_BODY_BYTES,
            max_token_bytes: MAX_TOKEN_BODY_BYTES,
            max_jwks_bytes: MAX_JWKS_BODY_BYTES,
            #[cfg(test)]
            dns_resolver: None,
            #[cfg(test)]
            force_no_proxy: false,
            #[cfg(test)]
            post_eof_pause: None,
            #[cfg(test)]
            first_chunk_seen: None,
            #[cfg(test)]
            eof_reached: None,
        }
    }
}

pub(super) fn compute_deadline(timeout: Duration) -> Result<Instant, String> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| "OIDC request deadline overflow".to_string())
}

pub(super) fn remaining_budget(deadline: Instant, op: &str) -> Result<Duration, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!("OIDC {op} timed out"));
    }
    Ok(remaining)
}

pub(super) fn client_build_error(_: reqwest::Error) -> String {
    "OIDC HTTP client initialization failed".to_string()
}

fn classify_transport_error(op: &str, err: &reqwest::Error) -> String {
    if err.is_timeout() {
        format!("OIDC {op} timed out")
    } else {
        format!("OIDC {op} request failed")
    }
}

fn build_oidc_client(
    endpoint: &ValidatedEndpoint,
    policy: &OidcHttpPolicy,
    deadline: Instant,
    op: &str,
) -> Result<reqwest::Client, String> {
    let remaining = remaining_budget(deadline, op)?;
    let connect_limit = policy.connect_timeout.min(remaining);
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .connect_timeout(connect_limit);
    if endpoint.is_loopback {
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

#[tracing::instrument(skip_all)]
pub(super) async fn get_bounded_json<T: DeserializeOwned>(
    endpoint: &ValidatedEndpoint,
    op: &str,
    max_bytes: usize,
    policy: &OidcHttpPolicy,
    deadline: Instant,
) -> Result<T, String> {
    let client = build_oidc_client(endpoint, policy, deadline, op)?;
    let request = client
        .get(endpoint.url.clone())
        .header("Accept", "application/json")
        .header("User-Agent", "reformed-agent");
    execute_bounded_json(request, op, max_bytes, policy, deadline).await
}

#[tracing::instrument(skip_all)]
pub(super) async fn post_form_bounded_json<T: DeserializeOwned>(
    endpoint: &ValidatedEndpoint,
    form: &[(&str, String)],
    op: &str,
    max_bytes: usize,
    policy: &OidcHttpPolicy,
    deadline: Instant,
) -> Result<T, String> {
    let client = build_oidc_client(endpoint, policy, deadline, op)?;
    let request = client
        .post(endpoint.url.clone())
        .header("Accept", "application/json")
        .header("User-Agent", "reformed-agent")
        .form(form);
    execute_bounded_json(request, op, max_bytes, policy, deadline).await
}

#[tracing::instrument(skip_all)]
async fn execute_bounded_json<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
    op: &str,
    max_bytes: usize,
    #[allow(unused_variables)] policy: &OidcHttpPolicy,
    deadline: Instant,
) -> Result<T, String> {
    let result = tokio::time::timeout_at(deadline, request.send())
        .await
        .map_err(|_| format!("OIDC {op} timed out"))?;
    remaining_budget(deadline, op)?;
    let mut response = result.map_err(|err| classify_transport_error(op, &err))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(format!(
            "OIDC {op} redirect rejected (HTTP {})",
            status.as_u16()
        ));
    }
    if !status.is_success() {
        return Err(format!("OIDC {op} rejected (HTTP {})", status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(format!("OIDC {op} response exceeded size limit"));
    }
    let body = read_bounded_body(&mut response, op, max_bytes, policy, deadline).await?;
    serde_json::from_slice::<T>(&body).map_err(|_| format!("OIDC {op} response invalid"))
}

#[cfg(test)]
async fn maybe_run_eof_hook<T, E>(result: &Result<Option<T>, E>, policy: &OidcHttpPolicy) {
    if matches!(result, Ok(None)) {
        if let Some(eof) = policy.eof_reached.as_ref() {
            eof.notify_one();
        }
        if let Some(pause) = policy.post_eof_pause {
            tokio::time::sleep(pause).await;
        }
    }
}

#[cfg(test)]
fn notify_first_chunk(policy: &OidcHttpPolicy) {
    if let Some(seen) = policy.first_chunk_seen.as_ref() {
        seen.notify_one();
    }
}

async fn read_bounded_body(
    response: &mut reqwest::Response,
    op: &str,
    max_bytes: usize,
    #[allow(unused_variables)] policy: &OidcHttpPolicy,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    let mut total: usize = 0;
    loop {
        let result = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| format!("OIDC {op} timed out"))?;
        #[cfg(test)]
        maybe_run_eof_hook(&result, policy).await;
        remaining_budget(deadline, op)?;
        let Some(chunk) = result.map_err(|err| classify_transport_error(op, &err))? else {
            return Ok(body);
        };
        #[cfg(test)]
        notify_first_chunk(policy);
        let next = total
            .checked_add(chunk.len())
            .filter(|&len| len <= max_bytes)
            .ok_or_else(|| format!("OIDC {op} response exceeded size limit"))?;
        body.extend_from_slice(&chunk);
        total = next;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use reqwest::dns::{Addrs, Name, Resolve, Resolving};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::dashboard_oidc::validate::validate_endpoint_url;

    const PROXY_CHILD_ENV: &str = "HERMES_HTTP_OIDC_CLIENT_PROXY_CHILD";

    struct CountingResolver {
        calls: Arc<AtomicUsize>,
    }

    impl Resolve for CountingResolver {
        fn resolve(&self, _name: Name) -> Resolving {
            let calls = Arc::clone(&self.calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let addrs: Addrs = Box::new(std::iter::empty());
                Ok(addrs)
            })
        }
    }

    async fn read_request_line(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        let mut n = 1;
        while n > 0 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            n = stream.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string()
    }

    #[tokio::test]
    async fn localhost_loopback_pins_loopback_without_dns_lookup() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_request_line(&mut sock).await;
            let reply =
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
            sock.write_all(reply).await.unwrap();
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = Arc::new(CountingResolver {
            calls: Arc::clone(&calls),
        });
        let policy = OidcHttpPolicy {
            dns_resolver: Some(Arc::clone(&resolver) as Arc<dyn Resolve>),
            ..OidcHttpPolicy::default()
        };
        let ep = validate_endpoint_url(&format!("http://localhost:{port}/probe"), "probe").unwrap();
        let deadline = compute_deadline(Duration::from_secs(2)).unwrap();
        let value: serde_json::Value = get_bounded_json(&ep, "probe", 1024, &policy, deadline)
            .await
            .unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let _ = resolver.resolve("probe.invalid".parse().unwrap()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.await.unwrap();
    }

    async fn spawn_loopback_probe_target() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = target.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let reply =
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
            for _ in 0..2 {
                let (mut sock, _) = target.accept().await.unwrap();
                let _ = read_request_line(&mut sock).await;
                sock.write_all(reply).await.unwrap();
            }
            for _ in 0..2 {
                let (mut sock, _) = target.accept().await.unwrap();
                let _ = sock.write_all(b"NOT-TLS\r\n").await;
            }
        });
        (addr, srv)
    }

    async fn run_proxy_child_probe() {
        let proxy_addr = std::env::var(PROXY_CHILD_ENV).unwrap();
        let (addr, srv) = spawn_loopback_probe_target().await;
        let port = addr.port();
        let policy = OidcHttpPolicy::default();
        let deadline = compute_deadline(Duration::from_secs(5)).unwrap();
        for ok_url in [
            format!("http://{addr}/probe"),
            format!("http://localhost:{port}/probe"),
        ] {
            let ep = validate_endpoint_url(&ok_url, "probe").unwrap();
            let val: serde_json::Value = get_bounded_json(&ep, "probe", 1024, &policy, deadline)
                .await
                .unwrap();
            assert_eq!(val["ok"], true);
        }
        for fail_url in [
            format!("https://{addr}/probe"),
            format!("https://localhost:{port}/probe"),
            "https://oidc-proxy.invalid/probe".to_string(),
        ] {
            let ep = validate_endpoint_url(&fail_url, "probe").unwrap();
            let err = get_bounded_json::<serde_json::Value>(&ep, "probe", 1024, &policy, deadline)
                .await
                .unwrap_err();
            assert_eq!(err, "OIDC probe request failed");
            assert!(!err.contains(&proxy_addr));
        }
        srv.await.unwrap();
    }

    fn build_proxy_child_cmd(proxy_addr: SocketAddr, test_name: &str) -> tokio::process::Command {
        let proxy_url = format!("http://{proxy_addr}");
        let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
        let mut cmd = tokio::process::Command::new(exe);
        cmd.env_clear()
            .envs([
                (PROXY_CHILD_ENV, proxy_addr.to_string()),
                ("HTTP_PROXY", proxy_url.clone()),
                ("HTTPS_PROXY", proxy_url.clone()),
                ("ALL_PROXY", proxy_url.clone()),
                ("http_proxy", proxy_url.clone()),
                ("https_proxy", proxy_url.clone()),
                ("all_proxy", proxy_url),
                ("NO_PROXY", String::new()),
                ("no_proxy", String::new()),
            ])
            .envs(Some("SystemRoot").zip(std::env::var_os("SystemRoot")))
            .envs(Some("LLVM_PROFILE_FILE").zip(std::env::var_os("LLVM_PROFILE_FILE")))
            .args(["--exact", test_name, "--color", "never"])
            .kill_on_drop(true);
        cmd
    }

    #[tokio::test]
    async fn isolated_subprocess_verifies_loopback_no_proxy_and_non_loopback_https_proxy() {
        if std::env::var_os(PROXY_CHILD_ENV).is_some() {
            run_proxy_child_probe().await;
            return;
        }
        let proxy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&proxy_hits);
        let proxy_task = tokio::spawn(async move {
            let (mut sock, _) = proxy.accept().await.unwrap();
            hits.fetch_add(1, Ordering::SeqCst);
            let line = read_request_line(&mut sock).await;
            let resp =
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            sock.write_all(resp).await.unwrap();
            line
        });
        let (_, module) = module_path!().split_once("::").unwrap();
        let test_name = format!(
            "{module}::isolated_subprocess_verifies_loopback_no_proxy_and_non_loopback_https_proxy"
        );
        let out = build_proxy_child_cmd(proxy_addr, &test_name)
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let ok = out.status.success() && stdout.contains("1 passed; 0 failed");
        assert!(ok, "{stdout}\n{stderr}");
        let request_line = tokio::time::timeout(Duration::from_secs(5), proxy_task)
            .await
            .expect("proxy did not receive non-loopback HTTPS CONNECT request")
            .expect("proxy task failed");
        assert_eq!(request_line, "CONNECT oidc-proxy.invalid:443 HTTP/1.1");
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    }
}
