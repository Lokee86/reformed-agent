//! Loopback `hermes-gateway-v1` WebSocket JSON-RPC client modules.

mod client;
mod connect;
mod error;
mod token;
mod wire;

#[cfg(test)]
pub(crate) mod mock_server;
#[cfg(test)]
mod tests;

pub use client::RpcClient;
pub use client::RpcEvent;
pub use connect::RpcConfig;
pub use error::RpcError;
pub use token::GatewayToken;
pub use token::TOKEN_ENV_VAR;
pub use token::TOKEN_FILE_NAME;
pub use token::load_token_file;
pub use token::resolve_token;
pub use wire::GatewayNotification;
pub use wire::LoopbackTarget;
pub use wire::ReadyInfo;
pub use wire::RpcFrame;
pub use wire::encode_request;
pub use wire::parse_frame;
pub use wire::parse_ready_epoch;
pub use wire::parse_ready_info;
pub use wire::resolve_loopback_target;
