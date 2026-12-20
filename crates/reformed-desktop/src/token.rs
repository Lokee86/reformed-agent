//! The gateway's session token: the one type for it in the app, held in a zeroising buffer
//! and never printed.

use std::fmt;
use std::net::SocketAddr;

use zeroize::Zeroizing;

use crate::client::{Error, PROTOCOL};

/// The gateway takes tokens of at least this many characters.
const MIN_LEN: usize = 32;

/// ... and at most this many: its token line holds 4096 bytes with its ending.
const MAX_LEN: usize = 4095;

/// Subprotocol prefix for one-use native local-mode tickets.
const TICKET_PROTOCOL_PREFIX: &str = "hermes-gateway-ticket.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Bearer,
    Ticket,
}

/// A gateway session credential (bearer token or one-use native ticket). It has no `Display`, no
/// `Clone` and no way to read it back, and its `Debug` shows no value. The buffer is zeroised on
/// drop; the copies the WebSocket library makes of the request are not the app's to clear.
pub struct Token {
    value: Zeroizing<String>,
    kind: TokenKind,
}

impl Token {
    /// Takes a bearer `value`, which must be 32 to 4095 characters of `A-Z a-z 0-9 . _ ~ -`, so
    /// that it is a token the gateway accepts and can go into a URL as it is. A token the engine
    /// supervisor generated (random bytes as hexadecimal text, 64 characters) is one. The
    /// error never contains the value, and a rejected value is zeroised too.
    pub fn new(value: String) -> Result<Token, Error> {
        Self::checked(value, TokenKind::Bearer)
    }

    /// Takes a one-use local-mode ticket minted over `<home>/gateway.sock`. Sent in the
    /// `Sec-WebSocket-Protocol` upgrade header rather than the query string.
    pub fn ticket(value: String) -> Result<Token, Error> {
        Self::checked(value, TokenKind::Ticket)
    }

    fn checked(value: String, kind: TokenKind) -> Result<Token, Error> {
        let value = Zeroizing::new(value);
        let allowed = |c: char| c.is_ascii_alphanumeric() || "._~-".contains(c);
        if !(MIN_LEN..=MAX_LEN).contains(&value.len()) || !value.chars().all(allowed) {
            return Err(Error::BadToken);
        }
        Ok(Token { value, kind })
    }

    /// The WebSocket URL and `Sec-WebSocket-Protocol` header value for `addr`, both held in
    /// buffers that are zeroised on drop.
    pub(crate) fn ws_url_and_protocols(
        &self,
        addr: SocketAddr,
    ) -> (Zeroizing<String>, Zeroizing<String>) {
        match self.kind {
            TokenKind::Bearer => (
                Zeroizing::new(format!("ws://{addr}/api/ws?token={}", self.value.as_str())),
                Zeroizing::new(PROTOCOL.to_owned()),
            ),
            TokenKind::Ticket => (
                Zeroizing::new(format!("ws://{addr}/api/ws")),
                Zeroizing::new(format!(
                    "{PROTOCOL}, {TICKET_PROTOCOL_PREFIX}{}",
                    self.value.as_str()
                )),
            ),
        }
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}
