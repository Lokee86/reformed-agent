//! Zeroised gateway session credentials loaded strictly inside Rust.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use zeroize::Zeroizing;

use crate::gateway::GATEWAY_PROTOCOL;
use crate::rpc::error::RpcError;
use crate::rpc::wire::LoopbackTarget;

/// Environment variable matching `hermes-desktop-gateway` session token authentication.
pub const TOKEN_ENV_VAR: &str = "HERMES_DASHBOARD_SESSION_TOKEN";
/// Loopback token file inside the active Hermes home directory.
pub const TOKEN_FILE_NAME: &str = "gateway.token";

const MIN_TOKEN_LEN: usize = 32;
const MAX_TOKEN_LEN: usize = 4095;
const MAX_TOKEN_FILE_BYTES: u64 = 4096;
const TICKET_PROTOCOL_PREFIX: &str = "hermes-gateway-ticket.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Bearer,
    Ticket,
}

/// Gateway authentication material stored in a zeroising buffer and never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct GatewayToken {
    value: Zeroizing<String>,
    kind: TokenKind,
}

/// Prepared WebSocket request URI and authentication headers in zeroising buffers.
pub struct WsAuthHeaders {
    pub url: Zeroizing<String>,
    pub protocol: Option<Zeroizing<String>>,
    pub bearer: Option<Zeroizing<String>>,
}

impl GatewayToken {
    /// Validates a bearer session token (32 to 4095 visible ASCII characters).
    pub fn bearer(raw: String) -> Result<Self, RpcError> {
        Self::checked(raw, TokenKind::Bearer)
    }

    /// Validates a one-use local-mode ticket sent via `Sec-WebSocket-Protocol`.
    pub fn ticket(raw: String) -> Result<Self, RpcError> {
        Self::checked(raw, TokenKind::Ticket)
    }

    /// Returns whether this credential is a one-use subprotocol ticket.
    #[must_use]
    pub fn is_ticket(&self) -> bool {
        self.kind == TokenKind::Ticket
    }

    fn checked(raw: String, kind: TokenKind) -> Result<Self, RpcError> {
        let value = Zeroizing::new(raw);
        let valid_len = (MIN_TOKEN_LEN..=MAX_TOKEN_LEN).contains(&value.len());
        let (valid_chars, message) = match kind {
            TokenKind::Bearer => (
                value.chars().all(is_valid_bearer_char),
                "bearer token must be 32 to 4095 visible ASCII characters",
            ),
            TokenKind::Ticket => (
                value.chars().all(is_valid_ticket_char),
                "ticket must be 32 to 4095 URL-safe ASCII characters",
            ),
        };
        if !valid_len || !valid_chars {
            return Err(RpcError::InvalidToken(message.to_owned()));
        }
        Ok(Self { value, kind })
    }

    /// Builds the loopback WebSocket URL and subprotocol/Bearer headers without exposing raw text.
    #[must_use]
    pub fn prepare_ws_headers(
        &self,
        target: &LoopbackTarget,
        offer_protocol: bool,
    ) -> WsAuthHeaders {
        match self.kind {
            TokenKind::Bearer => {
                let sep = if target.path_and_query.contains('?') {
                    '&'
                } else {
                    '?'
                };
                let encoded = percent_encode_query_value(self.value.as_str());
                let url = Zeroizing::new(format!(
                    "ws://{}{}{sep}token={}",
                    target.host_header,
                    target.path_and_query,
                    encoded.as_str()
                ));
                let bearer = Zeroizing::new(self.value.as_str().to_owned());
                let protocol = offer_protocol.then(|| Zeroizing::new(GATEWAY_PROTOCOL.to_owned()));
                WsAuthHeaders {
                    url,
                    protocol,
                    bearer: Some(bearer),
                }
            }
            TokenKind::Ticket => WsAuthHeaders {
                url: Zeroizing::new(target.ws_url()),
                protocol: Some(Zeroizing::new(format!(
                    "{GATEWAY_PROTOCOL}, {TICKET_PROTOCOL_PREFIX}{}",
                    self.value.as_str()
                ))),
                bearer: None,
            },
        }
    }
}

impl fmt::Debug for GatewayToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GatewayToken(..)")
    }
}

fn is_valid_bearer_char(ch: char) -> bool {
    ch.is_ascii_graphic()
}

fn is_valid_ticket_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '~' | '-')
}

fn percent_encode_query_value(raw: &str) -> Zeroizing<String> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = Zeroizing::new(String::with_capacity(raw.len()));
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

/// Loads a bearer token from a regular, non-symlink file bounded to 4096 bytes.
pub fn load_token_file(path: &Path) -> Result<Option<GatewayToken>, RpcError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RpcError::InvalidToken(format!(
                "could not inspect token file ({})",
                err.kind()
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(RpcError::InvalidToken(
            "token path must be a regular non-symlink file".to_owned(),
        ));
    }
    if meta.len() > MAX_TOKEN_FILE_BYTES {
        return Err(RpcError::InvalidToken(
            "token file exceeds 4096 byte limit".to_owned(),
        ));
    }
    let raw =
        Zeroizing::new(fs::read_to_string(path).map_err(|err| {
            RpcError::InvalidToken(format!("could not read token ({})", err.kind()))
        })?);
    let trimmed = raw.trim().to_owned();
    GatewayToken::bearer(trimmed).map(Some)
}

/// Resolves an optional gateway token from `env_token` first, then `<home>/gateway.token`.
pub fn resolve_token(
    home: Option<&Path>,
    env_token: Option<String>,
) -> Result<Option<GatewayToken>, RpcError> {
    if let Some(raw) = env_token {
        let trimmed = Zeroizing::new(raw.trim().to_owned());
        if !trimmed.is_empty() {
            return GatewayToken::bearer(trimmed.as_str().to_owned()).map(Some);
        }
    }
    match home {
        Some(dir) => load_token_file(&dir.join(TOKEN_FILE_NAME)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use crate::rpc::wire::resolve_loopback_target;

    use super::GatewayToken;
    use super::TOKEN_FILE_NAME;
    use super::load_token_file;
    use super::resolve_token;

    fn sample_token() -> String {
        "0123456789abcdef0123456789abcdef".to_owned()
    }

    #[test]
    fn validates_bearer_and_ticket_tokens_and_redacts_debug() {
        let token = GatewayToken::bearer(sample_token()).expect("valid bearer token");
        assert!(!token.is_ticket());
        assert_eq!(format!("{token:?}"), "GatewayToken(..)");

        let target = resolve_loopback_target("ws://127.0.0.1:9120/api/ws").expect("target");
        let headers = token.prepare_ws_headers(&target, true);
        assert!(headers.url.contains("?token="));
        assert_eq!(
            headers.protocol.as_deref().map(String::as_str),
            Some("hermes-gateway-v1")
        );
        assert_eq!(
            headers.bearer.as_deref().map(String::as_str),
            Some(sample_token().as_str())
        );

        let shared_headers = token.prepare_ws_headers(&target, false);
        assert!(shared_headers.url.contains("?token="));
        assert!(shared_headers.protocol.is_none());

        let with_query =
            resolve_loopback_target("ws://127.0.0.1:9120/api/ws?profile=default").expect("target");
        let headers_q = token.prepare_ws_headers(&with_query, true);
        assert!(headers_q.url.contains("&token="));

        let ticket = GatewayToken::ticket(sample_token()).expect("valid ticket");
        assert!(ticket.is_ticket());
        let ticket_headers = ticket.prepare_ws_headers(&target, true);
        assert_eq!(ticket_headers.url.as_str(), "ws://127.0.0.1:9120/api/ws");
        assert!(
            ticket_headers
                .protocol
                .as_deref()
                .is_some_and(|proto| proto.contains("hermes-gateway-ticket."))
        );
        assert!(ticket_headers.bearer.is_none());
    }

    #[test]
    fn accepts_visible_ascii_bearer_tokens_and_keeps_tickets_strict() {
        let raw_bearer = format!("{}+/=%&#", "a".repeat(32));
        let token = GatewayToken::bearer(raw_bearer.clone())
            .expect("gateway-valid visible ASCII bearer token must pass");
        let target = resolve_loopback_target("ws://127.0.0.1:9120/api/ws").expect("target");
        let headers = token.prepare_ws_headers(&target, false);
        let expected_url = format!(
            "ws://127.0.0.1:9120/api/ws?token={}%2B%2F%3D%25%26%23",
            "a".repeat(32)
        );
        assert_eq!(
            headers.url.as_str(),
            expected_url,
            "query token must be percent-encoded"
        );
        assert_eq!(
            headers.bearer.as_deref().map(String::as_str),
            Some(raw_bearer.as_str())
        );
        assert!(
            GatewayToken::ticket(format!("{}=", "a".repeat(32))).is_err(),
            "subprotocol ticket must continue rejecting '=' and non-RFC-6455 token characters"
        );
    }

    #[test]
    fn rejects_short_long_and_invalid_character_tokens() {
        assert!(GatewayToken::bearer("short".to_owned()).is_err());
        assert!(GatewayToken::bearer("a".repeat(4096)).is_err());
        assert!(GatewayToken::bearer("0123456789abcdef 123456789abcdef".to_owned()).is_err());
        assert!(GatewayToken::bearer(format!("{}é", "a".repeat(32))).is_err());
        assert!(GatewayToken::ticket("bad\n".repeat(10)).is_err());
    }

    #[test]
    fn resolves_token_from_env_or_bounded_home_file() {
        let temp = TempDir::new().expect("tempdir");
        assert_eq!(
            resolve_token(Some(temp.path()), None).expect("missing file is ok"),
            None
        );
        assert_eq!(
            resolve_token(None, Some("   ".to_owned())).expect("blank env and no home"),
            None
        );

        let env_tok = resolve_token(Some(temp.path()), Some(format!("  {}  ", sample_token())))
            .expect("env token must resolve")
            .expect("env token present");
        assert_eq!(env_tok, GatewayToken::bearer(sample_token()).expect("tok"));

        let file_path = temp.path().join(TOKEN_FILE_NAME);
        fs::write(&file_path, format!("{}\n", sample_token())).expect("write token file");
        let file_tok = resolve_token(Some(temp.path()), None)
            .expect("file token must resolve")
            .expect("file token present");
        assert_eq!(file_tok, env_tok);
    }

    #[test]
    fn rejects_directory_oversized_and_unreadable_token_paths() {
        let temp = TempDir::new().expect("tempdir");
        let dir_token = temp.path().join("dir.token");
        fs::create_dir(&dir_token).expect("create dir");
        assert!(load_token_file(&dir_token).is_err());

        let big_token = temp.path().join("big.token");
        fs::write(&big_token, "a".repeat(4097)).expect("write big file");
        assert!(load_token_file(&big_token).is_err());

        let invalid_utf8 = temp.path().join("bin.token");
        fs::write(&invalid_utf8, [0xff_u8; 40]).expect("write invalid utf8");
        assert!(load_token_file(&invalid_utf8).is_err());

        let invalid_nul = std::path::Path::new("bad\0token");
        assert!(load_token_file(invalid_nul).is_err());
    }
}
