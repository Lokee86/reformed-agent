//! The I/O thread's work: one connection at a time, its writes and reads, and the queue that
//! carries events to the UI.
//!
//! Every wait here has an end. Connecting is bounded step by step (`Options::handshake`), a
//! request write by `Options::write` and the closing frame by `Options::close`; a bound that
//! runs out ends the connection. Two waits are open on purpose: for a command whilst no
//! connection exists, and for room in the event queue, which is the UI's back-pressure (see
//! [`Options::event_queue`]).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

use super::connect::{self, Socket};
use super::wire::{self, Frame};
use super::{Error, Event, Options, Token};

/// Where a request's answer goes.
pub(super) type Settle = oneshot::Sender<Result<Value, Error>>;

/// An event in the queue, with the share of the byte allowance it holds until the UI takes it.
pub(super) type Queued = (Event, OwnedSemaphorePermit);

/// A target for a connection: the address, the token and the caller's run number.
type Target = (SocketAddr, Token, u64);

pub(super) enum Command {
    Connect(SocketAddr, Token, u64),
    Request {
        id: u64,
        method: String,
        params: Value,
        reply: Settle,
    },
    Close,
}

/// The way out to the UI: the event queue and the wake closure.
pub(super) struct Out {
    events: mpsc::Sender<Queued>,
    /// One permit per KiB of queued frame text.
    bytes: Arc<Semaphore>,
    most_bytes: u32,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Out {
    pub(super) fn new(
        options: &Options,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> (Out, mpsc::Receiver<Queued>) {
        let (events, receiver) = mpsc::channel(options.event_queue.max(1));
        let most_bytes = (options.queue_bytes / 1024).clamp(1, 1 << 24) as u32;
        let out = Out {
            events,
            bytes: Arc::new(Semaphore::new(most_bytes as usize)),
            most_bytes,
            wake,
        };
        (out, receiver)
    }

    /// Queues `event`, which came in `size` bytes of frame text (0 for the client's own),
    /// waiting whilst the queue or its byte allowance is full. A frame bigger than the whole
    /// allowance takes all of it, so it waits for an empty queue rather than for ever.
    async fn event(&self, event: Event, size: usize) {
        let wanted = size.div_ceil(1024).min(self.most_bytes as usize) as u32;
        let held = Arc::clone(&self.bytes)
            .acquire_many_owned(wanted)
            .await
            .expect("the byte allowance is never closed");
        // A dropped `Events` means nobody is listening.
        let _ = self.events.send((event, held)).await;
        (self.wake)();
    }

    fn settle(&self, reply: Settle, result: Result<Value, Error>) {
        let _ = reply.send(result);
        (self.wake)();
    }
}

/// The I/O thread: one connection at a time, until every `Client` is dropped.
pub(super) async fn run(
    mut commands: mpsc::UnboundedReceiver<Command>,
    out: Out,
    options: Options,
) {
    let mut next = None;
    loop {
        let (addr, token, run) = match next.take() {
            Some(target) => target,
            None => match commands.recv().await {
                Some(Command::Connect(addr, token, run)) => (addr, token, run),
                Some(Command::Request { reply, .. }) => {
                    out.settle(reply, Err(Error::Closed));
                    continue;
                }
                Some(Command::Close) => continue,
                None => return,
            },
        };
        match connect::open(addr, token, &options).await {
            Err(error) => out.event(Event::Disconnected { run, error }, 0).await,
            Ok((socket, version, replay_epoch)) => {
                out.event(
                    Event::Connected {
                        run,
                        version,
                        replay_epoch,
                    },
                    0,
                )
                .await;
                let (error, again) = session(run, socket, &mut commands, &out, &options).await;
                out.event(Event::Disconnected { run, error }, 0).await;
                next = again;
            }
        }
    }
}

/// Serves one open connection. Returns why it ended and the connection to make next, if a
/// new `connect` ended it.
async fn session(
    run: u64,
    socket: Socket,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    out: &Out,
    options: &Options,
) -> (Error, Option<Target>) {
    let (mut sink, mut stream) = socket.split();
    let mut pending: HashMap<u64, Settle> = HashMap::new();
    let served = serve(
        run,
        &mut sink,
        &mut stream,
        &mut pending,
        commands,
        out,
        options,
    )
    .await;
    let (end, again) = match served {
        Ok(again) => (Error::Closed, again),
        Err(err) => (err, None),
    };
    for (_, reply) in pending {
        out.settle(reply, Err(end.clone()));
    }
    let normal = CloseFrame {
        code: CloseCode::Normal,
        reason: "".into(),
    };
    // Best effort and bounded: a gateway that has stopped reading would hold it for ever.
    let _ = timeout(options.close, sink.send(Message::Close(Some(normal)))).await;
    (end, again)
}

/// Runs until the connection ends: `Ok` for a close or a new `connect` the caller asked for
/// (with its target), `Err` for the connection's own end.
async fn serve(
    run: u64,
    sink: &mut SplitSink<Socket, Message>,
    stream: &mut SplitStream<Socket>,
    pending: &mut HashMap<u64, Settle>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    out: &Out,
    options: &Options,
) -> Result<Option<Target>, Error> {
    loop {
        // Commands first, so a request is sent before more events are read.
        tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(Command::Request { id, method, params, reply }) => {
                    if pending.len() >= options.max_pending {
                        // A request nobody waits for any more gives its slot back.
                        pending.retain(|_, waiting| !waiting.is_closed());
                        if pending.len() >= options.max_pending {
                            out.settle(reply, Err(Error::Busy));
                            continue;
                        }
                    }
                    let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method});
                    if !params.is_null() {
                        request["params"] = params;
                    }
                    // Kept first, so that a failed write settles it with the cause.
                    pending.insert(id, reply);
                    write(sink, Message::text(request.to_string()), options.write).await?;
                }
                Some(Command::Connect(addr, token, run)) => return Ok(Some((addr, token, run))),
                Some(Command::Close) | None => return Ok(None),
            },
            frame = stream.next() => incoming(run, frame, pending, out).await?,
        }
    }
}

/// Writes `message` within `limit`. A gateway that has stopped reading ends the connection
/// with [`Error::Timeout`] instead of holding the thread.
async fn write(
    sink: &mut SplitSink<Socket, Message>,
    message: Message,
    limit: Duration,
) -> Result<(), Error> {
    timeout(limit, sink.send(message))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(connect::error)
}

/// Handles one frame from the gateway; an error ends the connection.
async fn incoming(
    run: u64,
    frame: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    pending: &mut HashMap<u64, Settle>,
    out: &Out,
) -> Result<(), Error> {
    let text = match frame {
        None | Some(Ok(Message::Close(_))) => return Err(Error::Closed),
        Some(Err(err)) => return Err(connect::error(err)),
        Some(Ok(Message::Text(text))) => text,
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => return Ok(()),
        Some(Ok(_)) => return Err(wire::malformed()),
    };
    match wire::parse(text.as_str())? {
        // An answer to an abandoned or unknown request is dropped.
        Frame::Reply { id, result } => {
            if let Some(reply) = pending.remove(&id) {
                out.settle(reply, result);
            }
        }
        Frame::Event(notification) => {
            out.event(Event::Gateway { run, notification }, text.len())
                .await
        }
    }
    Ok(())
}
