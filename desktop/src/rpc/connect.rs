//! Loopback WebSocket connection, subprotocol verification, and `gateway.ready` handshake.

use std::future::Future;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::net::TcpStream;
use tokio::time;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::error::SubProtocolError;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use zeroize::Zeroizing;

use crate::gateway::GATEWAY_PROTOCOL;
use crate::rpc::error::RpcError;
use crate::rpc::token::GatewayToken;
use crate::rpc::wire;
use crate::rpc::wire::LoopbackTarget;
use crate::rpc::wire::ReadyInfo;

/// Established loopback WebSocket stream.
pub type WsStream = WebSocketStream<TcpStream>;

/// Bounds and timeouts governing one loopback gateway RPC connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcConfig {
    pub max_frame_bytes: usize,
    pub max_pending: usize,
    pub handshake_timeout: Duration,
    pub write_timeout: Duration,
    pub request_timeout: Duration,
    pub close_timeout: Duration,
    pub event_capacity: usize,
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            max_frame_bytes: 16 << 20,
            max_pending: 64,
            handshake_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
            close_timeout: Duration::from_secs(1),
            event_capacity: 1024,
        }
    }
}

/// Dials a strictly loopback gateway, negotiating `hermes-gateway-v1` for ticket/private-child
/// gateways and falling back cleanly for ordinary shared token-mode gateways, then validates the
/// initial `gateway.ready` announcement.
pub async fn open_websocket(
    target: &LoopbackTarget,
    token: Option<&GatewayToken>,
    config: &RpcConfig,
) -> Result<(WsStream, ReadyInfo), RpcError> {
    if !target.addr.ip().is_loopback() {
        return Err(RpcError::InvalidEndpoint(
            "gateway address must be loopback".to_owned(),
        ));
    }
    let deadline = time::Instant::now() + config.handshake_timeout;
    let is_ticket = token.is_some_and(GatewayToken::is_ticket);

    match dial_raw(target, token, config, true, deadline).await? {
        Ok((socket, response)) => finish_canonical_handshake(socket, &response, deadline).await,
        Err(err) if !is_ticket && is_no_subprotocol(&err) => {
            open_shared_fallback(target, token, config, deadline).await
        }
        Err(err) => Err(map_ws_error(err)),
    }
}

fn is_no_subprotocol(err: &WsError) -> bool {
    matches!(
        err,
        WsError::Protocol(ProtocolError::SecWebSocketSubProtocolError(
            SubProtocolError::NoSubProtocol
        ))
    )
}

async fn finish_canonical_handshake(
    mut socket: WsStream,
    response: &Response,
    deadline: time::Instant,
) -> Result<(WsStream, ReadyInfo), RpcError> {
    verify_negotiated_protocol(response)?;
    let ready = read_ready_frame(&mut socket, remaining_until(deadline), true).await?;
    Ok((socket, ready))
}

async fn open_shared_fallback(
    target: &LoopbackTarget,
    token: Option<&GatewayToken>,
    config: &RpcConfig,
    deadline: time::Instant,
) -> Result<(WsStream, ReadyInfo), RpcError> {
    let (mut socket, _) = dial_raw(target, token, config, false, deadline)
        .await?
        .map_err(map_ws_error)?;
    let ready = read_ready_frame(&mut socket, remaining_until(deadline), false).await?;
    Ok((socket, ready))
}

async fn dial_raw(
    target: &LoopbackTarget,
    token: Option<&GatewayToken>,
    config: &RpcConfig,
    offer_protocol: bool,
    deadline: time::Instant,
) -> Result<Result<(WsStream, Response), WsError>, RpcError> {
    let request = build_upgrade_request(target, token, offer_protocol);
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(config.max_frame_bytes))
        .max_frame_size(Some(config.max_frame_bytes));
    let addr = target.addr;

    within(remaining_until(deadline), async move {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|err| RpcError::Connect(err.kind().to_string()))?;
        Ok(tokio_tungstenite::client_async_with_config(request, stream, Some(ws_config)).await)
    })
    .await
}

fn remaining_until(deadline: time::Instant) -> Duration {
    deadline.saturating_duration_since(time::Instant::now())
}

fn build_upgrade_request(
    target: &LoopbackTarget,
    token: Option<&GatewayToken>,
    offer_protocol: bool,
) -> Request<()> {
    let (url, protocol, bearer) = match token {
        Some(tok) => {
            let auth = tok.prepare_ws_headers(target, offer_protocol);
            (auth.url, auth.protocol, auth.bearer)
        }
        None => (
            Zeroizing::new(target.ws_url()),
            offer_protocol.then(|| Zeroizing::new(GATEWAY_PROTOCOL.to_owned())),
            None,
        ),
    };

    let mut request = url
        .as_str()
        .into_client_request()
        .expect("validated loopback target produces a valid WebSocket URI");
    if let Some(proto) = protocol {
        let proto_hdr = HeaderValue::from_str(proto.as_str())
            .expect("validated protocol header contains ASCII bytes");
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", proto_hdr);
    }

    if let Some(secret) = bearer {
        let auth_val = Zeroizing::new(format!("Bearer {}", secret.as_str()));
        let auth_hdr = HeaderValue::from_str(auth_val.as_str())
            .expect("validated bearer token contains ASCII bytes");
        let token_hdr = HeaderValue::from_str(secret.as_str())
            .expect("validated session token contains ASCII bytes");
        request.headers_mut().insert("Authorization", auth_hdr);
        request
            .headers_mut()
            .insert("X-Hermes-Session-Token", token_hdr);
    }
    request
}

pub(super) fn verify_negotiated_protocol(response: &Response) -> Result<(), RpcError> {
    let negotiated = response
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|val| val.to_str().ok());
    if negotiated == Some(GATEWAY_PROTOCOL) {
        Ok(())
    } else {
        Err(RpcError::Protocol("subprotocol not negotiated"))
    }
}

async fn read_ready_frame(
    socket: &mut WsStream,
    limit: Duration,
    require_session_authority: bool,
) -> Result<ReadyInfo, RpcError> {
    let first = within(limit, async { socket.next().await.ok_or(RpcError::Closed) }).await?;
    match first.map_err(map_ws_error)? {
        Message::Text(text) => wire::parse_ready_info(text.as_str(), require_session_authority)
            .ok_or(RpcError::Protocol("missing gateway.ready announcement")),
        _ => Err(RpcError::Protocol("expected text gateway.ready frame")),
    }
}

pub(super) async fn within<T>(
    limit: Duration,
    work: impl Future<Output = Result<T, RpcError>>,
) -> Result<T, RpcError> {
    time::timeout(limit, work)
        .await
        .map_err(|_| RpcError::Timeout)?
}

/// Maps WebSocket library errors without leaking URLs, query parameters, or tokens.
pub fn map_ws_error(err: WsError) -> RpcError {
    match err {
        WsError::Http(resp) => RpcError::Connect(format!("HTTP {}", resp.status().as_u16())),
        WsError::Capacity(_) => RpcError::Protocol("frame exceeds maximum size"),
        WsError::Protocol(ProtocolError::SecWebSocketSubProtocolError(_)) => {
            RpcError::Protocol("subprotocol not negotiated")
        }
        _ => RpcError::Closed,
    }
}
