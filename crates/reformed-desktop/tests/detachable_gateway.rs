//! Integration tests for detachable background-gateway mode (PR B5):
//! - Distinguishes `GatewayOwnership::OwnedEphemeral` from `GatewayOwnership::SharedPersistent`.
//! - Sends one-use tickets strictly in `Sec-WebSocket-Protocol` (never in the query string).
//! - Dropping a shared `Bridge` leaves the shared gateway alive; a second `Bridge` reattaches.
//! - Rejects non-loopback targets fail-closed and applies backoff on unreachable endpoints.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use eframe::egui;
use reformed_desktop::app::DesktopApp;
use reformed_desktop::bridge::{Bridge, Status};
use reformed_desktop::client::{Token, PROTOCOL};
use reformed_desktop::engine::{
    parse_loopback_origin, parse_status_reply, parse_ticket_reply, AttachLoop, AttachState, Clock,
    Event as SupEvent, GatewayOwnership, LocalSocketProvider, SharedProvider, SharedTarget,
};
use serde_json::json;

struct FakeClock {
    now: Mutex<Duration>,
    waits: Mutex<Vec<Duration>>,
    stop_after: Option<usize>,
}

impl FakeClock {
    fn new(stop_after: Option<usize>) -> Self {
        Self {
            now: Mutex::new(Duration::ZERO),
            waits: Mutex::new(Vec::new()),
            stop_after,
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        *self.now.lock().unwrap()
    }

    fn wait(
        &self,
        _events: &std::sync::mpsc::Receiver<SupEvent>,
        delay: Duration,
    ) -> Option<SupEvent> {
        let mut waits = self.waits.lock().unwrap();
        waits.push(delay);
        *self.now.lock().unwrap() += delay;
        if self.stop_after.is_some_and(|n| waits.len() >= n) {
            return Some(SupEvent::Stop);
        }
        None
    }
}

struct ScriptedProvider {
    calls: AtomicU64,
    handler: Box<dyn Fn(u64) -> Result<SharedTarget, String> + Send + Sync>,
}

impl SharedProvider for ScriptedProvider {
    fn resolve(&self) -> Result<SharedTarget, String> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
        (self.handler)(n)
    }
}

fn spawn_shared_ticket_gateway(
    rt: &tokio::runtime::Runtime,
) -> (SocketAddr, Arc<AtomicU64>, tokio::task::JoinHandle<()>) {
    let connections = Arc::new(AtomicU64::new(0));
    let conn_counter = Arc::clone(&connections);
    let (addr, handle) = rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/api/health",
                get(|| async { Json(json!({"version": env!("CARGO_PKG_VERSION")})) }),
            )
            .route(
                "/api/ws",
                get(
                    move |headers: HeaderMap,
                          axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
                          ws: WebSocketUpgrade| {
                        let conn_counter = Arc::clone(&conn_counter);
                        async move {
                            // Ticket mode must never leak credentials in the query string.
                            if raw_query.is_some() {
                                return StatusCode::BAD_REQUEST.into_response();
                            }
                            let proto = headers
                                .get(header::SEC_WEBSOCKET_PROTOCOL)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or_default();
                            let has_ticket = proto
                                .split(',')
                                .map(str::trim)
                                .any(|p| p.starts_with("hermes-gateway-ticket."));
                            if !has_ticket {
                                return StatusCode::UNAUTHORIZED.into_response();
                            }
                            conn_counter.fetch_add(1, Ordering::SeqCst);
                            ws.protocols([PROTOCOL])
                                .on_upgrade(handle_shared_socket)
                                .into_response()
                        }
                    },
                ),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    });
    (addr, connections, handle)
}

async fn handle_shared_socket(mut socket: WebSocket) {
    let ready = json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": {
            "type": "gateway.ready",
            "payload": {
                "session_authority": true,
                "replay_epoch": "shared-epoch-1",
                "skin": {},
                "change_events": false
            }
        }
    });
    let _ = socket.send(Message::Text(ready.to_string().into())).await;
    while let Some(Ok(msg)) = socket.recv().await {
        if matches!(msg, Message::Close(_)) {
            break;
        }
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "condition timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn parses_loopback_origin_status_and_ticket_replies_fail_closed() {
    assert_eq!(
        parse_loopback_origin("http://127.0.0.1:9119").unwrap(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9119)
    );
    assert_eq!(
        parse_loopback_origin("http://localhost:9120").unwrap(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9120)
    );
    assert!(parse_loopback_origin("http://[::1]:9121").is_ok());
    assert!(parse_loopback_origin("http://192.168.1.5:9119").is_err());
    assert!(parse_loopback_origin("https://127.0.0.1:9119").is_err());
    assert!(parse_loopback_origin("http://127.0.0.1").is_err());
    assert!(parse_loopback_origin("not-a-url").is_err());

    let ok_status = json!({
        "ok": true,
        "result": {
            "state": "ready",
            "api_origin": "http://127.0.0.1:9119",
            "instance_id": "inst-1",
            "hermes_home": "/home/user/.reformed-agent"
        }
    });
    let (addr, inst, prof) = parse_status_reply(&ok_status).unwrap();
    assert_eq!(addr.port(), 9119);
    assert_eq!(inst, "inst-1");
    assert_eq!(prof, "/home/user/.reformed-agent");
    assert!(parse_status_reply(&json!({"ok": false, "error": "nope"})).is_err());
    assert!(parse_status_reply(&json!({"ok": true, "result": {"state": "draining"}})).is_err());
    assert!(parse_status_reply(&json!({"ok": true, "result": {"state": "ready"}})).is_err());

    let valid_ticket = "t".repeat(40);
    let parsed = parse_ticket_reply(&json!({"ok": true, "result": {"ticket": valid_ticket}}))
        .expect("valid ticket");
    assert_eq!(format!("{parsed:?}"), "Token(..)");
    assert!(parse_ticket_reply(&json!({"ok": false, "error": "denied"})).is_err());
    assert!(parse_ticket_reply(&json!({"ok": true, "result": {"ticket": "short"}})).is_err());
}

#[test]
fn attach_loop_refuses_non_loopback_and_backs_off_on_errors() {
    let bad_provider = Arc::new(ScriptedProvider {
        calls: AtomicU64::new(0),
        handler: Box::new(|_| {
            Ok(SharedTarget {
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 9119),
                token: Token::ticket("a".repeat(40)).unwrap(),
                instance_id: None,
            })
        }),
    });
    let clock = Arc::new(FakeClock::new(None));
    let loop_handle = AttachLoop::start_with_clock(bad_provider, clock, Arc::new(|_, _| {}));
    wait_until(Duration::from_secs(5), || {
        matches!(loop_handle.state(), AttachState::Stopped { .. })
    });
    assert!(matches!(
        loop_handle.state(),
        AttachState::Stopped { ref reason } if reason.contains("non-loopback")
    ));

    // Unreachable provider backs off and stops cleanly after MAX_QUICK failures.
    let err_provider = Arc::new(ScriptedProvider {
        calls: AtomicU64::new(0),
        handler: Box::new(|_| Err("gateway offline".to_owned())),
    });
    let clock2 = Arc::new(FakeClock::new(None));
    let loop2 = AttachLoop::start_with_clock(
        err_provider,
        Arc::clone(&clock2) as Arc<dyn Clock>,
        Arc::new(|_, _| {}),
    );
    wait_until(Duration::from_secs(5), || {
        matches!(loop2.state(), AttachState::Stopped { .. })
    });
    assert!(!clock2.waits.lock().unwrap().is_empty());
}

#[test]
fn shared_bridge_detaches_without_stopping_gateway_and_reattaches_with_fresh_ticket() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, connections, server) = spawn_shared_ticket_gateway(&rt);

    let make_provider = || {
        Arc::new(ScriptedProvider {
            calls: AtomicU64::new(0),
            handler: Box::new(move |n| {
                Ok(SharedTarget {
                    addr,
                    token: Token::ticket(format!("ticket-{n:032}")).unwrap(),
                    instance_id: Some("inst-shared".to_owned()),
                })
            }),
        }) as Arc<dyn SharedProvider>
    };

    let bridge1 = Bridge::attach_shared(make_provider(), Arc::new(|| {}));
    assert_eq!(bridge1.ownership(), GatewayOwnership::SharedPersistent);
    wait_until(Duration::from_secs(10), || {
        matches!(bridge1.status(), Status::Connected { .. })
    });
    assert_eq!(
        bridge1.snapshot().ownership,
        GatewayOwnership::SharedPersistent
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);

    // Dropping bridge1 detaches cleanly without stopping the shared gateway.
    drop(bridge1);

    // A second desktop window reattaches with a fresh one-use ticket to the same live gateway.
    let bridge2 = Bridge::attach_shared(make_provider(), Arc::new(|| {}));
    wait_until(Duration::from_secs(10), || {
        matches!(bridge2.status(), Status::Connected { .. })
    });
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    drop(bridge2);

    // DesktopApp::build_attached and build_for_mode work in both smoke-test and attached modes.
    let home = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let _smoke = DesktopApp::build_attached(&ctx, None, home.path(), make_provider(), true);
    let _attached = DesktopApp::build_attached(&ctx, None, home.path(), make_provider(), false);
    let _mode_attached = DesktopApp::build_for_mode(&ctx, None, home.path(), true, true);
    let _mode_owned = DesktopApp::build_for_mode(&ctx, None, home.path(), false, true);

    // A missing local gateway is retryable on supported platforms.
    let local_err = LocalSocketProvider::new(home.path().to_path_buf())
        .resolve()
        .err()
        .expect("expected error");
    #[cfg(not(any(unix, windows)))]
    {
        assert!(local_err.starts_with("permanent: "));
        let perm_clock = Arc::new(FakeClock::new(None));
        let perm_loop = AttachLoop::start_with_clock(
            Arc::new(LocalSocketProvider::new(home.path().to_path_buf())),
            Arc::clone(&perm_clock) as Arc<dyn Clock>,
            Arc::new(|_, _| {}),
        );
        wait_until(Duration::from_secs(5), || {
            matches!(perm_loop.state(), AttachState::Stopped { .. })
        });
        assert!(perm_clock.waits.lock().unwrap().is_empty());
    }
    #[cfg(any(unix, windows))]
    assert!(!local_err.starts_with("permanent: "));

    server.abort();
}

#[test]
fn shared_bridge_reports_restarting_stopped_and_recovers_after_connection_loss() {
    // Failing provider puts the shared bridge into Status::Restarting.
    let fail_provider = Arc::new(ScriptedProvider {
        calls: AtomicU64::new(0),
        handler: Box::new(|_| Err("shared gateway unreachable".to_owned())),
    }) as Arc<dyn SharedProvider>;
    let bridge_retry = Bridge::attach_shared(fail_provider, Arc::new(|| {}));
    wait_until(Duration::from_secs(5), || {
        matches!(bridge_retry.status(), Status::Restarting { .. })
    });
    drop(bridge_retry);

    // Non-loopback target puts the shared bridge straight into Status::Stopped.
    let bad_provider = Arc::new(ScriptedProvider {
        calls: AtomicU64::new(0),
        handler: Box::new(|_| {
            Ok(SharedTarget {
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9)), 9119),
                token: Token::ticket("b".repeat(40)).unwrap(),
                instance_id: None,
            })
        }),
    }) as Arc<dyn SharedProvider>;
    let bridge_stopped = Bridge::attach_shared(bad_provider, Arc::new(|| {}));
    wait_until(Duration::from_secs(5), || {
        matches!(bridge_stopped.status(), Status::Stopped { .. })
    });
    drop(bridge_stopped);

    // Dropping a live shared socket triggers Event::Lost and reconnects with a fresh ticket.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let connections = Arc::new(AtomicU64::new(0));
    let conn_counter = Arc::clone(&connections);
    let (addr, server) = rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/api/health",
                get(|| async { Json(json!({"version": env!("CARGO_PKG_VERSION")})) }),
            )
            .route(
                "/api/ws",
                get(move |ws: WebSocketUpgrade| {
                    let conn_counter = Arc::clone(&conn_counter);
                    async move {
                        let n = conn_counter.fetch_add(1, Ordering::SeqCst) + 1;
                        ws.protocols([PROTOCOL])
                            .on_upgrade(move |mut socket| async move {
                                let ready = json!({
                                    "jsonrpc": "2.0",
                                    "method": "event",
                                    "params": {
                                        "type": "gateway.ready",
                                        "payload": {
                                            "session_authority": true,
                                            "replay_epoch": format!("epoch-{n}"),
                                            "skin": {},
                                            "change_events": false
                                        }
                                    }
                                });
                                let _ = socket.send(Message::Text(ready.to_string().into())).await;
                                if n == 1 {
                                    let _ = socket.send(Message::Close(None)).await;
                                } else {
                                    while let Some(Ok(msg)) = socket.recv().await {
                                        if matches!(msg, Message::Close(_)) {
                                            break;
                                        }
                                    }
                                }
                            })
                            .into_response()
                    }
                }),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    });
    let provider = Arc::new(ScriptedProvider {
        calls: AtomicU64::new(0),
        handler: Box::new(move |n| {
            Ok(SharedTarget {
                addr,
                token: Token::ticket(format!("reconnect-{n:030}")).unwrap(),
                instance_id: Some("inst-loss".to_owned()),
            })
        }),
    }) as Arc<dyn SharedProvider>;
    let bridge = Bridge::attach_shared(provider, Arc::new(|| {}));
    wait_until(Duration::from_secs(10), || {
        connections.load(Ordering::SeqCst) >= 2
            && matches!(bridge.status(), Status::Connected { .. })
    });
    drop(bridge);
    server.abort();
}

#[path = "detachable_gateway/local.rs"]
mod local;
