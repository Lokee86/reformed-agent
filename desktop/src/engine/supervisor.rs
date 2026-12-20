//! Restart-supervised child gateway lifecycle running on a dedicated OS thread.

use std::io;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::Sender;
use std::sync::mpsc::channel;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use tokio::sync::watch;

use super::Config;
use super::DurableProbe;
use super::DurableStatus;
use super::Endpoint;
use super::EngineState;
use super::launch::ManagedChild;
use super::launch::Probe;
use super::launch::check_admissions_lock;
use super::launch::probe_version;
use super::launch::resolve_config_home;
use super::launch::start;
use super::policy::Clock;
use super::policy::Decision;
use super::policy::Policy;
use super::policy::SystemClock;
use super::token::Token;
use super::words::span;

/// Interval for checking whether a child exited even if its stdout pipe stayed open.
const POLL: Duration = Duration::from_millis(250);

const STOPPED_CLOSING: &str = "The engine was stopped because the app is closing.";
const STOPPED_VOLATILE: &str = "The private engine could not claim durable prompt storage and was stopped to avoid dropping queued prompts. Close any other gateway or connect to it directly in Gateway settings.";

/// Signals delivered to the supervisor thread by the app, output pumps, and readiness probes.
#[derive(Debug)]
pub enum Event {
    Stop,
    Lost(u64),
    Ready(u64, u16),
    Durable(u64, DurableStatus),
    Closed(u64),
    Volatile(u64),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Stop,
    Fatal(String),
    Exited(String),
}

#[derive(Debug, PartialEq, Eq)]
enum NextStep {
    Continue,
    Stop,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WatchStep {
    KeepWaiting,
    Done(Outcome),
}

struct Shared {
    state: watch::Sender<EngineState>,
    on_change: Arc<dyn Fn(&EngineState) + Send + Sync>,
}

impl Shared {
    fn set(&self, state: EngineState) {
        self.state.send_replace(state.clone());
        (self.on_change)(&state);
    }

    fn current(&self) -> EngineState {
        self.state.borrow().clone()
    }
}

/// Supervises one private child gateway process; `stop` or `Drop` terminates and reaps it cleanly.
pub struct Supervisor {
    events: Sender<Event>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Supervisor {
    /// Starts supervising with `SystemClock`. `on_change` runs on the supervisor OS thread.
    #[must_use]
    pub fn start(config: Config, on_change: Arc<dyn Fn(&EngineState) + Send + Sync>) -> Self {
        Self::start_with_clock(config, Arc::new(SystemClock(Instant::now())), on_change)
    }

    /// Starts supervising with an explicit `Clock` implementation.
    #[must_use]
    pub fn start_with_clock(
        config: Config,
        clock: Arc<dyn Clock>,
        on_change: Arc<dyn Fn(&EngineState) + Send + Sync>,
    ) -> Self {
        let (events, inbox) = channel();
        let (state_tx, _) = watch::channel(EngineState::Starting);
        let shared = Arc::new(Shared {
            state: state_tx,
            on_change,
        });
        let thread_shared = Arc::clone(&shared);
        let thread_events = events.clone();
        let thread = thread::spawn(move || {
            supervise(&config, &*clock, &inbox, &thread_events, &thread_shared);
        });
        Self {
            events,
            shared,
            thread: Some(thread),
        }
    }

    /// Returns the latest engine lifecycle state without lock poisoning.
    #[must_use]
    pub fn state(&self) -> EngineState {
        self.shared.current()
    }

    /// Reports that the single WebSocket connection to `run` ended; stale runs are ignored.
    pub fn connection_lost(&self, run: u64) {
        let _ = self.events.send(Event::Lost(run));
    }

    /// Returns a lightweight callback forwarding `connection_lost(run)` to this supervisor.
    #[must_use]
    pub fn lost_notifier(&self) -> Arc<dyn Fn(u64) + Send + Sync> {
        let events = self.events.clone();
        Arc::new(move |run| {
            let _ = events.send(Event::Lost(run));
        })
    }

    /// Gracefully stops the child gateway and waits for the supervisor thread to exit.
    pub fn stop(&mut self) {
        let _ = self.events.send(Event::Stop);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn supervise(
    config: &Config,
    clock: &dyn Clock,
    inbox: &Receiver<Event>,
    events: &Sender<Event>,
    shared: &Shared,
) {
    let mut policy = Policy::default();
    for run in 1_u64.. {
        shared.set(EngineState::Starting);
        let (outcome, ran_for) = match attempt(config, clock, inbox, events, shared, run) {
            Ok(result) => result,
            Err(fatal) => (fatal, Duration::ZERO),
        };
        match handle_outcome(outcome, &mut policy, ran_for, clock, inbox, shared) {
            NextStep::Continue => {}
            NextStep::Stop => return,
        }
    }
}

fn handle_outcome(
    outcome: Outcome,
    policy: &mut Policy,
    ran_for: Duration,
    clock: &dyn Clock,
    inbox: &Receiver<Event>,
    shared: &Shared,
) -> NextStep {
    let reason = match outcome {
        Outcome::Stop => {
            shared.set(stopped(STOPPED_CLOSING));
            return NextStep::Stop;
        }
        Outcome::Fatal(reason) => {
            shared.set(stopped(&reason));
            return NextStep::Stop;
        }
        Outcome::Exited(reason) => reason,
    };
    match policy.after_exit(ran_for) {
        Decision::GiveUp { failures } => {
            let msg = format!(
                "The engine stopped {failures} times in a row and is not being restarted. Close and reopen the app to try again. Last: {reason}."
            );
            shared.set(stopped(&msg));
            NextStep::Stop
        }
        Decision::Retry(retry_in) => {
            shared.set(EngineState::Restarting { retry_in, reason });
            if matches!(clock.wait(inbox, retry_in), Some(Event::Stop)) {
                shared.set(stopped(STOPPED_CLOSING));
                return NextStep::Stop;
            }
            NextStep::Continue
        }
    }
}

fn fatal_start(err: io::Error) -> Outcome {
    Outcome::Fatal(format!("The engine could not be started: {err}"))
}

fn stopped(reason: &str) -> EngineState {
    EngineState::Stopped {
        reason: reason.to_owned(),
    }
}

fn attempt(
    config: &Config,
    clock: &dyn Clock,
    inbox: &Receiver<Event>,
    events: &Sender<Event>,
    shared: &Shared,
    run: u64,
) -> Result<(Outcome, Duration), Outcome> {
    match probe_version(config).map_err(fatal_start)? {
        Probe::Match => {}
        Probe::Refused(reason) => return Err(Outcome::Fatal(reason)),
        Probe::NoAnswer(reason) => return Ok((Outcome::Exited(reason), Duration::ZERO)),
    }
    let resolved_home = resolve_config_home(&config.home);
    check_admissions_lock(&resolved_home).map_err(Outcome::Fatal)?;
    let token = Token::generate().map_err(fatal_start)?;
    let mut running = start(config, &token, run, events).map_err(fatal_start)?;
    let began = clock.now();
    let outcome = run_started_child(
        &mut running,
        config,
        &resolved_home,
        token,
        inbox,
        events,
        shared,
        run,
    );
    Ok((outcome, clock.now().saturating_sub(began)))
}

#[allow(clippy::too_many_arguments)]
fn run_started_child(
    running: &mut dyn ManagedChild,
    config: &Config,
    resolved_home: &Path,
    token: Token,
    inbox: &Receiver<Event>,
    events: &Sender<Event>,
    shared: &Shared,
    run: u64,
) -> Outcome {
    let mut spawn_probe = |port, remaining| {
        spawn_durable_probe(
            &config.durable_probe,
            resolved_home,
            port,
            remaining,
            run,
            events,
        );
    };
    let port = match await_ready(
        running,
        config.ready_deadline,
        config.grace,
        inbox,
        run,
        &mut spawn_probe,
    ) {
        Ok(port) => port,
        Err(outcome) => return outcome,
    };
    shared.set(EngineState::Running(Endpoint {
        addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        token,
        run,
    }));
    watch_running(running, config.grace, POLL, inbox, run)
}

fn spawn_durable_probe(
    probe: &DurableProbe,
    home: &Path,
    port: u16,
    timeout: Duration,
    run: u64,
    events: &Sender<Event>,
) {
    let probe = Arc::clone(probe);
    let home = home.to_path_buf();
    let tx = events.clone();
    thread::spawn(move || {
        let status = probe(&home, port, timeout);
        let _ = tx.send(Event::Durable(run, status));
    });
}

pub(super) fn await_ready(
    running: &mut dyn ManagedChild,
    ready_deadline: Duration,
    grace: Duration,
    inbox: &Receiver<Event>,
    run: u64,
    on_ready_port: &mut dyn FnMut(u16, Duration),
) -> Result<u16, Outcome> {
    let deadline = Instant::now() + ready_deadline;
    let mut announced_port = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match inbox.recv_timeout(remaining) {
            Ok(Event::Stop) => {
                running.stop(grace);
                return Err(Outcome::Stop);
            }
            Ok(Event::Ready(from, port)) if from == run && announced_port.is_none() => {
                announced_port = Some(port);
                let left = deadline.saturating_duration_since(Instant::now());
                on_ready_port(port, left);
            }
            Ok(event) => {
                if let Some(done) =
                    match_ready_progress(running, grace, inbox, event, run, announced_port)
                {
                    return done;
                }
            }
            Err(_) => return Err(ready_timeout(running, ready_deadline, announced_port)),
        }
    }
}

fn ready_timeout(
    running: &mut dyn ManagedChild,
    ready_deadline: Duration,
    announced_port: Option<u16>,
) -> Outcome {
    let _ = running.reap();
    let stage = if announced_port.is_some() {
        "initialize its prompt store"
    } else {
        "report its address"
    };
    Outcome::Exited(format!(
        "The engine did not {stage} within {}",
        span(ready_deadline)
    ))
}

fn match_ready_progress(
    running: &mut dyn ManagedChild,
    grace: Duration,
    inbox: &Receiver<Event>,
    event: Event,
    run: u64,
    announced_port: Option<u16>,
) -> Option<Result<u16, Outcome>> {
    match event {
        Event::Durable(from, status) if from == run => {
            let port = announced_port?;
            Some(apply_durable_status(
                running, grace, inbox, run, port, status,
            ))
        }
        Event::Volatile(from) if from == run => {
            running.stop(grace);
            Some(Err(Outcome::Fatal(STOPPED_VOLATILE.to_owned())))
        }
        Event::Closed(from) if from == run => Some(Err(stopped_before_ready(running))),
        _ => None,
    }
}

fn apply_durable_status(
    running: &mut dyn ManagedChild,
    grace: Duration,
    inbox: &Receiver<Event>,
    run: u64,
    port: u16,
    status: DurableStatus,
) -> Result<u16, Outcome> {
    match status {
        DurableStatus::Ready => drain_queued_failures(running, grace, inbox, run, port),
        DurableStatus::Volatile => {
            running.stop(grace);
            Err(Outcome::Fatal(STOPPED_VOLATILE.to_owned()))
        }
        DurableStatus::Unready => Err(stopped_before_ready(running)),
    }
}

fn drain_queued_failures(
    running: &mut dyn ManagedChild,
    grace: Duration,
    inbox: &Receiver<Event>,
    run: u64,
    port: u16,
) -> Result<u16, Outcome> {
    while let Ok(queued) = inbox.try_recv() {
        match queued {
            Event::Stop => {
                running.stop(grace);
                return Err(Outcome::Stop);
            }
            Event::Volatile(from) if from == run => {
                running.stop(grace);
                return Err(Outcome::Fatal(STOPPED_VOLATILE.to_owned()));
            }
            Event::Closed(from) if from == run => return Err(stopped_before_ready(running)),
            _ => {}
        }
    }
    Ok(port)
}

fn stopped_before_ready(running: &mut dyn ManagedChild) -> Outcome {
    let how = running.reap();
    Outcome::Exited(format!("The engine stopped before it was ready ({how})"))
}

pub(super) fn watch_running(
    running: &mut dyn ManagedChild,
    grace: Duration,
    poll: Duration,
    inbox: &Receiver<Event>,
    run: u64,
) -> Outcome {
    loop {
        match step_running(running, grace, inbox.recv_timeout(poll), run) {
            WatchStep::KeepWaiting => {}
            WatchStep::Done(outcome) => return outcome,
        }
    }
}

pub(super) fn step_running(
    running: &mut dyn ManagedChild,
    grace: Duration,
    received: Result<Event, RecvTimeoutError>,
    run: u64,
) -> WatchStep {
    match received {
        Ok(event) => step_running_event(running, grace, event, run),
        Err(_) => {
            if running.ended() {
                WatchStep::Done(unexpected(running))
            } else {
                WatchStep::KeepWaiting
            }
        }
    }
}

fn step_running_event(
    running: &mut dyn ManagedChild,
    grace: Duration,
    event: Event,
    run: u64,
) -> WatchStep {
    match event {
        Event::Closed(from) if from == run => WatchStep::Done(unexpected(running)),
        Event::Volatile(from) if from == run => {
            running.stop(grace);
            WatchStep::Done(Outcome::Fatal(STOPPED_VOLATILE.to_owned()))
        }
        Event::Lost(from) if from == run => {
            running.stop(grace);
            WatchStep::Done(Outcome::Exited(
                "The connection to the engine was lost".to_owned(),
            ))
        }
        Event::Stop => {
            running.stop(grace);
            WatchStep::Done(Outcome::Stop)
        }
        Event::Ready(_, _)
        | Event::Durable(_, _)
        | Event::Closed(_)
        | Event::Lost(_)
        | Event::Volatile(_) => WatchStep::KeepWaiting,
    }
}

fn unexpected(running: &mut dyn ManagedChild) -> Outcome {
    Outcome::Exited(format!(
        "The engine stopped unexpectedly ({})",
        running.reap()
    ))
}
