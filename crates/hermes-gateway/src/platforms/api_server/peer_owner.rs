//! Bind-address policy and Linux loopback peer-UID ownership verification.
//!
//! When the API server binds to loopback without an `auth_token`, Linux
//! deployments verify via `/proc/self/status` and `/proc/net/tcp*` that the
//! connecting loopback TCP socket belongs to the same effective UID as the
//! server process, failing closed if the UID differs or cannot be resolved, or if the
//! server runs as the kernel overflow UID.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
#[cfg(target_os = "linux")]
use std::path::Path;

const MIN_NETWORK_AUTH_TOKEN_LEN: usize = 32;
const MAX_NETWORK_AUTH_TOKEN_LEN: usize = 512;

/// Rejections returned while checking loopback ownership for an unauthenticated peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerOwnerError {
    NonLoopbackAddress(SocketAddr),
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        expect(
            dead_code,
            reason = "Constructed by Linux /proc verification and cross-platform unit tests"
        )
    )]
    ProcessUidUnavailable,
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        expect(
            dead_code,
            reason = "Constructed by Linux /proc verification and cross-platform unit tests"
        )
    )]
    PeerUidUnavailable,
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        expect(
            dead_code,
            reason = "Constructed by Linux /proc verification and cross-platform unit tests"
        )
    )]
    UidMismatch {
        expected: u32,
        observed: u32,
    },
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        expect(
            dead_code,
            reason = "Constructed by Linux /proc verification and cross-platform unit tests"
        )
    )]
    OverflowServerUid,
}

impl fmt::Display for PeerOwnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonLoopbackAddress(addr) => {
                write!(f, "non-loopback address {addr} requires an auth token")
            }
            Self::ProcessUidUnavailable => {
                write!(
                    f,
                    "failed to verify effective UID against kernel overflow UID"
                )
            }
            Self::PeerUidUnavailable => {
                write!(f, "failed to resolve loopback peer UID from /proc/net/tcp*")
            }
            Self::UidMismatch { expected, observed } => write!(
                f,
                "loopback peer UID {observed} does not match server UID {expected}"
            ),
            Self::OverflowServerUid => write!(
                f,
                "server runs as the kernel overflow UID, which unmapped peers share"
            ),
        }
    }
}

impl std::error::Error for PeerOwnerError {}

#[must_use]
pub(super) fn ip_is_network_accessible(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return false;
            }
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return !mapped.is_loopback();
            }
            true
        }
    }
}

#[must_use]
pub(super) fn is_network_accessible_with_lookup<F>(host: &str, lookup: F) -> bool
where
    F: Fn(&str) -> std::io::Result<Vec<IpAddr>>,
{
    let trimmed = host.trim();
    let candidate = trimmed
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(trimmed);
    if candidate.is_empty() {
        return true;
    }

    if let Ok(ip) = candidate.parse::<IpAddr>() {
        return ip_is_network_accessible(ip);
    }

    match lookup(candidate) {
        Ok(ips) => {
            if ips.is_empty() {
                return true;
            }
            ips.into_iter().any(ip_is_network_accessible)
        }
        Err(_) => true,
    }
}

#[must_use]
pub(super) fn is_network_accessible(host: &str) -> bool {
    use std::net::ToSocketAddrs;

    is_network_accessible_with_lookup(host, |candidate| {
        (candidate, 0_u16)
            .to_socket_addrs()
            .map(|iter| iter.map(|addr| addr.ip()).collect())
    })
}

pub(super) fn validate_bind_auth_token(host: &str, auth_token: Option<&str>) -> Result<(), String> {
    let raw = auth_token.unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if is_network_accessible(host) {
            Err(format!(
                "Refusing to bind API server to '{host}' without auth token. Set api_server.auth_token (or API_SERVER_KEY) or bind to loopback."
            ))
        } else {
            Ok(())
        };
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(
            "API server auth token must not contain control characters or embedded whitespace."
                .to_string(),
        );
    }
    if trimmed.len() > MAX_NETWORK_AUTH_TOKEN_LEN {
        return Err(format!(
            "API server auth token exceeds maximum length of {MAX_NETWORK_AUTH_TOKEN_LEN} bytes."
        ));
    }
    if is_network_accessible(host) && trimmed.len() < MIN_NETWORK_AUTH_TOKEN_LEN {
        return Err(format!(
            "Refusing to bind API server to '{host}' with an auth token shorter than {MIN_NETWORK_AUTH_TOKEN_LEN} bytes."
        ));
    }
    Ok(())
}

/// Returns `true` when token authentication is absent and local peer-UID checks apply.
#[must_use]
pub(super) fn requires_loopback_peer_check(auth_token: Option<&str>) -> bool {
    auth_token.is_none_or(|token| token.trim().is_empty())
}

/// Ensures both endpoints of an unauthenticated TCP connection are loopback addresses.
pub(super) fn check_loopback_addresses(
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
) -> Result<(), PeerOwnerError> {
    if ip_is_network_accessible(local_addr.ip()) {
        return Err(PeerOwnerError::NonLoopbackAddress(local_addr));
    }
    if ip_is_network_accessible(peer_addr.ip()) {
        return Err(PeerOwnerError::NonLoopbackAddress(peer_addr));
    }
    Ok(())
}

const HTTP_FORBIDDEN: super::HttpStatus = super::HttpStatus {
    code: 403,
    reason: "Forbidden",
};

pub(super) const PEER_FORBIDDEN_BODY: &str = r#"{"error":{"code":"403","message":"Without API_SERVER_KEY this server accepts only connections it can verify come from the user it runs as; set API_SERVER_KEY and send it as a Bearer token to connect as another user.","type":"auth_error"}}"#;

pub(super) async fn write_peer_forbidden(stream: &mut tokio::net::TcpStream) {
    use tokio::io::AsyncWriteExt;

    let resp = super::http_response(HTTP_FORBIDDEN, "application/json", PEER_FORBIDDEN_BODY);
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(target_os = "linux")]
pub(super) async fn verify_loopback_peer_owner(
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
) -> Result<(), PeerOwnerError> {
    static SERVER_UID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let expected_uid = match SERVER_UID.get() {
        Some(uid) => *uid,
        None => {
            let uid = proc_table::read_server_uid(
                Path::new("/proc/self/status"),
                Path::new("/proc/sys/kernel/overflowuid"),
            )
            .await?;
            *SERVER_UID.get_or_init(|| uid)
        }
    };
    proc_table::verify_loopback_peer_owner_from_paths(
        expected_uid,
        &[Path::new("/proc/net/tcp"), Path::new("/proc/net/tcp6")],
        local_addr,
        peer_addr,
    )
    .await
}

#[cfg(not(target_os = "linux"))]
pub(super) use allow_without_procfs as verify_loopback_peer_owner;

/// Other platforms retain address checks but do not have Linux peer UID lookup.
#[cfg(any(test, not(target_os = "linux")))]
pub(super) async fn allow_without_procfs(
    _local_addr: SocketAddr,
    _peer_addr: SocketAddr,
) -> Result<(), PeerOwnerError> {
    Ok(())
}

#[cfg(test)]
pub(super) use proc_table::{
    check_peer_uid_policy, lookup_peer_uid_in_proc_table, parse_effective_uid_from_proc_status,
    read_server_uid, verify_loopback_peer_owner_from_paths,
};

#[cfg_attr(
    not(any(target_os = "linux", test)),
    expect(
        dead_code,
        reason = "Linux /proc peer-UID verifier is tested cross-platform"
    )
)]
mod proc_table {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::path::Path;

    use super::PeerOwnerError;

    const TCP_ESTABLISHED_STATE: u8 = 0x01;
    const TCP_FIN_WAIT1_STATE: u8 = 0x04;
    const TCP_FIN_WAIT2_STATE: u8 = 0x05;

    struct ProcSocketRow {
        local: (IpAddr, u16),
        remote: (IpAddr, u16),
        state: u8,
        uid: u32,
    }

    /// Reads the server's effective UID, refusing the kernel overflow UID that unmapped
    /// peers are reported as.
    pub(in super::super) async fn read_server_uid(
        status_path: &Path,
        overflow_path: &Path,
    ) -> Result<u32, PeerOwnerError> {
        let uid = read_effective_uid_from_path(status_path)
            .await
            .ok_or(PeerOwnerError::ProcessUidUnavailable)?;
        let overflow_uid = tokio::fs::read_to_string(overflow_path)
            .await
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .ok_or(PeerOwnerError::ProcessUidUnavailable)?;
        if uid == overflow_uid {
            return Err(PeerOwnerError::OverflowServerUid);
        }
        Ok(uid)
    }

    /// Checks that the connecting loopback socket is owned by `expected_uid`.
    pub(in super::super) async fn verify_loopback_peer_owner_from_paths(
        expected_uid: u32,
        table_paths: &[&Path],
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
    ) -> Result<(), PeerOwnerError> {
        let observed_uid = lookup_peer_uid_in_proc_paths(table_paths, local_addr, peer_addr).await;
        check_peer_uid_policy(expected_uid, observed_uid)
    }

    async fn read_effective_uid_from_path(status_path: &Path) -> Option<u32> {
        let text = tokio::fs::read_to_string(status_path).await.ok()?;
        parse_effective_uid_from_proc_status(&text)
    }

    async fn lookup_peer_uid_in_proc_paths(
        table_paths: &[&Path],
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
    ) -> Option<u32> {
        for path in table_paths {
            let Ok(table) = tokio::fs::read_to_string(path).await else {
                continue;
            };
            if let Some(uid) = lookup_peer_uid_in_proc_table(&table, local_addr, peer_addr) {
                return Some(uid);
            }
        }
        None
    }

    /// Extracts the effective UID (second column of the `Uid:` line) from `/proc/self/status`.
    #[must_use]
    pub(in super::super) fn parse_effective_uid_from_proc_status(status: &str) -> Option<u32> {
        status.lines().find_map(|line| {
            let rest = line.strip_prefix("Uid:")?;
            let mut fields = rest.split_whitespace();
            let _real_uid = fields.next()?;
            fields.next()?.parse::<u32>().ok()
        })
    }

    /// Compares the resolved peer UID against the server's effective UID, failing closed.
    pub(in super::super) fn check_peer_uid_policy(
        expected_uid: u32,
        observed_uid: Option<u32>,
    ) -> Result<(), PeerOwnerError> {
        match observed_uid {
            Some(uid) if uid == expected_uid => Ok(()),
            Some(uid) => Err(PeerOwnerError::UidMismatch {
                expected: expected_uid,
                observed: uid,
            }),
            None => Err(PeerOwnerError::PeerUidUnavailable),
        }
    }

    /// Finds the client socket owner UID in a `/proc/net/tcp` or `/proc/net/tcp6` snapshot.
    ///
    /// `local_addr` is the server's accepted socket endpoint and `peer_addr` is the client's
    /// endpoint. The client's socket row lists `peer_addr` as `local_address` and `local_addr`
    /// as `rem_address` in `TCP_ESTABLISHED` (`0x01`) state, or in `FIN_WAIT1`/`FIN_WAIT2`
    /// (`0x04`/`0x05`) while a half-closed client still holds its socket.
    #[must_use]
    pub(in super::super) fn lookup_peer_uid_in_proc_table(
        table: &str,
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
    ) -> Option<u32> {
        let expected_client = canonicalize_socket_addr(peer_addr);
        let expected_server = canonicalize_socket_addr(local_addr);
        table.lines().find_map(|line| {
            let row = parse_proc_socket_row(line)?;
            let matches_endpoints = row.local == expected_client && row.remote == expected_server;
            let owned_state = matches!(
                row.state,
                TCP_ESTABLISHED_STATE | TCP_FIN_WAIT1_STATE | TCP_FIN_WAIT2_STATE
            );
            (matches_endpoints && owned_state).then_some(row.uid)
        })
    }

    fn canonicalize_socket_addr(addr: SocketAddr) -> (IpAddr, u16) {
        let ip = match addr.ip() {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            IpAddr::V4(v4) => IpAddr::V4(v4),
        };
        (ip, addr.port())
    }

    fn parse_proc_socket_row(row: &str) -> Option<ProcSocketRow> {
        let mut fields = row.split_whitespace();
        let _slot = fields.next()?;
        let local_raw = fields.next()?;
        let remote_raw = fields.next()?;
        let state_raw = fields.next()?;
        let uid_raw = fields.nth(3)?;
        let inode_raw = fields.nth(1)?;
        build_proc_socket_row(local_raw, remote_raw, state_raw, uid_raw, inode_raw)
    }

    fn build_proc_socket_row(
        local_raw: &str,
        remote_raw: &str,
        state_raw: &str,
        uid_raw: &str,
        inode_raw: &str,
    ) -> Option<ProcSocketRow> {
        // Orphaned rows have inode zero and no verifiable socket owner.
        inode_raw.parse::<std::num::NonZeroU64>().ok()?;
        Some(ProcSocketRow {
            local: parse_proc_socket_addr(local_raw)?,
            remote: parse_proc_socket_addr(remote_raw)?,
            state: parse_hex_u8(state_raw)?,
            uid: uid_raw.parse::<u32>().ok()?,
        })
    }

    fn parse_proc_ip(ip_hex: &str) -> Option<IpAddr> {
        match ip_hex.len() {
            8 => parse_proc_ipv4(ip_hex).map(IpAddr::V4),
            32 => parse_proc_ipv6(ip_hex).map(IpAddr::V6),
            _ => None,
        }
    }

    fn parse_proc_socket_addr(field: &str) -> Option<(IpAddr, u16)> {
        let (ip_hex, port_hex) = field.split_once(':')?;
        let port = parse_hex_u16(port_hex)?;
        let ip = parse_proc_ip(ip_hex)?;
        Some(canonicalize_socket_addr(SocketAddr::new(ip, port)))
    }

    fn is_ascii_hex_of_len(input: &str, expected_len: usize) -> bool {
        input.len() == expected_len && input.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    fn parse_hex_u8(input: &str) -> Option<u8> {
        is_ascii_hex_of_len(input, 2)
            .then(|| u8::from_str_radix(input, 16).ok())
            .flatten()
    }

    fn parse_hex_u16(input: &str) -> Option<u16> {
        is_ascii_hex_of_len(input, 4)
            .then(|| u16::from_str_radix(input, 16).ok())
            .flatten()
    }

    fn parse_hex_u32(word: &str) -> Option<u32> {
        is_ascii_hex_of_len(word, 8)
            .then(|| u32::from_str_radix(word, 16).ok())
            .flatten()
    }

    fn parse_proc_ipv4(ip_hex: &str) -> Option<Ipv4Addr> {
        let word = parse_hex_u32(ip_hex)?;
        Some(Ipv4Addr::from(word.to_ne_bytes()))
    }

    fn parse_proc_ipv6(ip_hex: &str) -> Option<Ipv6Addr> {
        let mut octets = [0_u8; 16];
        for idx in 0..4 {
            let start = idx * 8;
            let word = parse_hex_u32(ip_hex.get(start..start + 8)?)?;
            octets[idx * 4..(idx + 1) * 4].copy_from_slice(&word.to_ne_bytes());
        }
        Some(Ipv6Addr::from(octets))
    }
}
