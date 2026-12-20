//! HTTP reachability probe client builder and bound-auth attachment for `hermes mcp test`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;

use hermes_core::AgentError;

use super::{
    resolve_bound_mcp_auth_token_in_async, validate_mcp_probe_url, McpAuthLookup,
    ValidatedMcpProbeUrl,
};

/// Returns true when a validated probe target is an eligible loopback `http://`
/// bearer target that must bypass HTTP proxies and pin `localhost` to loopback.
pub(crate) fn is_loopback_http_bearer_target(target: &ValidatedMcpProbeUrl) -> bool {
    target.allows_bearer_auth && target.request_url.scheme() == "http"
}

/// Builds a `reqwest::ClientBuilder` configured for MCP HTTP reachability probes:
/// automatic redirects are always disabled, and loopback `http://` bearer
/// targets disable environment proxies and pin `localhost` to loopback.
pub(crate) fn build_probe_client_builder(target: &ValidatedMcpProbeUrl) -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if is_loopback_http_bearer_target(target) {
        let loopback_addrs = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
        ];
        builder = builder
            .no_proxy()
            .resolve_to_addrs("localhost", &loopback_addrs);
    }
    builder
}

async fn attach_bound_mcp_auth(
    req: reqwest::RequestBuilder,
    config_dir: &Path,
    mcp_auth_path: &Path,
    srv: &str,
    url: &str,
) -> reqwest::RequestBuilder {
    match resolve_bound_mcp_auth_token_in_async(
        config_dir.to_path_buf(),
        mcp_auth_path.to_path_buf(),
        srv.to_string(),
        url.to_string(),
    )
    .await
    {
        Ok(McpAuthLookup::Bound { token, .. }) => req.bearer_auth(token),
        Ok(other) => {
            if let Some(prompt) = other.reauth_prompt(srv) {
                println!("  Auth: refused ({prompt})");
            }
            req
        }
        Err(err) => {
            println!("  Auth: refused ({err})");
            req
        }
    }
}

async fn probe_validated_mcp_http_server(
    client: &reqwest::Client,
    config_dir: &Path,
    mcp_auth_path: &Path,
    srv: &str,
    url: &str,
    target: ValidatedMcpProbeUrl,
    allow_auth: bool,
) -> Result<(), AgentError> {
    let mut req = client
        .get(target.request_url)
        .timeout(std::time::Duration::from_secs(5));
    if !allow_auth {
        println!("  Auth: withheld (server is disabled)");
    } else if target.allows_bearer_auth {
        req = attach_bound_mcp_auth(req, config_dir, mcp_auth_path, srv, url).await;
    } else {
        println!("  Auth: withheld (bearer tokens require https:// or loopback http://)");
    }
    match req.send().await {
        Ok(resp) => println!("  Status: {} (reachable)", resp.status()),
        // The error would otherwise print the unredacted URL.
        Err(e) => println!("  Status: unreachable ({})", e.without_url()),
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn probe_mcp_http_server_with_client(
    client: &reqwest::Client,
    mcp_auth_path: &Path,
    srv: &str,
    url: &str,
) -> Result<(), AgentError> {
    let target = validate_mcp_probe_url(url)?;
    let config_dir = mcp_auth_path.parent().unwrap_or(Path::new(""));
    probe_validated_mcp_http_server(client, config_dir, mcp_auth_path, srv, url, target, true).await
}

pub(crate) async fn probe_mcp_http_server_in(
    config_dir: &Path,
    mcp_auth_path: &Path,
    srv: &str,
    url: &str,
    allow_auth: bool,
) -> Result<(), AgentError> {
    let target = validate_mcp_probe_url(url)?;
    let client = build_probe_client_builder(&target)
        .build()
        .expect("HTTP client builds as Client::new() does");
    probe_validated_mcp_http_server(
        &client,
        config_dir,
        mcp_auth_path,
        srv,
        url,
        target,
        allow_auth,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn probe_mcp_http_server(
    mcp_auth_path: &Path,
    srv: &str,
    url: &str,
) -> Result<(), AgentError> {
    let config_dir = mcp_auth_path.parent().unwrap_or(Path::new(""));
    probe_mcp_http_server_in(config_dir, mcp_auth_path, srv, url, true).await
}
