//! End-to-end loopback WebSocket JSON-RPC client tests.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::time::Duration;

use serde_json::Value;
use serde_json::json;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::handshake::client::Response;

use super::GatewayToken;
use super::LoopbackTarget;
use super::RpcClient;
use super::RpcConfig;
use super::RpcError;
use super::RpcEvent;
use super::connect::map_ws_error;
use super::connect::verify_negotiated_protocol;
use super::mock_server::MockBehavior;
use super::mock_server::MockGateway;
use super::mock_server::SetupMode;
use super::resolve_loopback_target;

fn test_token() -> GatewayToken {
    GatewayToken::bearer("0123456789abcdef0123456789abcdef".to_owned())
        .expect("synthetic test token must validate")
}

#[tokio::test]
async fn connects_authenticates_and_multiplexes_rpc_requests() {
    let token_str = "0123456789abcdef0123456789abcdef".to_owned();
    let server = MockGateway::start(
        MockBehavior::Standard,
        Some(token_str),
        SetupMode::Ready,
        true,
    )
    .await;
    let target = resolve_loopback_target(&server.url).expect("target");
    let token = test_token();
    let (client, mut events, epoch) =
        RpcClient::connect(&target, Some(&token), RpcConfig::default())
            .await
            .expect("authenticated connect should succeed");
    assert_eq!(epoch, "epoch-mock-1");

    let pong: Value = client
        .request("test.ping", Value::Null)
        .await
        .expect("ping");
    assert_eq!(pong["pong"], true);
    let list: Value = client
        .request("session.list", json!({ "limit": 10, "offset": 0 }))
        .await
        .expect("session.list");
    assert_eq!(list["sessions"].as_array().map(Vec::len), Some(1));
    assert!(matches!(
        client.request::<Value>("unknown.rpc", Value::Null).await,
        Err(RpcError::Rpc { code: -32601, .. })
    ));
    assert!(matches!(
        client.request::<u64>("setup.status", Value::Null).await,
        Err(RpcError::Protocol(_))
    ));

    client.close();
    assert!(matches!(
        events.recv().await,
        Some(RpcEvent::Disconnected { .. })
    ));
    assert_eq!(
        client.request::<Value>("setup.status", Value::Null).await,
        Err(RpcError::Closed)
    );
}

#[tokio::test]
async fn streams_assistant_turn_notifications_in_order() {
    let server = MockGateway::start(MockBehavior::Standard, None, SetupMode::Ready, true).await;
    let target = resolve_loopback_target(&server.url).expect("target");
    let (client, mut events, _) = RpcClient::connect(&target, None, RpcConfig::default())
        .await
        .expect("connect should succeed");

    let _: Value = client
        .request(
            "prompt.submit",
            json!({
                "session_id": "20261218_100000_cedar01",
                "text": "hello",
                "submission_id": "sub-1",
            }),
        )
        .await
        .expect("prompt.submit should succeed");

    let mut seen_kinds = Vec::new();
    for _ in 0..5 {
        let Some(RpcEvent::Notification(note)) = events.recv().await else {
            panic!("expected streamed gateway notification");
        };
        seen_kinds.push(note.kind);
    }
    assert_eq!(
        seen_kinds,
        vec![
            "session.info",
            "message.start",
            "message.delta",
            "message.delta",
            "message.complete"
        ]
    );
    client.close();
}

#[tokio::test]
async fn rejects_non_loopback_and_unauthenticated_servers() {
    let non_loopback = LoopbackTarget {
        addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 9120),
        host_header: "10.0.0.1:9120".to_owned(),
        path_and_query: "/api/ws".to_owned(),
        normalized_url: "ws://10.0.0.1:9120/api/ws".to_owned(),
    };
    let err = RpcClient::connect(&non_loopback, None, RpcConfig::default())
        .await
        .err()
        .expect("non-loopback target must be refused");
    assert!(matches!(err, RpcError::InvalidEndpoint(_)));

    let auth_server = MockGateway::start(
        MockBehavior::Standard,
        Some("0123456789abcdef0123456789abcdef".to_owned()),
        SetupMode::Ready,
        false,
    )
    .await;
    let target = resolve_loopback_target(&auth_server.url).expect("target");
    let refused = RpcClient::connect(&target, None, RpcConfig::default())
        .await
        .err()
        .expect("missing token must be HTTP 401");
    assert_eq!(refused, RpcError::Connect("HTTP 401".to_owned()));

    let missing_proto = Response::new(None);
    assert_eq!(
        verify_negotiated_protocol(&missing_proto),
        Err(RpcError::Protocol("subprotocol not negotiated"))
    );
}

#[tokio::test]
async fn ticket_dial_fails_closed_without_subprotocol() {
    let ticket = GatewayToken::ticket("fedcba9876543210fedcba9876543210".to_owned())
        .expect("synthetic test ticket must validate");
    let no_proto_srv =
        MockGateway::start(MockBehavior::NoSubprotocol, None, SetupMode::Ready, false).await;
    let no_proto_tgt = resolve_loopback_target(&no_proto_srv.url).expect("target");
    let ticket_err = RpcClient::connect(&no_proto_tgt, Some(&ticket), RpcConfig::default())
        .await
        .err()
        .expect("ticket dial must fail closed without subprotocol");
    assert!(
        ticket_err
            .to_string()
            .contains("subprotocol not negotiated"),
        "got: {ticket_err}"
    );
}

#[tokio::test]
async fn rejects_invalid_handshake_ready_frames_and_handshake_timeout() {
    for (behavior, expected_msg) in [
        (MockBehavior::WrongSubprotocol, "subprotocol not negotiated"),
        (MockBehavior::SharedFalseAuthority, "missing gateway.ready"),
        (MockBehavior::WrongReady, "missing gateway.ready"),
        (MockBehavior::BinaryReady, "expected text gateway.ready"),
    ] {
        let srv = MockGateway::start(behavior, None, SetupMode::Ready, false).await;
        let tgt = resolve_loopback_target(&srv.url).expect("target");
        let err = RpcClient::connect(&tgt, None, RpcConfig::default())
            .await
            .err()
            .expect("bad handshake server must fail");
        assert!(err.to_string().contains(expected_msg), "got: {err}");
    }

    let closed_srv = MockGateway::start(
        MockBehavior::CloseImmediately,
        None,
        SetupMode::Ready,
        false,
    )
    .await;
    let closed_tgt = resolve_loopback_target(&closed_srv.url).expect("target");
    assert_eq!(
        RpcClient::connect(&closed_tgt, None, RpcConfig::default())
            .await
            .err(),
        Some(RpcError::Closed)
    );

    let slow_srv = MockGateway::start(MockBehavior::SlowReady, None, SetupMode::Ready, false).await;
    let slow_tgt = resolve_loopback_target(&slow_srv.url).expect("target");
    let fast_cfg = RpcConfig {
        handshake_timeout: Duration::from_millis(10),
        ..RpcConfig::default()
    };
    assert_eq!(
        RpcClient::connect(&slow_tgt, None, fast_cfg).await.err(),
        Some(RpcError::Timeout)
    );
    tokio::time::sleep(Duration::from_millis(45)).await;
}

#[tokio::test]
async fn enforces_frame_size_and_binary_frame_rejection() {
    let oversized =
        MockGateway::start(MockBehavior::OversizedFrame, None, SetupMode::Ready, false).await;
    let over_tgt = resolve_loopback_target(&oversized.url).expect("target");
    let small_cfg = RpcConfig {
        max_frame_bytes: 512,
        ..RpcConfig::default()
    };
    let (_client, mut over_events, _) = RpcClient::connect(&over_tgt, None, small_cfg)
        .await
        .expect("ready frame fits within 512 bytes");
    let disc = over_events.recv().await.expect("disconnect event");
    assert!(matches!(disc, RpcEvent::Disconnected { reason } if reason.contains("maximum size")));

    let srv = MockGateway::start(MockBehavior::Standard, None, SetupMode::Ready, false).await;
    let tgt = resolve_loopback_target(&srv.url).expect("target");
    let (client, mut events, _) = RpcClient::connect(&tgt, None, RpcConfig::default())
        .await
        .expect("connect");
    let binary_err = client
        .request::<Value>("test.binary", Value::Null)
        .await
        .expect_err("binary frame must terminate connection");
    assert!(matches!(
        binary_err,
        RpcError::Protocol("unexpected non-text frame")
    ));
    let _ = events.recv().await;
}

#[tokio::test]
async fn enforces_pending_limit_pruning_and_request_timeout() {
    let srv = MockGateway::start(MockBehavior::Standard, None, SetupMode::Ready, false).await;
    let tgt = resolve_loopback_target(&srv.url).expect("target");
    let tight_cfg = RpcConfig {
        max_pending: 1,
        request_timeout: Duration::from_millis(60),
        ..RpcConfig::default()
    };
    let (client, mut events, _) = RpcClient::connect(&tgt, None, tight_cfg)
        .await
        .expect("connect");

    let c1 = client.clone();
    let slow_task =
        tokio::spawn(async move { c1.request::<Value>("test.slow", Value::Null).await });
    tokio::time::sleep(Duration::from_millis(10)).await;
    let busy_err = client
        .request::<Value>("setup.status", Value::Null)
        .await
        .expect_err("second concurrent request exceeds max_pending=1");
    assert!(matches!(
        busy_err,
        RpcError::Protocol("too many pending requests")
    ));
    assert_eq!(slow_task.await.expect("join"), Err(RpcError::Timeout));

    // Immediately reuse the slot while slow_task's entry is still in `pending` with a closed waiter.
    let _ = client.request::<Value>("setup.status", Value::Null).await;
    client.close();
    let _ = events.recv().await;
}

#[tokio::test]
async fn handles_refused_port_close_frame_dropped_socket_and_ws_mapping() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let unused_port = listener.local_addr().expect("addr").port();
    drop(listener);
    let dead_tgt =
        resolve_loopback_target(&format!("ws://127.0.0.1:{unused_port}/api/ws")).expect("target");
    assert!(matches!(
        RpcClient::connect(&dead_tgt, None, RpcConfig::default())
            .await
            .err(),
        Some(RpcError::Connect(_))
    ));

    let srv = MockGateway::start(MockBehavior::Standard, None, SetupMode::Ready, false).await;
    let tgt = resolve_loopback_target(&srv.url).expect("target");
    let (c_drop, mut ev_drop, _) = RpcClient::connect(&tgt, None, RpcConfig::default())
        .await
        .expect("connect");
    assert_eq!(
        c_drop.request::<Value>("test.drop", Value::Null).await,
        Err(RpcError::Closed)
    );
    assert!(matches!(
        ev_drop.recv().await,
        Some(RpcEvent::Disconnected { .. })
    ));

    let (c_close, mut ev_close, _) = RpcClient::connect(&tgt, None, RpcConfig::default())
        .await
        .expect("connect");
    assert_eq!(
        c_close
            .request::<Value>("test.close_frame", Value::Null)
            .await,
        Err(RpcError::Closed)
    );
    assert!(matches!(
        ev_close.recv().await,
        Some(RpcEvent::Disconnected { .. })
    ));

    let mapped = map_ws_error(WsError::Protocol(
        ProtocolError::SecWebSocketSubProtocolError(
            tokio_tungstenite::tungstenite::error::SubProtocolError::NoSubProtocol,
        ),
    ));
    assert_eq!(mapped, RpcError::Protocol("subprotocol not negotiated"));
}

#[tokio::test]
async fn connects_to_shared_token_mode_gateway() {
    let shared_tok = "0123456789abcdef0123456789ab+/==".to_owned();
    let shared_srv = MockGateway::start(
        MockBehavior::SharedToken,
        Some(shared_tok.clone()),
        SetupMode::Ready,
        true,
    )
    .await;
    let shared_tgt = resolve_loopback_target(&shared_srv.url).expect("shared target");
    let bearer = GatewayToken::bearer(shared_tok).expect("bearer");
    let (shared_client, mut shared_events, shared_epoch) =
        RpcClient::connect(&shared_tgt, Some(&bearer), RpcConfig::default())
            .await
            .expect("shared token gateway should connect cleanly");
    assert_eq!(shared_epoch, "epoch-shared-1");
    assert!(!shared_client.has_session_authority());
    assert_eq!(shared_client.protocol_name(), "json-rpc-2.0");
    let list: Value = shared_client
        .request("session.list", json!({ "limit": 10, "offset": 0 }))
        .await
        .expect("session.list on shared gateway");
    assert_eq!(list["sessions"].as_array().map(Vec::len), Some(1));
    assert!(matches!(
        shared_client
            .request::<Value>(
                "prompt.submit",
                json!({
                    "session_id": "20261218_100000_cedar01",
                    "text": "rejected",
                    "submission_id": "sub-not-allowed",
                }),
            )
            .await,
        Err(RpcError::Rpc { code: 4000, .. })
    ));
    shared_client.close();
    let _ = shared_events.recv().await;
}

#[tokio::test]
async fn connects_to_ticket_mode_gateway_and_rejects_query_token() {
    let ticket_str = "fedcba9876543210fedcba9876543210".to_owned();
    let ticket_srv = MockGateway::start(
        MockBehavior::Ticket,
        Some(ticket_str.clone()),
        SetupMode::Ready,
        true,
    )
    .await;
    let ticket_tgt = resolve_loopback_target(&ticket_srv.url).expect("ticket target");
    let bearer = test_token();
    assert_eq!(
        RpcClient::connect(&ticket_tgt, Some(&bearer), RpcConfig::default())
            .await
            .err(),
        Some(RpcError::Connect("HTTP 401".to_owned()))
    );
    let ticket = GatewayToken::ticket(ticket_str).expect("ticket");
    let (ticket_client, mut ticket_events, ticket_epoch) =
        RpcClient::connect(&ticket_tgt, Some(&ticket), RpcConfig::default())
            .await
            .expect("ticket gateway should negotiate canonical wire");
    assert_eq!(ticket_epoch, "epoch-mock-1");
    assert!(ticket_client.has_session_authority());
    assert_eq!(ticket_client.protocol_name(), "hermes-gateway-v1");
    ticket_client.close();
    let _ = ticket_events.recv().await;
}
