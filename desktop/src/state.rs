//! Application state shared across Tauri IPC commands without poisoning mutexes.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio::sync::watch;

use crate::gateway::GATEWAY_PROTOCOL;
use crate::gateway::GatewayMode;
use crate::gateway::GatewayStatus;
use crate::onboarding;
use crate::onboarding::OnboardingStatus;
use crate::rpc::GatewayToken;
use crate::rpc::RpcClient;

/// Window title matching the existing desktop identity.
pub const TITLE: &str = "Reformed Agent Desktop";
/// Easter egg shown on the About view once 'semper' is typed.
pub const MOTTO: &str = "Semper reformanda: always reforming.";
/// Active runtime identifier printed for smoke diagnostics.
pub const RUNTIME_NAME: &str = "tauri-v2-wry";

/// User-selected UI colour theme preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    fn to_u8(self) -> u8 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Light,
            2 => Self::Dark,
            _ => Self::System,
        }
    }
}

/// Application metadata returned by the `app_info` IPC command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub name: String,
    pub binary: String,
    pub version: String,
    pub license: String,
    pub repository: String,
    pub motto: String,
    pub theme: ThemePreference,
    pub attach_gateway: bool,
    pub exit_after_first_frame: bool,
}

/// Acknowledgement returned by the `first_frame_ready` IPC command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstFrameAck {
    pub acknowledged: bool,
    pub will_exit: bool,
    pub runtime: String,
}

/// Shared Tauri managed state using atomics, `watch`, and async `Mutex` (zero lock poisoning).
pub struct AppState {
    theme: AtomicU8,
    first_frame_signaled: AtomicBool,
    attach_gateway: bool,
    exit_after_first_frame: bool,
    home_dir: Option<PathBuf>,
    gateway_status: watch::Sender<GatewayStatus>,
    onboarding: watch::Sender<OnboardingStatus>,
    connection_gen: AtomicU64,
    live_client: Mutex<Option<(u64, RpcClient)>>,
    active_handle: watch::Sender<Option<RpcClient>>,
    pending_ticket: Box<Mutex<Option<GatewayToken>>>,
    launch_id: Box<str>,
    op_counter: AtomicU64,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("theme", &self.theme())
            .field("attach_gateway", &self.attach_gateway)
            .field("exit_after_first_frame", &self.exit_after_first_frame)
            .finish()
    }
}

impl AppState {
    /// Creates initial application state without a home directory override.
    #[must_use]
    pub fn new(
        attach_gateway: bool,
        exit_after_first_frame: bool,
        gateway_endpoint: Option<String>,
    ) -> Self {
        Self::with_home(
            attach_gateway,
            exit_after_first_frame,
            gateway_endpoint,
            None,
        )
    }

    /// Creates initial application state anchored to an optional Hermes home directory.
    #[must_use]
    pub fn with_home(
        attach_gateway: bool,
        exit_after_first_frame: bool,
        gateway_endpoint: Option<String>,
        home_dir: Option<PathBuf>,
    ) -> Self {
        let mode = if attach_gateway {
            GatewayMode::Attached
        } else {
            GatewayMode::Owned
        };
        let initial_gateway = GatewayStatus {
            mode,
            state: "standby".to_owned(),
            protocol: GATEWAY_PROTOCOL.to_owned(),
            loopback_only: true,
            endpoint: gateway_endpoint,
            detail: None,
        };
        let initial_onboarding = onboarding::detect_local_onboarding(home_dir.as_deref());
        let (gateway_status, _) = watch::channel(initial_gateway);
        let (onboarding_tx, _) = watch::channel(initial_onboarding);
        let (active_handle, _) = watch::channel(None);
        Self {
            theme: AtomicU8::new(ThemePreference::System.to_u8()),
            first_frame_signaled: AtomicBool::new(false),
            attach_gateway,
            exit_after_first_frame,
            home_dir,
            gateway_status,
            onboarding: onboarding_tx,
            connection_gen: AtomicU64::new(0),
            live_client: Mutex::new(None),
            active_handle,
            pending_ticket: Box::new(Mutex::new(None)),
            launch_id: generate_launch_id().into_boxed_str(),
            op_counter: AtomicU64::new(1),
        }
    }

    /// Stores a one-use local-mode ticket in Rust memory for the next `connect_gateway` dial.
    pub async fn set_pending_ticket(&self, ticket: GatewayToken) {
        *self.pending_ticket.lock().await = Some(ticket);
    }

    /// Takes and consumes any pending one-use ticket stored for the next dial.
    pub async fn take_pending_ticket(&self) -> Option<GatewayToken> {
        self.pending_ticket.lock().await.take()
    }

    /// Returns whether this instance owns an ephemeral child gateway rather than attaching.
    #[must_use]
    pub fn is_owned_mode(&self) -> bool {
        !self.attach_gateway
    }

    /// Returns the configured Hermes home directory, if known.
    #[must_use]
    pub fn home_dir(&self) -> Option<PathBuf> {
        self.home_dir.clone()
    }

    /// Returns the currently active theme preference.
    #[must_use]
    pub fn theme(&self) -> ThemePreference {
        ThemePreference::from_u8(self.theme.load(Ordering::Relaxed))
    }

    /// Updates and returns the theme preference.
    pub fn set_theme(&self, theme: ThemePreference) -> ThemePreference {
        self.theme.store(theme.to_u8(), Ordering::Relaxed);
        theme
    }

    /// Builds the `app_info` snapshot.
    #[must_use]
    pub fn app_info(&self) -> AppInfo {
        AppInfo {
            name: TITLE.to_owned(),
            binary: "reformed-desktop".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            license: env!("CARGO_PKG_LICENSE").to_owned(),
            repository: env!("CARGO_PKG_REPOSITORY").to_owned(),
            motto: MOTTO.to_owned(),
            theme: self.theme(),
            attach_gateway: self.attach_gateway,
            exit_after_first_frame: self.exit_after_first_frame,
        }
    }

    /// Returns the live `gateway_status` snapshot.
    #[must_use]
    pub fn gateway_status(&self) -> GatewayStatus {
        self.gateway_status.borrow().clone()
    }

    /// Updates the gateway status snapshot from the owned engine supervisor.
    pub fn update_owned_status(
        &self,
        state_label: &str,
        endpoint: Option<String>,
        detail: Option<String>,
    ) -> GatewayStatus {
        self.gateway_status.send_modify(|status| {
            status.state = state_label.to_owned();
            status.endpoint = endpoint;
            status.detail = detail;
        });
        self.gateway_status()
    }

    /// Synchronously requests closure of any active RPC client without blocking or poisoning.
    pub fn close_active_client_now(&self) {
        if let Some(client) = self.active_handle.send_replace(None) {
            client.close();
        }
    }

    /// Closes and clears the installed RPC client only if `generation` is still current.
    pub async fn close_client_for_generation(&self, generation: u64) -> bool {
        let client = {
            let mut guard = self.live_client.lock().await;
            if guard
                .as_ref()
                .is_none_or(|(active_gen, _)| *active_gen != generation)
            {
                return false;
            }
            self.active_handle.send_replace(None);
            guard.take().expect("active generation verified above").1
        };
        client.close();
        true
    }

    /// Installs a new live RPC client, marks the gateway connected, and closes any prior socket.
    pub async fn install_client(
        &self,
        client: RpcClient,
        endpoint: String,
    ) -> (u64, GatewayStatus) {
        self.install_client_if(client, endpoint, |_| true)
            .await
            .expect("unconditional install predicate always accepts")
    }

    /// Atomically checks `accept(next_generation)` under the connection lock before installing
    /// `client`. When `accept` returns `false`, closes only `client`, leaves `connection_gen`
    /// unchanged, and preserves any currently installed connection.
    pub async fn install_client_if(
        &self,
        client: RpcClient,
        endpoint: String,
        accept: impl FnOnce(u64) -> bool,
    ) -> Option<(u64, GatewayStatus)> {
        self.install_client_with_setup(client, endpoint, None, accept)
            .await
            .map(|(generation, status, _)| (generation, status))
    }

    /// Atomically installs `client` and applies an optional `setup.status` tuple under the
    /// connection lock only when `accept(next_generation)` returns `true`.
    pub(crate) async fn install_client_with_setup(
        &self,
        client: RpcClient,
        endpoint: String,
        setup: Option<&(bool, String, bool)>,
        accept: impl FnOnce(u64) -> bool,
    ) -> Option<(u64, GatewayStatus, OnboardingStatus)> {
        let protocol = client.protocol_name().to_owned();
        let installed = {
            let mut guard = self.live_client.lock().await;
            let generation = self.connection_gen.load(Ordering::Acquire) + 1;
            if !accept(generation) {
                None
            } else {
                self.connection_gen.store(generation, Ordering::Release);
                self.active_handle.send_replace(Some(client.clone()));
                let previous = guard.replace((generation, client.clone()));
                self.gateway_status.send_modify(|st| {
                    st.state = "connected".to_owned();
                    st.protocol = protocol;
                    st.endpoint = Some(endpoint);
                    st.detail = None;
                });
                if let Some((ready, reason, configured)) = setup {
                    self.onboarding.send_modify(|st| {
                        *st = st.with_gateway_setup(*ready, reason, *configured);
                    });
                }
                Some((
                    generation,
                    previous,
                    self.gateway_status(),
                    self.onboarding_status(),
                ))
            }
        };
        match installed {
            Some((generation, previous, status, onboarding)) => {
                if let Some((_, old)) = previous {
                    old.close();
                }
                Some((generation, status, onboarding))
            }
            None => {
                client.close();
                None
            }
        }
    }

    /// Returns whether `generation` still matches the currently active gateway connection.
    #[must_use]
    pub fn is_current_connection(&self, generation: u64) -> bool {
        self.connection_gen.load(Ordering::Acquire) == generation
    }

    /// Returns the live gateway status only when `generation` is still installed and active.
    pub async fn live_status_for(&self, generation: u64) -> Option<GatewayStatus> {
        let guard = self.live_client.lock().await;
        let (active_gen, _) = guard.as_ref()?;
        if *active_gen != generation {
            return None;
        }
        Some(self.gateway_status())
    }

    /// Runs `emit` while holding the connection lock only if `generation` is still current.
    pub async fn with_current_connection(&self, generation: u64, emit: impl FnOnce()) -> bool {
        let guard = self.live_client.lock().await;
        if guard
            .as_ref()
            .is_none_or(|(active_gen, _)| *active_gen != generation)
        {
            return false;
        }
        emit();
        true
    }

    /// Clears the live client, updates status to disconnected, and invokes `emit` while holding
    /// the connection lock, only when `generation` is still current.
    pub async fn disconnect_and_emit(&self, generation: u64, emit: impl FnOnce()) -> bool {
        let mut guard = self.live_client.lock().await;
        if guard
            .as_ref()
            .is_none_or(|(active_gen, _)| *active_gen != generation)
        {
            return false;
        }
        guard.take();
        self.active_handle.send_replace(None);
        self.gateway_status.send_modify(|status| {
            status.state = "disconnected".to_owned();
            status.detail = None;
        });
        emit();
        true
    }

    /// Returns a clone of the active RPC client or an actionable error when disconnected.
    pub async fn active_client(&self) -> Result<RpcClient, String> {
        self.live_client
            .lock()
            .await
            .as_ref()
            .map(|(_, client)| client.clone())
            .ok_or_else(|| {
                "Gateway is not connected. Connect to a loopback gateway first.".to_owned()
            })
    }

    /// Allocates a canonical client operation identifier (`>= 16` ASCII characters) scoped to
    /// this launch's random namespace so sequence numbers never collide across restarts.
    #[must_use]
    pub fn next_op_id(&self, prefix: &str) -> String {
        let seq = self.op_counter.fetch_add(1, Ordering::Relaxed);
        format!("desktop-{prefix}-{}-{seq:08x}", self.launch_id)
    }

    /// Returns the current non-blocking onboarding status snapshot.
    #[must_use]
    pub fn onboarding_status(&self) -> OnboardingStatus {
        self.onboarding.borrow().clone()
    }

    /// Dismisses the non-blocking onboarding banner and returns the updated snapshot.
    pub fn dismiss_onboarding(&self) -> OnboardingStatus {
        self.onboarding.send_modify(|status| {
            *status = status.dismiss();
        });
        self.onboarding_status()
    }

    /// Updates onboarding state from an authoritative live gateway `setup.status` reply.
    pub fn apply_gateway_setup(
        &self,
        ready: bool,
        reason: &str,
        provider_configured: bool,
    ) -> OnboardingStatus {
        self.onboarding.send_modify(|status| {
            *status = status.with_gateway_setup(ready, reason, provider_configured);
        });
        self.onboarding_status()
    }

    /// Updates onboarding state from an authoritative live gateway `setup.status` reply
    /// only while `generation` remains the active connection under the connection lock.
    pub async fn apply_gateway_setup_for(
        &self,
        generation: u64,
        ready: bool,
        reason: &str,
        provider_configured: bool,
    ) -> OnboardingStatus {
        let guard = self.live_client.lock().await;
        if guard
            .as_ref()
            .is_some_and(|(active_gen, _)| *active_gen == generation)
        {
            self.onboarding.send_modify(|status| {
                *status = status.with_gateway_setup(ready, reason, provider_configured);
            });
        }
        self.onboarding_status()
    }

    /// Marks first-frame readiness; returns true only on the first call when auto-exit is armed.
    pub fn mark_first_frame_ready(&self) -> bool {
        let was_signaled = self.first_frame_signaled.swap(true, Ordering::SeqCst);
        self.exit_after_first_frame && !was_signaled
    }
}

fn generate_launch_id() -> String {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut parts = [0_u64; 2];
    for (idx, slot) in parts.iter_mut().enumerate() {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(pid);
        hasher.write_u128(nanos);
        hasher.write_usize(idx);
        *slot = hasher.finish();
    }
    format!("{:016x}{:016x}", parts[0], parts[1])
}

#[path = "profile.rs"]
pub(crate) mod profile;

pub use profile::resolve_home_dir;
pub use profile::select_home_override;
pub use profile::user_home_dir;

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
