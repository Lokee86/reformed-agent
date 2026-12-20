//! Tauri v2 managed lifecycle glue for an owned child `reformed desktop-gateway --private`.

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use tauri::AppHandle;
use tauri::Emitter;
use tauri::Manager;
use tauri::Runtime;

use crate::engine::Clock;
use crate::engine::Config;
use crate::engine::EngineState;
use crate::engine::Supervisor;
use crate::ipc;
use crate::rpc::GatewayToken;
use crate::sessions::ConnectOutcome;
use crate::state::AppState;

/// Tauri event emitted whenever the owned child engine transitions lifecycle states.
pub const GATEWAY_STATUS_EVENT: &str = "desktop://gateway-status";
/// Tauri event emitted once the owned child gateway finishes WebSocket handshake and hydration.
pub const GATEWAY_CONNECTED_EVENT: &str = "desktop://gateway-connected";

struct OwnedSlot {
    supervisor: Option<Supervisor>,
    active_run: u64,
    connected_gen: u64,
    stopped: bool,
}

/// Managed Tauri state owning the child gateway supervisor and its clean shutdown path.
pub struct OwnedGateway {
    inner: Mutex<OwnedSlot>,
}

impl Default for OwnedGateway {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnedGateway {
    /// Creates an idle owned-gateway slot; no child process starts until explicitly configured.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(OwnedSlot {
                supervisor: None,
                active_run: 0,
                connected_gen: 0,
                stopped: false,
            }),
        }
    }

    /// Stops and joins any active child supervisor so no orphan engine process remains.
    pub fn shutdown_supervisor(&self) {
        if let Some(mut sup) = self.retire_supervisor_slot() {
            sup.stop();
        }
    }

    /// Marks owned recovery retired under lock and returns any supervisor to stop outside locks.
    pub(crate) fn retire_supervisor_slot(&self) -> Option<Supervisor> {
        let mut slot = self
            .inner
            .lock()
            .expect("owned gateway lock should not be poisoned");
        slot.stopped = true;
        slot.active_run = 0;
        slot.connected_gen = 0;
        slot.supervisor.take()
    }

    /// Installs a newly started supervisor unless shutdown has already been requested.
    pub(crate) fn install_supervisor(&self, mut supervisor: Supervisor) -> bool {
        {
            let mut slot = self
                .inner
                .lock()
                .expect("owned gateway lock should not be poisoned");
            if !slot.stopped {
                slot.supervisor = Some(supervisor);
                return true;
            }
        }
        supervisor.stop();
        false
    }
}

/// Starts the owned child gateway during Tauri `setup` when running in owned mode without an
/// explicit `--gateway-url` override.
pub fn start_owned_for_app<R: Runtime>(app: &AppHandle<R>) {
    start_owned_with_discovery(app, &mut Config::discover);
}

pub(crate) fn start_owned_with_discovery<R: Runtime>(
    app: &AppHandle<R>,
    discover: &mut dyn FnMut(&Path) -> Result<Config, String>,
) {
    let state = app.state::<AppState>();
    if !state.is_owned_mode() || state.gateway_status().endpoint.is_some() {
        return;
    }
    let Some(home) = state.home_dir() else {
        return;
    };
    match discover(&home) {
        Ok(config) => start_owned_with_config(app, config),
        Err(reason) => publish_if_active(app, "stopped", None, Some(reason)),
    }
}

/// Starts supervising an explicit engine `Config` and wires auto-connect on `Running`.
pub fn start_owned_with_config<R: Runtime>(app: &AppHandle<R>, config: Config) {
    start_owned_with_clock(app, config, None);
}

pub(crate) fn start_owned_with_clock<R: Runtime>(
    app: &AppHandle<R>,
    config: Config,
    clock: Option<Arc<dyn Clock>>,
) {
    let previous = {
        let owned = app.state::<OwnedGateway>();
        let mut slot = owned
            .inner
            .lock()
            .expect("owned gateway lock should not be poisoned");
        slot.stopped = false;
        slot.active_run = 0;
        slot.connected_gen = 0;
        publish_locked_status(app, "starting", None, Some(EngineState::Starting.message()));
        slot.supervisor.take()
    };
    if let Some(mut old) = previous {
        old.stop();
    }

    let handle = app.clone();
    let on_change = Arc::new(move |engine_state: &EngineState| {
        handle_engine_state(&handle, engine_state);
    });
    let supervisor = match clock {
        Some(custom) => Supervisor::start_with_clock(config, custom, on_change),
        None => Supervisor::start(config, on_change),
    };
    let _ = app.state::<OwnedGateway>().install_supervisor(supervisor);
}

/// Gracefully closes the active RPC connection and stops/reaps the child gateway on exit.
pub fn shutdown<R: Runtime>(app: &AppHandle<R>) {
    app.state::<AppState>().close_active_client_now();
    app.state::<OwnedGateway>().shutdown_supervisor();
}

/// Notifies the owned supervisor when the currently active owned WebSocket disconnects.
pub(crate) fn notify_connection_lost<R: Runtime>(app: &AppHandle<R>, generation: u64) {
    let owned = app.state::<OwnedGateway>();
    let mut slot = owned
        .inner
        .lock()
        .expect("owned gateway lock should not be poisoned");
    if slot.stopped || generation == 0 || slot.connected_gen != generation {
        return;
    }
    let run = slot.active_run;
    slot.connected_gen = 0;
    if let Some(sup) = slot.supervisor.as_ref() {
        sup.connection_lost(run);
    }
}

fn handle_engine_state<R: Runtime>(app: &AppHandle<R>, engine_state: &EngineState) {
    let pending_connect = {
        let owned = app.state::<OwnedGateway>();
        let mut slot = owned
            .inner
            .lock()
            .expect("owned gateway lock should not be poisoned");
        if slot.stopped {
            return;
        }
        match engine_state {
            EngineState::Starting => {
                publish_locked_status(app, "starting", None, Some(engine_state.message()));
                None
            }
            EngineState::Running(endpoint) => {
                slot.active_run = endpoint.run;
                slot.connected_gen = 0;
                let url = format!("ws://{}/api/ws", endpoint.addr);
                publish_locked_status(
                    app,
                    "connecting",
                    Some(url.clone()),
                    Some(engine_state.message()),
                );
                Some((url, endpoint.token.to_gateway_token(), endpoint.run))
            }
            EngineState::Restarting { .. } => {
                publish_locked_status(app, "restarting", None, Some(engine_state.message()));
                None
            }
            EngineState::Stopped { .. } => {
                publish_locked_status(app, "stopped", None, Some(engine_state.message()));
                None
            }
        }
    };
    if let Some((url, token, run)) = pending_connect {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            connect_owned_run(handle, url, token, run).await;
        });
    }
}

/// Atomically verifies `run` is still active and records `generation` while the caller holds
/// `AppState`'s connection lock so obsolete runs can never replace a newer live client.
pub(crate) fn try_claim_run_generation<R: Runtime>(
    app: &AppHandle<R>,
    run: u64,
    generation: u64,
) -> bool {
    let owned = app.state::<OwnedGateway>();
    let mut slot = owned
        .inner
        .lock()
        .expect("owned gateway lock should not be poisoned");
    if slot.stopped || slot.active_run != run {
        return false;
    }
    slot.connected_gen = generation;
    true
}

/// Retires owned automatic recovery when the user commits an explicit gateway connection,
/// returning any active supervisor to stop outside the connection lock.
pub(crate) fn retire_for_explicit_connect<R: Runtime>(app: &AppHandle<R>) -> Option<Supervisor> {
    app.state::<OwnedGateway>().retire_supervisor_slot()
}

pub(crate) async fn connect_owned_run<R: Runtime>(
    app: AppHandle<R>,
    url: String,
    token: GatewayToken,
    run: u64,
) {
    if !is_active_run(&app, run) {
        return;
    }
    match ipc::connect_owned_gateway(app.clone(), url, token, run).await {
        Ok(Some((generation, outcome))) => {
            finalize_owned_connect(&app, run, generation, outcome).await;
        }
        Ok(None) => {}
        Err(err) => {
            handle_connect_failure(&app, run, err);
        }
    }
}

async fn finalize_owned_connect<R: Runtime>(
    app: &AppHandle<R>,
    run: u64,
    generation: u64,
    outcome: ConnectOutcome,
) {
    let mut published = false;
    let _ = app
        .state::<AppState>()
        .with_current_connection(generation, || {
            if is_active_connected_run(app, run, generation) {
                let _ = app.emit(GATEWAY_STATUS_EVENT, &outcome.status);
                let _ = app.emit(GATEWAY_CONNECTED_EVENT, &outcome);
                published = true;
            }
        })
        .await;
    if !published {
        let _ = app
            .state::<AppState>()
            .close_client_for_generation(generation)
            .await;
    }
}

fn handle_connect_failure<R: Runtime>(app: &AppHandle<R>, run: u64, err: String) {
    let notify = {
        let owned = app.state::<OwnedGateway>();
        let slot = owned
            .inner
            .lock()
            .expect("owned gateway lock should not be poisoned");
        if slot.stopped || slot.active_run != run {
            return;
        }
        publish_locked_status(app, "disconnected", None, Some(err));
        slot.supervisor.as_ref().map(Supervisor::lost_notifier)
    };
    if let Some(lost) = notify {
        lost(run);
    }
}

fn publish_if_active<R: Runtime>(
    app: &AppHandle<R>,
    state_label: &str,
    endpoint: Option<String>,
    detail: Option<String>,
) {
    let owned = app.state::<OwnedGateway>();
    let slot = owned
        .inner
        .lock()
        .expect("owned gateway lock should not be poisoned");
    if slot.stopped {
        return;
    }
    publish_locked_status(app, state_label, endpoint, detail);
}

fn publish_locked_status<R: Runtime>(
    app: &AppHandle<R>,
    state_label: &str,
    endpoint: Option<String>,
    detail: Option<String>,
) {
    let status = app
        .state::<AppState>()
        .update_owned_status(state_label, endpoint, detail);
    let _ = app.emit(GATEWAY_STATUS_EVENT, &status);
}

#[cfg(test)]
fn record_active_run<R: Runtime>(app: &AppHandle<R>, run: u64) {
    let owned = app.state::<OwnedGateway>();
    let mut slot = owned
        .inner
        .lock()
        .expect("owned gateway lock should not be poisoned");
    slot.active_run = run;
    slot.connected_gen = 0;
}

fn is_active_run<R: Runtime>(app: &AppHandle<R>, run: u64) -> bool {
    let owned = app.state::<OwnedGateway>();
    let slot = owned
        .inner
        .lock()
        .expect("owned gateway lock should not be poisoned");
    !slot.stopped && slot.active_run == run
}

fn is_active_connected_run<R: Runtime>(app: &AppHandle<R>, run: u64, generation: u64) -> bool {
    let owned = app.state::<OwnedGateway>();
    let slot = owned
        .inner
        .lock()
        .expect("owned gateway lock should not be poisoned");
    !slot.stopped && slot.active_run == run && slot.connected_gen == generation
}

#[cfg(test)]
#[path = "owned_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "owned_race_tests.rs"]
mod race_tests;
