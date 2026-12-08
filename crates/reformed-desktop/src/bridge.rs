//! Connects the engine supervisor to the gateway client on a dedicated off-paint FIFO consumer
//! thread, so gateway events drain continuously even when the window is hidden or minimised.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::chat::{ChatEffect, ChatSnapshot, ChatState, SessionLifecycle, SubmitRejected};
use crate::client::{self, Client, Event, Events, Notification, Options, Reply};
use crate::engine::{self, EngineState, Supervisor};

mod dispatch;
use dispatch::{random_prefix, to_chat_event, Dispatcher, OnLost};

/// Maximum gateway notifications retained in memory before the oldest entry is evicted.
pub const MAX_NOTIFICATIONS: usize = 256;

/// Plain-English engine status for the minimal status strip on `ui::Home`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Starting,
    Connected { run: u64, version: String },
    Restarting { retry_in: Duration, reason: String },
    Stopped { reason: String },
}

impl Status {
    pub fn label(&self) -> &'static str {
        match self {
            Status::Starting => "Starting",
            Status::Connected { .. } => "Connected",
            Status::Restarting { .. } => "Restarting",
            Status::Stopped { .. } => "Stopped",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Status::Starting => "Starting the engine".to_owned(),
            Status::Connected { version, .. } => format!("Engine v{version} ready"),
            Status::Restarting { retry_in, reason } => {
                let seconds = retry_in.as_secs();
                let unit = if seconds == 1 { "second" } else { "seconds" };
                format!("{reason}. Starting it again in {seconds} {unit}.")
            }
            Status::Stopped { reason } => reason.clone(),
        }
    }
}

/// Bounded snapshot of the bridge state, safe for the UI thread to read on any frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub status: Status,
    pub active_run: u64,
    pub notifications: Vec<Notification>,
    pub dropped_notifications: u64,
}

#[derive(Default)]
struct EventOutcome {
    lost_run: Option<u64>,
    effect: Option<ChatEffect>,
    wake: bool,
}

struct BridgeState {
    status: Status,
    active_run: u64,
    notifications: VecDeque<Notification>,
    max_notifications: usize,
    dropped_notifications: u64,
    shutting_down: bool,
    chat: ChatState,
    last_endpoint: Option<(SocketAddr, engine::Token)>,
    last_replay_epoch: Option<String>,
}

impl BridgeState {
    fn new(status: Status, max_notifications: usize) -> Self {
        Self {
            status,
            active_run: 0,
            notifications: VecDeque::new(),
            max_notifications: max_notifications.max(1),
            dropped_notifications: 0,
            shutting_down: false,
            chat: ChatState::new().with_id_prefix(random_prefix()),
            last_endpoint: None,
            last_replay_epoch: None,
        }
    }

    fn select_run(&mut self, run: u64) {
        self.active_run = run;
        self.status = Status::Starting;
        self.notifications.clear();
        self.last_replay_epoch = None;
        self.chat.on_run_selected(run);
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            status: self.status.clone(),
            active_run: self.active_run,
            notifications: self.notifications.iter().cloned().collect(),
            dropped_notifications: self.dropped_notifications,
        }
    }

    fn push_notification(&mut self, notification: Notification) {
        if self.notifications.len() >= self.max_notifications {
            self.notifications.pop_front();
            self.dropped_notifications += 1;
        }
        self.notifications.push_back(notification);
    }

    fn apply_event(&mut self, event: Event) -> EventOutcome {
        if self.shutting_down || self.active_run == 0 {
            return EventOutcome::default();
        }
        match event {
            Event::Connected {
                run,
                version,
                replay_epoch,
            } if run == self.active_run => {
                self.status = Status::Connected { run, version };
                self.last_replay_epoch = Some(replay_epoch.clone());
                EventOutcome {
                    lost_run: None,
                    effect: self.chat.on_connected(run, replay_epoch),
                    wake: true,
                }
            }
            Event::Gateway { run, notification } if run == self.active_run => {
                let chat_event = to_chat_event(run, &notification);
                self.push_notification(notification);
                EventOutcome {
                    lost_run: None,
                    effect: self.chat.on_event(chat_event),
                    wake: true,
                }
            }
            Event::Disconnected { run, error } if run == self.active_run => {
                self.last_replay_epoch = None;
                self.chat.on_disconnected(run, error.to_string());
                let notify_lost = !matches!(
                    self.status,
                    Status::Restarting { .. } | Status::Stopped { .. }
                );
                if notify_lost {
                    self.status = Status::Starting;
                }
                EventOutcome {
                    lost_run: notify_lost.then_some(run),
                    effect: None,
                    wake: true,
                }
            }
            _ => EventOutcome {
                lost_run: None,
                effect: None,
                wake: true,
            },
        }
    }
}

/// Owns the engine supervisor, gateway client and off-paint FIFO event consumer.
///
/// Shutdown order in [`Drop`] is fixed:
/// 1. Mark `shutting_down` (then release the state mutex).
/// 2. Stop and join the supervisor so no further engine callbacks can submit `connect`.
/// 3. Close and drop the sole `Client` handle so the I/O thread exits, closes `Events` and
///    settles every pending `Reply`.
/// 4. Join the off-paint consumer thread and drain-join every in-flight reply waiter.
pub struct Bridge {
    state: Arc<Mutex<BridgeState>>,
    supervisor: Option<Supervisor>,
    client: Arc<Mutex<Option<Client>>>,
    consumer: Option<JoinHandle<()>>,
    dispatcher: Dispatcher,
    on_lost: Option<OnLost>,
}

impl Bridge {
    /// Starts the supervisor, gateway client and off-paint consumer for `config`.
    pub fn start(config: engine::Config, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (client, events) = Client::with_options(Options::default(), || {});
        let state = Arc::new(Mutex::new(BridgeState::new(
            Status::Starting,
            MAX_NOTIFICATIONS,
        )));
        let client_slot = Arc::new(Mutex::new(Some(client)));
        let waiters = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = Dispatcher {
            state: Arc::clone(&state),
            client: Arc::clone(&client_slot),
            wake: Arc::clone(&wake),
            waiters,
        };

        let sup_state = Arc::clone(&state);
        let sup_client = Arc::clone(&client_slot);
        let sup_wake = Arc::clone(&wake);
        let supervisor = Supervisor::start(
            config,
            Arc::new(move |engine_state| {
                let connect_target = {
                    let mut guard = sup_state.lock().unwrap();
                    if guard.shutting_down {
                        return;
                    }
                    match engine_state {
                        EngineState::Starting => {
                            guard.status = Status::Starting;
                            None
                        }
                        EngineState::Running(endpoint) => {
                            guard.select_run(endpoint.run);
                            guard.last_endpoint = Some((endpoint.addr, endpoint.token.clone()));
                            Some((endpoint.addr, endpoint.token.clone(), endpoint.run))
                        }
                        EngineState::Restarting { retry_in, reason } => {
                            guard.status = Status::Restarting {
                                retry_in: *retry_in,
                                reason: reason.clone(),
                            };
                            None
                        }
                        EngineState::Stopped { reason } => {
                            guard.status = Status::Stopped {
                                reason: reason.clone(),
                            };
                            None
                        }
                    }
                };
                if let Some((addr, token, run)) = connect_target {
                    let active = sup_client.lock().unwrap().clone();
                    if let (Some(client), Ok(token)) =
                        (active, client::Token::new(token.expose().to_owned()))
                    {
                        client.connect(addr, token, run);
                    }
                }
                (sup_wake)();
            }),
        );

        let on_lost = supervisor.lost_notifier();
        let consumer = spawn_consumer(
            events,
            Arc::clone(&state),
            Arc::clone(&on_lost),
            dispatcher.clone(),
            wake,
        );

        Self {
            state,
            supervisor: Some(supervisor),
            client: client_slot,
            consumer: Some(consumer),
            dispatcher,
            on_lost: Some(on_lost),
        }
    }

    /// Starts from a resolved [`engine::Config`] result, turning a discovery error into a
    /// recoverable [`Status::Stopped`] state without panicking.
    pub fn start_from(
        config: Result<engine::Config, String>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        match config {
            Ok(config) => Self::start(config, wake),
            Err(reason) => Self::stopped(reason),
        }
    }

    /// A stopped bridge with no threads or child process, used when engine discovery fails.
    pub fn stopped(reason: String) -> Self {
        let state = Arc::new(Mutex::new(BridgeState::new(
            Status::Stopped { reason },
            MAX_NOTIFICATIONS,
        )));
        let client = Arc::new(Mutex::new(None));
        let dispatcher = Dispatcher {
            state: Arc::clone(&state),
            client: Arc::clone(&client),
            wake: Arc::new(|| {}),
            waiters: Arc::new(Mutex::new(Vec::new())),
        };
        Self {
            state,
            supervisor: None,
            client,
            consumer: None,
            dispatcher,
            on_lost: None,
        }
    }

    /// Headless constructor taking sole ownership of `(Client, Events)` for deterministic tests
    /// of run attribution, stale-reply filtering, backpressure, chat lifecycle and reconnect.
    pub fn from_client(
        client: Client,
        events: Events,
        max_notifications: usize,
        on_lost: OnLost,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let state = Arc::new(Mutex::new(BridgeState::new(
            Status::Starting,
            max_notifications,
        )));
        let client_slot = Arc::new(Mutex::new(Some(client)));
        let dispatcher = Dispatcher {
            state: Arc::clone(&state),
            client: Arc::clone(&client_slot),
            wake: Arc::clone(&wake),
            waiters: Arc::new(Mutex::new(Vec::new())),
        };
        let consumer = spawn_consumer(
            events,
            Arc::clone(&state),
            Arc::clone(&on_lost),
            dispatcher.clone(),
            wake,
        );
        Self {
            state,
            supervisor: None,
            client: client_slot,
            consumer: Some(consumer),
            dispatcher,
            on_lost: Some(on_lost),
        }
    }

    /// Selects `run` as the active run, resetting status to `Starting` and clearing notifications
    /// from any prior run.
    pub fn select_run(&self, run: u64) {
        self.state.lock().unwrap().select_run(run);
    }

    /// Connects the owned gateway client to `addr` for `run`.
    pub fn connect(&self, addr: SocketAddr, token: client::Token, run: u64) {
        let client = self.client.lock().unwrap().clone();
        if let Some(client) = client {
            client.connect(addr, token, run);
        }
    }

    /// Stores a reconnect target for headless tests or direct connections without exposing the token.
    pub fn set_reconnect_target(&self, addr: SocketAddr, token: engine::Token) {
        self.state.lock().unwrap().last_endpoint = Some((addr, token));
    }

    /// Reconnects the client socket when disconnected, or retries session creation/replay
    /// over an already-connected transport when the chat session is disconnected.
    pub fn reconnect(&self) -> bool {
        let (session_effect, target) = {
            let mut guard = self.state.lock().unwrap();
            if guard.active_run == 0 {
                return false;
            }
            if matches!(guard.status, Status::Connected { .. }) {
                if !matches!(guard.chat.lifecycle(), SessionLifecycle::Disconnected) {
                    return false;
                }
                let run = guard.active_run;
                let effect = guard
                    .last_replay_epoch
                    .clone()
                    .and_then(|epoch| guard.chat.on_connected(run, epoch));
                (effect, None)
            } else {
                let target = guard
                    .last_endpoint
                    .as_ref()
                    .map(|(addr, tok)| (*addr, tok.clone(), guard.active_run));
                (None, target)
            }
        };
        if let Some(effect) = session_effect {
            self.dispatcher.dispatch(effect);
            (self.dispatcher.wake)();
            return true;
        }
        let Some((addr, token, run)) = target else {
            return false;
        };
        let client = self.client.lock().unwrap().clone();
        if let (Some(client), Ok(token)) = (client, client::Token::new(token.expose().to_owned())) {
            client.connect(addr, token, run);
            true
        } else {
            false
        }
    }

    /// Restarts the supervised engine process (distinct from [`Self::reconnect`]).
    pub fn restart_engine(&self) -> bool {
        let run = self.state.lock().unwrap().active_run;
        if run == 0 {
            return false;
        }
        let Some(on_lost) = &self.on_lost else {
            return false;
        };
        self.close();
        on_lost(run);
        true
    }

    /// Sends a JSON-RPC request over the owned gateway client.
    pub fn request<T: DeserializeOwned>(&self, method: &str, params: Value) -> Option<Reply<T>> {
        let client = self.client.lock().unwrap().clone();
        client.map(|c| c.request(method, params))
    }

    /// Submits `text` on the active chat session off-paint, enforcing all [`ChatState`] invariants.
    pub fn submit_prompt(&self, text: &str) -> Result<(), SubmitRejected> {
        let effect = {
            let mut guard = self.state.lock().unwrap();
            guard.chat.set_composer(text);
            guard.chat.submit()?
        };
        self.dispatcher.dispatch(effect);
        (self.dispatcher.wake)();
        Ok(())
    }

    /// Explicitly resolves an uncertain submission outcome back to idle.
    pub fn resolve_uncertainty(&self) {
        self.state.lock().unwrap().chat.resolve_uncertainty();
        (self.dispatcher.wake)();
    }

    /// Closes the current gateway session without stopping the I/O thread.
    pub fn close(&self) {
        let client = self.client.lock().unwrap().clone();
        if let Some(client) = client {
            client.close();
        }
    }

    /// Returns `true` only when `run` matches the currently active run (non-zero), preventing
    /// stale replies from earlier runs from mutating current UI state.
    pub fn accepts_reply(&self, run: u64) -> bool {
        let guard = self.state.lock().unwrap();
        run != 0 && guard.active_run == run
    }

    /// Current plain-English engine status.
    pub fn status(&self) -> Status {
        self.state.lock().unwrap().status.clone()
    }

    /// Bounded snapshot of status, active run and retained notifications.
    pub fn snapshot(&self) -> Snapshot {
        self.state.lock().unwrap().snapshot()
    }

    /// Read-only snapshot of the chat state for rendering.
    pub fn chat_snapshot(&self) -> ChatSnapshot {
        self.state.lock().unwrap().chat.snapshot()
    }

    /// Drains all currently retained notifications in FIFO order.
    pub fn take_notifications(&self) -> Vec<Notification> {
        self.state.lock().unwrap().notifications.drain(..).collect()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // 1. Mark shutting_down and immediately release the state lock.
        self.state.lock().unwrap().shutting_down = true;
        // 2. Stop and join the supervisor first so no callback can submit new `connect` calls.
        drop(self.supervisor.take());
        // 3. Close and drop the sole `Client` handle so the I/O thread exits, closes `Events`
        //    and settles all waiting replies.
        let client = self.client.lock().unwrap().take();
        if let Some(client) = client {
            client.close();
            drop(client);
        }
        // 4. Join the off-paint consumer thread and drain-join every waiter thread.
        if let Some(consumer) = self.consumer.take() {
            let _ = consumer.join();
        }
        loop {
            let handles: Vec<JoinHandle<()>> =
                std::mem::take(&mut *self.dispatcher.waiters.lock().unwrap());
            if handles.is_empty() {
                break;
            }
            for handle in handles {
                let _ = handle.join();
            }
        }
    }
}

fn spawn_consumer(
    mut events: Events,
    state: Arc<Mutex<BridgeState>>,
    on_lost: OnLost,
    dispatcher: Dispatcher,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("desktop-bridge".into())
        .spawn(move || {
            while let Some(event) = events.recv() {
                let outcome = state.lock().unwrap().apply_event(event);
                if let Some(effect) = outcome.effect {
                    dispatcher.dispatch(effect);
                }
                if let Some(run) = outcome.lost_run {
                    on_lost(run);
                }
                if outcome.wake {
                    (wake)();
                }
            }
        })
        .expect("the desktop bridge consumer thread starts")
}

#[cfg(test)]
mod tests;
