//! A scripted gateway on a local port: the health route and the WebSocket upgrade, then a
//! script for each connection.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

pub type Ws = WebSocketStream<TcpStream>;
pub type Script = fn(Ws, Log, usize) -> Pin<Box<dyn Future<Output = ()> + Send>>;

/// What the fake saw, one line each.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    pub fn push(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    pub fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    /// Waits up to 10 seconds for a line containing `needle`.
    pub fn wait_for(&self, needle: &str) {
        let start = Instant::now();
        while !self.lines().iter().any(|l| l.contains(needle)) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no {needle:?} in {:?}",
                self.lines()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A step of connecting that the fake accepts and then never answers.
#[derive(Clone, Copy, PartialEq)]
pub enum Stall {
    Health,
    Upgrade,
}

#[derive(Clone)]
pub struct Behaviour {
    pub version: String,
    /// A whole HTTP answer to the health request, instead of the standard one.
    pub health: Option<String>,
    /// The subprotocol the upgrade answer selects.
    pub protocol: Option<&'static str>,
    /// Refuse the upgrade with this status.
    pub refuse: Option<u16>,
    /// Take the connection for this step and say nothing.
    pub stall: Option<Stall>,
}

impl Default for Behaviour {
    fn default() -> Self {
        Behaviour {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            health: None,
            protocol: Some(reformed_desktop::client::PROTOCOL),
            refuse: None,
            stall: None,
        }
    }
}

pub struct Fake {
    pub addr: SocketAddr,
    pub log: Log,
}

impl Fake {
    pub fn start(behaviour: Behaviour, script: Script) -> Fake {
        let log = Log::default();
        let (told, addr) = std::sync::mpsc::channel();
        let seen = log.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                told.send(listener.local_addr().unwrap()).unwrap();
                let count = Arc::new(AtomicUsize::new(0));
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(serve(
                        stream,
                        behaviour.clone(),
                        script,
                        seen.clone(),
                        Arc::clone(&count),
                    ));
                }
            });
        });
        Fake {
            addr: addr.recv().unwrap(),
            log,
        }
    }
}

async fn serve(
    mut stream: TcpStream,
    behaviour: Behaviour,
    script: Script,
    log: Log,
    count: Arc<AtomicUsize>,
) {
    let mut head = [0u8; 15];
    let n = stream.peek(&mut head).await.unwrap();
    if head[..n].starts_with(b"GET /api/health") {
        log.push("health");
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request).await;
        if behaviour.stall == Some(Stall::Health) {
            std::future::pending::<()>().await;
        }
        let answer = behaviour.health.clone().unwrap_or_else(|| {
            let body = json!({"ok": true, "version": behaviour.version}).to_string();
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
        });
        let _ = stream.write_all(answer.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    if behaviour.stall == Some(Stall::Upgrade) {
        log.push("upgrade held");
        std::future::pending::<()>().await;
    }
    let seen = log.clone();
    // The handshake library fixes the closure's error type, which is large.
    #[allow(clippy::result_large_err)]
    let upgrade = move |request: &Request, mut response: Response| {
        let offered = request
            .headers()
            .get("sec-websocket-protocol")
            .map_or("", |v| v.to_str().unwrap());
        seen.push(format!("upgrade {} offered={offered}", request.uri()));
        if let Some(status) = behaviour.refuse {
            let refusal = Response::builder().status(status).body(None);
            return Err::<Response, ErrorResponse>(refusal.unwrap());
        }
        if let Some(protocol) = behaviour.protocol {
            response
                .headers_mut()
                .insert("sec-websocket-protocol", HeaderValue::from_static(protocol));
        }
        Ok(response)
    };
    if let Ok(ws) = tokio_tungstenite::accept_hdr_async(stream, upgrade).await {
        script(ws, log, count.fetch_add(1, Ordering::Relaxed)).await;
    }
}

pub fn event(kind: &str, seq: u64) -> Message {
    let params = json!({"type": kind, "session_id": "s1", "seq": seq, "payload": {"n": seq}});
    Message::text(json!({"jsonrpc": "2.0", "method": "event", "params": params}).to_string())
}

pub fn ready() -> Message {
    let params = json!({"type": "gateway.ready", "payload": {"session_authority": true}});
    Message::text(json!({"jsonrpc": "2.0", "method": "event", "params": params}).to_string())
}

fn reply(id: &Value, result: Value) -> Message {
    Message::text(json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string())
}

/// Announces itself, then answers each request by its method:
/// `echo` (its params), `fail` (an error reply), `events` (3 events, then the reply),
/// `burst` (100 events, then the reply), `ping` (a ping and an event, then the reply),
/// `stray` (a reply to an unknown id, the real reply, then a repeat of it), `fat` (10 events of 3000 bytes, then the reply),
/// `silent` (no reply), `drop` (closes the socket), `close` (a close frame), `big` (a 4 KiB frame), `garbage` (not
/// JSON), `binary` (a binary frame), `shape` (a frame of no known shape).
pub fn standard(mut ws: Ws, log: Log, _n: usize) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(ready()).await.unwrap();
        while let Some(Ok(frame)) = ws.next().await {
            match frame {
                Message::Text(text) => {
                    let request: Value = serde_json::from_str(text.as_str()).unwrap();
                    let id = &request["id"];
                    let sent = match request["method"].as_str().unwrap() {
                        "echo" => ws.send(reply(id, request["params"].clone())).await,
                        "fail" => {
                            let error = json!({"code": 4000, "message": "No such session."});
                            let frame = json!({"jsonrpc": "2.0", "id": id, "error": error});
                            ws.send(Message::text(frame.to_string())).await
                        }
                        "events" | "burst" => {
                            let count = if request["method"] == "events" {
                                3
                            } else {
                                100
                            };
                            for seq in 1..=count {
                                ws.send(event("message.delta", seq)).await.unwrap();
                            }
                            ws.send(reply(id, json!("done"))).await
                        }
                        "stray" => {
                            ws.send(reply(&json!(u64::MAX), json!("stray")))
                                .await
                                .unwrap();
                            ws.send(reply(id, json!("done"))).await.unwrap();
                            ws.send(reply(id, json!("again"))).await
                        }
                        "fat" => {
                            for seq in 1..=10 {
                                let params = json!({"type": "message.delta", "seq": seq,
                                    "payload": {"text": "a".repeat(3000)}});
                                let frame =
                                    json!({"jsonrpc": "2.0", "method": "event", "params": params});
                                ws.send(Message::text(frame.to_string())).await.unwrap();
                            }
                            ws.send(reply(id, json!("done"))).await
                        }
                        "ping" => {
                            ws.send(Message::Ping(Vec::new().into())).await.unwrap();
                            ws.send(event("message.delta", 1)).await.unwrap();
                            ws.send(reply(id, json!("done"))).await
                        }
                        "drop" => return,
                        "close" => ws.close(None).await,
                        "big" => ws.send(Message::text("a".repeat(4096))).await,
                        "garbage" => ws.send(Message::text("not json")).await,
                        "binary" => ws.send(Message::Binary(vec![1, 2].into())).await,
                        "shape" => {
                            let frame = json!({"jsonrpc": "2.0", "id": 1, "method": "x"});
                            ws.send(Message::text(frame.to_string())).await
                        }
                        _ => Ok(()),
                    };
                    sent.unwrap();
                }
                Message::Pong(_) => log.push("pong"),
                Message::Close(frame) => {
                    log.push(format!(
                        "close {}",
                        frame.map_or(String::new(), |f| f.code.to_string())
                    ));
                    break;
                }
                _ => {}
            }
        }
        log.push("ended");
    })
}

/// Announces itself, then never reads again: a gateway that is alive but stopped.
pub fn deaf(mut ws: Ws, _log: Log, _n: usize) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(ready()).await.unwrap();
        std::future::pending::<()>().await;
    })
}

/// Accepts the upgrade and says nothing.
pub fn silent(ws: Ws, _log: Log, _n: usize) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        let _ws = ws;
        std::future::pending::<()>().await;
    })
}

/// Accepts the upgrade, then closes the socket.
pub fn hangs_up(ws: Ws, _log: Log, _n: usize) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move { drop(ws) })
}

/// Announces itself without `session_authority`, as a legacy wire does.
pub fn legacy_ready(mut ws: Ws, _log: Log, _n: usize) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        let params = json!({"type": "gateway.ready", "payload": {}});
        let frame = json!({"jsonrpc": "2.0", "method": "event", "params": params});
        ws.send(Message::text(frame.to_string())).await.unwrap();
        std::future::pending::<()>().await;
    })
}

/// Sends an event that is not `gateway.ready` first.
pub fn no_ready(mut ws: Ws, _log: Log, _n: usize) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(event("message.delta", 1)).await.unwrap();
        std::future::pending::<()>().await;
    })
}

/// Sends a binary frame instead of a text `gateway.ready` frame first.
pub fn binary_first(mut ws: Ws, _log: Log, _n: usize) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(Message::Binary(vec![1, 2].into())).await.unwrap();
        std::future::pending::<()>().await;
    })
}
