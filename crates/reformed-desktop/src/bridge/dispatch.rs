//! Off-paint JSON-RPC effect dispatcher and gateway notification translation for [`super::Bridge`].

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde::Deserialize;
use serde_json::json;

use crate::chat::{
    ChatEffect, GatewayEvent, GatewayEventKind, ReplayBatch, SubmitError, SubmitReceipt,
};
use crate::client::{self, Client, Notification};

use super::BridgeState;

pub(super) type OnLost = Arc<dyn Fn(u64) + Send + Sync>;
pub(super) type Waiters = Arc<Mutex<Vec<JoinHandle<()>>>>;

#[derive(Clone)]
pub(super) struct Dispatcher {
    pub(super) state: Arc<Mutex<BridgeState>>,
    pub(super) client: Arc<Mutex<Option<Client>>>,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
    pub(super) waiters: Waiters,
}

impl Dispatcher {
    pub(super) fn dispatch(&self, effect: ChatEffect) {
        {
            let guard = self.state.lock().unwrap();
            if guard.shutting_down || effect.run() != guard.active_run {
                return;
            }
        }
        let Some(client) = self.client.lock().unwrap().clone() else {
            return;
        };
        let handle = match effect {
            ChatEffect::CreateSession {
                run,
                epoch,
                request_id,
            } => self.spawn_create_session(client, run, epoch, request_id),
            ChatEffect::ReplayEvents {
                run,
                session_id,
                epoch,
                last_seen,
                request_id,
            } => self.spawn_replay(client, run, session_id, epoch, last_seen, request_id),
            ChatEffect::SubmitPrompt {
                run,
                session_id,
                epoch,
                op_id,
                text,
            } => self.spawn_submit(client, run, session_id, epoch, op_id, text),
        };

        let mut waiters = self.waiters.lock().unwrap();
        waiters.retain(|h| !h.is_finished());
        waiters.push(handle);
    }

    fn spawn_create_session(
        &self,
        client: Client,
        run: u64,
        epoch: String,
        request_id: String,
    ) -> JoinHandle<()> {
        let dispatcher = self.clone();
        let reply = client.request::<CreateReply>(
            "session.create",
            json!({"request_id": request_id, "source": "gui"}),
        );
        std::thread::Builder::new()
            .name("desktop-create".into())
            .spawn(move || {
                let res = reply
                    .wait()
                    .map(|r| r.session_id)
                    .map_err(|e| e.to_string());
                let mut guard = dispatcher.state.lock().unwrap();
                if guard.shutting_down || guard.active_run != run {
                    return;
                }
                guard.chat.on_session_created(run, &epoch, &request_id, res);
                drop(guard);
                (dispatcher.wake)();
            })
            .expect("desktop-create waiter starts")
    }

    fn spawn_replay(
        &self,
        client: Client,
        run: u64,
        session_id: String,
        epoch: String,
        last_seen: u64,
        request_id: String,
    ) -> JoinHandle<()> {
        let dispatcher = self.clone();
        let reply = client.request::<ReplayReply>(
            "session.events.since",
            json!({"session_id": session_id, "last_seen": last_seen}),
        );
        std::thread::Builder::new()
            .name("desktop-replay".into())
            .spawn(move || {
                let res = reply
                    .wait()
                    .map(|r| ReplayBatch {
                        events: r.events.iter().map(|n| to_chat_event(run, n)).collect(),
                        latest_seq: r.latest_seq,
                        truncated: r.truncated,
                        epoch: r.epoch,
                    })
                    .map_err(|e| e.to_string());
                let follow_up = {
                    let mut guard = dispatcher.state.lock().unwrap();
                    if guard.shutting_down || guard.active_run != run {
                        return;
                    }
                    guard
                        .chat
                        .on_replay_result(run, &session_id, &epoch, &request_id, res)
                };
                if let Some(next) = follow_up {
                    dispatcher.dispatch(next);
                }
                (dispatcher.wake)();
            })
            .expect("desktop-replay waiter starts")
    }

    fn spawn_submit(
        &self,
        client: Client,
        run: u64,
        session_id: String,
        epoch: String,
        op_id: String,
        text: String,
    ) -> JoinHandle<()> {
        let dispatcher = self.clone();
        let reply = client.request::<SubmitReply>(
            "prompt.submit",
            json!({
                "session_id": session_id,
                "text": text,
                "submission_id": op_id,
            }),
        );
        std::thread::Builder::new()
            .name("desktop-submit".into())
            .spawn(move || {
                let res = match reply.wait() {
                    Ok(r) => Ok(SubmitReceipt {
                        admission_id: r.admission_id,
                        terminal: r.status == "terminal",
                        failed: r.outcome.as_deref() == Some("failed"),
                        error: r.error,
                    }),
                    Err(client::Error::Timeout) => {
                        Err(SubmitError::Timeout(client::Error::Timeout.to_string()))
                    }
                    Err(client::Error::Rpc { message, .. }) => Err(SubmitError::Rejected(message)),
                    Err(err) => Err(SubmitError::Transport(err.to_string())),
                };
                let mut guard = dispatcher.state.lock().unwrap();
                if guard.shutting_down || guard.active_run != run {
                    return;
                }
                guard
                    .chat
                    .on_submit_result(run, &session_id, &epoch, &op_id, res);
                drop(guard);
                (dispatcher.wake)();
            })
            .expect("desktop-submit waiter starts")
    }
}

#[derive(Deserialize)]
struct CreateReply {
    session_id: String,
}

#[derive(Deserialize)]
struct ReplayReply {
    #[serde(default)]
    events: Vec<Notification>,
    #[serde(default)]
    latest_seq: u64,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    epoch: Option<String>,
}

#[derive(Deserialize)]
struct SubmitReply {
    #[serde(default)]
    admission_id: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

pub(super) fn to_chat_event(run: u64, n: &Notification) -> GatewayEvent {
    let kind = match n.kind.as_str() {
        "message.start" => GatewayEventKind::MessageStart {
            turn_id: n.payload["turn_id"].as_str().map(str::to_owned),
            admission_id: n.admission_id.clone(),
        },
        "message.delta" => GatewayEventKind::MessageDelta {
            turn_id: n.payload["turn_id"].as_str().map(str::to_owned),
            admission_id: n.admission_id.clone(),
            text: n.payload["text"].as_str().unwrap_or_default().to_owned(),
        },
        "message.complete" => GatewayEventKind::MessageComplete {
            turn_id: n.payload["turn_id"].as_str().map(str::to_owned),
            admission_id: n
                .admission_id
                .clone()
                .or_else(|| n.payload["admission_id"].as_str().map(str::to_owned)),
            text: n.payload["text"]
                .as_str()
                .or_else(|| n.payload["content"].as_str())
                .unwrap_or_default()
                .to_owned(),
            status: n.payload["status"]
                .as_str()
                .unwrap_or("complete")
                .to_owned(),
            error: n.payload["error"].as_str().map(str::to_owned),
        },
        _ => GatewayEventKind::Other,
    };
    GatewayEvent {
        run,
        session_id: n.session_id.clone(),
        seq: n.seq,
        replay_epoch: n.replay_epoch.clone(),
        kind,
    }
}

pub(super) fn random_prefix() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
