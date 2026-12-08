//! Chat for Hermes Desktop: `session.create`, `file.attach`, `prompt.submit` and the reply
//! streamed back as `message.start`, `message.delta` and `message.complete` events, saved to
//! the sessions database the CLI uses.
//!
//! Turns run the configured model with the gateway's tools for the `desktop` platform's
//! toolsets ([`tools`]): the terminal holds a command that needs confirmation (only one matching
//! the approval patterns does) for the session's approval, and each call is reported with
//! `tool.start` and `tool.complete`. Besides what its
//! tools write, a request writes only an attachment under `<working folder>/.hermes/attachments`
//! and an image (`image.attach_bytes`) under `<home>/images`, which the next prompt sends the
//! model. The agent expands a prompt's `@file:` references, confined to the working folder, so
//! the model reads an attachment's text. Answering an approval comes with a later change.
//!
//! Every connection that creates, resumes or prompts a session gets its events (see
//! [`session`]); a prompt sent during a turn waits for it.
//!
//! Methods are looked up in [`AREAS`]: each area is a module with a `METHODS` table of names
//! and [`Handler`]s, and a canonical connection looks in `canonical::METHODS` first.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use hermes_agent::{AgentLoop, InterruptController, SessionPersistence};
use hermes_config::GatewayConfig;
use hermes_core::{AgentResult, Message, MessageRole, StreamChunk, ToolSchema};
use hermes_tools::gateway_approval;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::attach::{ImageError, StagedImage, MAX_IMAGE_BYTES};

mod admissions;
pub use admissions::forget as forget_admissions;
pub use admissions::is_store_file as is_admissions_file;
#[cfg(test)]
mod admissions_order_tests;
#[cfg(test)]
mod admissions_restart_tests;
#[cfg(test)]
mod admissions_tests;
mod canonical;
mod history;
mod host;
mod images;
mod interrupt;
#[cfg(test)]
mod interrupt_tests;
mod model;
mod oneshot;
pub(crate) mod profiles;
mod relay;
mod session;
mod session_list;
mod setup_status;
mod slash;
mod tools;
#[cfg(test)]
mod tools_approval_tests;
#[cfg(test)]
mod tools_offered_tests;
#[cfg(test)]
mod tools_tests;
mod verify_key;
#[cfg(test)]
mod verify_key_tests;
use admissions::{Admissions, Row};
use canonical::{Admission, STORAGE_UNAVAILABLE};
pub(crate) use session::LiveSession;
use session::{Admitted, Budget, Next, Queued, Refused, MAX_STAGED_BYTES, MAX_STAGED_IMAGES};

/// Marks a message whose content is a JSON array of text and image parts, which the agent's
/// providers send as such (`ACP_MULTIMODAL_PREFIX` in hermes-agent).
const PARTS_PREFIX: &str = "__hermes_acp_parts_json__:";

/// Frames for one connection's socket.
pub(crate) type Outbox = UnboundedSender<Outgoing>;

/// A frame for the connection to write and when it was queued. A turn's last event carries
/// the turn's slot on the copy for the connection that prompted the turn, so the slot frees
/// once that copy is written, or dropped with a closed connection. Other connections' copies
/// carry none: a viewer that stops reading holds no slot, and its write deadline closes it.
pub(crate) struct Outgoing {
    pub(crate) text: Arc<str>,
    pub(crate) queued: Instant,
    _slot: Option<Arc<OwnedSemaphorePermit>>,
}

impl Outgoing {
    pub(crate) fn shared(
        text: Arc<str>,
        queued: Instant,
        slot: Option<Arc<OwnedSemaphorePermit>>,
    ) -> Self {
        Self {
            text,
            queued,
            _slot: slot,
        }
    }
}

impl From<Value> for Outgoing {
    fn from(frame: Value) -> Self {
        Self::shared(frame.to_string().into(), Instant::now(), None)
    }
}

/// Where a connection's client is, for the methods that serve only clients on this machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Not known to be on this machine. A connection has it until its listener says otherwise,
    /// so a listener that does not say gets the most restricted.
    #[default]
    Remote,
    /// A browser session of the Webapp.
    Webapp,
    /// This machine's desktop or terminal UI: the loopback token socket or local mode's ticket
    /// socket (`upgrade` in lib.rs).
    Local,
}

/// One WebSocket connection.
#[derive(Clone)]
pub(crate) struct Conn {
    /// Unique within the process.
    pub(crate) id: u64,
    pub(crate) outbox: Outbox,
    /// Speaks the canonical wire ([`crate::CANONICAL_PROTOCOL`]).
    pub(crate) canonical: bool,
    /// Where its client is; check it before serving a client that must be on this machine.
    #[allow(
        dead_code,
        reason = "read by the methods that serve only local clients"
    )]
    pub(crate) origin: Origin,
    /// May act on the host (`chat/host.rs`): set only in `upgrade` (lib.rs), for a local-mode
    /// ticket connection, which a native channel issues. Off by default.
    pub(crate) host_input: bool,
    /// May name a host path for the gateway to read (`image.attach`): set only in `upgrade`
    /// (lib.rs), for a connection with `host_input`, or a local token connection to a gateway
    /// its client launched privately ([`Chat::with_private_launch`]). Off by default.
    pub(crate) host_read: bool,
}

impl Conn {
    /// A connection with [`Origin::Remote`] until its listener sets `origin`.
    pub(crate) fn new(id: u64, outbox: Outbox, canonical: bool) -> Self {
        Self {
            id,
            outbox,
            canonical,
            origin: Origin::default(),
            host_input: false,
            host_read: false,
        }
    }
}

/// One request as a handler gets it. Absent params arrive as an empty map.
pub(crate) struct Request {
    pub(crate) chat: Arc<Chat>,
    pub(crate) conn: Conn,
    pub(crate) params: Map<String, Value>,
}

/// A method's result, ready now or later.
pub(crate) type Reply = Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send>>;

/// Runs one method. A handler may wait (for a turn, a slot or an answer from the client):
/// meanwhile its connection goes on writing events and answering other requests, so replies
/// can come out of order, and up to 16 of a connection's frames wait at once (`serve_socket`
/// in lib.rs). Past that, a handler that would wait is dropped before its first wait and its
/// request answered busy, so a method that answers a waiting handler (an approval's answer)
/// must answer at once. A handler that changes state does so before it returns, or makes no
/// change before its first wait (a task it spawns counts as a change, as it outlives the
/// handler), so a request answered busy has changed nothing. A waiting
/// handler is dropped at its await if the connection closes, so it must leave shared state
/// whole at each await: change state under a lock rather than across an await, or hold a
/// guard that undoes the change when dropped.
///
/// Each method name is registered once across [`AREAS`]; `canonical::METHODS` overrides an
/// area's name only where its test lists it (`each_method_is_registered_once`).
pub(crate) type Handler = fn(Request) -> Reply;

/// A reply that is ready now.
pub(crate) fn ready(result: Result<Value, RpcError>) -> Reply {
    Box::pin(std::future::ready(result))
}

/// Every area's methods; a new area adds its table here.
const AREAS: &[&[(&str, Handler)]] = &[
    METHODS,
    history::METHODS,
    images::METHODS,
    interrupt::METHODS,
    model::METHODS,
    oneshot::METHODS,
    profiles::METHODS,
    relay::METHODS,
    slash::METHODS,
    host::METHODS,
    session_list::METHODS,
    setup_status::METHODS,
    verify_key::METHODS,
    crate::config_get::METHODS,
];

/// The methods served on both wires.
const METHODS: &[(&str, Handler)] = &[
    ("setup.runtime_check", |r| ready(Ok(r.chat.runtime_check()))),
    ("wake.status", |_| ready(Ok(wake_status()))),
    ("session.create", |r| ready(Ok(r.chat.create(&r.conn)))),
    ("file.attach", |r| ready(r.chat.attach(&r.params))),
    ("image.attach_bytes", |r| {
        ready(r.chat.attach_image(&r.params))
    }),
    ("prompt.submit", |r| {
        ready(r.chat.submit(&r.params, &r.conn))
    }),
    ("session.events.since", |r| ready(events_since(&r))),
];

/// `session.events.since`: a session's events after `last_seen`, from its log of recent events
/// (upstream tui_gateway/methods_session.py); `truncated` when some were dropped, so the client
/// refetches the transcript. An unknown session has none.
fn events_since(req: &Request) -> Result<Value, RpcError> {
    let id = match req.params.get("session_id") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(id)) => id.clone(),
        Some(_) => return Err((INVALID_PARAMS, "session_id must be a string".into())),
    };
    let last_seen = match req.params.get("last_seen") {
        None | Some(Value::Null) => 0,
        // A negative watermark asks for every event, as upstream's `seq > last_seen` does.
        Some(Value::Number(n)) if n.is_u64() || n.is_i64() => n.as_u64().unwrap_or(0),
        Some(_) => {
            return Err((
                BAD_LAST_SEEN,
                "invalid params: last_seen must be an integer".into(),
            ))
        }
    };
    let session = req.chat.lock_sessions().get(&id).cloned();
    let session::Replay {
        events,
        latest_seq,
        truncated,
    } = match session {
        Some(session) => session.events_since(last_seen),
        None => session::Replay {
            events: Vec::new(),
            latest_seq: 0,
            truncated: false,
        },
    };
    Ok(json!({
        "count": events.len(),
        "events": events,
        "latest_seq": latest_seq,
        "truncated": truncated,
        "epoch": req.chat.replay_epoch(),
        "open_requests": [],
    }))
}

/// A JSON-RPC error: code and message.
pub(crate) type RpcError = (i64, String);

pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
// Upstream's gateway codes (tui_gateway): 4000 invalid params, 4001 unknown session,
// 4009 a turn already running, 4012 no text, 4090 no free turn slot.
const INVALID_PARAMS: i64 = 4000;
const SESSION_NOT_FOUND: i64 = 4001;
const SESSION_BUSY: i64 = 4009;
const TEXT_REQUIRED: i64 = 4012;
const NO_TURN_SLOT: i64 = 4090;
/// JSON-RPC's invalid params, which upstream gives a `last_seen` that is not an integer.
const BAD_LAST_SEEN: i64 = -32602;
// 4015 no attachment given, 5028 the attachment could not be staged.
const ATTACHMENT_REQUIRED: i64 = 4015;
const ATTACH_FAILED: i64 = 5028;
// `image.attach_bytes` refusals, as upstream numbers them.
const IMAGE_UNSUPPORTED: i64 = 4016;
const IMAGE_INVALID: i64 = 4017;
const IMAGE_TOO_LARGE: i64 = 4018;
const IMAGE_WRITE_FAILED: i64 = 5027;

/// Most turns running or with their last event not yet written to the connection that
/// prompted them, across the gateway; it bounds the replies held for those connections.
const MAX_TURNS: usize = 8;

/// How long a frame may wait, from being queued until it is written, before the connection
/// closes. A turn's events are all queued by its end, so its slot frees within this time of
/// the turn's end however slowly the client reads.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest session id a request may name.
const MAX_SESSION_ID: usize = 128;

/// Most `session.create` request ids remembered, so a retried create gets its session back.
const CREATE_RECORDS: usize = 1024;

/// The owner of a prompt recovered at start-up: no connection sent it to this process.
const NO_CONNECTION: u64 = u64::MAX;

/// The model, the sessions database and the live sessions.
pub struct Chat {
    config: GatewayConfig,
    home: PathBuf,
    // shortcut: sessions live until the gateway exits (a few hundred bytes each plus their
    // event logs, which the budget bounds; created only by a token holder); dropping idle ones
    // comes with session close.
    sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
    /// Canonical `session.create` request ids and the sessions they made, oldest first.
    created: Mutex<VecDeque<(String, String)>>,
    budget: Arc<Budget>,
    /// Held for each write to the sessions database (see [`Chat::write_store`]).
    writes: Arc<Mutex<()>>,
    turns: Arc<Semaphore>,
    write_timeout: Duration,
    /// Started as the private child of its local client ([`Chat::with_private_launch`]).
    private_launch: bool,
    replay_epoch: Arc<str>,
    /// Key variables changed since start-up (`model.save_key`, `model.disconnect`,
    /// `reload.env`).
    keys: model::Keys,
    /// Where prompts are recorded, once this gateway owns its home's ([`Chat::claim_admissions`]).
    admissions: OnceLock<Arc<Admissions>>,
    /// The tools turns are offered, built when first needed.
    tools: OnceLock<tools::GatewayTools>,
}

/// The reply streamed so far and its length in UTF-16 units, the desktop's offsets.
#[derive(Default)]
struct Streamed {
    text: String,
    units: usize,
}

/// A prompt taken for a session: its turn started, or it waits behind the running turn.
enum Taken {
    Started { generation: u64, sequence: u64 },
    Queued { sequence: u64 },
}

/// Leaves a session idle, dropping its waiting prompts, if its turn task ends before it has
/// run them all (a panic, or the runtime shutting down).
struct DrainGuard(Option<Arc<LiveSession>>);

/// Keeps a session from starting turns whilst it lives ([`Chat::hold`]); dropping it starts
/// the prompts sent meanwhile.
#[allow(dead_code, reason = "for session.undo and session.compress")]
pub(super) struct HoldGuard {
    chat: Arc<Chat>,
    id: String,
    session: Arc<LiveSession>,
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        if !self.session.release_hold() {
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            self.chat.drain(&self.id, Arc::clone(&self.session), None);
        } else {
            // No runtime to run them on: drop them rather than leave the session busy.
            self.session.abandon();
        }
    }
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.abandon();
        }
    }
}

impl Chat {
    /// The skills this gateway's profile offers: `<home>/skills`, the folder the tool-running
    /// turns read too (`hermes_tools::register_builtins::skills_root` once that lands, which
    /// this then calls).
    pub(crate) fn skills_root(&self) -> PathBuf {
        self.home.join("skills")
    }

    /// Chat with `config`'s model; sessions are saved under `config`'s home.
    pub fn new(config: GatewayConfig) -> Self {
        let home = config
            .home_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(hermes_config::hermes_home);
        Self {
            config,
            sessions: Mutex::default(),
            created: Mutex::default(),
            budget: Arc::default(),
            writes: Arc::default(),
            turns: Arc::new(Semaphore::new(MAX_TURNS)),
            write_timeout: WRITE_TIMEOUT,
            private_launch: false,
            replay_epoch: uuid::Uuid::new_v4().simple().to_string().into(),
            keys: model::Keys::at_start_up(&home),
            home,
            admissions: OnceLock::new(),
            tools: OnceLock::new(),
        }
    }

    /// Identifies this process's event numbering (`gateway.ready`'s `replay_epoch`).
    pub(crate) fn replay_epoch(&self) -> &str {
        &self.replay_epoch
    }

    /// Records this home's prompts from now on, unless another gateway does, and runs the
    /// ones a gateway before this one left waiting (see [`admissions`]). A gateway that does
    /// not own the home, or cannot recover its store, keeps its prompts in memory only.
    pub(crate) fn claim_admissions(self: &Arc<Self>) {
        let store = match Admissions::claim(&self.home) {
            Ok(store) => Arc::new(store),
            Err(error) => {
                return tracing::warn!("desktop prompts are kept in memory only: {error}");
            }
        };
        // A store that cannot be recovered stays as it is, so a prompt sent now cannot be
        // recorded ahead of the ones it left waiting.
        let rows = match store.recover() {
            Ok(rows) => rows,
            Err(error) => {
                return tracing::warn!("prompts are kept in memory only, recovery failed: {error}");
            }
        };
        tidy(&store);
        let _ = self.admissions.set(store);
        self.requeue(rows);
    }

    /// Makes each session with recovered admissions live again, on the model its waiting
    /// prompts were recorded to run on, and starts a runner for each with prompts waiting.
    fn requeue(self: &Arc<Self>, rows: Vec<Row>) {
        let mut sessions: HashMap<String, Vec<Row>> = HashMap::new();
        for row in rows {
            sessions
                .entry(row.session_id.clone())
                .or_default()
                .push(row);
        }
        for (id, rows) in sessions {
            // `config.set model` keeps every waiting prompt's model the session's choice.
            let model = rows
                .iter()
                .rfind(|row| row.status == "queued")
                .and_then(|row| row.model.clone());
            let (mut admitted, mut generation) = (0, 0);
            let (mut unknown, mut queue) = (Vec::new(), VecDeque::new());
            for row in rows {
                admitted = admitted.max(row.sequence);
                generation = generation.max(row.highest);
                let admission = row.canonical.then(|| {
                    let mut admission = Admission::new(
                        self,
                        row.admission_id.clone(),
                        row.input_id,
                        row.text.clone(),
                    );
                    admission.sequence = row.sequence;
                    admission.generation = row.generation.unwrap_or_default();
                    admission
                });
                if row.status == "unknown" {
                    unknown.extend(admission);
                } else {
                    queue.push_back(Queued {
                        owner: NO_CONNECTION,
                        text: row.text,
                        images: row.images.unwrap_or_default(),
                        admission: admission.map(Box::new),
                        receipt: row.admission_id,
                    });
                }
            }
            let session = self.new_session();
            session.set_model(model);
            let waiting = session.recover(admitted, generation, unknown, queue);
            self.lock_sessions()
                .insert(id.clone(), Arc::clone(&session));
            if waiting {
                self.drain(&id, session, None);
            }
        }
    }

    fn new_session(&self) -> Arc<LiveSession> {
        LiveSession::new(Arc::clone(&self.budget))
    }

    /// Stops streaming to connection `id`, which has closed.
    pub(crate) fn disconnect(&self, id: u64) {
        let sessions: Vec<Arc<LiveSession>> = self.lock_sessions().values().cloned().collect();
        for session in sessions {
            session.unsubscribe(id);
        }
    }

    pub(crate) fn write_timeout(&self) -> Duration {
        self.write_timeout
    }

    /// How long a frame may wait, from being queued until it is written, before the
    /// connection closes (30 seconds unless set).
    pub fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = timeout;
        self
    }

    /// Marks this gateway as the private child of its local client: that client launched it
    /// with a token it alone holds, which the gateway never printed, on a loopback listener,
    /// and it stops when the client does. Only then may a token connection name host paths for
    /// the gateway to read (`Conn::host_read`). The caller decides from its own start-up facts,
    /// never from anything a client sends.
    pub fn with_private_launch(mut self) -> Self {
        self.private_launch = true;
        self
    }

    pub(crate) fn private_launch(&self) -> bool {
        self.private_launch
    }

    fn model(&self) -> Option<&str> {
        self.config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
    }

    /// Answers one JSON-RPC request on `conn`, whose `params` must be absent (null) or an
    /// object. A canonical connection checks the params and profile first, as upstream's
    /// session authority does; the legacy wire names an unknown method before bad params.
    pub(crate) fn call(self: &Arc<Self>, conn: &Conn, method: &str, params: Value) -> Reply {
        let params = match params {
            Value::Object(map) => Ok(map),
            Value::Null => Ok(Map::new()),
            _ => Err((INVALID_PARAMS, "params must be an object".to_string())),
        };
        if conn.canonical {
            let refused = match &params {
                Err(e) => Some(e.clone()),
                Ok(params) => canonical::refuse_profile(params),
            };
            if let Some(refused) = refused {
                return ready(Err(refused));
            }
        }
        let canonical = conn.canonical.then_some(canonical::METHODS);
        let handler = canonical
            .into_iter()
            .chain(AREAS.iter().copied())
            .flatten()
            .find(|(name, _)| *name == method);
        let Some((_, handler)) = handler else {
            return ready(Err((
                METHOD_NOT_FOUND,
                // Upstream's text (tui_gateway/contracts/registry.py), which the desktop
                // matches to tell a method this backend lacks from one that failed.
                format!("unknown method: {method} \u{2014} not available on this Hermes backend"),
            )));
        };
        match params {
            Ok(params) => handler(Request {
                chat: Arc::clone(self),
                conn: conn.clone(),
                params,
            }),
            Err(e) => ready(Err(e)),
        }
    }

    /// Whether a turn can reach a model: one is configured and its provider has a key, or
    /// needs none (a local endpoint). The desktop keeps its set-up screen up until this is ok.
    fn runtime_check(&self) -> Value {
        match self.readiness() {
            Ok((provider, model)) => json!({"ok": true, "provider": provider, "model": model}),
            Err(Unready::NoModel) => {
                json!({"ok": false, "error": "No model is configured: run `hermes model`."})
            }
            Err(Unready::KeyRemoved(error)) => json!({"ok": false, "error": error}),
            Err(Unready::NoKey(provider)) => json!({
                "ok": false,
                "error": format!("No API key for provider '{provider}'."),
                "provider": provider,
            }),
        }
    }

    /// The provider and model a turn would use, or why it cannot reach one yet.
    fn readiness(&self) -> Result<(String, String), Unready> {
        let model = self.model().ok_or(Unready::NoModel)?;
        let config = self.turn_config(model).map_err(Unready::KeyRemoved)?;
        let route = hermes_provider_runtime::provider_runtime_diagnostic(&config, model);
        if route.api_key_present || route.local_no_key_allowed {
            Ok((route.requested_provider, route.model))
        } else {
            Err(Unready::NoKey(route.requested_provider))
        }
    }

    fn create(&self, conn: &Conn) -> Value {
        let id = uuid::Uuid::new_v4().to_string();
        let session = self.new_session();
        session.subscribe(conn.id, &conn.outbox);
        self.lock_sessions().insert(id.clone(), session);
        json!({
            "session_id": id,
            "stored_session_id": id,
            "message_count": 0,
            "messages": [],
            "info": self.session_info(),
        })
    }

    /// A session's `info`: the model, the tools its turns are offered by toolset, no skills, and
    /// the working folder.
    fn session_info(&self) -> Value {
        let cwd = std::env::current_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default();
        let tools = tools::offered_by_toolset(self.gateway_tools(), &self.config);
        json!({"model": self.model().unwrap_or_default(), "tools": tools, "skills": {}, "cwd": cwd})
    }

    /// The tools turns are offered, built when first needed.
    fn gateway_tools(&self) -> &tools::GatewayTools {
        self.tools.get_or_init(|| tools::GatewayTools::new(self))
    }

    /// Stages a file the desktop sends as a `data_url` (upstream's reply shape). A `path`
    /// alone is refused: this backend reads no host path a client names.
    fn attach(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let Some(Value::String(id)) = params.get("session_id") else {
            return Err((INVALID_PARAMS, "session_id must be a string".into()));
        };
        let data_url = match params.get("data_url") {
            Some(Value::String(data_url)) if !data_url.trim().is_empty() => data_url,
            None | Some(Value::String(_)) => {
                return Err((ATTACHMENT_REQUIRED, "data_url required".into()));
            }
            Some(_) => return Err((INVALID_PARAMS, "data_url must be a string".into())),
        };
        let name = match params.get("name") {
            Some(Value::String(name)) => name.as_str(),
            None => "",
            Some(_) => return Err((INVALID_PARAMS, "name must be a string".into())),
        };
        if !self.lock_sessions().contains_key(id) {
            return Err((SESSION_NOT_FOUND, "session not found".into()));
        }
        // The agent resolves `@file:` against the process's working folder.
        let workspace = std::env::current_dir()
            .map_err(|e| (ATTACH_FAILED, format!("no working folder: {e}")))?;
        // Writing up to 256 MiB blocks; on the multi-threaded runtime `hermes serve` uses, the
        // other tasks on this thread, other connections' writes among them, move meanwhile.
        let stage = || crate::attach::stage(&workspace, name, data_url);
        let staged = match tokio::runtime::Handle::current().runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(stage),
            _ => stage(),
        }
        .map_err(|e| (ATTACH_FAILED, e))?;
        Ok(json!({
            "attached": true,
            "name": staged.name,
            "path": staged.path.display().to_string(),
            "ref_path": staged.ref_path,
            "ref_text": format!("@file:{}", staged.ref_path),
            "uploaded": true,
        }))
    }

    /// Stages an image the desktop sends as base64 (`content_base64`, or upstream's `data`
    /// alias) under `<home>/images` for the session's next prompt. The bytes decide the type;
    /// `filename` and `ext` are ignored, so no client name reaches the disk.
    fn attach_image(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let Some(Value::String(id)) = params.get("session_id") else {
            return Err((INVALID_PARAMS, "session_id must be a string".into()));
        };
        // As upstream, an absent, null or empty `content_base64` gives way to `data`.
        let mut payload = None;
        for key in ["content_base64", "data"] {
            match params.get(key) {
                Some(Value::String(text)) if !text.is_empty() => {
                    payload = Some(text);
                    break;
                }
                None | Some(Value::Null | Value::String(_)) => {}
                Some(_) => return Err((INVALID_PARAMS, format!("{key} must be a string"))),
            }
        }
        let Some(payload) = payload.filter(|text| !text.trim().is_empty()) else {
            return Err((ATTACHMENT_REQUIRED, "content_base64 required".into()));
        };
        let Some(session) = self.lock_sessions().get(id).cloned() else {
            return Err((SESSION_NOT_FOUND, "session not found".into()));
        };
        let full = || {
            (
                IMAGE_TOO_LARGE,
                format!(
                    "a session holds at most {MAX_STAGED_IMAGES} images ({MAX_STAGED_BYTES} bytes)"
                ),
            )
        };
        if !session.has_room_for_image(0) {
            return Err(full());
        }
        let images = self.home.join("images");
        let stage = || crate::attach::stage_image(&images, payload);
        let staged = match tokio::runtime::Handle::current().runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(stage),
            _ => stage(),
        }
        .map_err(|e| match e {
            ImageError::Invalid(message) => (IMAGE_INVALID, message),
            ImageError::TooLarge => (
                IMAGE_TOO_LARGE,
                format!("image larger than {MAX_IMAGE_BYTES} bytes"),
            ),
            ImageError::Unsupported => (
                IMAGE_UNSUPPORTED,
                "unsupported image: send PNG, JPEG, GIF, WebP or BMP".into(),
            ),
            ImageError::Write(message) => (IMAGE_WRITE_FAILED, message),
        })?;
        let name = staged
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut reply = json!({
            "attached": true,
            "name": name,
            "path": staged.path.display().to_string(),
            "bytes": staged.bytes,
            "remainder": "",
            "text": format!("[User attached image: {name}]"),
        });
        match session.stage_image(staged) {
            Ok(count) => reply["count"] = count.into(),
            Err(refused) => {
                let _ = std::fs::remove_file(&refused.path);
                return Err(full());
            }
        }
        Ok(reply)
    }

    fn submit(
        self: &Arc<Self>,
        params: &Map<String, Value>,
        conn: &Conn,
    ) -> Result<Value, RpcError> {
        // The desktop sends a submission id first and, on this refusal, the prompt without
        // one; upstream's `hermes serve` answers the same way, as it keeps no submission log.
        if params.contains_key("submission_id") {
            return Err((
                INVALID_PARAMS,
                "invalid params for prompt.submit: submission_id is not accepted by this backend"
                    .into(),
            ));
        }
        let (id, text) = turn_request(params)?;
        Ok(match self.start_turn(id, text, conn, None)? {
            Taken::Started { .. } => json!({"status": "streaming"}),
            Taken::Queued { .. } => json!({"status": "queued"}),
        })
    }

    /// Takes a prompt for session `id` and streams its turn's events to every connection on
    /// the session, `conn` included, stamped with `admission` on the canonical wire. An idle
    /// session starts the turn now; a busy one runs it after the turns before it (upstream's
    /// `queue` busy mode: our turns cannot be redirected).
    fn start_turn(
        self: &Arc<Self>,
        id: &str,
        text: String,
        conn: &Conn,
        admission: Option<Admission>,
    ) -> Result<Taken, RpcError> {
        let Some(session) = self.lock_sessions().get(id).cloned() else {
            return Err((SESSION_NOT_FOUND, "session not found".into()));
        };
        session.subscribe(conn.id, &conn.outbox);
        // The prompt takes every image staged so far; one staged after it waits for the next
        // prompt.
        let images = std::mem::take(&mut *session.images());
        let receipt = admission.as_ref().map_or_else(
            || uuid::Uuid::new_v4().simple().to_string(),
            |admission| admission.id.clone(),
        );
        let prompt = Queued {
            owner: conn.id,
            text,
            images,
            admission: admission.map(Box::new),
            receipt,
        };
        let slot = || Arc::clone(&self.turns).try_acquire_owned().ok();
        // Written under the session's lock, which `config.set model` takes to record its
        // choice: the model read here is the one the session has when the prompt is recorded.
        let record = |prompt: &Queued, sequence, generation| match self.admissions.get() {
            Some(store) => {
                store.insert(id, prompt, sequence, generation, session.model().as_deref())
            }
            None => Ok(()),
        };
        let (refused, prompt) = match blocking(|| session.admit(slot, prompt, record)) {
            Ok(Admitted::Start {
                generation,
                sequence,
                slot,
                prompt,
            }) => {
                self.drain(id, session, Some((prompt, slot)));
                return Ok(Taken::Started {
                    generation,
                    sequence,
                });
            }
            Ok(Admitted::Queued { sequence }) => return Ok(Taken::Queued { sequence }),
            Err(refusal) => refusal,
        };
        // Refused: the images wait for the next prompt again.
        session.images().splice(0..0, prompt.images);
        Err(match refused {
            Refused::NoSlot => (
                NO_TURN_SLOT,
                format!("{MAX_TURNS} turns are running; send again when one ends"),
            ),
            Refused::QueueFull => (
                SESSION_BUSY,
                "session busy: its queue of prompts is full; send again when a turn ends".into(),
            ),
            Refused::Store(error) => {
                // The store's message can name a path: it stays in the log.
                tracing::warn!("a desktop prompt was not recorded: {error}");
                (
                    STORAGE_UNAVAILABLE,
                    "storage_unavailable: the prompt was not recorded".into(),
                )
            }
        })
    }

    /// Runs `prompt` as session `id`'s turn holding `slot`, then each prompt that waits for
    /// the session, in order, each with a turn slot as one frees. This task is the session's
    /// only runner until its queue is empty.
    fn drain(
        self: &Arc<Self>,
        id: &str,
        session: Arc<LiveSession>,
        first: Option<(Queued, OwnedSemaphorePermit)>,
    ) {
        let chat = Arc::clone(self);
        let id = id.to_string();
        // Made before the task, so a task dropped before it first runs leaves the session idle.
        let guard = DrainGuard(Some(Arc::clone(&session)));
        tokio::spawn(async move {
            // Moves the whole guard in; a closure would capture only the field it assigns.
            let mut guard = guard;
            let mut next = first;
            loop {
                if let Some((prompt, slot)) = next.take() {
                    chat.run_turn(&id, &session, prompt, slot).await;
                }
                let mut slot = None;
                next = loop {
                    match session.next(&mut slot) {
                        Next::Run(prompt, slot) => break Some((prompt, slot)),
                        Next::Idle => {
                            guard.0 = None;
                            break None;
                        }
                        // The prompt was accepted, so it waits for a slot rather than failing.
                        Next::Wait => match Arc::clone(&chat.turns).acquire_owned().await {
                            Ok(permit) => slot = Some(permit),
                            Err(_) => break None,
                        },
                    }
                };
                let Some((prompt, slot)) = next.take() else {
                    break;
                };
                // Recorded as started before it runs, so a gateway that stops during the turn
                // is never taken to have left it waiting.
                match chat
                    .record(&prompt.receipt, "started", prompt.generation())
                    .await
                {
                    Ok(()) => next = Some((prompt, slot)),
                    Err(error) => {
                        tracing::warn!("a desktop prompt's start was not recorded: {error}");
                        let payload =
                            not_run("the prompt was not run: its start was not recorded".into());
                        chat.turn(&id, &prompt, None)
                            .finish(&session, payload)
                            .await;
                    }
                }
            }
        });
    }

    /// A turn for session `id`'s `prompt`, holding `slot`.
    fn turn(
        self: &Arc<Self>,
        id: &str,
        prompt: &Queued,
        slot: Option<OwnedSemaphorePermit>,
    ) -> Turn {
        Turn {
            chat: Arc::clone(self),
            id: id.to_string(),
            turn_id: uuid::Uuid::new_v4().simple().to_string(),
            slot: slot.map(Arc::new),
            owner: prompt.owner,
            admission: prompt.admission.as_deref().cloned(),
            receipt: prompt.receipt.clone(),
        }
    }

    /// Runs `prompt` as session `id`'s turn in a task of its own, so a turn that panics ends
    /// with its outcome recorded and an error event, and the session's runner goes on.
    async fn run_turn(
        self: &Arc<Self>,
        id: &str,
        session: &Arc<LiveSession>,
        prompt: Queued,
        slot: OwnedSemaphorePermit,
    ) {
        let turn = self.turn(id, &prompt, Some(slot));
        let report = Turn {
            slot: None,
            ..turn.clone()
        };
        let task = tokio::spawn(turn.run(prompt.text, prompt.images, Arc::clone(session)));
        if task.await.is_err() {
            let payload = not_run("the turn stopped unexpectedly".into());
            report.finish(session, payload).await;
        }
    }

    /// Moves the admission recorded as `receipt` to `status`, when this gateway records them.
    async fn record(
        &self,
        receipt: &str,
        status: &'static str,
        generation: Option<u64>,
    ) -> Result<(), String> {
        let Some(store) = self.admissions.get().cloned() else {
            return Ok(());
        };
        let receipt = receipt.to_string();
        // Not behind the sessions database's writes: the admissions are a database of their own.
        tokio::task::spawn_blocking(move || {
            store.set(&receipt, status, generation)?;
            if status != "started" {
                tidy(&store);
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Holds `session` (id `id`) idle for a change to its saved rows, such as an undo, that a
    /// turn's save would otherwise undo: `None` whilst a turn runs or a prompt waits. Prompts
    /// sent whilst the guard lives queue, or are refused past the queue's limits, and start
    /// once it drops. A handler whose change is a blocking store write moves the guard into
    /// that write's closure, so the hold lasts until the write ends even if the handler is
    /// dropped at its await (a closed connection) whilst the write still runs.
    #[allow(dead_code, reason = "for session.undo and session.compress")]
    pub(super) fn hold(
        self: &Arc<Self>,
        id: &str,
        session: &Arc<LiveSession>,
    ) -> Option<HoldGuard> {
        session.try_hold().then(|| HoldGuard {
            chat: Arc::clone(self),
            id: id.to_string(),
            session: Arc::clone(session),
        })
    }

    /// Runs `work` on the sessions database on the blocking pool. A turn's store calls block,
    /// and on the turn's thread they would hold its queued events past their write deadline.
    async fn with_store<T: Send + 'static>(
        &self,
        work: impl FnOnce(SessionPersistence) -> T + Send + 'static,
    ) -> Result<T, String> {
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || work(SessionPersistence::new(home)))
            .await
            .map_err(|e| e.to_string())
    }

    /// As [`Chat::with_store`], one write at a time. The gateway's turns share one sessions
    /// database, and SQLite fails a writer that waits past its busy timeout (5 seconds), which
    /// would lose a reply when several long turns end together.
    async fn write_store<T: Send + 'static>(
        &self,
        work: impl FnOnce(SessionPersistence) -> T + Send + 'static,
    ) -> Result<T, String> {
        let writes = Arc::clone(&self.writes);
        self.with_store(move |store| {
            // Held only around a write, which leaves nothing half-done on a panic.
            let _one = writes.lock().unwrap_or_else(|e| e.into_inner());
            work(store)
        })
        .await
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<LiveSession>>> {
        // A panic while the map is held cannot leave it half-updated (single inserts and
        // reads), so a poisoned lock is still safe to use.
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The user and assistant messages saved for `id`, oldest first, each with its position
    /// among the session's active rows as `id`. `None` when `id` is not a session id.
    pub(crate) fn history(&self, id: &str) -> Option<Result<Vec<Value>, String>> {
        if !valid_session_id(id) {
            return None;
        }
        let rows = match SessionPersistence::new(&self.home).load_session(id) {
            Ok(rows) => rows,
            Err(err) => return Some(Err(err.to_string())),
        };
        let messages = rows
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                let role = match message.role {
                    MessageRole::User => "user",
                    MessageRole::Assistant => "assistant",
                    _ => return None,
                };
                Some(json!({
                    "id": index + 1,
                    "session_id": id,
                    "role": role,
                    "content": message.content.as_deref().unwrap_or_default(),
                }))
            })
            .collect();
        Some(Ok(messages))
    }
}

/// Drops settled admissions past their keeping; a failure is logged, as the prompts are safe.
fn tidy(store: &Admissions) {
    if let Err(error) = store.prune() {
        tracing::warn!("settled desktop prompts were not pruned: {error}");
    }
}

/// The `message.complete` payload of a turn that ended with `error` and no reply.
fn not_run(error: String) -> Value {
    json!({"text": "", "status": "error", "error": error, "partial": false})
}

/// Runs `work`, which blocks, letting the multi-threaded runtime move this thread's other tasks
/// meanwhile.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::current().runtime_flavor() {
        tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// The words a session keeps for a prompt `text` with `images`, as upstream's
/// `build_native_content_parts`: the text, then an `[Image attached at: <path>]` marker per
/// staged file.
fn with_markers(text: String, images: &[StagedImage]) -> String {
    let markers: Vec<String> = images
        .iter()
        .map(|image| format!("[Image attached at: {}]", image.path.display()))
        .collect();
    format!("{text}\n\n{}", markers.join("\n"))
}

/// The content the model gets for a prompt's `words` and `images`: the words as a text part,
/// then each image as a `data:` URL part.
fn with_images(words: String, images: &[StagedImage]) -> Result<String, String> {
    use base64::Engine as _;
    let mut parts = vec![json!({"type": "text", "text": words})];
    for image in images {
        let data = std::fs::read(&image.path)
            .map_err(|e| format!("cannot read the attached image: {e}"))?;
        let url = format!(
            "data:{};base64,{}",
            image.mime,
            base64::engine::general_purpose::STANDARD.encode(data)
        );
        parts.push(json!({"type": "image_url", "image_url": {"url": url}}));
    }
    Ok(format!("{PARTS_PREFIX}{}", Value::Array(parts)))
}

/// Gives the newest user row in `rows` that holds image parts its text parts' text instead,
/// so the session keeps the prompt's words and markers, not the image data, and later turns
/// do not send the images again.
fn keep_words(rows: &mut [Message]) {
    for row in rows
        .iter_mut()
        .rev()
        .filter(|row| row.role == MessageRole::User)
    {
        let parts = row
            .content
            .as_deref()
            .and_then(|content| content.trim().strip_prefix(PARTS_PREFIX))
            .and_then(|json| serde_json::from_str::<Vec<Value>>(json).ok());
        if let Some(parts) = parts {
            let text: Vec<&str> = parts
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect();
            row.content = Some(text.join("\n"));
            return;
        }
    }
}

/// A prompt's session id and text, refused as upstream refuses them.
fn turn_request(params: &Map<String, Value>) -> Result<(&str, String), RpcError> {
    let Some(Value::String(id)) = params.get("session_id") else {
        return Err((INVALID_PARAMS, "session_id must be a string".into()));
    };
    match params.get("text") {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok((id, text.clone())),
        None | Some(Value::String(_)) => Err((TEXT_REQUIRED, "text required".into())),
        Some(_) => Err((INVALID_PARAMS, "text must be a string".into())),
    }
}

/// No wake word is served: upstream's `WakeStatusResult` (tui_gateway/contracts/prompt_voice.py)
/// for a detector that is unavailable and off, with upstream's default phrase, provider and frame
/// format, so the desktop shows the wake word as off.
fn wake_status() -> Value {
    json!({
        "listening": false,
        "owned_by_caller": false,
        "owner_surface": null,
        "phrase": "hey hermes",
        "provider": "openwakeword",
        "configured_surface": "auto",
        "input_device": {"selector": null, "error": null},
        "available": false,
        "hint": "The wake word is not served by this gateway.",
        "enabled": false,
        "audio_silent": false,
        "capture": "client",
        "local_input_available": false,
        "sample_rate": 16000,
        "frame_length": 1280,
    })
}

/// Why a turn cannot reach a model yet.
enum Unready {
    NoModel,
    /// A key that was there at start-up has been removed; the text says so.
    KeyRemoved(String),
    /// The provider named has no key and needs one.
    NoKey(String),
}

/// Session ids are this gateway's UUIDs or the CLI's; anything else names no session.
fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SESSION_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Clone)]
struct Turn {
    chat: Arc<Chat>,
    id: String,
    turn_id: String,
    /// The turn's slot, sent with its last event.
    slot: Option<Arc<OwnedSemaphorePermit>>,
    /// The connection that prompted the turn.
    owner: u64,
    /// Set on the canonical wire.
    admission: Option<Admission>,
    /// Its admission's row in the store.
    receipt: String,
}

impl Turn {
    /// Sends the event to the session's connections; the number it reached.
    fn emit(
        &self,
        session: &LiveSession,
        kind: &str,
        payload: Value,
        slot: Option<Arc<OwnedSemaphorePermit>>,
    ) -> usize {
        let mut params = json!({"type": kind, "session_id": self.id, "payload": payload});
        if let Some(admission) = &self.admission {
            admission.stamp(&mut params);
        }
        // With no connection left the turn still runs and is saved.
        session.publish(params, slot.map(|slot| (self.owner, slot)))
    }

    async fn run(self, text: String, images: Vec<StagedImage>, session: Arc<LiveSession>) {
        let session = &session;
        self.emit(
            session,
            "message.start",
            json!({"turn_id": self.turn_id}),
            None,
        );
        if let Some(admission) = &self.admission {
            self.emit(
                session,
                "session.info",
                admission.info(&self.id, true, session.pending(&self.id, true)),
                None,
            );
        }
        #[cfg(test)]
        if text == admissions_tests::PANIC_TURN {
            panic!("a turn that panics");
        }
        let streamed = Arc::new(Mutex::new(Streamed::default()));
        let started = std::time::Instant::now();
        let asked = self.ask(text, images, session, &streamed).await;
        // A command approval granted before this turn began lapses with it.
        gateway_approval::end_turn(session.approval_key(), started);
        let payload = match asked {
            Ok((reply, None)) => json!({"text": reply, "status": "complete"}),
            Ok((reply, Some(warning))) => {
                json!({"text": reply, "status": "complete", "warning": warning})
            }
            Err(error) => {
                let streamed = streamed_text(&streamed);
                interrupt::stopped(&error, &streamed).unwrap_or_else(|| {
                    json!({
                        "text": streamed,
                        "status": "error",
                        "error": error,
                        "partial": !streamed.is_empty(),
                    })
                })
            }
        };
        self.finish(session, payload).await;
    }

    /// Ends the turn with `payload`: records its outcome, then sends `message.complete`.
    async fn finish(mut self, session: &LiveSession, mut payload: Value) {
        let outcome = if payload["status"] == "complete" {
            "completed"
        } else {
            "failed"
        };
        if let Err(error) = self.chat.record(&self.receipt, outcome, None).await {
            // Left `started`: a gateway that starts again reports it `unknown`.
            tracing::warn!("the outcome of a desktop turn was not recorded: {error}");
        }
        session.end_turn();
        let slot = self.slot.take();
        match &self.admission {
            None => {
                self.emit(session, "message.complete", payload, slot);
            }
            Some(admission) => {
                admission.complete(&mut payload);
                self.emit(session, "message.complete", payload, None);
                self.emit(
                    session,
                    "session.info",
                    admission.info(&self.id, false, session.pending(&self.id, false)),
                    slot,
                );
            }
        }
    }

    /// Runs the turn; returns the reply and a warning when it could not be saved.
    async fn ask(
        &self,
        text: String,
        images: Vec<StagedImage>,
        session: &Arc<LiveSession>,
        streamed: &Arc<Mutex<Streamed>>,
    ) -> Result<(String, Option<String>), String> {
        // The session's own choice (`config.set model`), else the gateway's.
        let model = session
            .model()
            .or_else(|| self.chat.model().map(str::to_string))
            .ok_or("no model is configured: run `hermes model`")?;
        let sent_images = !images.is_empty();
        let text = if sent_images {
            with_markers(text, &images)
        } else {
            text
        };
        let id = self.id.clone();
        let mut transcript = self
            .chat
            .with_store(move |store| store.load_session(&id))
            .await?
            .map_err(|e| e.to_string())?;
        // The leading system rows hold the stored system prompt, which the agent adds itself.
        let prompt_rows = transcript
            .iter()
            .take_while(|m| m.role == MessageRole::System)
            .count();
        let mut messages = transcript[prompt_rows..].to_vec();
        transcript.push(Message::user(text.clone()));
        // The model gets the images; the session keeps the prompt's words, also when an image
        // can no longer be read.
        let content = if sent_images {
            tokio::task::spawn_blocking(move || with_images(text, &images))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        } else {
            Ok(text)
        };
        let answered = match content {
            Ok(content) => {
                messages.push(Message::user(content));
                self.run_agent(&model, messages, session, streamed).await
            }
            Err(error) => Err(error),
        };
        let mut result = match answered {
            Ok(result) => result,
            Err(error) => {
                // As upstream keeps the user's row once a prompt is admitted, a failed turn
                // keeps the prompt and what streamed, for the transcript and the next turn.
                let partial = streamed_text(streamed);
                if !partial.is_empty() {
                    transcript.push(Message::assistant(partial));
                }
                let (id, model) = (self.id.clone(), model.clone());
                let saved = self
                    .chat
                    .write_store(move |store| {
                        store.persist_session(
                            &id,
                            &transcript,
                            Some(&model),
                            Some("desktop"),
                            None,
                            None,
                        )
                    })
                    .await
                    .and_then(|saved| saved.map_err(|e| e.to_string()));
                return Err(match saved {
                    Ok(()) => error,
                    Err(e) => format!("{error} (the prompt was not saved: {e})"),
                });
            }
        };
        if sent_images {
            keep_words(&mut result.messages);
            for replaced in &mut result.compressed_transcripts {
                keep_words(replaced);
            }
        }
        let stopped = result.interrupted;
        if stopped {
            without_blank_reply(&mut result.messages);
        }
        let reply = hermes_app_runtime::assistant_reply_from_result(&result);
        let id = self.id.clone();
        let unsaved = self
            .chat
            .write_store(move |store| {
                store
                    .persist_agent_result(&id, &result, Some(&model), Some("desktop"))
                    .map_err(|e| e.to_string())
            })
            .await
            .and_then(|saved| saved)
            .err();
        // Stopped where the agent could end: what it did is saved with the prompt, in the form
        // `interrupt::stopped` reads.
        if stopped {
            return Err(match unsaved {
                None => interrupt::STOPPED.to_string(),
                Some(e) => format!("{} (the prompt was not saved: {e})", interrupt::STOPPED),
            });
        }
        Ok((
            reply,
            unsaved.map(|e| format!("The reply was not saved: {e}")),
        ))
    }

    /// The turn's agent run over `messages` until it ends or the turn is stopped; a call it
    /// started and never finished is then closed with `tool.complete`.
    async fn run_agent(
        &self,
        model: &str,
        messages: Vec<Message>,
        session: &Arc<LiveSession>,
        streamed: &Arc<Mutex<Streamed>>,
    ) -> Result<AgentResult, String> {
        let (agent, offered, unfinished) = self.prepare(model, session).await?;
        let run = self.answer(&agent, messages, offered, session, streamed);
        let answered = interrupt::unless_stopped(session, &agent.interrupt, run).await;
        unfinished.close(|payload| {
            self.emit(session, "tool.complete", payload, None);
        });
        answered
    }

    /// The turn's agent, with its tools ([`tools`]), the schemas its model is offered, and the
    /// calls its tools start and have not finished. The agent starts no review agent once the
    /// turn ends: that would run the turn's tools unseen, and no stop could end it.
    async fn prepare(
        &self,
        model: &str,
        session: &Arc<LiveSession>,
    ) -> Result<(AgentLoop, Vec<ToolSchema>, tools::Unfinished), String> {
        let chat = &self.chat;
        // The gateway's configuration, with a key changed since start-up.
        let config = chat.turn_config(model)?;
        let mut agent_config = hermes_app_runtime::build_agent_config(&config, model);
        agent_config.session_id = Some(self.id.clone());
        agent_config.background_review_enabled = false;
        let home = chat.home.clone();
        let agent_config = tokio::task::spawn_blocking(move || {
            AgentLoop::hydrate_stored_system_prompt_from_hermes_home(&mut agent_config, &home)
                .map(|()| agent_config)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        let provider = hermes_provider_runtime::build_provider(&config, model);
        let stop = InterruptController::new();
        let turn_tools = tools::for_turn(chat.gateway_tools(), &config, self, session, &stop);
        let tools = Arc::new(turn_tools.agent);
        let mut agent = AgentLoop::with_interrupt(agent_config, tools, provider, stop);
        agent.callbacks = Arc::new(turn_tools.callbacks);
        Ok((agent, turn_tools.offered, turn_tools.unfinished))
    }

    /// `agent`'s run over `messages`, offering `offered` and streaming the reply as it comes.
    async fn answer(
        &self,
        agent: &AgentLoop,
        messages: Vec<Message>,
        offered: Vec<ToolSchema>,
        session: &Arc<LiveSession>,
        streamed: &Arc<Mutex<Streamed>>,
    ) -> Result<AgentResult, String> {
        let delta = DeltaSink {
            id: self.id.clone(),
            turn_id: self.turn_id.clone(),
            session: Arc::clone(session),
            streamed: Arc::clone(streamed),
            admission: self.admission.clone(),
        };
        let on_chunk: Box<dyn Fn(StreamChunk) + Send + Sync> =
            Box::new(move |chunk| delta.send(chunk));
        agent
            .run_stream(messages, Some(offered), Some(on_chunk))
            .await
            .map_err(|e| e.to_string())
    }
}

/// Drops the blank reply a stopped agent can end with (stopped before the model sent anything),
/// so the session keeps no empty message.
fn without_blank_reply(messages: &mut Vec<Message>) {
    let blank = messages.last().is_some_and(|m| {
        m.role == MessageRole::Assistant
            && m.content.as_deref().unwrap_or_default().trim().is_empty()
            && m.tool_calls.as_ref().is_none_or(Vec::is_empty)
    });
    if blank {
        messages.pop();
    }
}

fn streamed_text(streamed: &Mutex<Streamed>) -> String {
    streamed
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .text
        .clone()
}

/// Sends each streamed piece of the reply as `message.delta`, stamped with the turn, segment
/// and UTF-16 offset the desktop uses to drop a piece it already has.
struct DeltaSink {
    id: String,
    turn_id: String,
    session: Arc<LiveSession>,
    streamed: Arc<Mutex<Streamed>>,
    admission: Option<Admission>,
}

impl DeltaSink {
    fn send(&self, chunk: StreamChunk) {
        let Some(text) = chunk
            .delta
            .and_then(|d| d.content)
            .filter(|t| !t.is_empty())
        else {
            return;
        };
        let offset = {
            let mut streamed = self.streamed.lock().unwrap_or_else(|e| e.into_inner());
            let offset = streamed.units;
            streamed.units += text.encode_utf16().count();
            streamed.text.push_str(&text);
            offset
        };
        let mut params = json!({
            "type": "message.delta",
            "session_id": self.id,
            "payload": {"text": text, "turn_id": self.turn_id, "segment": 0, "offset": offset},
        });
        if let Some(admission) = &self.admission {
            admission.stamp(&mut params);
        }
        self.session.publish(params, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The methods the canonical wire answers in place of an area's handler.
    const CANONICAL_OVERRIDES: &[&str] = &["session.create", "session.resume", "prompt.submit"];

    /// `Chat::call` takes the first handler that names a method, so a second registration
    /// would never run: each name is registered once across the areas, and the canonical
    /// table repeats an area's name only where it is meant to override it.
    #[test]
    fn each_method_is_registered_once() {
        let mut served = std::collections::HashSet::new();
        for (name, _) in AREAS.iter().flat_map(|area| area.iter()) {
            assert!(served.insert(*name), "{name} is registered twice in AREAS");
        }
        let mut canonical_names = std::collections::HashSet::new();
        for (name, _) in canonical::METHODS {
            assert!(
                canonical_names.insert(*name),
                "{name} is registered twice in canonical::METHODS"
            );
            assert_eq!(
                served.contains(name),
                CANONICAL_OVERRIDES.contains(name),
                "{name}: served by an area but not a listed canonical override, or the reverse"
            );
        }
    }

    /// A prompt sent during a hold waits until the hold ends, then runs.
    #[tokio::test]
    async fn a_prompt_sent_during_a_hold_runs_once_it_ends() {
        // A model on a closed local port: the turn fails fast and reaches nothing.
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.yaml"),
            "model:\n  default: m\n  provider: local\nproviders:\n  local:\n    \
             api: http://127.0.0.1:9/v1\n    name: Local\n    api_mode: chat_completions\n",
        )
        .unwrap();
        let config = hermes_config::load_config(home.path().to_str()).unwrap();
        let chat = Arc::new(Chat::new(config));
        let (outbox, mut events) = tokio::sync::mpsc::unbounded_channel();
        let conn = Conn::new(1, outbox, false);
        let id = chat.create(&conn)["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let session = chat.lock_sessions().get(&id).cloned().unwrap();
        let hold = chat.hold(&id, &session).expect("an idle session");
        assert!(chat.hold(&id, &session).is_none(), "already held");
        assert!(matches!(
            chat.start_turn(&id, "hi".into(), &conn, None),
            Ok(Taken::Queued { .. })
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(events.try_recv().is_err(), "nothing ran during the hold");
        drop(hold);
        let first = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("the queued prompt starts")
            .unwrap();
        assert!(first.text.contains("message.start"), "{}", first.text);
    }

    /// A `session.title` set that its connection answers busy (polled once, then dropped, as
    /// `serve_socket` does past its 16 waiting frames) leaves the title as it was.
    #[tokio::test]
    async fn a_title_set_dropped_at_its_first_poll_changes_nothing() {
        use futures::FutureExt as _;

        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.yaml"),
            "model:\n  default: m\n  provider: local\nproviders:\n  local:\n    \
             api: http://127.0.0.1:9/v1\n    name: Local\n    api_mode: chat_completions\n",
        )
        .unwrap();
        let config = hermes_config::load_config(home.path().to_str()).unwrap();
        let chat = Arc::new(Chat::new(config));
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let conn = Conn::new(1, outbox, false);
        let id = chat.create(&conn)["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let set = chat.call(
            &conn,
            "session.title",
            json!({"session_id": id, "title": "New"}),
        );
        assert!(set.now_or_never().is_none(), "a set waits for the store");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let read = chat
            .call(&conn, "session.title", json!({"session_id": id}))
            .await
            .unwrap();
        assert_eq!(read["title"], "", "{read}");
    }

    /// A `session.resume` that its connection answers busy (polled once, then dropped) leaves
    /// that connection unsubscribed: the session's later events do not reach it.
    #[tokio::test]
    async fn a_resume_dropped_at_its_first_poll_subscribes_nothing() {
        use futures::FutureExt as _;

        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.yaml"),
            "model:\n  default: m\n  provider: local\nproviders:\n  local:\n    \
             api: http://127.0.0.1:9/v1\n    name: Local\n    api_mode: chat_completions\n",
        )
        .unwrap();
        let config = hermes_config::load_config(home.path().to_str()).unwrap();
        let chat = Arc::new(Chat::new(config));
        let (outbox, mut owner_events) = tokio::sync::mpsc::unbounded_channel();
        let owner = Conn::new(1, outbox, false);
        let (outbox, mut other_events) = tokio::sync::mpsc::unbounded_channel();
        let other = Conn::new(2, outbox, false);
        let id = chat.create(&owner)["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let resume = chat.call(&other, "session.resume", json!({"session_id": id}));
        assert!(resume.now_or_never().is_none(), "a resume waits");
        assert!(matches!(
            chat.start_turn(&id, "hi".into(), &owner, None),
            Ok(Taken::Started { .. })
        ));
        let first = tokio::time::timeout(Duration::from_secs(10), owner_events.recv())
            .await
            .expect("the turn starts")
            .unwrap();
        assert!(first.text.contains("message.start"), "{}", first.text);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            other_events.try_recv().is_err(),
            "nothing reached the other connection"
        );
    }

    /// A gateway over `home` whose model is a closed local port: a turn fails fast.
    fn chat_in(home: &std::path::Path) -> Arc<Chat> {
        std::fs::write(
            home.join("config.yaml"),
            "model:\n  default: m\n  provider: local\nproviders:\n  local:\n    \
             api: http://127.0.0.1:9/v1\n    name: Local\n    api_mode: chat_completions\n",
        )
        .unwrap();
        Arc::new(Chat::new(
            hermes_config::load_config(home.to_str()).unwrap(),
        ))
    }

    /// A session saved by an earlier gateway, live nowhere, resumes with its rows and is live
    /// again.
    #[tokio::test]
    async fn a_session_saved_earlier_resumes_and_is_live_again() {
        let home = tempfile::tempdir().unwrap();
        let id = "20261127_080000_a1b2c3";
        hermes_agent::SessionPersistence::new(home.path())
            .persist_session(
                id,
                &[Message::user("question"), Message::assistant("answer")],
                Some("m"),
                Some("desktop"),
                None,
                None,
            )
            .unwrap();
        let chat = chat_in(home.path());
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let conn = Conn::new(1, outbox, false);
        assert!(!chat.lock_sessions().contains_key(id));
        let reply = chat
            .call(&conn, "session.resume", json!({"session_id": id}))
            .await
            .unwrap();
        assert_eq!(reply["message_count"], 2, "{reply}");
        assert_eq!(reply["messages"][1]["text"], "answer", "{reply}");
        assert_eq!(reply["running"], false, "{reply}");
        assert!(chat.lock_sessions().contains_key(id), "live again");
    }

    /// A sessions database that cannot be opened fails a resume with 5000.
    #[tokio::test]
    async fn a_resume_whose_sessions_database_cannot_be_read_is_5000() {
        let home = tempfile::tempdir().unwrap();
        let chat = chat_in(home.path());
        std::fs::create_dir(home.path().join("sessions.db")).unwrap();
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let conn = Conn::new(1, outbox, false);
        let refused = chat
            .call(
                &conn,
                "session.resume",
                json!({"session_id": "20261127_080000_a1b2c3"}),
            )
            .await
            .unwrap_err();
        assert_eq!(refused.0, 5000, "{}", refused.1);
    }

    /// A hold that ends with nothing waiting leaves the session idle: a prompt starts at once.
    #[tokio::test]
    async fn a_hold_with_nothing_waiting_leaves_the_session_idle() {
        let home = tempfile::tempdir().unwrap();
        let chat = chat_in(home.path());
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let conn = Conn::new(1, outbox, false);
        let id = chat.create(&conn)["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let session = chat.lock_sessions().get(&id).cloned().unwrap();
        drop(chat.hold(&id, &session).expect("an idle session"));
        assert!(matches!(
            chat.start_turn(&id, "hi".into(), &conn, None),
            Ok(Taken::Started { .. })
        ));
    }

    /// A hold dropped where no runtime can run its waiting prompts drops them, so the session
    /// is not left busy.
    #[test]
    fn a_hold_dropped_without_a_runtime_drops_its_waiting_prompts() {
        let home = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let conn = Conn::new(1, outbox, false);
        let (chat, id, session, hold) = runtime.block_on(async {
            let chat = chat_in(home.path());
            let id = chat.create(&conn)["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            let session = chat.lock_sessions().get(&id).cloned().unwrap();
            let hold = chat.hold(&id, &session).expect("an idle session");
            assert!(matches!(
                chat.start_turn(&id, "hi".into(), &conn, None),
                Ok(Taken::Queued { .. })
            ));
            (chat, id, session, hold)
        });
        drop(hold);
        assert!(
            chat.hold(&id, &session).is_some(),
            "idle, its waiting prompt dropped"
        );
    }

    #[test]
    fn a_connection_whose_listener_sets_no_origin_is_remote() {
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(Conn::new(1, outbox, false).origin, Origin::Remote);
    }

    #[test]
    fn session_ids() {
        assert!(valid_session_id("7f0c6a1e-2b4d-4c4e-9a37-1d2f3e4a5b6c"));
        assert!(valid_session_id("20261117_130257_ddafe3"));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("../state"));
        assert!(!valid_session_id("a b"));
        assert!(!valid_session_id(&"a".repeat(MAX_SESSION_ID + 1)));
    }
}
