//! The gateway's JSON-RPC frames.

use serde::Deserialize;
use serde_json::Value;

use super::{Error, Notification};

/// What one text frame from the gateway is.
pub(super) enum Frame {
    Reply {
        id: u64,
        result: Result<Value, Error>,
    },
    Event(Notification),
}

#[derive(Deserialize)]
struct Wire {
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

pub(super) fn malformed() -> Error {
    Error::Protocol("the engine sent a frame the app does not understand")
}

/// A reply (an `id`, no `method`) or an `event` notification; anything else is malformed.
pub(super) fn parse(text: &str) -> Result<Frame, Error> {
    let wire: Wire = serde_json::from_str(text).map_err(|_| malformed())?;
    match (wire.id, wire.method.as_deref()) {
        (Some(id), None) => Ok(Frame::Reply {
            id,
            result: match wire.error {
                Some(err) => Err(Error::Rpc {
                    code: err.code,
                    message: err.message,
                }),
                None => Ok(wire.result),
            },
        }),
        (None, Some("event")) => serde_json::from_value(wire.params)
            .map(Frame::Event)
            .map_err(|_| malformed()),
        _ => Err(malformed()),
    }
}

/// Returns the gateway's `replay_epoch` for the first frame of the canonical wire:
/// `gateway.ready` with `session_authority`.
pub(super) fn ready_epoch(text: &str) -> Option<String> {
    match parse(text) {
        Ok(Frame::Event(event))
            if event.kind == "gateway.ready" && event.payload["session_authority"] == true =>
        {
            Some(
                event.payload["replay_epoch"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        }
        _ => None,
    }
}
