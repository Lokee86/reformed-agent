//! The canonical session-authority wire, `hermes-gateway-v1`, that Hermes Desktop speaks on a
//! native dial (upstream gateway/session_controls.py `AuthorityConnection`): `session.create` and
//! `session.resume` answer with a session snapshot, `prompt.submit` with an admission receipt, and
//! a turn's events carry its admission, execution generation and the replay epoch, with a
//! `session.info` as the turn starts and ends. Every other method is answered as on the legacy
//! wire, so one this backend does not serve gets JSON-RPC 'method not found' (-32601).
//!
//! One profile is served, `default`, so a request naming any other is refused. A session's
//! metadata cannot be changed here, so its revision stays 0.
//!
//! A prompt sent whilst a turn runs is queued (its receipt says `queued`, and snapshots and
//! `session.info` list it in `pending` until it starts), a session resumed on another
//! connection streams there too, and a retried `session.create` with the same `request_id`
//! gets the same session while the gateway remembers it (its last [`super::CREATE_RECORDS`]
//! creates, of ids at least [`MIN_REMEMBERED_REQUEST_ID`] long).
//!
//! A prompt is recorded before its receipt is sent (see [`super::admissions`]), and one sent
//! again with the same `submission_id` gets that receipt, as the admission now stands, rather
//! than running twice, and is subscribed to the session's events as the first send was; one
//! with other text is refused. Snapshots and `session.info` list a turn that a gateway before
//! this one started and left with no recorded outcome in `pending` as `unknown`.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::admissions::{self, Row};
use super::{ready, Chat, Conn, Handler, LiveSession, RpcError, Taken, CREATE_RECORDS};
use crate::CANONICAL_PROTOCOL;

/// Upstream's code for every canonical refusal (its `data.reason` names the cause).
const REFUSED: i64 = 4001;
/// Upstream's code when the sessions database cannot be read, or a prompt cannot be recorded.
pub(super) const STORAGE_UNAVAILABLE: i64 = 5001;
/// This process owns its sessions from the start, so their authority epoch never moves.
const AUTHORITY_EPOCH: u64 = 1;
/// The only profile served.
const PROFILE: &str = "default";
/// The `session.create` keys taken: the desktop's own (apps/desktop/src/api/canonical-protocol.ts
/// `prepareCreate`) that change nothing this backend does. Any other launch option (a model, a
/// working folder, toolsets) is refused rather than dropped.
const CREATE_KEYS: [&str; 4] = ["request_id", "source", "profile", "service_tier"];
/// Shortest `request_id` remembered. Any connection with the gateway's credential can create,
/// so a remembered id opens its session to whoever sends it again: a short one could be
/// guessed, where the desktop sends a UUID (36 characters).
const MIN_REMEMBERED_REQUEST_ID: usize = 16;
/// Longest `request_id` and `submission_id` (`input_id`) taken. The desktop sends UUIDs (36
/// characters); a request id is remembered with its session and a submission id kept with its
/// queued prompt, so neither may be as long as a frame.
const MAX_CLIENT_ID: usize = 128;

/// The methods a canonical connection answers its own way; the rest are the legacy wire's.
pub(super) const METHODS: &[(&str, Handler)] = &[
    ("session.create", |r| {
        ready(r.chat.canonical_create(&r.params, &r.conn))
    }),
    ("session.resume", |r| {
        Box::pin(async move { r.chat.canonical_resume(&r.params, &r.conn).await })
    }),
    ("prompt.submit", |r| {
        ready(r.chat.canonical_submit(&r.params, &r.conn))
    }),
];

/// Refuses a request that names a profile other than the one served.
pub(super) fn refuse_profile(params: &Map<String, Value>) -> Option<RpcError> {
    params
        .get("profile")
        .is_some_and(|p| p != PROFILE)
        .then(|| {
            (
                REFUSED,
                "profile_mismatch: this gateway serves the default profile only".into(),
            )
        })
}

/// A turn admitted on the canonical wire, stamped on each of its events.
#[derive(Clone)]
pub(super) struct Admission {
    pub(super) id: String,
    /// Prompts admitted in its session up to and including this one.
    pub(super) sequence: u64,
    /// Its turn's number among the session's turns, once it starts.
    pub(super) generation: u64,
    replay_epoch: String,
    pub(super) input_id: Option<String>,
    text: String,
    profile_id: String,
}

impl Admission {
    /// Admission `id` of `text`, sent as submission `input_id`, to `chat`.
    pub(super) fn new(chat: &Chat, id: String, input_id: Option<String>, text: String) -> Self {
        Self {
            id,
            sequence: 0,
            generation: 0,
            replay_epoch: chat.replay_epoch().to_string(),
            input_id,
            text,
            profile_id: chat.home.display().to_string(),
        }
    }

    /// Adds the admission's fields to an event's `params`, as upstream stamps them.
    pub(super) fn stamp(&self, params: &mut Value) {
        params["authority_epoch"] = AUTHORITY_EPOCH.into();
        params["execution_generation"] = self.generation.into();
        params["admission_id"] = self.id.clone().into();
        params["replay_epoch"] = self.replay_epoch.clone().into();
    }

    fn reference(&self, session_id: &str) -> Value {
        json!({"profile_id": self.profile_id, "session_id": session_id})
    }

    /// Its row in a snapshot's or `session.info`'s `pending`, as upstream's
    /// `CanonicalPendingAdmission`: `queued` with no generation, or `started` or `unknown` with
    /// its generation.
    pub(super) fn row(&self, session_id: &str, status: &str) -> Value {
        let generation = (status != "queued").then_some(self.generation);
        json!({
            "admission_id": self.id,
            "ref": self.reference(session_id),
            "sequence": self.sequence,
            "status": status,
            "outcome": null,
            "authority_epoch": AUTHORITY_EPOCH,
            "execution_generation": generation,
            "input_id": self.input_id,
            "text": self.text,
            "controls": [],
            "steering": false,
        })
    }

    /// Bytes it holds besides its prompt's text, which a queue counts against its limits.
    pub(super) fn held_bytes(&self) -> usize {
        self.text.len() + self.input_id.as_ref().map_or(0, String::len)
    }

    /// The `session.info` payload as the turn starts (`running`) and once it has ended, with
    /// the session's `pending` admissions.
    pub(super) fn info(&self, session_id: &str, running: bool, pending: Vec<Value>) -> Value {
        json!({
            "stored_session_id": session_id,
            "pending": pending,
            "authority_epoch": AUTHORITY_EPOCH,
            "desktop_protocol": CANONICAL_PROTOCOL,
            "running": running,
            "execution_generation": self.generation,
            "revision": 0,
        })
    }

    /// Adds upstream's canonical fields to a `message.complete` payload.
    pub(super) fn complete(&self, payload: &mut Value) {
        payload["content"] = payload["text"].clone();
        payload["admission_id"] = self.id.clone().into();
        if payload["status"] == "complete" {
            payload["outcome"] = "completed".into();
        }
    }
}

impl Chat {
    /// Creates a session, or answers again for the one an earlier request with the same
    /// `request_id` made, and streams it to `conn`.
    fn canonical_create(
        &self,
        params: &Map<String, Value>,
        conn: &Conn,
    ) -> Result<Value, RpcError> {
        if let Some(key) = params.keys().find(|k| !CREATE_KEYS.contains(&k.as_str())) {
            return Err((
                REFUSED,
                format!("invalid_params: {key} is not a session option this gateway serves"),
            ));
        }
        let request_id: &String = match params.get("request_id") {
            Some(Value::String(r)) if r.len() > MAX_CLIENT_ID => {
                return Err((
                    REFUSED,
                    format!("invalid_params: request_id is longer than {MAX_CLIENT_ID} bytes"),
                ))
            }
            Some(Value::String(r)) if !r.is_empty() => r,
            _ => {
                return Err((
                    REFUSED,
                    "invalid_params: request_id must be a non-empty string".into(),
                ))
            }
        };
        if params.get("source").is_some_and(|s| !s.is_string()) {
            return Err((REFUSED, "invalid_params: source must be a string".into()));
        }
        // `normal` is the desktop's default speed; another tier would not be honoured.
        if params.get("service_tier").is_some_and(|t| t != "normal") {
            return Err((
                REFUSED,
                "invalid_params: only the normal service tier is served".into(),
            ));
        }
        // One lock over the lookup, the creation and the record, so 2 requests with one id
        // make one session.
        let remembered = request_id.len() >= MIN_REMEMBERED_REQUEST_ID;
        let mut created = self.created.lock().unwrap_or_else(|e| e.into_inner());
        let earlier = created
            .iter()
            .filter(|_| remembered)
            .find(|(request, _)| request == request_id)
            .and_then(|(_, id)| Some((id.clone(), self.lock_sessions().get(id).cloned()?)));
        let repeat = earlier.is_some();
        let (id, session) = match earlier {
            Some(found) => found,
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                let session =
                    self.new_session_with_policy(&id, conn.allows_workspace_instructions());
                self.lock_sessions()
                    .insert(id.clone(), Arc::clone(&session));
                if remembered {
                    created.retain(|(request, _)| request != request_id);
                    created.push_back((request_id.clone(), id.clone()));
                    if created.len() > CREATE_RECORDS {
                        created.pop_front();
                    }
                }
                (id, session)
            }
        };
        drop(created);
        session.subscribe(conn.id, &conn.outbox);
        // A repeated create answers with what the session holds by now.
        let rows = match repeat.then(|| self.history(&id)).flatten() {
            Some(Ok(rows)) => rows,
            _ => Vec::new(),
        };
        Ok(self.snapshot(&id, &session, rows, false, None))
    }

    /// Attaches `conn` to a live session, or to one saved earlier (a restarted gateway's).
    async fn canonical_resume(
        &self,
        params: &Map<String, Value>,
        conn: &Conn,
    ) -> Result<Value, RpcError> {
        let Some(Value::String(id)) = params.get("session_id") else {
            return Err((
                REFUSED,
                "invalid_params: session_id must be a string".into(),
            ));
        };
        let input = match params.get("submission_id") {
            None => None,
            Some(Value::String(input)) if !input.is_empty() && input.len() <= MAX_CLIENT_ID => {
                Some(input)
            }
            Some(_) => return Err((REFUSED, "invalid_params: invalid submission_id".into())),
        };
        let not_found = || (REFUSED, "session_not_found".to_string());
        let history = || match self.history(id) {
            None => Err(not_found()),
            Some(Err(e)) => Err((STORAGE_UNAVAILABLE, format!("storage_unavailable: {e}"))),
            Some(Ok(rows)) => Ok(rows),
        };
        let live = self.lock_sessions().get(id).cloned();
        let session = match live {
            Some(session) => session,
            None if history()?.is_empty() => return Err(not_found()),
            None => Arc::clone(
                self.lock_sessions()
                    .entry(id.clone())
                    .or_insert_with(|| self.restore_session(id)),
            ),
        };
        // A turn publishes its transcript, receipt and final event in that
        // order. Reading between them would replay an already saved answer.
        let _publication = session.publication.lock().await;
        let rows = history()?;
        let omit = params.get("omit_messages") == Some(&Value::Bool(true));
        let input = input.map(String::as_str);
        let row = self.recorded(id, input)?;
        session.subscribe(conn.id, &conn.outbox);
        let mut snapshot = self.snapshot(id, &session, rows, omit, input);
        if let Some(row) = row {
            snapshot["submission"] = self.resume_receipt(&session, row, omit);
        }
        Ok(snapshot)
    }

    fn resume_receipt(&self, session: &LiveSession, row: Row, omit: bool) -> Value {
        let mut receipt = self.receipt(&row);
        receipt["input_id"] = row.input_id.into();
        if !omit && row.error.as_deref() == Some(admissions::UNSAVED_REPLY) {
            // Only the same admission's retained completion can supply a
            // missing reply. The transcript does not contain it.
            if let Some(reply) = session.unsaved_reply(&row.admission_id) {
                receipt["unsaved_reply"] = reply;
            }
        }
        receipt
    }

    fn canonical_submit(
        self: &Arc<Self>,
        params: &Map<String, Value>,
        conn: &Conn,
    ) -> Result<Value, RpcError> {
        let (id, text) = super::turn_request(params)?;
        // The desktop names its input `submission_id`; upstream's wire calls it `input_id`.
        let input_id = match params.get("submission_id").or(params.get("input_id")) {
            None => None,
            Some(Value::String(input)) if input.len() > MAX_CLIENT_ID => {
                return Err((
                    REFUSED,
                    format!("invalid_params: submission_id is longer than {MAX_CLIENT_ID} bytes"),
                ))
            }
            Some(Value::String(input)) if input.is_empty() => {
                return Err((REFUSED, "invalid_params: submission_id is empty".into()))
            }
            Some(Value::String(input)) => Some(input.clone()),
            Some(_) => {
                return Err((
                    REFUSED,
                    "invalid_params: submission_id must be a string".into(),
                ))
            }
        };
        let digest = admissions::digest(&text);
        if let Some(found) = self.recorded(id, input_id.as_deref())? {
            return self.resent(id, &found, &digest, conn);
        }
        let admission_id = uuid::Uuid::new_v4().simple().to_string();
        let admission = Admission::new(self, admission_id, input_id.clone(), text.clone());
        let reference = admission.reference(id);
        let admission_id = admission.id.clone();
        let taken = match self.start_turn(id, text, conn, Some(admission)) {
            Ok(taken) => taken,
            // A send of the same submission at the same moment recorded it first.
            Err(refused) => {
                return match self.recorded(id, input_id.as_deref())? {
                    Some(found) => self.resent(id, &found, &digest, conn),
                    None => Err(refused),
                }
            }
        };
        let (status, sequence, generation) = match taken {
            Taken::Started {
                generation,
                sequence,
            } => ("started", sequence, Some(generation)),
            Taken::Queued { sequence } => ("queued", sequence, None),
        };
        Ok(json!({
            "admission_id": admission_id,
            "ref": reference,
            "sequence": sequence,
            "status": status,
            "outcome": null,
            "authority_epoch": AUTHORITY_EPOCH,
            "execution_generation": generation,
        }))
    }

    /// The admission recorded for submission `input_id` to session `id`, when this gateway
    /// records them.
    fn recorded(&self, id: &str, input_id: Option<&str>) -> Result<Option<Row>, RpcError> {
        let (Some(store), Some(input_id)) = (self.admissions.get(), input_id) else {
            return Ok(None);
        };
        super::blocking(|| store.find(id, input_id)).map_err(|error| {
            // The store's message can name a path: it stays in the log.
            tracing::warn!("a desktop prompt's admission was not read: {error}");
            (
                STORAGE_UNAVAILABLE,
                "storage_unavailable: the prompt's admission was not read".into(),
            )
        })
    }

    /// Answers a resend of the submission recorded as `found` with its receipt, and streams
    /// the session's events to the sender as a first send does; other text (`digest`) is
    /// refused.
    fn resent(&self, id: &str, found: &Row, digest: &str, conn: &Conn) -> Result<Value, RpcError> {
        if found.digest != digest {
            return Err((
                REFUSED,
                "invalid_params: submission_id was sent with another prompt".into(),
            ));
        }
        if let Some(session) = self.lock_sessions().get(id).cloned() {
            session.subscribe(conn.id, &conn.outbox);
        }
        Ok(self.receipt(found))
    }

    /// The receipt of a recorded admission as it now stands: `terminal` once settled, with
    /// its outcome.
    fn receipt(&self, row: &Row) -> Value {
        let (status, outcome) = match row.status.as_str() {
            "completed" | "failed" => ("terminal", json!(row.status)),
            status => (status, Value::Null),
        };
        let mut receipt = json!({
            "admission_id": row.admission_id,
            "ref": {"profile_id": self.home.display().to_string(), "session_id": row.session_id},
            "sequence": row.sequence,
            "status": status,
            "outcome": outcome,
            "authority_epoch": AUTHORITY_EPOCH,
            "execution_generation": row.generation,
        });
        // A failed admission or a completed turn whose reply was not saved.
        if let Some(error) = &row.error {
            receipt["error"] = json!(error);
        }
        receipt
    }

    /// A session's snapshot, as upstream's `session.create` and `session.resume` answer: its saved
    /// user and assistant `rows`, or only their count when `omit` is set.
    fn snapshot(
        &self,
        id: &str,
        session: &LiveSession,
        rows: Vec<Value>,
        omit: bool,
        input_id: Option<&str>,
    ) -> Value {
        // One look at the session, so `running`, the generation and `pending` agree.
        let ((running, last_sequence, generation), pending) =
            session.resume_status(id, input_id.filter(|_| !omit));
        let mut info = self.session_info();
        info["desktop_protocol"] = CANONICAL_PROTOCOL.into();
        info["profile_name"] = PROFILE.into();
        let count = rows.len();
        let mut snapshot = json!({
            "session_id": id,
            "stored_session_id": id,
            "messages": if omit { Vec::new() } else { rows },
            "message_count": count,
            "running": running,
            "authority_epoch": AUTHORITY_EPOCH,
            "replay_epoch": self.replay_epoch(),
            "last_sequence": last_sequence,
            "revision": 0,
            "execution_generation": generation,
            "pending": pending,
            "prompts": [],
            "info": info,
        });
        if omit {
            snapshot["messages_omitted"] = true.into();
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn canonical_profile_refusal_eviction_and_missing_history() {
        let other: Map<String, Value> = serde_json::from_value(json!({"profile": "work"})).unwrap();
        assert!(refuse_profile(&other).is_some());

        let dir = tempfile::tempdir().unwrap();
        let chat = Chat::new(hermes_config::load_config(dir.path().to_str()).unwrap());
        let (outbox, _rx) = mpsc::unbounded_channel();
        let conn = Conn::new(1, outbox, true);
        for i in 0..=CREATE_RECORDS {
            let mut params = Map::new();
            params.insert(
                "request_id".into(),
                json!(format!("req-id-00000000000000-{i}")),
            );
            assert!(chat.canonical_create(&params, &conn).is_ok());
        }
        let mut bad = Map::new();
        bad.insert("session_id".into(), json!(""));
        assert!(chat.canonical_resume(&bad, &conn).await.is_err());
        bad.insert("session_id".into(), json!(123));
        assert_eq!(
            chat.canonical_resume(&bad, &conn).await.unwrap_err().0,
            REFUSED
        );
    }
}
