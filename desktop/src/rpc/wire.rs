//! `hermes-gateway-v1` JSON-RPC 2.0 wire framing and loopback target resolution.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;

use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use url::Url;

use crate::gateway;
use crate::rpc::error::RpcError;

const DEFAULT_WS_PATH: &str = "/api/ws";
const REQUIRED_SHARED_METHODS: &[&str] = &[
    "session.list",
    "session.create",
    "session.resume",
    "prompt.submit",
    "session.interrupt",
];

/// Verified metadata parsed from the initial `gateway.ready` announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyInfo {
    pub replay_epoch: String,
    pub session_authority: bool,
}

/// Strictly loopback TCP destination and WebSocket request coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackTarget {
    pub addr: SocketAddr,
    pub host_header: String,
    pub path_and_query: String,
    pub normalized_url: String,
}

impl LoopbackTarget {
    /// Returns the plain loopback WebSocket URL without credentials.
    #[must_use]
    pub fn ws_url(&self) -> String {
        format!("ws://{}{}", self.host_header, self.path_and_query)
    }
}

/// Validates `raw` through `gateway::validate_gateway_url` and maps it to a loopback socket
/// address without external DNS resolution.
pub fn resolve_loopback_target(raw: &str) -> Result<LoopbackTarget, RpcError> {
    let validated = gateway::validate_gateway_url(raw)
        .map_err(|err| RpcError::InvalidEndpoint(err.to_string()))?;
    if !matches!(validated.scheme.as_str(), "ws" | "http") {
        return Err(RpcError::InvalidEndpoint(
            "loopback WebSocket requires ws:// or http:// scheme".to_owned(),
        ));
    }
    let ip = if validated.host == "[::1]" {
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    let parsed =
        Url::parse(&validated.normalized_url).expect("validated gateway URL always parses");
    let path = match parsed.path() {
        "" | "/" => DEFAULT_WS_PATH,
        other => other,
    };
    let path_and_query = match parsed.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    };
    let host_header = format!("{}:{}", validated.host, validated.port);
    let normalized_url = format!("ws://{host_header}{path_and_query}");

    Ok(LoopbackTarget {
        addr: SocketAddr::new(ip, validated.port),
        host_header,
        path_and_query,
        normalized_url,
    })
}

/// Gateway event notification matching `hermes-gateway-v1` `params`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GatewayNotification {
    #[serde(rename = "type")]
    pub kind: String,
    pub session_id: Option<String>,
    pub seq: Option<u64>,
    #[serde(default)]
    pub replay_epoch: Option<String>,
    #[serde(default)]
    pub admission_id: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

/// Parsed inbound text frame from the loopback gateway.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcFrame {
    Reply {
        id: u64,
        result: Result<Value, RpcError>,
    },
    Event(GatewayNotification),
}

#[derive(Deserialize)]
struct WireFrame {
    id: Option<u64>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    result: Value,
    error: Option<WireError>,
}

#[derive(Deserialize)]
struct WireError {
    code: i64,
    message: String,
}

/// Encodes a JSON-RPC 2.0 request frame matching `hermes-gateway-v1`.
#[must_use]
pub fn encode_request(id: u64, method: &str, params: Value) -> String {
    let mut payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
    });
    if !params.is_null() {
        payload["params"] = params;
    }
    payload.to_string()
}

/// Parses one text frame as either a JSON-RPC reply or a gateway `event` notification.
pub fn parse_frame(text: &str) -> Result<RpcFrame, RpcError> {
    let malformed = || RpcError::Protocol("malformed JSON-RPC frame");
    let wire: WireFrame = serde_json::from_str(text).map_err(|_| malformed())?;
    match (wire.id, wire.method.as_deref()) {
        (Some(id), None) => {
            let result = match wire.error {
                Some(err) => Err(RpcError::Rpc {
                    code: err.code,
                    message: err.message,
                }),
                None => Ok(wire.result),
            };
            Ok(RpcFrame::Reply { id, result })
        }
        (None, Some("event")) => serde_json::from_value(wire.params)
            .map(RpcFrame::Event)
            .map_err(|_| malformed()),
        _ => Err(malformed()),
    }
}

/// Validates the initial `gateway.ready` frame for either canonical (`session_authority: true`)
/// or ordinary shared token-mode gateways (which omit `session_authority` and announce a
/// `replay_epoch` and supported session methods).
#[must_use]
pub fn parse_ready_info(text: &str, require_session_authority: bool) -> Option<ReadyInfo> {
    let Ok(RpcFrame::Event(event)) = parse_frame(text) else {
        return None;
    };
    if event.kind != "gateway.ready" {
        return None;
    }
    let payload = event.payload.as_object()?;
    let session_authority = extract_session_authority(payload, require_session_authority)?;
    let replay_epoch = payload
        .get("replay_epoch")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some(ReadyInfo {
        replay_epoch,
        session_authority,
    })
}

fn extract_session_authority(
    payload: &serde_json::Map<String, Value>,
    require_session_authority: bool,
) -> Option<bool> {
    match payload.get("session_authority") {
        Some(Value::Bool(true)) => Some(true),
        Some(_) => None,
        None if require_session_authority => None,
        None => shared_ready_is_valid(payload).then_some(false),
    }
}

fn shared_ready_is_valid(payload: &serde_json::Map<String, Value>) -> bool {
    let has_epoch = payload
        .get("replay_epoch")
        .and_then(Value::as_str)
        .is_some_and(|epoch| !epoch.is_empty());
    let methods_ok = match payload.get("supported_methods") {
        None => true,
        Some(Value::Array(items)) => REQUIRED_SHARED_METHODS.iter().all(|required| {
            items
                .iter()
                .any(|item| item.as_str().is_some_and(|name| name == *required))
        }),
        Some(_) => false,
    };
    has_epoch && methods_ok
}

/// Validates the initial `gateway.ready` frame carrying `session_authority: true` and returns
/// its `replay_epoch`.
#[must_use]
pub fn parse_ready_epoch(text: &str) -> Option<String> {
    parse_ready_info(text, true).map(|info| info.replay_epoch)
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::net::Ipv4Addr;
    use std::net::Ipv6Addr;

    use serde_json::Value;
    use serde_json::json;

    use crate::rpc::error::RpcError;

    use super::ReadyInfo;
    use super::RpcFrame;
    use super::encode_request;
    use super::parse_frame;
    use super::parse_ready_epoch;
    use super::parse_ready_info;
    use super::resolve_loopback_target;

    #[test]
    fn resolves_loopback_ipv4_ipv6_and_localhost_targets() {
        let v4 = resolve_loopback_target("http://127.0.0.1:9120").expect("ipv4 http");
        assert_eq!(v4.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(v4.addr.port(), 9120);
        assert_eq!(v4.ws_url(), "ws://127.0.0.1:9120/api/ws");

        let v6 =
            resolve_loopback_target("ws://[::1]:9121/custom/ws?profile=default").expect("ipv6 ws");
        assert_eq!(v6.addr.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(v6.ws_url(), "ws://[::1]:9121/custom/ws?profile=default");

        let local = resolve_loopback_target("ws://localhost:9122/api/ws").expect("localhost");
        assert_eq!(local.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(local.host_header, "localhost:9122");
    }

    #[test]
    fn rejects_non_loopback_and_unsupported_schemes() {
        assert!(matches!(
            resolve_loopback_target("ws://example.com:9120/api/ws"),
            Err(RpcError::InvalidEndpoint(_))
        ));
        assert!(matches!(
            resolve_loopback_target("wss://127.0.0.1:9120/api/ws"),
            Err(RpcError::InvalidEndpoint(_))
        ));
        assert!(matches!(
            resolve_loopback_target("https://127.0.0.1:9120"),
            Err(RpcError::InvalidEndpoint(_))
        ));
    }

    #[test]
    fn encodes_and_parses_json_rpc_frames_and_ready_epoch() {
        let with_params = encode_request(7, "session.list", json!({ "limit": 20 }));
        let parsed: Value = serde_json::from_str(&with_params).expect("valid json");
        assert_eq!(parsed["id"], 7);
        assert_eq!(parsed["method"], "session.list");
        assert_eq!(parsed["params"]["limit"], 20);

        let no_params = encode_request(8, "setup.status", Value::Null);
        let parsed_null: Value = serde_json::from_str(&no_params).expect("valid json");
        assert!(parsed_null.get("params").is_none());

        let ok_reply = parse_frame(r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#)
            .expect("reply must parse");
        assert_eq!(
            ok_reply,
            RpcFrame::Reply {
                id: 7,
                result: Ok(json!({ "ok": true })),
            }
        );

        let err_reply =
            parse_frame(r#"{"jsonrpc":"2.0","id":9,"error":{"code":-32601,"message":"nope"}}"#)
                .expect("error reply must parse");
        assert_eq!(
            err_reply,
            RpcFrame::Reply {
                id: 9,
                result: Err(RpcError::Rpc {
                    code: -32601,
                    message: "nope".to_owned(),
                }),
            }
        );

        let ready = r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"session_authority":true,"replay_epoch":"ep-42"}}}"#;
        assert_eq!(parse_ready_epoch(ready).as_deref(), Some("ep-42"));
        assert_eq!(
            parse_ready_epoch(
                r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"session_authority":false}}}"#
            ),
            None
        );

        assert!(parse_frame("not json").is_err());
        assert!(parse_frame(r#"{"jsonrpc":"2.0","method":"other"}"#).is_err());
        assert!(parse_frame(r#"{"jsonrpc":"2.0","method":"event","params":{}}"#).is_err());
    }

    #[test]
    fn validates_canonical_and_shared_token_ready_announcements() {
        let shared = r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"replay_epoch":"ep-shared","supported_methods":["setup.status","session.list","session.create","session.resume","prompt.submit","session.interrupt"]}}}"#;
        assert_eq!(parse_ready_info(shared, true), None);
        assert_eq!(
            parse_ready_info(shared, false),
            Some(ReadyInfo {
                replay_epoch: "ep-shared".to_owned(),
                session_authority: false,
            })
        );

        let shared_no_methods = r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"replay_epoch":"ep-min"}}}"#;
        assert_eq!(
            parse_ready_info(shared_no_methods, false),
            Some(ReadyInfo {
                replay_epoch: "ep-min".to_owned(),
                session_authority: false,
            })
        );

        for invalid in [
            r#"{"jsonrpc":"2.0","method":"event","params":{"type":"other.event","payload":{"replay_epoch":"ep"}}}"#,
            r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":"bad"}}"#,
            r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"session_authority":false,"replay_epoch":"ep"}}}"#,
            r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"replay_epoch":""}}}"#,
            r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"replay_epoch":"ep","supported_methods":["setup.status"]}}}"#,
            r#"{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{"replay_epoch":"ep","supported_methods":"bad"}}}"#,
        ] {
            assert_eq!(parse_ready_info(invalid, false), None, "input: {invalid}");
        }
    }
}
