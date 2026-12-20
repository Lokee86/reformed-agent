//! Raw URL, origin, override, and redirect-target validation for dashboard OIDC.

use std::collections::HashSet;
use std::fmt;

use url::{Host, Url};

use super::OidcProviderMetadata;

pub(super) struct ValidatedEndpoint {
    pub(super) url: Url,
    pub(super) is_loopback: bool,
    pub(super) is_localhost_domain: bool,
    pub(super) port: u16,
}

impl fmt::Debug for ValidatedEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedEndpoint")
            .field("scheme", &self.url.scheme())
            .field("host", &self.url.host_str().unwrap_or("<none>"))
            .field("port", &self.port)
            .field("is_loopback", &self.is_loopback)
            .finish()
    }
}

#[derive(Debug)]
pub(super) struct ValidatedMetadata {
    pub(super) authorization: ValidatedEndpoint,
    pub(super) token: ValidatedEndpoint,
    pub(super) jwks: ValidatedEndpoint,
}

fn reject_raw_url_chars(raw: &str, label: &str) -> Result<(), String> {
    if raw.is_empty()
        || raw.contains('\\')
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(format!("OIDC {label} URL is invalid"));
    }
    Ok(())
}

fn validate_raw_port(port_str: &str, label: &str) -> Result<u16, String> {
    if port_str.is_empty()
        || port_str.starts_with('0')
        || !port_str.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("OIDC {label} URL is invalid"));
    }
    port_str
        .parse::<u16>()
        .map_err(|_| format!("OIDC {label} URL is invalid"))
}

const RESERVED_AUTH_QUERY_PARAMS: [&str; 8] = [
    "response_type",
    "client_id",
    "redirect_uri",
    "scope",
    "state",
    "nonce",
    "code_challenge",
    "code_challenge_method",
];

fn parse_raw_authority<'a>(
    raw: &'a str,
    label: &str,
) -> Result<(&'a str, &'a str, Option<u16>), String> {
    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| format!("OIDC {label} URL is invalid"))?;
    if !matches!(scheme, "http" | "https") {
        return Err(format!("OIDC {label} URL must use HTTPS or loopback HTTP"));
    }
    if rest.starts_with('/') {
        return Err(format!("OIDC {label} URL is invalid"));
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('%') {
        return Err(format!("OIDC {label} URL is invalid"));
    }
    if authority.contains('@') {
        return Err(format!("OIDC {label} URL must not contain credentials"));
    }
    if authority.starts_with('[') {
        let close = authority
            .find(']')
            .ok_or_else(|| format!("OIDC {label} URL is invalid"))?;
        let host = &authority[..=close];
        let tail = &authority[close + 1..];
        if tail.is_empty() {
            return Ok((scheme, host, None));
        }
        let port_str = tail
            .strip_prefix(':')
            .ok_or_else(|| format!("OIDC {label} URL is invalid"))?;
        return Ok((scheme, host, Some(validate_raw_port(port_str, label)?)));
    }
    if let Some((host, port_str)) = authority.split_once(':') {
        return Ok((scheme, host, Some(validate_raw_port(port_str, label)?)));
    }
    Ok((scheme, authority, None))
}

fn parse_validated_url(
    raw: &str,
    label: &str,
    allow_query: bool,
) -> Result<ValidatedEndpoint, String> {
    reject_raw_url_chars(raw, label)?;
    let (scheme, raw_host, raw_port) = parse_raw_authority(raw, label)?;
    let url = Url::parse(raw).map_err(|_| format!("OIDC {label} URL is invalid"))?;
    if url.fragment().is_some() || (!allow_query && url.query().is_some()) {
        return Err(format!("OIDC {label} URL contains a disallowed component"));
    }
    let is_localhost_domain = raw_host.eq_ignore_ascii_case("localhost");
    let is_canonical_loopback =
        raw_host == "127.0.0.1" || raw_host == "[::1]" || is_localhost_domain;
    let parsed_is_loopback = matches!(url.host(), Some(Host::Ipv4(ip)) if ip.is_loopback())
        || matches!(
            url.host(),
            Some(Host::Ipv6(ip))
                if ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        )
        || matches!(
            url.host(),
            Some(Host::Domain(domain))
                if domain.eq_ignore_ascii_case("localhost")
                    || domain.eq_ignore_ascii_case("localhost.")
        );
    if parsed_is_loopback && !is_canonical_loopback {
        return Err(format!("OIDC {label} URL is invalid"));
    }
    if scheme == "http" && !parsed_is_loopback {
        return Err(format!("OIDC {label} URL must use HTTPS outside loopback"));
    }
    let port = raw_port.unwrap_or(if scheme == "http" { 80 } else { 443 });
    Ok(ValidatedEndpoint {
        url,
        is_loopback: parsed_is_loopback,
        is_localhost_domain,
        port,
    })
}

pub(super) fn validate_authorization_query(url: &Url) -> Result<(), String> {
    if url
        .query_pairs()
        .any(|(name, _)| RESERVED_AUTH_QUERY_PARAMS.contains(&name.as_ref()))
    {
        return Err(
            "OIDC authorization_endpoint URL contains a reserved query parameter".to_string(),
        );
    }
    Ok(())
}

pub(super) fn validate_issuer_url(raw: &str) -> Result<ValidatedEndpoint, String> {
    parse_validated_url(raw, "issuer", false)
}

pub(super) fn validate_endpoint_url(raw: &str, label: &str) -> Result<ValidatedEndpoint, String> {
    parse_validated_url(raw, label, true)
}

pub(super) fn parse_allowed_origin(raw: &str) -> Result<String, String> {
    let endpoint = parse_validated_url(raw, "allowed_endpoint_origin", false)?;
    if !matches!(endpoint.url.path(), "" | "/") {
        return Err("OIDC allowed_endpoint_origin must not contain a path".to_string());
    }
    Ok(endpoint.url.origin().ascii_serialization())
}

pub(super) fn discovery_url_for_issuer(issuer: &str) -> Result<ValidatedEndpoint, String> {
    let mut endpoint = validate_issuer_url(issuer)?;
    let prefix = endpoint.url.path().trim_end_matches('/');
    let discovery_path = format!("{prefix}/.well-known/openid-configuration");
    endpoint.url.set_path(&discovery_path);
    Ok(endpoint)
}

pub(super) fn validate_endpoint_against_issuer(
    raw: &str,
    label: &str,
    issuer: &ValidatedEndpoint,
    allowed_origins: &HashSet<String>,
) -> Result<ValidatedEndpoint, String> {
    let endpoint = validate_endpoint_url(raw, label)?;
    if issuer.url.scheme() == "https" && endpoint.url.scheme() != "https" {
        return Err(format!("OIDC {label} URL must use HTTPS"));
    }
    let endpoint_origin = endpoint.url.origin().ascii_serialization();
    let issuer_origin = issuer.url.origin().ascii_serialization();
    if endpoint_origin != issuer_origin && !allowed_origins.contains(&endpoint_origin) {
        return Err(format!("OIDC {label} origin is not allowed"));
    }
    if label == "authorization_endpoint" {
        validate_authorization_query(&endpoint.url)?;
    }
    Ok(endpoint)
}

pub(super) fn validate_provider_metadata(
    metadata: &OidcProviderMetadata,
    expected_issuer: &str,
    allowed_origins: &HashSet<String>,
) -> Result<ValidatedMetadata, String> {
    let issuer = validate_issuer_url(expected_issuer)?;
    if metadata.issuer != expected_issuer {
        return Err("OIDC discovery issuer mismatch".to_string());
    }
    let authorization = validate_endpoint_against_issuer(
        &metadata.authorization_endpoint,
        "authorization_endpoint",
        &issuer,
        allowed_origins,
    )?;
    let token = validate_endpoint_against_issuer(
        &metadata.token_endpoint,
        "token_endpoint",
        &issuer,
        allowed_origins,
    )?;
    let jwks =
        validate_endpoint_against_issuer(&metadata.jwks_uri, "jwks_uri", &issuer, allowed_origins)?;
    Ok(ValidatedMetadata {
        authorization,
        token,
        jwks,
    })
}

pub(super) fn validate_override_triple(
    issuer: &ValidatedEndpoint,
    allowed_origins: &HashSet<String>,
    authorization_endpoint: Option<&str>,
    token_endpoint: Option<&str>,
    jwks_uri: Option<&str>,
) -> Result<Option<ValidatedMetadata>, String> {
    match (authorization_endpoint, token_endpoint, jwks_uri) {
        (Some(auth), Some(token), Some(jwks)) => Ok(Some(ValidatedMetadata {
            authorization: validate_endpoint_against_issuer(
                auth,
                "authorization_endpoint",
                issuer,
                allowed_origins,
            )?,
            token: validate_endpoint_against_issuer(
                token,
                "token_endpoint",
                issuer,
                allowed_origins,
            )?,
            jwks: validate_endpoint_against_issuer(jwks, "jwks_uri", issuer, allowed_origins)?,
        })),
        (None, None, None) => Ok(None),
        _ => Err(
            "OIDC endpoint overrides must specify all of authorization_endpoint, token_endpoint, and jwks_uri"
                .to_string(),
        ),
    }
}

pub(super) fn sanitize_return_to(input: Option<&str>) -> String {
    let Some(raw) = input else {
        return "/".to_string();
    };
    if raw.starts_with('/')
        && !raw.starts_with("//")
        && !raw.contains('\\')
        && !raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        raw.to_string()
    } else {
        "/".to_string()
    }
}

pub(super) fn validate_callback_param<'a>(
    raw: Option<&'a str>,
    name: &str,
) -> Result<&'a str, String> {
    let Some(value) = raw else {
        return Err(format!("missing {name}"));
    };
    if value.trim().is_empty() {
        return Err(format!("missing {name}"));
    }
    if value
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(format!("invalid {name}"));
    }
    Ok(value)
}
