//! A live session's shared state: the connections it streams to, the log of its recent events
//! for `session.events.since`, and the prompts waiting for its running turn.
//!
//! One lock guards it all, so an event's seq, its place in the log and its order on every
//! connection are decided together. Sends are to unbounded channels and never wait; a
//! connection that stops reading is closed by its write deadline (`lib.rs`), which bounds what
//! waits for it.
//!
//! The gateway's log budget is shared: a session short of it clears the logs of idle sessions,
//! the least recently written first. It only tries their locks, never waits for them, as it
//! holds its own.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use hermes_tools::gateway_approval::{self, SessionGeneration};
use serde_json::Value;
use tokio::sync::{Notify, OwnedSemaphorePermit};
use tokio::time::Instant;

use super::canonical::Admission;
use super::defaults::{SessionDefaults, TurnModelConfig};
use super::{Outbox, Outgoing};
use crate::attach::StagedImage;

/// Most events, and most bytes of them, one session's log keeps (upstream keeps 512 events
/// and 4 MiB per session in tui_gateway/event_replay.py).
const LOG_EVENTS: usize = 512;
const LOG_BYTES: usize = 1 << 20;
/// Most bytes of event logs kept across the gateway (upstream: 64 MiB). Past it, idle
/// sessions' logs are cleared to make room; with none to clear, an event is sent but not kept,
/// and a replay from before it reports `truncated`.
const PROCESS_LOG_BYTES: usize = 64 << 20;

/// Most prompts, and most bytes of their text, one session holds for its running turn.
pub(crate) const QUEUE_PROMPTS: usize = 16;
const QUEUE_BYTES: usize = 1 << 20;
/// Most bytes of queued prompt text across the gateway.
const PROCESS_QUEUE_BYTES: usize = 16 << 20;

/// Most images one session holds staged for its next prompt, and their total bytes.
pub(crate) const MAX_STAGED_IMAGES: usize = 16;
pub(crate) const MAX_STAGED_BYTES: usize = 64 << 20;

/// Bytes kept in event logs and prompt queues across the gateway's sessions.
#[derive(Default)]
pub(crate) struct Budget {
    log: AtomicUsize,
    queue: AtomicUsize,
    /// Every session made with this budget, to take log bytes from.
    sessions: Mutex<Vec<Weak<LiveSession>>>,
    /// Orders sessions by when their logs were last written.
    clock: AtomicU64,
}

impl Budget {
    /// Clears idle sessions' logs, the least recently written first, until `size` bytes are
    /// reserved; false when no idle session other than `me` has a log to clear.
    fn reclaim(&self, me: &LiveSession, size: usize) -> bool {
        let mut idle: Vec<(u64, Arc<LiveSession>)> = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions.retain(|session| session.strong_count() > 0);
            sessions
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|session| !std::ptr::eq(Arc::as_ptr(session), me))
                .filter_map(|session| {
                    // Only tried: another session's publisher may be waiting for `me`'s lock.
                    let touched = {
                        let hub = session.hub.try_lock().ok()?;
                        (!hub.busy && hub.log_bytes > 0).then_some(hub.touched)?
                    };
                    Some((touched, session))
                })
                .collect()
        };
        idle.sort_by_key(|(touched, _)| *touched);
        for (_, session) in idle {
            if let Some(mut hub) = session.hub.try_lock().ok().filter(|h| !h.busy) {
                hub.clear_log(self);
            }
            if reserve(&self.log, size, PROCESS_LOG_BYTES) {
                return true;
            }
        }
        false
    }
}

/// Takes `bytes` from `counter` if the total stays within `cap`.
fn reserve(counter: &AtomicUsize, bytes: usize, cap: usize) -> bool {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
            held.checked_add(bytes).filter(|total| *total <= cap)
        })
        .is_ok()
}

fn release(counter: &AtomicUsize, bytes: usize) {
    counter.fetch_sub(bytes, Ordering::AcqRel);
}

/// A prompt waiting for the session's running turn.
pub(super) struct Queued {
    /// The connection that sent it.
    pub(super) owner: u64,
    /// Whether the prompting connection may read/pin workspace project instructions.
    pub(super) allow_workspace_instructions: bool,
    pub(super) text: String,
    pub(super) images: Vec<StagedImage>,
    pub(super) admission: Option<Box<Admission>>,
    /// Its admission's row in the store (the canonical admission's id, else its own).
    pub(super) receipt: String,
    /// Immutable model and reasoning-effort snapshot captured at prompt admission.
    pub(super) turn_config: Box<TurnModelConfig>,
}

impl Queued {
    /// Bytes it holds that the queue limits count: its text, and its admission's copy.
    fn size(&self) -> usize {
        self.text.len() + self.admission.as_ref().map_or(0, |a| a.held_bytes())
    }

    /// Its turn's generation, on the canonical wire.
    pub(super) fn generation(&self) -> Option<u64> {
        self.admission.as_ref().map(|a| a.generation)
    }
}

/// What a session's runner does when a turn ends.
pub(super) enum Next {
    /// Run this prompt with this slot.
    Run(Queued, OwnedSemaphorePermit),
    /// A prompt waits: get a turn slot and ask again.
    Wait,
    /// Nothing waits; the session is idle.
    Idle,
}

/// How a prompt was taken.
pub(super) enum Admitted {
    /// It runs now as turn `generation`, holding `slot`; the prompt comes back to be run.
    Start {
        generation: u64,
        sequence: u64,
        slot: OwnedSemaphorePermit,
        prompt: Queued,
    },
    /// It waits behind the running turn.
    Queued { sequence: u64 },
}

/// Why a prompt was not taken.
pub(super) enum Refused {
    /// The session is idle and every turn slot is taken.
    NoSlot,
    /// The session's queue, or the gateway's, is full.
    QueueFull,
    /// Its admission could not be recorded.
    Store(String),
}

/// What `session.events.since` answers from the log.
pub(crate) struct Replay {
    /// Each event's `params`, oldest first.
    pub(crate) events: Vec<Value>,
    pub(crate) latest_seq: u64,
    pub(crate) truncated: bool,
}

#[derive(Default)]
struct Hub {
    /// Last event number sent; the desktop orders and deduplicates by it.
    seq: u64,
    /// Connection ids and their outboxes.
    subscribers: Vec<(u64, Outbox)>,
    /// Recent events' `params` as sent, with their seq.
    log: VecDeque<(u64, Arc<str>)>,
    log_bytes: usize,
    /// Highest seq dropped from the log or never kept in it.
    evicted_through: u64,
    /// The budget's clock when the log was last written.
    touched: u64,
    /// A runner owns the session: a turn runs, or none does (`between_turns`) because the
    /// turn has ended and its runner has not yet started the next, the next waits for a turn
    /// slot, or the session is held.
    busy: bool,
    between_turns: bool,
    queue: VecDeque<Queued>,
    queue_bytes: usize,
    /// Prompts admitted (the canonical receipt's `sequence`).
    admitted: u64,
    /// Turns started (the canonical wire's execution generation).
    generation: u64,
    current: Option<Box<Admission>>,
    /// The same reply used to save a partial turn on failure. Update it with
    /// the event sequence so a resume never duplicates or misses a delta.
    streamed: String,
    /// The wire uses UTF-16 units for offsets.
    units: usize,
    /// Wakes the running turn to stop it (`session.interrupt`): set when a prompt is taken for
    /// a turn, cleared as the turn ends, so a stop reaches only the turn running when it is
    /// sent.
    stop: Option<Arc<Notify>>,
    /// Turns a gateway before this one started and left with no recorded outcome.
    unknown: Vec<Admission>,
}

pub(crate) struct LiveSession {
    hub: Mutex<Hub>,
    /// A resume sees the state before a turn is saved or after its final event.
    /// Never held whilst waiting for a model, a tool or a client.
    pub(super) publication: tokio::sync::Mutex<()>,
    budget: Arc<Budget>,
    /// Images staged by `image.attach_bytes` for the next prompt.
    images: Mutex<Vec<StagedImage>>,
    /// Durable defaults (`model`, `reasoning_effort`, `settings_revision`) applied to future
    /// prompt admissions (`applies_from: "next_admission"`).
    defaults: Mutex<SessionDefaults>,
    /// The scope its turns' command approvals are bound to (`hermes_tools::gateway_approval`),
    /// retired when it drops.
    approvals: SessionGeneration,
    /// The key its pending request and grant are kept under: its own, so no other session, nor
    /// a later one for the same stored session, can use them. Cleared when it drops.
    approval_key: String,
    /// Whether this session may read/pin workspace project instructions (local `host_read` only).
    allow_workspace_instructions: AtomicBool,
}

impl LiveSession {
    pub(super) fn new(budget: Arc<Budget>) -> Arc<Self> {
        let session = Arc::new(Self {
            hub: Mutex::default(),
            publication: tokio::sync::Mutex::default(),
            budget: Arc::clone(&budget),
            images: Mutex::default(),
            defaults: Mutex::default(),
            approvals: SessionGeneration::default(),
            approval_key: format!("desktop:{}", uuid::Uuid::new_v4().simple()),
            allow_workspace_instructions: AtomicBool::new(false),
        });
        budget
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::downgrade(&session));
        session
    }

    fn hub(&self) -> MutexGuard<'_, Hub> {
        // Every update leaves the hub whole before it can panic (sends do not panic), so a
        // poisoned lock is still safe to use.
        self.hub.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Current session defaults snapshot.
    pub(super) fn defaults(&self) -> SessionDefaults {
        self.defaults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Replaces the in-memory session defaults (used on restore/recovery).
    pub(super) fn set_defaults(&self, defaults: SessionDefaults) {
        *self.defaults.lock().unwrap_or_else(|e| e.into_inner()) = defaults;
    }

    /// Captures an immutable [`TurnModelConfig`] from the current session defaults.
    pub(super) fn turn_model_config(&self) -> TurnModelConfig {
        self.defaults().snapshot()
    }

    /// Atomically updates session defaults under the session hub lock so no prompt admission
    /// can interleave between validation, SQLite commit and in-memory update.
    pub(super) fn update_defaults<T, E>(
        &self,
        commit: impl FnOnce(&SessionDefaults) -> Result<(SessionDefaults, T), E>,
    ) -> Result<(SessionDefaults, T), E> {
        let _hub = self.hub();
        let current = self.defaults();
        let (committed, extra) = commit(&current)?;
        self.set_defaults(committed.clone());
        Ok((committed, extra))
    }

    /// The model chosen for this session's turns, if one was.
    pub(super) fn model(&self) -> Option<String> {
        self.defaults().model
    }

    /// Chooses the model for this session's next turns.
    pub(super) fn set_model(&self, model: Option<String>) {
        self.defaults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .model = model;
    }

    pub(super) fn allows_workspace_instructions(&self) -> bool {
        self.allow_workspace_instructions.load(Ordering::Acquire)
    }

    pub(super) fn set_allow_workspace_instructions(&self, allow: bool) {
        self.allow_workspace_instructions
            .store(allow, Ordering::Release);
    }

    /// Chooses `model` once `record` has stored it for the prompts waiting, under the lock
    /// [`Self::admit`] records a prompt under, so a prompt is recorded on the model its
    /// session has then. Lock order: the hub, then defaults. A choice `record` refuses is not made.
    pub(super) fn choose_model(
        &self,
        model: String,
        record: impl FnOnce(&str) -> Result<Option<u64>, String>,
    ) -> Result<(), String> {
        let mut hub = self.hub();
        let new_rev = record(&model)?;
        {
            let mut defaults = self.defaults.lock().unwrap_or_else(|e| e.into_inner());
            defaults.model = Some(model.clone());
            defaults.reasoning_effort = None;
            if let Some(rev) = new_rev {
                defaults.settings_revision = rev;
            }
        }
        for queued in &mut hub.queue {
            queued.turn_config.model = Some(model.clone());
            queued.turn_config.reasoning_effort = None;
            if let Some(rev) = new_rev {
                queued.turn_config.settings_revision = rev;
            }
        }
        Ok(())
    }

    pub(super) fn images(&self) -> MutexGuard<'_, Vec<StagedImage>> {
        // Pushes and takes only, so a poisoned lock is still whole.
        self.images.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether an image of `bytes` more would stay within [`MAX_STAGED_IMAGES`] and
    /// [`MAX_STAGED_BYTES`]; a method may ask before it reads or writes an image.
    pub(crate) fn has_room_for_image(&self, bytes: usize) -> bool {
        fits(&self.images(), bytes)
    }

    /// Stages `image` for the next prompt if the session stays within [`MAX_STAGED_IMAGES`]
    /// and [`MAX_STAGED_BYTES`], answering how many it then holds; past them it hands the
    /// image back, whose file the caller removes. Every method that stages an image calls it.
    pub(crate) fn stage_image(&self, image: StagedImage) -> Result<usize, StagedImage> {
        let mut images = self.images();
        if !fits(&images, image.bytes) {
            return Err(image);
        }
        images.push(image);
        Ok(images.len())
    }

    /// Streams this session's events to connection `id` too; once per connection.
    pub(crate) fn subscribe(&self, id: u64, outbox: &Outbox) {
        let mut hub = self.hub();
        if !hub.subscribers.iter().any(|(conn, _)| *conn == id) {
            hub.subscribers.push((id, outbox.clone()));
        }
    }

    pub(super) fn unsubscribe(&self, id: u64) {
        self.hub().subscribers.retain(|(conn, _)| *conn != id);
    }

    /// The approval scope of this session's turns.
    pub(super) fn approvals(&self) -> &SessionGeneration {
        &self.approvals
    }

    /// The key this session's command approvals are kept under.
    pub(super) fn approval_key(&self) -> &str {
        &self.approval_key
    }

    /// Sends one event, its `params` stamped with the next seq, to every connection and keeps
    /// it in the log; the number of connections it was sent to. `slot` is a turn's slot and the
    /// connection that prompted the turn: it rides on that connection's copy only, and frees
    /// once that copy is written or dropped, or at once when that connection no longer streams
    /// the session.
    pub(crate) fn publish(
        &self,
        mut params: Value,
        slot: Option<(u64, Arc<OwnedSemaphorePermit>)>,
    ) -> usize {
        let (owner, mut slot) = match slot {
            Some((owner, slot)) => (Some(owner), Some(slot)),
            None => (None, None),
        };
        let mut hub = self.hub();
        if params["type"] == "message.delta" {
            if let Some(text) = params["payload"]["text"].as_str() {
                let offset = hub.units;
                hub.units += text.encode_utf16().count();
                hub.streamed.push_str(text);
                params["payload"]["offset"] = offset.into();
            }
        }
        hub.seq += 1;
        let seq = hub.seq;
        params["seq"] = seq.into();
        let text: Arc<str> = params.to_string().into();
        self.keep(&mut hub, seq, &text);
        let frame: Arc<str> =
            format!(r#"{{"jsonrpc":"2.0","method":"event","params":{text}}}"#).into();
        let queued = Instant::now();
        // A connection that has closed drops out here.
        hub.subscribers.retain(|(conn, outbox)| {
            let carried = if owner == Some(*conn) {
                slot.take()
            } else {
                None
            };
            outbox
                .send(Outgoing::shared(Arc::clone(&frame), queued, carried))
                .is_ok()
        });
        hub.subscribers.len()
    }

    /// Logs event `seq`, then drops the oldest events past the session's limits.
    fn keep(&self, hub: &mut Hub, seq: u64, text: &Arc<str>) {
        let size = text.len();
        let budget = &self.budget;
        if size > LOG_BYTES
            || !(reserve(&budget.log, size, PROCESS_LOG_BYTES) || budget.reclaim(self, size))
        {
            hub.evicted_through = seq;
            return;
        }
        hub.touched = budget.clock.fetch_add(1, Ordering::Relaxed);
        hub.log.push_back((seq, Arc::clone(text)));
        hub.log_bytes += size;
        while hub.log.len() > LOG_EVENTS || hub.log_bytes > LOG_BYTES {
            let (old, text) = hub.log.pop_front().expect("log is non-empty");
            hub.log_bytes -= text.len();
            release(&budget.log, text.len());
            hub.evicted_through = hub.evicted_through.max(old);
        }
    }

    /// The admissions waiting in `pending` (upstream's snapshot and `session.info` field): the
    /// running turn's when `running` is asked for, then each queued one in order.
    pub(super) fn pending(&self, session_id: &str, running: bool) -> Vec<Value> {
        self.hub().pending(session_id, running, None)
    }

    /// A failed transcript write may leave one copy in the bounded event
    /// log. Read newest first and parse outside the hub lock.
    pub(super) fn unsaved_reply(&self, admission: &str) -> Option<Value> {
        let log = self.hub().log.clone();
        log.into_iter().rev().find_map(|(_, text)| {
            let mut event: Value = serde_json::from_str(&text).ok()?;
            (event["type"] == "message.complete"
                && event["admission_id"] == admission
                && event["payload"]["status"] == "complete")
                .then(|| event["payload"]["text"].take())
        })
    }

    /// The logged events after `last_seen`.
    pub(crate) fn events_since(&self, last_seen: u64) -> Replay {
        let (kept, latest_seq, truncated) = {
            let hub = self.hub();
            let kept: Vec<Arc<str>> = hub
                .log
                .iter()
                .filter(|(seq, _)| *seq > last_seen)
                .map(|(_, text)| Arc::clone(text))
                .collect();
            (kept, hub.seq, last_seen < hub.evicted_through)
        };
        // Parsed after the lock is released: a large replay does not hold up a turn's events.
        let events = kept
            .iter()
            .filter_map(|text| serde_json::from_str(text).ok())
            .collect();
        Replay {
            events,
            latest_seq,
            truncated,
        }
    }

    /// Whether a turn runs (not one waiting for a slot), the last seq and the turns started.
    #[cfg(test)]
    fn state(&self) -> (bool, u64, u64) {
        self.status("").0
    }

    /// [`Self::state`] and the running and queued admissions, taken together.
    pub(super) fn status(&self, session_id: &str) -> ((bool, u64, u64), Vec<Value>) {
        self.resume_status(session_id, None)
    }

    pub(super) fn streamed_text(&self) -> String {
        self.hub().streamed.clone()
    }

    pub(super) fn resume_status(
        &self,
        session_id: &str,
        input_id: Option<&str>,
    ) -> ((bool, u64, u64), Vec<Value>) {
        let hub = self.hub();
        let running = hub.busy && !hub.between_turns;
        let pending = hub.pending(session_id, running, input_id);
        ((running, hub.seq, hub.generation), pending)
    }

    /// Takes `prompt`: it starts now when the session is idle and `slot` gives a turn slot,
    /// or waits behind the running turn. Its admission, if any, gets its sequence here and
    /// its generation when it starts. `record` writes the prompt, its sequence and, when it
    /// starts now, its generation, before the session changes: a prompt it cannot record is
    /// refused.
    pub(super) fn admit(
        &self,
        slot: impl FnOnce() -> Option<OwnedSemaphorePermit>,
        mut prompt: Queued,
        record: impl FnOnce(&Queued, u64, Option<u64>) -> Result<(), String>,
    ) -> Result<Admitted, Box<(Refused, Queued)>> {
        let mut hub = self.hub();
        *prompt.turn_config = self.turn_model_config();
        let sequence = hub.admitted + 1;
        if let Some(admission) = prompt.admission.as_mut() {
            admission.sequence = sequence;
        }
        if !hub.busy {
            let Some(slot) = slot() else {
                return Err(Box::new((Refused::NoSlot, prompt)));
            };
            let generation = hub.generation + 1;
            if let Some(admission) = prompt.admission.as_mut() {
                admission.generation = generation;
            }
            if let Err(error) = record(&prompt, sequence, Some(generation)) {
                return Err(Box::new((Refused::Store(error), prompt)));
            }
            hub.busy = true;
            hub.admitted = sequence;
            hub.generation = generation;
            hub.current = prompt.admission.clone();
            hub.stop = Some(Arc::default());
            return Ok(Admitted::Start {
                generation: hub.generation,
                sequence,
                slot,
                prompt,
            });
        }
        let bytes = prompt.size();
        if hub.queue.len() >= QUEUE_PROMPTS
            || hub.queue_bytes + bytes > QUEUE_BYTES
            || !reserve(&self.budget.queue, bytes, PROCESS_QUEUE_BYTES)
        {
            return Err(Box::new((Refused::QueueFull, prompt)));
        }
        if let Err(error) = record(&prompt, sequence, None) {
            release(&self.budget.queue, bytes);
            return Err(Box::new((Refused::Store(error), prompt)));
        }
        hub.queue_bytes += bytes;
        hub.queue.push_back(prompt);
        hub.admitted = sequence;
        Ok(Admitted::Queued { sequence })
    }

    /// Called when a turn ends, and again with a turn slot in `slot` after [`Next::Wait`]:
    /// the next waiting prompt runs as the next generation only once it has a slot, and an
    /// empty queue leaves the session idle.
    pub(super) fn next(&self, slot: &mut Option<OwnedSemaphorePermit>) -> Next {
        let mut hub = self.hub();
        hub.clear_current();
        hub.stop = None;
        hub.between_turns = false;
        if hub.queue.is_empty() {
            hub.busy = false;
            return Next::Idle;
        }
        let Some(permit) = slot.take() else {
            hub.between_turns = true;
            return Next::Wait;
        };
        let mut prompt = hub.queue.pop_front().expect("the queue was not empty");
        hub.queue_bytes -= prompt.size();
        release(&self.budget.queue, prompt.size());
        hub.generation += 1;
        if let Some(admission) = prompt.admission.as_mut() {
            admission.generation = hub.generation;
        }
        hub.current = prompt.admission.clone();
        hub.stop = Some(Arc::default());
        Next::Run(prompt, permit)
    }

    /// Gives a session made at start-up what a gateway before this one left: its last
    /// sequence and generation, the turns it left `unknown` and the prompts it left waiting, in
    /// order. True when prompts wait, for a runner to take (the session is busy for it).
    pub(super) fn recover(
        &self,
        admitted: u64,
        generation: u64,
        unknown: Vec<Admission>,
        queue: VecDeque<Queued>,
    ) -> bool {
        let mut hub = self.hub();
        let bytes = queue.iter().map(Queued::size).sum();
        self.budget.queue.fetch_add(bytes, Ordering::AcqRel);
        hub.queue_bytes = bytes;
        hub.admitted = admitted;
        hub.generation = generation;
        hub.unknown = unknown;
        hub.busy = !queue.is_empty();
        hub.between_turns = hub.busy;
        hub.queue = queue;
        hub.busy
    }

    /// Marks the idle session busy with nothing queued, so a change to its saved rows can run
    /// with no turn's save between its check and its write; false whilst a turn runs or a
    /// prompt waits. Prompts sent during the hold queue as behind a turn.
    #[allow(dead_code, reason = "for session.undo and session.compress")]
    pub(super) fn try_hold(&self) -> bool {
        let mut hub = self.hub();
        if hub.busy || !hub.queue.is_empty() {
            return false;
        }
        hub.busy = true;
        hub.between_turns = true;
        true
    }

    /// Ends a hold: true when prompts queued during it wait for a runner (the session stays
    /// busy for it), else the session is idle again.
    #[allow(dead_code, reason = "for session.undo and session.compress")]
    pub(super) fn release_hold(&self) -> bool {
        let mut hub = self.hub();
        if hub.queue.is_empty() {
            hub.busy = false;
            hub.between_turns = false;
            return false;
        }
        true
    }

    /// Marks the running turn finished, just before its end event, so a snapshot taken
    /// before the runner starts the next prompt says no turn runs.
    pub(super) fn end_turn(&self) {
        let mut hub = self.hub();
        hub.clear_current();
        hub.stop = None;
        hub.between_turns = hub.busy;
    }

    /// The running turn's stop signal, which [`LiveSession::interrupt`] wakes. A turn that has
    /// ended has none to wake: this one is never woken.
    pub(super) fn stop_signal(&self) -> Arc<Notify> {
        self.hub().stop.clone().unwrap_or_default()
    }

    /// Stops the turn running now, or the one just taken for a runner that has not started
    /// it, and does nothing when none runs. The stop stays pending until the turn takes it,
    /// whatever it is doing, so it cannot miss one that is between awaits.
    pub(super) fn interrupt(&self) {
        if let Some(stop) = &self.hub().stop {
            stop.notify_one();
        }
    }

    /// Leaves the session idle and drops its waiting prompts, for a turn task that ends
    /// without draining them (a panic, or the runtime shutting down).
    pub(super) fn abandon(&self) {
        let mut hub = self.hub();
        hub.busy = false;
        hub.between_turns = false;
        hub.clear_current();
        hub.stop = None;
        hub.queue.clear();
        release(&self.budget.queue, hub.queue_bytes);
        hub.queue_bytes = 0;
    }
}

/// Whether `staged` and one more image of `bytes` stay within the staging limits.
fn fits(staged: &[StagedImage], bytes: usize) -> bool {
    let held: usize = staged.iter().map(|image| image.bytes).sum();
    staged.len() < MAX_STAGED_IMAGES && held.saturating_add(bytes) <= MAX_STAGED_BYTES
}

impl Hub {
    /// Drops the whole log, so a replay from before now reports `truncated`.
    fn clear_log(&mut self, budget: &Budget) {
        release(&budget.log, self.log_bytes);
        self.log.clear();
        self.log_bytes = 0;
        self.evicted_through = self.seq;
    }

    fn clear_current(&mut self) {
        self.current = None;
        self.streamed = String::new();
        self.units = 0;
    }

    /// See [`LiveSession::pending`]. Include the visible prefix only on a
    /// matching resume, never in unrelated snapshots or every session.info.
    fn pending(&self, session_id: &str, running: bool, input_id: Option<&str>) -> Vec<Value> {
        let unknown = self.unknown.iter().map(|a| a.row(session_id, "unknown"));
        let current = self.current.iter().filter(|_| running && self.busy);
        let started = current.map(|admission| {
            let mut row = admission.row(session_id, "started");
            if input_id.is_some() && input_id == admission.input_id.as_deref() {
                // Match the native desktop's MAX_MESSAGE_BYTES.
                let end = self.streamed.floor_char_boundary(512 * 1024);
                row["streamed_text"] = self.streamed[..end].into();
                if end < self.streamed.len() {
                    row["streamed_truncated"] = true.into();
                }
            }
            row
        });
        let queued = self
            .queue
            .iter()
            .filter_map(|prompt| prompt.admission.as_ref())
            .map(|admission| admission.row(session_id, "queued"));
        unknown.chain(started).chain(queued).collect()
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        // A grant made in this session cannot outlive it: retiring first refuses a call still
        // being decided, then its pending request and grant go.
        self.approvals.retire();
        gateway_approval::clear(&self.approval_key);
        let hub = self.hub.get_mut().unwrap_or_else(|e| e.into_inner());
        release(&self.budget.log, hub.log_bytes);
        release(&self.budget.queue, hub.queue_bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::sync::mpsc;

    fn session() -> Arc<LiveSession> {
        LiveSession::new(Arc::default())
    }

    /// Records nothing.
    fn ok(_: &Queued, _: u64, _: Option<u64>) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn every_subscriber_gets_each_event_in_order_and_a_closed_one_drops_out() {
        let live = session();
        let (a, mut a_rx) = mpsc::unbounded_channel();
        let (b, b_rx) = mpsc::unbounded_channel();
        live.subscribe(1, &a);
        live.subscribe(2, &b);
        live.subscribe(1, &a);
        live.publish(json!({"type": "x"}), None);
        drop(b_rx);
        live.publish(json!({"type": "y"}), None);
        let seqs: Vec<u64> = std::iter::from_fn(|| a_rx.try_recv().ok())
            .map(|out| {
                serde_json::from_str::<Value>(&out.text).unwrap()["params"]["seq"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert_eq!(seqs, [1, 2]);
        assert_eq!(live.hub().subscribers.len(), 1);
    }

    #[test]
    fn the_log_keeps_the_last_events_and_reports_what_it_dropped() {
        let live = session();
        for n in 0..LOG_EVENTS + 3 {
            live.publish(json!({"n": n}), None);
        }
        let all = live.events_since(0);
        assert!(all.truncated);
        assert_eq!(all.events.len(), LOG_EVENTS);
        assert_eq!(all.events[0]["seq"], 4);
        assert_eq!(all.latest_seq, (LOG_EVENTS + 3) as u64);
        let recent = live.events_since(3);
        assert!(!recent.truncated);
        assert_eq!(recent.events.len(), LOG_EVENTS);
        let none = live.events_since(all.latest_seq);
        assert!(none.events.is_empty() && !none.truncated);
    }

    #[test]
    fn an_event_past_the_gateways_log_budget_is_sent_but_not_kept() {
        let budget = Arc::new(Budget::default());
        budget.log.store(PROCESS_LOG_BYTES, Ordering::Release);
        let live = LiveSession::new(Arc::clone(&budget));
        let (tx, mut rx) = mpsc::unbounded_channel();
        live.subscribe(1, &tx);
        live.publish(json!({"type": "x"}), None);
        assert!(rx.try_recv().is_ok());
        let replay = live.events_since(0);
        assert!(replay.events.is_empty() && replay.truncated);
        assert_eq!(budget.log.load(Ordering::Acquire), PROCESS_LOG_BYTES);
    }

    /// A session short of the gateway's log budget takes it from the idle session whose log
    /// was written longest ago, which then reports its replay as truncated; a session with a
    /// running turn keeps its log.
    #[test]
    fn a_session_short_of_the_log_budget_takes_it_from_the_least_recent_idle_session() {
        let budget = Arc::new(Budget::default());
        let old = LiveSession::new(Arc::clone(&budget));
        let running = LiveSession::new(Arc::clone(&budget));
        let new = LiveSession::new(Arc::clone(&budget));
        running.publish(json!({"n": 1}), None);
        old.publish(json!({"n": 2}), None);
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        assert!(matches!(
            running.admit(
                || Arc::clone(&slots).try_acquire_owned().ok(),
                prompt("a"),
                ok
            ),
            Ok(Admitted::Start { .. })
        ));
        let held = budget.log.load(Ordering::Acquire);
        budget
            .log
            .fetch_add(PROCESS_LOG_BYTES - held, Ordering::AcqRel);

        new.publish(json!({"n": 3}), None);
        let kept = new.events_since(0);
        assert_eq!((kept.events.len(), kept.truncated), (1, false));
        let taken = old.events_since(0);
        assert!(taken.events.is_empty() && taken.truncated);
        assert_eq!(running.events_since(0).events.len(), 1);
        assert_eq!(budget.log.load(Ordering::Acquire), PROCESS_LOG_BYTES);
    }

    /// A turn's slot rides only on the copy of its last event for the connection that
    /// prompted it, so a viewer that stops reading holds no slot.
    #[test]
    fn a_turns_slot_rides_only_on_the_prompting_connections_copy() {
        let live = session();
        let (owner, mut owner_rx) = mpsc::unbounded_channel();
        let (viewer, mut viewer_rx) = mpsc::unbounded_channel();
        live.subscribe(1, &owner);
        live.subscribe(2, &viewer);
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = Arc::new(Arc::clone(&slots).try_acquire_owned().unwrap());
        live.publish(json!({"type": "message.complete"}), Some((1, slot)));
        assert_eq!(slots.available_permits(), 0);
        drop(owner_rx.try_recv().unwrap());
        assert_eq!(slots.available_permits(), 1, "the viewer's copy holds it");
        assert!(viewer_rx.try_recv().is_ok());

        // With the prompting connection gone, no copy holds it.
        live.unsubscribe(1);
        let slot = Arc::new(Arc::clone(&slots).try_acquire_owned().unwrap());
        live.publish(json!({"type": "message.complete"}), Some((1, slot)));
        assert_eq!(slots.available_permits(), 1);
        assert!(viewer_rx.try_recv().is_ok());
    }

    fn image(bytes: usize) -> StagedImage {
        StagedImage {
            path: std::path::PathBuf::from("staged.png"),
            mime: "image/png",
            bytes,
        }
    }

    #[test]
    fn a_session_stages_at_most_16_images_and_64_mib() {
        let live = session();
        for n in 1..=MAX_STAGED_IMAGES {
            assert_eq!(live.stage_image(image(1)).ok(), Some(n));
        }
        assert!(!live.has_room_for_image(0));
        assert!(live.stage_image(image(1)).is_err(), "a 17th image");

        let live = session();
        assert!(live.stage_image(image(MAX_STAGED_BYTES - 1)).is_ok());
        assert!(live.has_room_for_image(1));
        assert!(live.stage_image(image(2)).is_err(), "a byte over 64 MiB");
        assert_eq!(live.stage_image(image(1)).ok(), Some(2));
    }

    #[test]
    fn dropping_a_session_returns_its_bytes() {
        let budget = Arc::new(Budget::default());
        let live = LiveSession::new(Arc::clone(&budget));
        live.publish(json!({"type": "x"}), None);
        assert!(budget.log.load(Ordering::Acquire) > 0);
        drop(live);
        assert_eq!(budget.log.load(Ordering::Acquire), 0);
    }

    fn prompt(text: &str) -> Queued {
        Queued {
            owner: 0,
            allow_workspace_instructions: false,
            text: text.into(),
            images: Vec::new(),
            admission: None,
            receipt: String::new(),
            turn_config: Box::default(),
        }
    }

    #[test]
    fn prompts_queue_behind_the_running_turn_in_order_up_to_the_limit() {
        let live = session();
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = || Arc::clone(&slots).try_acquire_owned().ok();
        assert!(matches!(
            live.admit(slot, prompt("a"), ok),
            Ok(Admitted::Start {
                generation: 1,
                sequence: 1,
                ..
            })
        ));
        for n in 0..QUEUE_PROMPTS {
            let text = format!("q{n}");
            assert!(matches!(
                live.admit(|| None, prompt(&text), ok),
                Ok(Admitted::Queued { sequence }) if sequence == n as u64 + 2
            ));
        }
        assert!(matches!(
            live.admit(|| None, prompt("over"), ok).map_err(|b| *b),
            Err((Refused::QueueFull, _))
        ));
        assert!(matches!(live.next(&mut None), Next::Wait));
        assert_eq!(live.state().2, 1, "no generation before a slot");
        assert!(
            !live.state().0,
            "no turn runs whilst the next waits for a slot"
        );
        let freed = Arc::new(tokio::sync::Semaphore::new(1));
        let mut slot = Arc::clone(&freed).try_acquire_owned().ok();
        assert!(matches!(
            live.next(&mut slot),
            Next::Run(ref first, _) if first.text == "q0"
        ));
        assert_eq!(live.state().2, 2);
        assert!(live.state().0, "the next turn runs once it has a slot");
        loop {
            let mut slot = Arc::clone(&freed).try_acquire_owned().ok();
            if matches!(live.next(&mut slot), Next::Idle) {
                break;
            }
        }
        assert!(!live.state().0);
        assert_eq!(live.budget.queue.load(Ordering::Acquire), 0);
    }

    #[test]
    fn an_idle_session_without_a_free_slot_refuses_and_stays_idle() {
        let live = session();
        assert!(matches!(
            live.admit(|| None, prompt("a"), ok).map_err(|b| *b),
            Err((Refused::NoSlot, _))
        ));
        assert_eq!(live.state(), (false, 0, 0));
    }

    #[test]
    fn a_hold_waits_for_an_idle_session_and_queues_prompts_until_it_ends() {
        let live = session();
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = || Arc::clone(&slots).try_acquire_owned().ok();
        assert!(matches!(
            live.admit(slot, prompt("a"), ok),
            Ok(Admitted::Start { .. })
        ));
        assert!(!live.try_hold(), "a turn runs");
        assert!(matches!(live.next(&mut None), Next::Idle));
        assert!(live.try_hold());
        assert!(!live.state().0, "no turn runs during a hold");
        assert!(!live.try_hold(), "already held");
        assert!(matches!(
            live.admit(slot, prompt("b"), ok),
            Ok(Admitted::Queued { .. })
        ));
        assert!(live.release_hold(), "a prompt waits for a runner");
        let mut given = slot();
        assert!(matches!(live.next(&mut given), Next::Run(..)));
        assert!(live.state().0, "the queued prompt runs once the hold ends");
        assert!(matches!(live.next(&mut None), Next::Idle));
        assert!(live.try_hold());
        assert!(!live.release_hold(), "nothing waits");
        assert!(!live.state().0);
    }

    #[test]
    fn abandoning_drops_the_queue_and_its_bytes() {
        let live = session();
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let _ = live.admit(
            || Arc::clone(&slots).try_acquire_owned().ok(),
            prompt("a"),
            ok,
        );
        let _ = live.admit(|| None, prompt("waiting"), ok);
        live.abandon();
        assert!(!live.state().0);
        assert!(matches!(live.next(&mut None), Next::Idle));
        assert_eq!(live.budget.queue.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_runner_abandoned_whilst_its_next_prompt_waits_for_a_slot_leaves_the_session_idle() {
        let live = session();
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let _ = live.admit(
            || Arc::clone(&slots).try_acquire_owned().ok(),
            prompt("a"),
            ok,
        );
        let _ = live.admit(|| None, prompt("waiting"), ok);
        assert!(matches!(live.next(&mut None), Next::Wait));
        live.abandon();
        assert_eq!(live.status("s"), ((false, 0, 1), Vec::new()));
        assert!(matches!(
            live.admit(
                || Arc::clone(&slots).try_acquire_owned().ok(),
                prompt("b"),
                ok
            ),
            Ok(Admitted::Start { .. })
        ));
    }

    #[test]
    fn a_finished_turn_is_not_running_before_its_runner_takes_the_next_prompt() {
        let live = session();
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let _ = live.admit(
            || Arc::clone(&slots).try_acquire_owned().ok(),
            prompt("a"),
            ok,
        );
        let _ = live.admit(|| None, prompt("b"), ok);
        assert!(live.state().0);
        live.end_turn();
        assert!(!live.state().0, "the turn has ended");
        let mut slot = Arc::clone(&slots).try_acquire_owned().ok();
        assert!(matches!(live.next(&mut slot), Next::Run(..)));
        assert!(live.state().0, "the next turn runs");
    }

    #[test]
    fn only_a_completed_reply_for_the_requested_admission_can_be_recovered() {
        let live = session();
        let publish = |kind: &str, id: &str, status: &str, text: &str| {
            live.publish(
                json!({"type": kind, "admission_id": id, "payload": {"status": status, "text": text}}),
                None,
            );
        };
        publish("message.complete", "a", "complete", "first");
        publish("message.complete", "b", "complete", "second");
        publish("message.complete", "a", "failed", "failure");
        publish("message.delta", "a", "complete", "fragment");
        assert_eq!(live.unsaved_reply("a"), Some(json!("first")));
        assert_eq!(live.unsaved_reply("b"), Some(json!("second")));
        assert_eq!(live.unsaved_reply("missing"), None);
        for _ in 0..LOG_EVENTS {
            live.publish(json!({"type":"session.info"}), None);
        }
        assert_eq!(live.unsaved_reply("a"), None);
    }

    fn session_with_two_submissions() -> (Arc<LiveSession>, Arc<tokio::sync::Semaphore>) {
        let chat = crate::chat::Chat::new(hermes_config::GatewayConfig::default());
        let live = session();
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = || Arc::clone(&slots).try_acquire_owned().ok();
        live.publish(json!({"type": "message.complete"}), None);
        for id in ["first", "next"] {
            let mut queued = prompt(id);
            queued.admission = Some(Box::new(Admission::new(
                &chat,
                id.into(),
                Some(id.into()),
                id.into(),
            )));
            assert!(live.admit(slot, queued, ok).is_ok());
        }
        (live, slots)
    }

    #[test]
    fn a_resume_keeps_only_its_own_stream_even_after_event_eviction() {
        let (live, slots) = session_with_two_submissions();
        let delta = |text: &str| {
            live.publish(
                json!({"type":"message.delta","payload":{"text":text}}),
                None,
            );
        };
        delta("💡");
        for _ in 0..LOG_EVENTS {
            delta("a");
        }
        let replay = live.events_since(1);
        assert!(replay.truncated);
        assert_eq!(replay.events[0]["payload"]["offset"], 2);
        let ((_, seq, _), pending) = live.resume_status("s", Some("first"));
        assert_eq!(seq, replay.latest_seq);
        assert_eq!(
            pending[0]["streamed_text"],
            format!("💡{}", "a".repeat(LOG_EVENTS))
        );
        assert!(pending[1].get("streamed_text").is_none());
        assert!(live.pending("s", true)[0].get("streamed_text").is_none());
        assert!(live.resume_status("s", Some("next")).1[0]
            .get("streamed_text")
            .is_none());
        delta(&"a".repeat(512 * 1024 - LOG_EVENTS - 5));
        delta("💡");
        let (_, pending) = live.resume_status("s", Some("first"));
        assert_eq!(
            pending[0]["streamed_text"].as_str().unwrap().len(),
            512 * 1024 - 1
        );
        assert_eq!(pending[0]["streamed_truncated"], true);
        live.end_turn();
        live.publish(json!({"type": "message.complete"}), None);
        let mut slot = slots.try_acquire_owned().ok();
        assert!(matches!(live.next(&mut slot), Next::Run(..)));
        let (_, pending) = live.resume_status("s", Some("next"));
        assert_eq!(pending[0]["admission_id"], "next");
        assert_eq!(pending[0]["streamed_text"], "");
        delta("new");
        assert_eq!(
            live.events_since(live.state().1 - 1).events[0]["payload"]["offset"],
            0
        );
        live.abandon();
        assert!(live.streamed_text().is_empty());
    }

    #[test]
    fn record_model_switch_updates_queued_prompt_settings_revision() {
        let live = session();
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let _ = live.admit(
            || Arc::clone(&slots).try_acquire_owned().ok(),
            prompt("running"),
            ok,
        );
        let _ = live.admit(|| None, prompt("queued"), ok);
        live.choose_model("openai:gpt-5.4".into(), |_| Ok(Some(7)))
            .unwrap();
        live.end_turn();
        let mut slot = Arc::clone(&slots).try_acquire_owned().ok();
        assert!(matches!(
            live.next(&mut slot),
            Next::Run(queued, _)
                if queued.turn_config.model.as_deref() == Some("openai:gpt-5.4")
                    && queued.turn_config.settings_revision == 7
        ));
    }

    #[test]
    fn reclaim_clears_multiple_idle_sessions_until_enough_bytes_are_free() {
        let budget = Arc::new(Budget::default());
        let first = LiveSession::new(Arc::clone(&budget));
        let second = LiveSession::new(Arc::clone(&budget));
        let third = LiveSession::new(Arc::clone(&budget));
        first.publish(json!({"a": 1}), None);
        second.publish(json!({"b": 2}), None);
        let held = budget.log.load(Ordering::Acquire);
        budget
            .log
            .fetch_add(PROCESS_LOG_BYTES - held, Ordering::AcqRel);
        // Bigger than either single idle log, so reclaim must clear both.
        let big = "x".repeat(40);
        third.publish(json!({"c": big}), None);
        assert!(first.events_since(0).truncated);
        assert!(second.events_since(0).truncated);
    }
}
