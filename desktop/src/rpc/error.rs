//! Error types for the loopback `hermes-gateway-v1` JSON-RPC client.

use std::fmt;

/// Failure while validating, connecting, or communicating with the loopback gateway.
///
/// Error messages are safe to surface to the WebView and never contain credentials.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// Candidate gateway URL failed loopback or scheme validation.
    InvalidEndpoint(String),
    /// Configured bearer token or ticket file failed validation.
    InvalidToken(String),
    /// Loopback TCP dial or HTTP WebSocket upgrade was refused.
    Connect(String),
    /// Gateway violated `hermes-gateway-v1` framing, subprotocol, or bounds.
    Protocol(&'static str),
    /// Active gateway connection closed.
    Closed,
    /// Handshake, frame write, or RPC reply exceeded its deadline.
    Timeout,
    /// Gateway returned a JSON-RPC error object.
    Rpc { code: i64, message: String },
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEndpoint(msg) => write!(f, "Invalid gateway endpoint: {msg}"),
            Self::InvalidToken(msg) => write!(f, "Invalid gateway credential: {msg}"),
            Self::Connect(msg) => write!(f, "Could not connect to gateway: {msg}"),
            Self::Protocol(msg) => write!(f, "Gateway protocol error: {msg}"),
            Self::Closed => f.write_str("Gateway connection closed"),
            Self::Timeout => f.write_str("Gateway request timed out"),
            Self::Rpc { code, message } => write!(f, "Gateway RPC error ({code}): {message}"),
        }
    }
}

impl std::error::Error for RpcError {}

#[cfg(test)]
mod tests {
    use super::RpcError;

    #[test]
    fn display_formats_all_variants_without_empty_strings() {
        let cases = [
            (
                RpcError::InvalidEndpoint("bad host".to_owned()),
                "Invalid gateway endpoint: bad host",
            ),
            (
                RpcError::InvalidToken("too short".to_owned()),
                "Invalid gateway credential: too short",
            ),
            (
                RpcError::Connect("HTTP 401".to_owned()),
                "Could not connect to gateway: HTTP 401",
            ),
            (
                RpcError::Protocol("malformed frame"),
                "Gateway protocol error: malformed frame",
            ),
            (RpcError::Closed, "Gateway connection closed"),
            (RpcError::Timeout, "Gateway request timed out"),
            (
                RpcError::Rpc {
                    code: -32601,
                    message: "method not found".to_owned(),
                },
                "Gateway RPC error (-32601): method not found",
            ),
        ];
        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected);
        }
    }
}
