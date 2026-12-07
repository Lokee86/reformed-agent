//! The session token: 32 random bytes from the operating system as 64 hexadecimal characters,
//! which is visible ASCII and above the gateway's 32-character minimum.

use std::fmt::{self, Write as _};
use std::io;

use zeroize::{ZeroizeOnDrop, Zeroizing};

/// A session token. It has no `Display`, its `Debug` shows no value, and its memory is zeroised
/// on drop (the copies the app made; not the operating system's pipe buffers).
#[derive(Clone)]
pub struct Token(Zeroizing<String>);

impl ZeroizeOnDrop for Token {}

impl Token {
    pub fn generate() -> io::Result<Token> {
        let mut bytes = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *bytes).map_err(io::Error::other)?;
        let mut hex = Zeroizing::new(String::with_capacity(64));
        for byte in bytes.iter() {
            let _ = write!(hex, "{byte:02x}");
        }
        Ok(Token(hex))
    }

    /// The value, for the one place that needs it: the pipe, or the connection's address.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}
