//! Session token for private child gateways: 32 OS-random bytes encoded as 64 lowercase hex
//! characters in a zeroising buffer.

use std::fmt;
use std::io;

use zeroize::ZeroizeOnDrop;
use zeroize::Zeroizing;

use crate::rpc::GatewayToken;

const TOKEN_BYTES: usize = 32;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Private child session token. It has no `Display`, its `Debug` shows no value, and its memory
/// is zeroised on drop.
#[derive(Clone)]
pub struct Token(Zeroizing<String>);

impl ZeroizeOnDrop for Token {}

impl Token {
    /// Generates a fresh 64-character lowercase hexadecimal token from OS randomness.
    pub fn generate() -> io::Result<Self> {
        Self::generate_with(getrandom::fill)
    }

    pub(crate) fn generate_with<E>(
        fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> io::Result<Self>
    where
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let mut bytes = Zeroizing::new([0_u8; TOKEN_BYTES]);
        fill(&mut *bytes).map_err(io::Error::other)?;
        Ok(Self::from_bytes(&bytes))
    }

    /// Encodes 32 raw bytes as 64 lowercase hexadecimal characters in a zeroising buffer.
    #[must_use]
    pub fn from_bytes(bytes: &[u8; TOKEN_BYTES]) -> Self {
        let mut hex = Zeroizing::new(String::with_capacity(TOKEN_BYTES * 2));
        for &byte in bytes {
            hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
            hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
        }
        Self(hex)
    }

    /// Exposes the raw token strictly for writing the child's stdin pipe or redaction checks.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    /// Converts this session token into a validated zeroising bearer credential for WebSocket auth.
    #[must_use]
    pub fn to_gateway_token(&self) -> GatewayToken {
        GatewayToken::bearer(self.0.as_str().to_owned())
            .expect("64-character hex session token is valid visible ASCII")
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}
