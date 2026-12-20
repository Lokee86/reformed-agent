//! Loopback gateway connection, pre-commit hydration, and atomic client installation.

use std::env;
use std::path::PathBuf;

use serde_json::Value;
use serde_json::json;
use tauri::AppHandle;
use tauri::Manager;
use tauri::Runtime;

use crate::gateway::GatewayStatus;
use crate::onboarding::OnboardingStatus;
use crate::rpc;
use crate::rpc::RpcClient;
use crate::rpc::RpcConfig;
use crate::rpc::RpcEvent;
use crate::rpc::TOKEN_ENV_VAR;
use crate::sessions;
use crate::sessions::ConnectOutcome;
use crate::sessions::SessionHistory;
use crate::sessions::SessionListPage;
use crate::state::AppState;
use tokio::sync::mpsc;

use super::spawn_stream_forwarder;

struct HydratedGateway {
    setup: Option<(bool, String, bool)>,
    page: SessionListPage,
    active_session: Option<SessionHistory>,
}

pub(super) async fn connect_gateway_core<R: Runtime>(
    app: AppHandle<R>,
    url: Option<String>,
    credential: Option<rpc::GatewayToken>,
    owned_run: Option<u64>,
) -> Result<Option<(u64, ConnectOutcome)>, String> {
    let state = app.state::<AppState>();
    let (normalized_url, client, events, replay_epoch) =
        dial_candidate(&state, url, credential).await?;
    let hydrated = match hydrate_candidate(&client).await {
        Ok(data) => data,
        Err(err) => {
            client.close();
            return Err(err);
        }
    };
    let Some((generation, status, onboarding)) = commit_connected_client(
        &app,
        &state,
        client,
        normalized_url,
        owned_run,
        hydrated.setup.as_ref(),
    )
    .await
    else {
        return Ok(None);
    };
    spawn_stream_forwarder(app, generation, events);
    Ok(Some((
        generation,
        ConnectOutcome {
            status,
            replay_epoch,
            sessions: hydrated.page.sessions,
            next_offset: hydrated.page.next_offset,
            active_session: hydrated.active_session,
            onboarding,
        },
    )))
}

async fn dial_candidate(
    state: &AppState,
    url: Option<String>,
    credential: Option<rpc::GatewayToken>,
) -> Result<(String, RpcClient, mpsc::Receiver<RpcEvent>, String), String> {
    let candidate = resolve_connect_url(url, state.gateway_status().endpoint)?;
    let target = rpc::resolve_loopback_target(&candidate).map_err(|err| err.to_string())?;
    let token = match credential {
        Some(tok) => Some(tok),
        None => resolve_gateway_credential(state).await?,
    };
    let (client, events, replay_epoch) =
        RpcClient::connect(&target, token.as_ref(), RpcConfig::default())
            .await
            .map_err(|err| err.to_string())?;
    Ok((target.normalized_url, client, events, replay_epoch))
}

async fn hydrate_candidate(client: &RpcClient) -> Result<HydratedGateway, String> {
    let setup = query_setup_status(client).await;
    let page = fetch_sessions_page(client, None, None).await?;
    let active_session = load_latest_session(client, &page.sessions).await?;
    Ok(HydratedGateway {
        setup,
        page,
        active_session,
    })
}

async fn commit_connected_client<R: Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    client: RpcClient,
    endpoint: String,
    owned_run: Option<u64>,
    setup: Option<&(bool, String, bool)>,
) -> Option<(u64, GatewayStatus, OnboardingStatus)> {
    let mut retired_supervisor = None;
    let committed = state
        .install_client_with_setup(client, endpoint, setup, |generation| match owned_run {
            Some(run) => crate::owned::try_claim_run_generation(app, run, generation),
            None => {
                retired_supervisor = crate::owned::retire_for_explicit_connect(app);
                true
            }
        })
        .await;
    if let Some(mut sup) = retired_supervisor {
        let _ = tokio::task::spawn_blocking(move || sup.stop()).await;
    }
    committed
}

fn resolve_connect_url(
    explicit: Option<String>,
    configured: Option<String>,
) -> Result<String, String> {
    explicit
        .filter(|raw| !raw.trim().is_empty())
        .or(configured)
        .ok_or_else(|| "No loopback gateway URL configured".to_owned())
}

async fn resolve_gateway_credential(state: &AppState) -> Result<Option<rpc::GatewayToken>, String> {
    if let Some(ticket) = state.take_pending_ticket().await {
        return Ok(Some(ticket));
    }
    load_gateway_token_async(state.home_dir()).await
}

async fn load_gateway_token_async(
    home: Option<PathBuf>,
) -> Result<Option<rpc::GatewayToken>, String> {
    let env_token = env::var(TOKEN_ENV_VAR).ok();
    tokio::task::spawn_blocking(move || rpc::resolve_token(home.as_deref(), env_token))
        .await
        .expect("token resolution task should not panic")
        .map_err(|err| err.to_string())
}

async fn query_setup_status(client: &RpcClient) -> Option<(bool, String, bool)> {
    let reply = client
        .request::<Value>("setup.status", json!({}))
        .await
        .ok()?;
    sessions::parse_setup_status(&reply)
}

pub(super) async fn fetch_sessions_page(
    client: &RpcClient,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<SessionListPage, String> {
    let clamped = sessions::clamp_session_limit(limit);
    let reply: Value = client
        .request(
            "session.list",
            json!({ "limit": clamped, "offset": offset.unwrap_or(0) }),
        )
        .await
        .map_err(|err| err.to_string())?;
    sessions::parse_session_list(reply)
}

async fn load_latest_session(
    client: &RpcClient,
    listed: &[sessions::SessionSummary],
) -> Result<Option<SessionHistory>, String> {
    let Some(newest) = listed.first() else {
        return Ok(None);
    };
    match client
        .request::<Value>("session.resume", json!({ "session_id": newest.id }))
        .await
    {
        Ok(reply) => Ok(sessions::parse_session_history(&newest.id, reply).ok()),
        Err(rpc::RpcError::Rpc { .. }) => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}
