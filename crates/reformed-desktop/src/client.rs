//! The app's client of its private local gateway: JSON-RPC over a loopback WebSocket.
//!
//! One I/O thread runs the connection so the UI thread never waits: it sends [`Client`]
//! calls and polls [`Events`] and [`Reply`] each frame. The caller that starts the engine
//! (the supervisor) gives each new address and token to [`Client::connect`] and owns the
//! backoff between attempts.

mod connect;
mod io;
mod wire;

use std::marker::PhantomData;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use io::{Command, Out, Queued};

pub use crate::token::Token;

/// The canonical subprotocol the gateway must select.
pub const PROTOCOL: &str = "hermes-gateway-v1";

/// What can go wrong. Each message is a plain sentence and none contains the token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("The engine is not on this computer's loopback address, so the app will not send it its token.")]
    NotLoopback,
    #[error("The engine's token has characters or a length the app cannot send.")]
    BadToken,
    #[error("Couldn't reach the engine ({0}).")]
    Connect(String),
    #[error("The engine refused the connection (HTTP {0}).")]
    Refused(u16),
    #[error(
        "The engine is version {gateway} but this app is version {app}. Install matching versions."
    )]
    VersionMismatch { gateway: String, app: String },
    #[error("The engine did not speak the protocol the app expects: {0}.")]
    Protocol(&'static str),
    #[error("The engine sent more data in one message than the app accepts.")]
    FrameTooLarge,
    #[error("The connection to the engine closed.")]
    Closed,
    #[error("Too many requests are waiting for the engine.")]
    Busy,
    #[error("The engine took too long to answer.")]
    Timeout,
    /// The gateway's own JSON-RPC error reply.
    #[error("{message}")]
    Rpc { code: i64, message: String },
}

/// Limits. The defaults suit the app; tests use small ones.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Events waiting for the UI. When full, the I/O thread stops reading the socket until
    /// the UI polls: nothing is dropped and order is kept. Whilst it waits it serves no
    /// command either (a request, [`Client::close`] or [`Client::connect`]), and a gateway
    /// that is not read for 30 seconds ends the connection, so poll [`Events`] on every
    /// frame and whilst the window is hidden.
    pub event_queue: usize,
    /// Most bytes of frame text held in the event queue, as well as the count above. A frame
    /// bigger than this waits for the queue to empty and then takes all of it.
    pub queue_bytes: usize,
    /// Requests waiting for a reply; the next gets [`Error::Busy`]. A request whose
    /// [`Reply`] was dropped does not count.
    pub max_pending: usize,
    /// Largest message accepted from the gateway, in bytes.
    pub frame_bytes: usize,
    /// How long each step of connecting may take: the version check, the upgrade and the
    /// gateway's first frame.
    pub handshake: Duration,
    /// How long writing one request may take. A gateway that is alive but has stopped reading
    /// ends the connection with [`Error::Timeout`] after this, the same as the gateway's own
    /// write timeout.
    pub write: Duration,
    /// How long the closing frame may take, after which the socket is dropped.
    pub close: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            event_queue: 1024,
            queue_bytes: 64 << 20,
            max_pending: 64,
            frame_bytes: 16 << 20,
            handshake: Duration::from_secs(10),
            write: Duration::from_secs(30),
            close: Duration::from_secs(1),
        }
    }
}

/// A gateway event, as the gateway sent it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Notification {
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

/// What the I/O thread tells the UI. `run` is the number given to [`Client::connect`] for the
/// connection the event belongs to, so the supervisor knows which run was lost.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The version check passed and the gateway announced itself on the canonical wire.
    Connected {
        run: u64,
        version: String,
        replay_epoch: String,
    },
    Gateway {
        run: u64,
        notification: Notification,
    },
    /// The connection ended, or could not be made: one after each `Connected`, and one for
    /// each failed attempt. One more, with [`Error::Closed`] and the latest run given to
    /// `connect`, tells that the I/O thread itself has ended.
    Disconnected { run: u64, error: Error },
}

/// The sending side. Clones share one connection; the I/O thread ends, closing the socket,
/// when the last one is dropped.
#[derive(Clone)]
pub struct Client {
    commands: mpsc::UnboundedSender<Command>,
    next_id: Arc<AtomicU64>,
    /// The latest run given to `connect`, for [`Events`].
    run: Arc<AtomicU64>,
}

/// The receiving side, kept by the UI.
pub struct Events {
    queue: mpsc::Receiver<Queued>,
    run: Arc<AtomicU64>,
    ended: bool,
}

impl Events {
    /// The next event, if one is waiting. Never blocks. If the I/O thread has ended (a panic
    /// in it, or in the `wake` closure), the queue's end is reported once as
    /// `Disconnected(Error::Closed)` instead of looking like a quiet connection.
    pub fn poll(&mut self) -> Option<Event> {
        match self.queue.try_recv() {
            Ok((event, _held)) => Some(event),
            Err(mpsc::error::TryRecvError::Empty) => None,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                let first = !std::mem::replace(&mut self.ended, true);
                first.then(|| Event::Disconnected {
                    run: self.run.load(Ordering::Relaxed),
                    error: Error::Closed,
                })
            }
        }
    }

    /// Waits for the next event, blocking the calling thread until one arrives or the I/O thread
    /// ends. Reports the I/O thread's end once as `Disconnected(Error::Closed)`, then `None`.
    pub fn recv(&mut self) -> Option<Event> {
        if self.ended {
            return None;
        }
        match self.queue.blocking_recv() {
            Some((event, _held)) => Some(event),
            None => {
                self.ended = true;
                Some(Event::Disconnected {
                    run: self.run.load(Ordering::Relaxed),
                    error: Error::Closed,
                })
            }
        }
    }
}

/// A request's answer, typed as `T`.
pub struct Reply<T> {
    receiver: oneshot::Receiver<Result<Value, Error>>,
    kind: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned> Reply<T> {
    /// The answer once it has come, `None` until then. Take it once: a second call after
    /// the answer reports the connection closed. A reply and the events are separate queues:
    /// every event the gateway sent before a reply is queued before the reply settles, but
    /// a caller that polls [`Events`] first can see events sent after the reply before it.
    pub fn poll(&mut self) -> Option<Result<T, Error>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result.and_then(typed)),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err(Error::Closed)),
        }
    }

    /// Waits for the answer, which has no time limit of its own. Never on the UI thread, and
    /// not inside an async runtime.
    pub fn wait(self) -> Result<T, Error> {
        let result = self.receiver.blocking_recv().unwrap_or(Err(Error::Closed));
        result.and_then(typed)
    }
}

fn typed<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::Protocol("a reply of an unexpected shape"))
}

impl Client {
    /// Starts the I/O thread. `wake` runs on it after each event queued and each reply
    /// settled; give it the UI's repaint request.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> (Client, Events) {
        Client::with_options(Options::default(), wake)
    }

    pub fn with_options(
        options: Options,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> (Client, Events) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (out, queue) = Out::new(&options, Arc::new(wake));
        std::thread::Builder::new()
            .name("gateway-client".into())
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("the gateway client's runtime starts")
                    .block_on(io::run(command_rx, out, options));
            })
            .expect("the gateway client's thread starts");
        let run = Arc::new(AtomicU64::new(0));
        let client = Client {
            commands,
            next_id: Arc::new(AtomicU64::new(1)),
            run: Arc::clone(&run),
        };
        let events = Events {
            queue,
            run,
            ended: false,
        };
        (client, events)
    }

    /// Starts a connection, closing any open one first (its waiting replies fail with
    /// [`Error::Closed`]). Never blocks: the outcome is [`Event::Connected`] or
    /// [`Event::Disconnected`], each carrying `run`, a number the caller chooses for this
    /// start of the engine. The call is served only between the I/O thread's other work: it
    /// waits whilst the event queue is full (see [`Options::event_queue`]) or a write is
    /// stuck (see [`Options::write`]). Requests made meanwhile wait for the connection.
    pub fn connect(&self, addr: SocketAddr, token: Token, run: u64) {
        self.run.store(run, Ordering::Relaxed);
        let _ = self.commands.send(Command::Connect(addr, token, run));
    }

    /// Sends a JSON-RPC request; `Value` as `T` leaves the result untyped. With no connection
    /// open or being made it fails at once with [`Error::Closed`].
    pub fn request<T: DeserializeOwned>(&self, method: &str, params: Value) -> Reply<T> {
        let (reply, receiver) = oneshot::channel();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let method = method.to_owned();
        // A failed send means the I/O thread is gone, and dropping `reply` says so.
        let _ = self.commands.send(Command::Request {
            id,
            method,
            params,
            reply,
        });
        Reply {
            receiver,
            kind: PhantomData,
        }
    }

    /// Closes the connection with a WebSocket close frame, which can be lost if the gateway
    /// has unread data for the app: do not rely on it. [`Event::Disconnected`] follows if a
    /// connection was open; with none, nothing happens. Like [`Client::connect`], it waits
    /// whilst the event queue is full or a write is stuck.
    pub fn close(&self) {
        let _ = self.commands.send(Command::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply whose I/O thread is gone (its sender dropped) reports a closed connection.
    #[test]
    fn a_reply_with_no_thread_behind_it_is_closed() {
        let gone = || {
            let (sender, receiver) = oneshot::channel();
            drop(sender);
            Reply::<Value> {
                receiver,
                kind: PhantomData,
            }
        };
        assert_eq!(gone().poll(), Some(Err(Error::Closed)));
        assert_eq!(gone().wait(), Err(Error::Closed));
    }

    /// Blocking `Events::recv` reports channel closure once, then returns `None` on every call.
    #[test]
    fn recv_reports_channel_end_once_then_returns_none() {
        let (client, mut events) = Client::new(|| {});
        drop(client);
        assert_eq!(
            events.recv(),
            Some(Event::Disconnected {
                run: 0,
                error: Error::Closed,
            })
        );
        assert_eq!(events.recv(), None);
        assert_eq!(events.recv(), None);
    }
}
