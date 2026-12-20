//! Strict loopback-only gateway URL validation and gateway status snapshot.

use std::fmt;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;

use serde::Deserialize;
use serde::Serialize;
use url::Host;
use url::Url;

/// Canonical subprotocol negotiated with ticket and private-child desktop gateways.
pub const GATEWAY_PROTOCOL: &str = "hermes-gateway-v1";
/// Wire protocol label reported when attached to a shared token-mode gateway without subprotocol.
pub const SHARED_GATEWAY_PROTOCOL: &str = "json-rpc-2.0";

/// Rejection reason for a candidate gateway URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayUrlError {
    Empty,
    InvalidUrl,
    DisallowedScheme,
    CredentialsForbidden,
    FragmentForbidden,
    NonLoopbackHost,
}

impl fmt::Display for GatewayUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            Self::Empty => "gateway URL must not be empty",
            Self::InvalidUrl => "gateway URL is not a valid URL",
            Self::DisallowedScheme => "gateway URL scheme must be ws, wss, http, or https",
            Self::CredentialsForbidden => "gateway URL must not embed credentials",
            Self::FragmentForbidden => "gateway URL must not include a fragment",
            Self::NonLoopbackHost => {
                "gateway URL host must be strictly loopback (127.0.0.1, [::1], or localhost)"
            }
        };
        f.write_str(msg)
    }
}

impl std::error::Error for GatewayUrlError {}

/// Validated, normalised loopback gateway endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedGatewayUrl {
    pub normalized_url: String,
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

/// Whether the desktop shell owns an ephemeral gateway or attaches to a shared one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GatewayMode {
    Owned,
    Attached,
}

/// Read-only status snapshot exposed to the WebView over Tauri IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayStatus {
    pub mode: GatewayMode,
    pub state: String,
    pub protocol: String,
    pub loopback_only: bool,
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Validates that `raw` uses an allowed protocol and strictly targets `127.0.0.1`,
/// `[::1]`, or `localhost` without control characters, credentials, backslashes in
/// authority, fragments, or obfuscated IP encodings.
pub fn validate_gateway_url(raw: &str) -> Result<ValidatedGatewayUrl, GatewayUrlError> {
    if raw.chars().any(char::is_control) {
        return Err(GatewayUrlError::InvalidUrl);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(GatewayUrlError::Empty);
    }
    let parsed = Url::parse(trimmed).map_err(|_| GatewayUrlError::InvalidUrl)?;
    check_allowed_parts(&parsed)?;
    let canonical_host = validate_loopback_host(trimmed, &parsed)?;
    let port = parsed
        .port_or_known_default()
        .ok_or(GatewayUrlError::DisallowedScheme)?;

    Ok(ValidatedGatewayUrl {
        normalized_url: parsed.as_str().to_owned(),
        scheme: parsed.scheme().to_owned(),
        host: canonical_host.to_owned(),
        port,
    })
}

fn check_allowed_parts(parsed: &Url) -> Result<(), GatewayUrlError> {
    if !matches!(parsed.scheme(), "ws" | "wss" | "http" | "https") {
        return Err(GatewayUrlError::DisallowedScheme);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(GatewayUrlError::CredentialsForbidden);
    }
    if parsed.fragment().is_some() {
        return Err(GatewayUrlError::FragmentForbidden);
    }
    Ok(())
}

fn validate_loopback_host(raw: &str, parsed: &Url) -> Result<&'static str, GatewayUrlError> {
    let authority = extract_raw_authority(raw)?;
    let raw_host =
        extract_host_from_authority(authority).ok_or(GatewayUrlError::NonLoopbackHost)?;
    let parsed_host = parsed.host().ok_or(GatewayUrlError::NonLoopbackHost)?;
    match_canonical_loopback(parsed_host, raw_host).ok_or(GatewayUrlError::NonLoopbackHost)
}

fn extract_raw_authority(raw: &str) -> Result<&str, GatewayUrlError> {
    let (_, rest) = raw.split_once("://").ok_or(GatewayUrlError::InvalidUrl)?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.contains('@') {
        return Err(GatewayUrlError::CredentialsForbidden);
    }
    if authority.contains('\\') {
        return Err(GatewayUrlError::InvalidUrl);
    }
    Ok(authority)
}

fn extract_host_from_authority(authority: &str) -> Option<&str> {
    if authority.starts_with('[') {
        let end = authority.find(']')?;
        return Some(&authority[..=end]);
    }
    Some(
        authority
            .split_once(':')
            .map_or(authority, |(host, _)| host),
    )
}

fn match_canonical_loopback(host: Host<&str>, raw_host: &str) -> Option<&'static str> {
    match host {
        Host::Ipv4(ip) => {
            (ip == Ipv4Addr::LOCALHOST && raw_host == "127.0.0.1").then_some("127.0.0.1")
        }
        Host::Ipv6(ip) => (ip == Ipv6Addr::LOCALHOST && raw_host == "[::1]").then_some("[::1]"),
        Host::Domain(domain) => {
            let is_local = domain.eq_ignore_ascii_case("localhost")
                && raw_host.eq_ignore_ascii_case("localhost");
            is_local.then_some("localhost")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GatewayUrlError;
    use super::validate_gateway_url;

    #[test]
    fn accepts_strict_loopback_endpoints() {
        let v4 = validate_gateway_url("ws://127.0.0.1:9120/ws").expect("127.0.0.1 must pass");
        assert_eq!(v4.scheme, "ws");
        assert_eq!(v4.host, "127.0.0.1");
        assert_eq!(v4.port, 9120);

        let v6 = validate_gateway_url("https://[::1]/api/health").expect("[::1] must pass");
        assert_eq!(v6.scheme, "https");
        assert_eq!(v6.host, "[::1]");
        assert_eq!(v6.port, 443);

        let local =
            validate_gateway_url("  http://LOCALHOST:9120/  ").expect("localhost must pass");
        assert_eq!(local.host, "localhost");
        assert_eq!(local.port, 9120);
        assert_eq!(local.normalized_url, "http://localhost:9120/");
    }

    #[test]
    fn rejects_empty_malformed_controls_and_disallowed_schemes() {
        assert_eq!(validate_gateway_url("   "), Err(GatewayUrlError::Empty));
        for malformed in [
            "not a url",
            "ws://127.0.0.1:9120/ws\n",
            "ws://127.0.0.1:91\n20/ws",
            "ws://127.0.0.1:9120/ws\tfoo",
            "ws://127.0.0.1:9120/ws\r\nX-Injected: 1",
            "ws://127.0.0.1:9120/\0ws",
            "\u{0085}ws://127.0.0.1:9120/ws",
            "http://127.0.0.1:9120\\foo",
        ] {
            assert_eq!(
                validate_gateway_url(malformed),
                Err(GatewayUrlError::InvalidUrl),
                "malformed input must be rejected: {malformed:?}"
            );
        }
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://127.0.0.1/file",
            "data:text/plain,hi",
        ] {
            let err = validate_gateway_url(bad).expect_err("scheme must be rejected");
            assert_eq!(err, GatewayUrlError::DisallowedScheme, "input: {bad}");
            assert!(!err.to_string().is_empty());
        }
    }

    #[test]
    fn rejects_credentials_fragments_and_non_loopback_or_obfuscated_hosts() {
        let user_only = format!("http://{}@127.0.0.1:9120", "alice");
        let pass_only = format!("http://:{}@127.0.0.1:9120", "bob");
        for cred in [
            user_only.as_str(),
            pass_only.as_str(),
            "http://@127.0.0.1:9120",
        ] {
            assert_eq!(
                validate_gateway_url(cred),
                Err(GatewayUrlError::CredentialsForbidden),
                "credential delimiter must be rejected: {cred}"
            );
        }
        assert_eq!(
            validate_gateway_url("http://127.0.0.1:9120/#frag"),
            Err(GatewayUrlError::FragmentForbidden)
        );
        for bad in [
            "http://example.com:9120",
            "ws://192.168.1.10:9120/ws",
            "http://0.0.0.0:9120",
            "http://127.0.0.2:9120",
            "http://127.1:9120",
            "http://0177.0.0.1:9120",
            "http://localhost.evil.test:9120",
            "http://2130706433:9120",
            "http://0x7f000001:9120",
            "http://[::0:1]:9120",
            "http://[::ffff:127.0.0.1]:9120",
        ] {
            let err = validate_gateway_url(bad).expect_err("host must be rejected");
            assert_eq!(err, GatewayUrlError::NonLoopbackHost, "input: {bad}");
        }
    }

    #[test]
    fn error_display_messages_are_non_empty() {
        let all = [
            GatewayUrlError::Empty,
            GatewayUrlError::InvalidUrl,
            GatewayUrlError::DisallowedScheme,
            GatewayUrlError::CredentialsForbidden,
            GatewayUrlError::FragmentForbidden,
            GatewayUrlError::NonLoopbackHost,
        ];
        for err in all {
            assert!(!err.to_string().is_empty());
        }
    }
}
