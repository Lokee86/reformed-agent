//! Opening a connection: the version check, the WebSocket upgrade and the ready event.

use std::future::Future;
use std::net::SocketAddr;

use futures::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::WebSocketStream;

use super::wire;
use super::{Error, Options, Token};

pub(super) type Socket = WebSocketStream<TcpStream>;

/// Most bytes read from the health answer.
const HEALTH_LIMIT: u64 = 64 * 1024;

/// Opens a connection to the gateway at `addr`; returns it with the gateway's version. Three
/// steps each have the `handshake` limit: the version check, the upgrade (its TCP connect
/// included) and the gateway's first frame.
pub(super) async fn open(
    addr: SocketAddr,
    token: Token,
    options: &Options,
) -> Result<(Socket, String, String), Error> {
    if !addr.ip().is_loopback() {
        return Err(Error::NotLoopback);
    }
    let limit = options.handshake;
    // Before the upgrade: the private gateway gives its one socket to the first upgrade, so a
    // gateway of another version is refused without taking it.
    let version = within(limit, health(addr)).await?;
    if version != env!("CARGO_PKG_VERSION") {
        return Err(Error::VersionMismatch {
            // Cut: it is the gateway's text, and goes to the screen.
            gateway: version.chars().take(64).collect(),
            app: env!("CARGO_PKG_VERSION").to_owned(),
        });
    }
    let (url, protocols) = token.ws_url_and_protocols(addr);
    drop(token);
    let mut request = url
        .as_str()
        .into_client_request()
        .unwrap_or_else(|_| unreachable!("an address and a checked token make a valid URL"));
    drop(url);
    let protocol_header = HeaderValue::from_str(protocols.as_str())
        .unwrap_or_else(|_| unreachable!("checked token characters are valid HTTP header bytes"));
    drop(protocols);
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", protocol_header);
    let config = WebSocketConfig::default()
        .max_message_size(Some(options.frame_bytes))
        .max_frame_size(Some(options.frame_bytes));
    let upgrade = async {
        let stream = tcp(addr).await?;
        tokio_tungstenite::client_async_with_config(request, stream, Some(config))
            .await
            .map_err(error)
    };
    let (mut socket, _) = within(limit, upgrade).await?;
    let first = within(limit, async { socket.next().await.ok_or(Error::Closed) }).await?;
    match first.map_err(error)? {
        Message::Text(text) => match wire::ready_epoch(text.as_str()) {
            Some(replay_epoch) => Ok((socket, version, replay_epoch)),
            None => Err(Error::Protocol("the engine did not announce itself")),
        },
        _ => Err(Error::Protocol("the engine did not announce itself")),
    }
}

async fn tcp(addr: SocketAddr) -> Result<TcpStream, Error> {
    TcpStream::connect(addr)
        .await
        .map_err(|err| Error::Connect(err.kind().to_string()))
}

/// The version in the gateway's `GET /api/health` answer, which needs no token.
async fn health(addr: SocketAddr) -> Result<String, Error> {
    let mut stream = tcp(addr).await?;
    let request = format!("GET /api/health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    let mut answer = Vec::new();
    let read = async {
        stream.write_all(request.as_bytes()).await?;
        (&mut stream)
            .take(HEALTH_LIMIT)
            .read_to_end(&mut answer)
            .await
    };
    read.await
        .map_err(|err| Error::Connect(err.kind().to_string()))?;
    let answer = String::from_utf8_lossy(&answer);
    let (head, body) = answer.split_once("\r\n\r\n").ok_or_else(not_http)?;
    let status: u16 = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(not_http)?;
    if status != 200 {
        return Err(Error::Refused(status));
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["version"].as_str().map(str::to_owned))
        .ok_or(Error::Protocol("the engine did not report its version"))
}

fn not_http() -> Error {
    Error::Protocol("the engine's health answer was not HTTP")
}

/// `work`, or `Error::Timeout` if it takes longer than `limit`.
async fn within<T>(
    limit: std::time::Duration,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout(limit, work)
        .await
        .map_err(|_| Error::Timeout)?
}

/// The client's error for one from the WebSocket library. Its text is not used: it can name
/// the URL.
pub(super) fn error(err: WsError) -> Error {
    match err {
        WsError::Http(response) => Error::Refused(response.status().as_u16()),
        WsError::Capacity(_) => Error::FrameTooLarge,
        WsError::Protocol(ProtocolError::SecWebSocketSubProtocolError(_)) => {
            Error::Protocol("the engine did not select the app's protocol")
        }
        _ => Error::Closed,
    }
}
