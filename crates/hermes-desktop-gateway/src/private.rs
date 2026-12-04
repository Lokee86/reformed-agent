//! A private launch: the gateway as the child of one local client, such as a desktop app, which
//! starts it with a pipe as standard input.
//!
//! The client writes the session token as the first line of that pipe and keeps the pipe open;
//! the token is never an argument or an environment variable, whose values other processes of the
//! same user (and, for arguments, other users) can read, and which a command the gateway runs
//! could find in its parent's start-up environment. The pipe's closing stops the gateway. The
//! first socket admitted with the token is the only one: a later upgrade is refused while it is
//! open, and the gateway stops when it ends, as its client is then gone or starting another.

use std::io::{BufRead, Read as _, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::{oneshot, Notify};

use crate::{is_usable_token, router_with, Auth, Chat, Extras, MIN_TOKEN_LEN};

/// Longest token line read, line ending included.
const MAX_TOKEN_LINE: u64 = 4096;

/// The session token in the first line of `input`, without its line ending (`\n` or `\r\n`).
/// None when the input ends before a line ending, or the line is not UTF-8, is longer than
/// [`MAX_TOKEN_LINE`] bytes, or is not at least [`MIN_TOKEN_LEN`] characters of visible ASCII.
pub fn read_token(input: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    input.take(MAX_TOKEN_LINE).read_line(&mut line).ok()?;
    let token = line.strip_suffix('\n')?;
    let token = token.strip_suffix('\r').unwrap_or(token);
    is_usable_token(token).then(|| token.to_owned())
}

/// Reads the token from standard input with [`read_token`], then watches the pipe: the first
/// receiver gets the token, the second resolves once standard input reaches end of file or
/// fails. A plain thread reads it, as a blocked runtime read would hold up shutdown.
pub fn token_from_stdin() -> (oneshot::Receiver<Option<String>>, oneshot::Receiver<()>) {
    let (token_tx, token) = oneshot::channel();
    let (closed_tx, closed) = oneshot::channel();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let _ = token_tx.send(read_token(&mut stdin));
        let _ = std::io::copy(&mut stdin, &mut std::io::sink());
        let _ = closed_tx.send(());
    });
    (token, closed)
}

/// Writes the lines a launcher reads the gateway's port from, and flushes them.
pub fn announce_ready(out: &mut impl Write, port: u16) -> std::io::Result<()> {
    writeln!(out, "HERMES_BACKEND_READY port={port}")?;
    writeln!(out, "HERMES_DASHBOARD_READY port={port}")?;
    out.flush()
}

/// Serves the private child of the client that chose `token` and holds it alone, on `listener`,
/// which must be bound to a loopback address (this grants host file reads), and `token`, which
/// must be at least [`MIN_TOKEN_LEN`] characters of visible ASCII. Anything else is refused with
/// `InvalidInput`, without repeating the token. As [`crate::serve`], except that a dial with
/// the token may select the canonical wire (`hermes-gateway-v1`), the chat is a private launch
/// ([`Chat::with_private_launch`]), and only one socket is served: the first upgrade the token
/// and `Origin` checks admit takes it, later ones get 409 Conflict, and this returns once that
/// socket ends or its upgrade fails.
pub async fn serve_private(
    listener: tokio::net::TcpListener,
    token: String,
    chat: Chat,
) -> std::io::Result<()> {
    if !is_usable_token(&token) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("a private launch needs a token of at least {MIN_TOKEN_LEN} visible ASCII characters"),
        ));
    }
    let local = listener.local_addr()?;
    if !local.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a private launch serves loopback only",
        ));
    }
    let port = local.port();
    let private = Arc::new(Private::default());
    let extras = Extras {
        private: Some(Arc::clone(&private)),
        ..Extras::default()
    };
    let chat = chat.with_private_launch();
    let app = router_with(Auth::Token(token), port, chat, extras, None, false);
    let served = std::future::IntoFuture::into_future(axum::serve(listener, app));
    tokio::select! {
        served = served => served,
        () = private.ended.notified() => Ok(()),
    }
}

/// A private launch's one socket.
#[derive(Default)]
pub(crate) struct Private {
    /// Set by the first socket admitted; never cleared.
    taken: AtomicBool,
    /// Notified when that socket ends.
    ended: Notify,
}

impl Private {
    /// The socket's hold on the gateway for the first caller; None for every later one.
    pub(crate) fn claim(self: &Arc<Self>) -> Option<Owner> {
        (!self.taken.swap(true, Ordering::AcqRel)).then(|| Owner(Arc::clone(self)))
    }
}

/// Held for as long as the private launch's socket is open (or its upgrade pending); dropping it
/// stops the gateway.
pub(crate) struct Owner(Arc<Private>);

impl Drop for Owner {
    fn drop(&mut self) {
        // A stored permit: `serve_private` sees it even if it is not waiting yet.
        self.0.ended.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_a_whole_first_line_of_at_least_32_visible_ascii_characters() {
        let token = "t".repeat(MIN_TOKEN_LEN);
        let read = |input: &[u8]| read_token(&mut std::io::BufReader::new(input));
        assert_eq!(read(format!("{token}\n").as_bytes()), Some(token.clone()));
        assert_eq!(
            read(format!("{token}\r\nmore\n").as_bytes()),
            Some(token.clone())
        );
        for refused in [
            "é".repeat(MIN_TOKEN_LEN),
            format!("{} {}", "t".repeat(16), "t".repeat(16)),
            format!("{}\t{}", "t".repeat(16), "t".repeat(16)),
            format!("{}\u{7f}", "t".repeat(MIN_TOKEN_LEN)),
        ] {
            assert_eq!(read(format!("{refused}\n").as_bytes()), None, "{refused:?}");
        }
        assert_eq!(read(format!("{}\n", &token[1..]).as_bytes()), None);
        assert_eq!(
            read(token.as_bytes()),
            None,
            "no line ending: the pipe closed"
        );
        assert_eq!(read(b""), None);
        assert_eq!(read(b"\n"), None);
        assert_eq!(
            read(b"\xff\xfe-not-utf8-0123456789abcdef0123456789\n"),
            None
        );
        let long = "t".repeat(MAX_TOKEN_LINE as usize);
        assert_eq!(read(format!("{long}\n").as_bytes()), None);
        let longest = "t".repeat(MAX_TOKEN_LINE as usize - 1);
        assert_eq!(read(format!("{longest}\n").as_bytes()), Some(longest));
    }

    #[test]
    fn the_ready_lines_name_the_port() {
        let mut out = Vec::new();
        announce_ready(&mut out, 4321).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "HERMES_BACKEND_READY port=4321\nHERMES_DASHBOARD_READY port=4321\n"
        );
    }

    #[tokio::test]
    async fn only_the_first_claim_holds_and_its_end_is_seen_later() {
        let private = Arc::new(Private::default());
        let owner = private.claim().expect("the first claim");
        assert!(private.claim().is_none());
        drop(owner);
        assert!(private.claim().is_none(), "the slot is never reopened");
        tokio::time::timeout(std::time::Duration::from_secs(1), private.ended.notified())
            .await
            .expect("the end is stored for a later waiter");
    }
}
