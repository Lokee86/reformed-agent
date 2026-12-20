//! Tauri v2 IPC command handlers and shared builder configuration.

use std::future::Future;

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;
use tauri::AppHandle;
use tauri::Builder;
use tauri::Emitter;
use tauri::Manager;
use tauri::Runtime;
use tauri::State;
use tauri::WebviewWindow;
use tauri::ipc::Invoke;
use tauri::ipc::InvokeBody;
use tauri::ipc::InvokeError;
use tokio::sync::mpsc;

use crate::gateway;
use crate::gateway::GatewayStatus;
use crate::gateway::ValidatedGatewayUrl;
use crate::markdown;
use crate::markdown::MAX_INPUT_BYTES;
use crate::markdown::RenderedMarkdown;
use crate::onboarding::OnboardingStatus;
use crate::rpc;
use crate::rpc::RpcClient;
use crate::rpc::RpcEvent;
use crate::sessions;
use crate::sessions::CHAT_STREAM_EVENT;
use crate::sessions::CancelTurnAck;
use crate::sessions::ConnectOutcome;
use crate::sessions::SendMessageAck;
use crate::sessions::SessionHistory;
use crate::sessions::SessionListPage;
use crate::sessions::StreamAccumulator;
use crate::sessions::StreamEvent;
use crate::state::AppInfo;
use crate::state::AppState;
use crate::state::FirstFrameAck;
use crate::state::RUNTIME_NAME;
use crate::state::ThemePreference;

#[path = "ipc_connect.rs"]
mod connect;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectGatewayArgs {
    #[serde(default)]
    url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListSessionsArgs {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionIdArgs {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendMessageArgs {
    #[serde(default)]
    session_id: Option<String>,
    text: String,
}

/// Returns desktop version, licence, motto, and active launch metadata.
#[tauri::command]
pub fn app_info(state: State<'_, AppState>) -> AppInfo {
    state.app_info()
}

/// Parses and sanitises Markdown in Rust, rejecting oversized inputs.
#[tauri::command]
pub fn render_markdown(input: String) -> Result<RenderedMarkdown, String> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(format!(
            "markdown input exceeds {MAX_INPUT_BYTES} byte limit"
        ));
    }
    Ok(markdown::render_markdown(&input))
}

/// Returns the current loopback gateway status snapshot.
#[tauri::command]
pub fn gateway_status(state: State<'_, AppState>) -> GatewayStatus {
    state.gateway_status()
}

/// Validates that a candidate gateway URL is strictly loopback-only.
#[tauri::command]
pub fn validate_gateway_url(url: String) -> Result<ValidatedGatewayUrl, String> {
    gateway::validate_gateway_url(&url).map_err(|err| err.to_string())
}

/// Updates the session theme preference.
#[tauri::command]
pub fn set_theme(state: State<'_, AppState>, theme: ThemePreference) -> ThemePreference {
    state.set_theme(theme)
}

/// Records first-frame readiness and closes the window when `--exit-after-first-frame` is armed.
#[tauri::command]
pub fn first_frame_ready<R: Runtime>(
    window: WebviewWindow<R>,
    state: State<'_, AppState>,
) -> FirstFrameAck {
    let will_exit = state.mark_first_frame_ready();
    if will_exit {
        eprintln!("reformed-desktop: first frame ready ({RUNTIME_NAME})");
        let _ = window.close();
    }
    FirstFrameAck {
        acknowledged: true,
        will_exit,
        runtime: RUNTIME_NAME.to_owned(),
    }
}

/// Returns the current non-blocking onboarding status (`blocking` is always `false`).
#[tauri::command]
pub fn onboarding_status(state: State<'_, AppState>) -> OnboardingStatus {
    state.onboarding_status()
}

/// Dismisses the non-blocking onboarding banner for this session.
#[tauri::command]
pub fn dismiss_onboarding(state: State<'_, AppState>) -> OnboardingStatus {
    state.dismiss_onboarding()
}

/// Connects to a validated loopback gateway WebSocket endpoint using Rust-only credentials,
/// retiring any owned-gateway auto-recovery once the replacement connection is committed,
/// loads onboarding status, lists sessions, and hydrates the latest session history.
pub async fn connect_gateway<R: Runtime>(
    app: AppHandle<R>,
    url: Option<String>,
) -> Result<ConnectOutcome, String> {
    connect_gateway_with_credential(app, url, None)
        .await
        .map(|(_, outcome)| outcome)
}

pub(crate) async fn connect_gateway_with_credential<R: Runtime>(
    app: AppHandle<R>,
    url: Option<String>,
    credential: Option<rpc::GatewayToken>,
) -> Result<(u64, ConnectOutcome), String> {
    connect::connect_gateway_core(app, url, credential, None)
        .await
        .map(|opt| opt.expect("explicit gateway connect always accepts install"))
}

pub(crate) async fn connect_owned_gateway<R: Runtime>(
    app: AppHandle<R>,
    url: String,
    credential: rpc::GatewayToken,
    run: u64,
) -> Result<Option<(u64, ConnectOutcome)>, String> {
    connect::connect_gateway_core(app, Some(url), Some(credential), Some(run)).await
}

/// Lists stored gateway sessions for the accessible session sidebar.
pub async fn list_sessions<R: Runtime>(
    app: AppHandle<R>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<SessionListPage, String> {
    let client = app.state::<AppState>().active_client().await?;
    connect::fetch_sessions_page(&client, limit, offset).await
}

/// Resumes a saved or live session and returns its full Rust-sanitised transcript.
pub async fn load_session_history<R: Runtime>(
    app: AppHandle<R>,
    session_id: String,
) -> Result<SessionHistory, String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return Err("session_id must not be empty".to_owned());
    }
    let client = app.state::<AppState>().active_client().await?;
    let reply: Value = client
        .request("session.resume", json!({ "session_id": trimmed }))
        .await
        .map_err(|err| err.to_string())?;
    sessions::parse_session_history(trimmed, reply)
}

/// Submits a user prompt to an existing session or creates a new canonical session first.
pub async fn send_message<R: Runtime>(
    app: AppHandle<R>,
    session_id: Option<String>,
    text: String,
) -> Result<SendMessageAck, String> {
    if text.trim().is_empty() {
        return Err("message text must not be empty".to_owned());
    }
    if text.len() > MAX_INPUT_BYTES {
        return Err(format!("message exceeds {MAX_INPUT_BYTES} byte limit"));
    }
    let state = app.state::<AppState>();
    let client = state.active_client().await?;
    let sid = resolve_or_create_session(&client, &state, session_id).await?;
    let submission_id = state.next_op_id("sub");
    let params = if client.has_session_authority() {
        json!({
            "session_id": sid,
            "text": text,
            "submission_id": submission_id,
        })
    } else {
        json!({
            "session_id": sid,
            "text": text,
        })
    };
    let reply: Value = client
        .request("prompt.submit", params)
        .await
        .map_err(|err| err.to_string())?;
    Ok(sessions::parse_submit_ack(sid, submission_id, &reply))
}

/// Requests interruption (`session.interrupt`) of the active turn for `session_id`.
pub async fn cancel_turn<R: Runtime>(
    app: AppHandle<R>,
    session_id: String,
) -> Result<CancelTurnAck, String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return Err("session_id must not be empty".to_owned());
    }
    let client = app.state::<AppState>().active_client().await?;
    let _: Value = client
        .request("session.interrupt", json!({ "session_id": trimmed }))
        .await
        .map_err(|err| err.to_string())?;
    Ok(CancelTurnAck {
        session_id: trimmed.to_owned(),
        cancelled: true,
    })
}

fn parse_json_args<T: DeserializeOwned>(body: &InvokeBody) -> Result<T, String> {
    match body {
        InvokeBody::Json(value) => {
            serde_json::from_value(value.clone()).map_err(|err| format!("invalid arguments: {err}"))
        }
        InvokeBody::Raw(_) => Err("expected JSON IPC payload".to_owned()),
    }
}

fn dispatch_async<R, A, T, F, Fut>(invoke: Invoke<R>, handler: F)
where
    R: Runtime,
    A: DeserializeOwned + Send + 'static,
    T: Serialize + Send + 'static,
    F: FnOnce(AppHandle<R>, A) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
{
    let app = invoke.message.webview().app_handle().clone();
    let parsed = parse_json_args::<A>(invoke.message.payload());
    invoke.resolver.respond_async(async move {
        let args = parsed.map_err(InvokeError::from)?;
        handler(app, args).await.map_err(InvokeError::from)
    });
}

async fn resolve_or_create_session(
    client: &RpcClient,
    state: &AppState,
    session_id: Option<String>,
) -> Result<String, String> {
    if let Some(existing) = session_id.filter(|s| !s.trim().is_empty()) {
        return Ok(existing.trim().to_owned());
    }
    let params = if client.has_session_authority() {
        json!({ "request_id": state.next_op_id("req"), "source": "gui" })
    } else {
        json!({})
    };
    let created: Value = client
        .request("session.create", params)
        .await
        .map_err(|err| err.to_string())?;
    created["session_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "gateway session.create returned no session_id".to_owned())
}

fn spawn_stream_forwarder<R: Runtime>(
    app: AppHandle<R>,
    generation: u64,
    mut events: mpsc::Receiver<RpcEvent>,
) {
    tokio::spawn(async move {
        let mut accumulator = StreamAccumulator::default();
        while let Some(event) = events.recv().await {
            forward_rpc_event(&app, generation, &mut accumulator, event).await;
        }
    });
}

async fn forward_rpc_event<R: Runtime>(
    app: &AppHandle<R>,
    generation: u64,
    accumulator: &mut StreamAccumulator,
    event: RpcEvent,
) {
    let state = app.state::<AppState>();
    match event {
        RpcEvent::Notification(note) => {
            if let Some(stream_event) = accumulator.translate(&note) {
                state
                    .with_current_connection(generation, || {
                        let _ = app.emit(CHAT_STREAM_EVENT, &stream_event);
                    })
                    .await;
            }
        }
        RpcEvent::Disconnected { reason } => {
            disconnect_generation(app, &state, generation, reason).await;
        }
    }
}

async fn disconnect_generation<R: Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    generation: u64,
    reason: String,
) {
    let disconnected = state
        .disconnect_and_emit(generation, || {
            let _ = app.emit(
                CHAT_STREAM_EVENT,
                &StreamEvent::GatewayDisconnected { reason },
            );
        })
        .await;
    if disconnected {
        crate::owned::notify_connection_lost(app, generation);
    }
}

fn dispatch_sync_command<R: Runtime>(invoke: Invoke<R>) -> bool {
    let handler: fn(Invoke<R>) -> bool = tauri::generate_handler![
        app_info,
        render_markdown,
        gateway_status,
        validate_gateway_url,
        set_theme,
        first_frame_ready,
        onboarding_status,
        dismiss_onboarding,
    ];
    handler(invoke)
}

/// Wires managed state and all Phase 1 and Phase 2 IPC commands onto a real or mock builder.
#[must_use]
pub fn configure_builder<R: Runtime>(builder: Builder<R>, state: AppState) -> Builder<R> {
    builder
        .manage(state)
        .manage(crate::owned::OwnedGateway::new())
        .invoke_handler(move |invoke| {
            match invoke.message.command() {
                "connect_gateway" => {
                    dispatch_async(invoke, |app, args: ConnectGatewayArgs| {
                        connect_gateway(app, args.url)
                    });
                }
                "list_sessions" => {
                    dispatch_async(invoke, |app, args: ListSessionsArgs| {
                        list_sessions(app, args.limit, args.offset)
                    });
                }
                "load_session_history" => {
                    dispatch_async(invoke, |app, args: SessionIdArgs| {
                        load_session_history(app, args.session_id)
                    });
                }
                "send_message" => {
                    dispatch_async(invoke, |app, args: SendMessageArgs| {
                        send_message(app, args.session_id, args.text)
                    });
                }
                "cancel_turn" => {
                    dispatch_async(invoke, |app, args: SessionIdArgs| {
                        cancel_turn(app, args.session_id)
                    });
                }
                _ => return dispatch_sync_command(invoke),
            }
            true
        })
}

#[cfg(test)]
#[path = "ipc_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "ipc_mode_tests.rs"]
mod mode_tests;
