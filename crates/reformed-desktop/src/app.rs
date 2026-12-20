//! The eframe application: the screens in [`ui`], and the `--exit-after-first-frame`
//! hook used by start-up smoke tests.

use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::onboarding::{OnboardingFlow, ProviderVerificationInput};
use crate::proposal_review::{
    ProposalDetailView, ProposalReviewAction, ProposalReviewState, ProposalSummaryItem,
};
use crate::ui::UiAction;
use crate::{bridge, ui};

const DEFAULT_VERIFY_RPC_TIMEOUT: Duration = Duration::from_secs(35);

/// Outcome of an off-paint `skills.proposals.*` JSON-RPC call tagged with its monotonic sequence
/// number so late responses from earlier selections never overwrite a newer selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalRpcOutcome {
    List {
        req_seq: u64,
        append: bool,
        result: Result<(Vec<ProposalSummaryItem>, Option<String>), String>,
    },
    Get {
        req_seq: u64,
        append_diff: bool,
        expected_revision_sha256: Option<String>,
        result: Result<ProposalDetailView, String>,
    },
    Mutated {
        req_seq: u64,
        proposal_id: String,
        result: Result<(), String>,
    },
}

/// Applies `outcome` to `state` only if its `req_seq` matches `latest_seq`, preventing stale
/// out-of-order responses from overwriting a newer selection or list page.
pub fn apply_proposal_outcome(
    state: &mut ProposalReviewState,
    latest_seq: u64,
    outcome: ProposalRpcOutcome,
) -> bool {
    let seq = match &outcome {
        ProposalRpcOutcome::List { req_seq, .. }
        | ProposalRpcOutcome::Get { req_seq, .. }
        | ProposalRpcOutcome::Mutated { req_seq, .. } => *req_seq,
    };
    if seq != latest_seq {
        return false;
    }
    state.busy = false;
    match outcome {
        ProposalRpcOutcome::List {
            append,
            result: Ok((items, next_cursor)),
            ..
        } => {
            state.last_error = None;
            if append {
                state.items.extend(items);
            } else {
                state.items = items;
            }
            state.next_cursor = next_cursor;
        }
        ProposalRpcOutcome::Get {
            append_diff: true,
            expected_revision_sha256,
            result: Ok(detail),
            ..
        } => {
            state.last_error = None;
            let rev = expected_revision_sha256
                .as_deref()
                .unwrap_or(&detail.summary.revision_sha256);
            state.append_diff_chunk(
                rev,
                &detail.unified_diff,
                detail.truncated,
                detail.next_offset,
            );
        }
        ProposalRpcOutcome::Get {
            append_diff: false,
            result: Ok(detail),
            ..
        } => {
            state.last_error = None;
            state.selected = Some(detail);
        }
        ProposalRpcOutcome::Mutated {
            proposal_id,
            result: Ok(()),
            ..
        } => {
            state.last_error = None;
            state.items.retain(|i| i.proposal_id != proposal_id);
            if state
                .selected
                .as_ref()
                .is_some_and(|s| s.summary.proposal_id == proposal_id)
            {
                state.selected = None;
            }
        }
        ProposalRpcOutcome::List {
            result: Err(err), ..
        }
        | ProposalRpcOutcome::Get {
            result: Err(err), ..
        }
        | ProposalRpcOutcome::Mutated {
            result: Err(err), ..
        } => {
            state.last_error = Some(err);
        }
    }
    true
}

/// Off-paint provider verification handler invoked on a background thread.
pub type ProviderVerifier =
    Arc<dyn Fn(ProviderVerificationInput) -> Result<(), String> + Send + Sync>;

pub struct DesktopApp {
    state: ui::AppState,
    bridge: Option<bridge::Bridge>,
    provider_verifier: Option<ProviderVerifier>,
    verify_tx: mpsc::Sender<(u64, Result<(), String>)>,
    verify_rx: mpsc::Receiver<(u64, Result<(), String>)>,
    proposal_tx: mpsc::Sender<ProposalRpcOutcome>,
    proposal_rx: mpsc::Receiver<ProposalRpcOutcome>,
    proposal_req_seq: u64,
    verify_timeout: Duration,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    last_confirmed_seq: u64,
    exit_after_first_frame: bool,
    reported: bool,
    close_blocked: bool,
}

/// The window's size, title and event loop.
pub fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(ui::TITLE)
            .with_inner_size([720.0, 480.0])
            .with_min_inner_size([360.0, 240.0])
            // No icon of our own yet; an empty one keeps the toolkit's off the window.
            .with_icon(std::sync::Arc::new(egui::IconData::default())),
        // winit prefers Wayland whenever WAYLAND_DISPLAY is set, and a
        // dependency links the Wayland back end in; this app runs on X11
        // (XWayland on a Wayland desktop) until native Wayland is tested.
        #[cfg(target_os = "linux")]
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::x11::EventLoopBuilderExtX11;
            builder.with_x11();
        })),
        ..Default::default()
    }
}

impl DesktopApp {
    pub fn new(state: ui::AppState, exit_after_first_frame: bool) -> Self {
        let (verify_tx, verify_rx) = mpsc::channel();
        let (proposal_tx, proposal_rx) = mpsc::channel();
        Self {
            state,
            bridge: None,
            provider_verifier: None,
            verify_tx,
            verify_rx,
            proposal_tx,
            proposal_rx,
            proposal_req_seq: 0,
            verify_timeout: DEFAULT_VERIFY_RPC_TIMEOUT,
            wake: None,
            last_confirmed_seq: 0,
            exit_after_first_frame,
            reported: false,
            close_blocked: false,
        }
    }

    /// Configures the initial onboarding flow (for first-run or explicit policy gating).
    pub fn with_onboarding(mut self, onboarding: OnboardingFlow) -> Self {
        self.state.onboarding = onboarding;
        self
    }

    /// Attaches an off-paint provider verification handler for onboarding.
    pub fn with_provider_verifier(mut self, verifier: ProviderVerifier) -> Self {
        self.provider_verifier = Some(verifier);
        self
    }

    /// Overrides the bounded deadline for off-paint `provider.verify_key` replies.
    pub fn with_verify_timeout(mut self, timeout: Duration) -> Self {
        self.verify_timeout = timeout;
        self
    }

    /// Attaches a live [`bridge::Bridge`] after UI construction, keeping unit tests and
    /// `--exit-after-first-frame` decoupled from engine startup.
    pub fn with_bridge(mut self, bridge: bridge::Bridge) -> Self {
        self.state.engine_status = Some(bridge.status());
        self.state.chat = Some(bridge.chat_snapshot());
        self.bridge = Some(bridge);
        self
    }

    /// Builds the desktop app for production or smoke-test startup. When
    /// `exit_after_first_frame` is true, no engine bridge or onboarding modal is started.
    pub fn build(
        ctx: &egui::Context,
        fonts: Option<egui::FontDefinitions>,
        home: &Path,
        exit_after_first_frame: bool,
    ) -> Self {
        let config = (!exit_after_first_frame).then(|| crate::engine::Config::discover(home));
        let app = Self::build_from(ctx, fonts, config, exit_after_first_frame);
        if exit_after_first_frame {
            return app;
        }
        app.with_onboarding(crate::onboarding::detect_initial_onboarding(home))
    }

    /// Builds the desktop app in either owned-ephemeral or attached-shared gateway mode.
    pub fn build_for_mode(
        ctx: &egui::Context,
        fonts: Option<egui::FontDefinitions>,
        home: &Path,
        attach_gateway: bool,
        exit_after_first_frame: bool,
    ) -> Self {
        if attach_gateway {
            let provider = Arc::new(crate::engine::LocalSocketProvider::new(home.to_path_buf()));
            Self::build_attached(ctx, fonts, home, provider, exit_after_first_frame)
        } else {
            Self::build(ctx, fonts, home, exit_after_first_frame)
        }
    }

    /// Builds the desktop app attached to an existing shared persistent gateway without
    /// spawning or taking process ownership of it.
    pub fn build_attached(
        ctx: &egui::Context,
        fonts: Option<egui::FontDefinitions>,
        home: &Path,
        provider: Arc<dyn crate::engine::SharedProvider>,
        exit_after_first_frame: bool,
    ) -> Self {
        let wake_ctx = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake_ctx.request_repaint());
        let mut app = Self::new(ui::setup(ctx, fonts), exit_after_first_frame);
        app.wake = Some(Arc::clone(&wake));
        if exit_after_first_frame {
            return app;
        }
        app.with_bridge(bridge::Bridge::attach_shared(provider, wake))
            .with_onboarding(crate::onboarding::detect_initial_onboarding(home))
    }

    /// Builds the desktop app from an optional resolved engine config.
    pub fn build_from(
        ctx: &egui::Context,
        fonts: Option<egui::FontDefinitions>,
        config: Option<Result<crate::engine::Config, String>>,
        exit_after_first_frame: bool,
    ) -> Self {
        let wake_ctx = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake_ctx.request_repaint());
        let mut app = Self::new(ui::setup(ctx, fonts), exit_after_first_frame);
        app.wake = Some(Arc::clone(&wake));
        let Some(config) = config else {
            return app;
        };
        app.with_bridge(bridge::Bridge::start_from(config, wake))
    }

    /// Mutable access to the UI state for deterministic integration tests.
    pub fn state_mut(&mut self) -> &mut ui::AppState {
        &mut self.state
    }

    fn sync_from_bridge(&mut self, closing: bool) {
        while let Ok((request_id, outcome)) = self.verify_rx.try_recv() {
            self.state
                .onboarding
                .apply_verification_result(request_id, outcome);
        }
        while let Ok(outcome) = self.proposal_rx.try_recv() {
            apply_proposal_outcome(&mut self.state.proposals, self.proposal_req_seq, outcome);
        }
        let Some(bridge) = &self.bridge else {
            return;
        };
        self.state.engine_status = Some(bridge.status());
        let showing_chat =
            !closing && self.state.screen == ui::Screen::Home && !self.state.onboarding.is_active();
        let snap = bridge.chat_for_frame(showing_chat);
        if snap.confirmed_seq > self.last_confirmed_seq {
            self.last_confirmed_seq = snap.confirmed_seq;
            if snap.confirmed_prompt.as_deref() == Some(self.state.composer.as_str()) {
                self.state.composer.clear();
            }
        }
        self.state.chat = Some(snap);
    }

    fn dispatch_actions(&mut self) {
        let actions = self.state.take_actions();
        for action in actions {
            match action {
                UiAction::VerifyProvider(req) => {
                    if !self.state.onboarding.can_dispatch_request(&req) {
                        continue;
                    }
                    let request_id = req.request_id();
                    if let Some(verifier) = &self.provider_verifier {
                        let verifier = Arc::clone(verifier);
                        let tx = self.verify_tx.clone();
                        let wake = self.wake.clone();
                        std::thread::spawn(move || {
                            let outcome = verifier(req);
                            let _ = tx.send((request_id, outcome));
                            if let Some(wake) = wake {
                                wake();
                            }
                        });
                    } else if let Some(reply) = self.bridge.as_ref().and_then(|bridge| {
                        bridge.request::<serde_json::Value>(
                            "provider.verify_key",
                            verify_key_rpc_params(&req),
                        )
                    }) {
                        let tx = self.verify_tx.clone();
                        let wake = self.wake.clone();
                        let timeout = self.verify_timeout;
                        std::thread::spawn(move || {
                            let outcome = wait_verify_reply(reply, timeout);
                            let _ = tx.send((request_id, outcome));
                            if let Some(wake) = wake {
                                wake();
                            }
                        });
                    } else {
                        self.state.onboarding.apply_verification_result(
                            request_id,
                            Err("Provider verification service is not connected.".to_string()),
                        );
                    }
                }
                UiAction::Submit(text) => {
                    if let Some(bridge) = &self.bridge {
                        let _ = bridge.submit_prompt(&text);
                    }
                }
                UiAction::ResolveUncertainty => {
                    if let Some(bridge) = &self.bridge {
                        bridge.resolve_uncertainty();
                    }
                }
                UiAction::Reconnect => {
                    if let Some(bridge) = &self.bridge {
                        let _ = bridge.reconnect();
                    }
                }
                UiAction::RestartEngine => {
                    if let Some(bridge) = &self.bridge {
                        let _ = bridge.restart_engine();
                    }
                }
                UiAction::RefreshProposals => {
                    self.dispatch_proposal_list(None, false);
                }
                UiAction::ProposalReview(act) => {
                    self.dispatch_proposal_action(act);
                }
                UiAction::UpdateSessionDefaults(patch) => {
                    if let Some(bridge) = &self.bridge {
                        let _ = bridge.update_session_defaults(patch);
                    }
                }
            }
        }
    }

    fn dispatch_proposal_list(&mut self, cursor: Option<String>, append: bool) {
        self.proposal_req_seq = self.proposal_req_seq.saturating_add(1);
        let req_seq = self.proposal_req_seq;
        let params = match cursor {
            Some(c) => serde_json::json!({ "cursor": c }),
            None => serde_json::json!({}),
        };
        let Some(reply) = self
            .bridge
            .as_ref()
            .and_then(|b| b.request::<serde_json::Value>("skills.proposals.list", params))
        else {
            apply_proposal_outcome(
                &mut self.state.proposals,
                req_seq,
                ProposalRpcOutcome::List {
                    req_seq,
                    append,
                    result: Err("Gateway is not connected.".into()),
                },
            );
            return;
        };
        self.state.proposals.busy = true;
        let tx = self.proposal_tx.clone();
        let wake = self.wake.clone();
        let timeout = self.verify_timeout;
        std::thread::spawn(move || {
            let result = wait_rpc_reply(reply, timeout).and_then(parse_proposal_list_response);
            let _ = tx.send(ProposalRpcOutcome::List {
                req_seq,
                append,
                result,
            });
            if let Some(wake) = wake {
                wake();
            }
        });
    }

    fn dispatch_proposal_action(&mut self, action: ProposalReviewAction) {
        match action {
            ProposalReviewAction::LoadMore { cursor } => {
                self.dispatch_proposal_list(Some(cursor), true);
            }
            ProposalReviewAction::Select {
                proposal_id,
                revision_sha256,
            } => {
                self.dispatch_proposal_get(proposal_id, revision_sha256, 0, false);
            }
            ProposalReviewAction::LoadMoreDiff {
                proposal_id,
                revision_sha256,
                offset,
            } => {
                self.dispatch_proposal_get(proposal_id, revision_sha256, offset, true);
            }
            ProposalReviewAction::Approve {
                proposal_id,
                revision_sha256,
            } => {
                self.dispatch_proposal_mutate(
                    "skills.proposals.approve",
                    proposal_id,
                    revision_sha256,
                );
            }
            ProposalReviewAction::Reject {
                proposal_id,
                revision_sha256,
            } => {
                self.dispatch_proposal_mutate(
                    "skills.proposals.reject",
                    proposal_id,
                    revision_sha256,
                );
            }
        }
    }

    fn dispatch_proposal_get(
        &mut self,
        proposal_id: String,
        revision_sha256: String,
        diff_offset: usize,
        append_diff: bool,
    ) {
        self.proposal_req_seq = self.proposal_req_seq.saturating_add(1);
        let req_seq = self.proposal_req_seq;
        let params = proposal_get_rpc_params(&proposal_id, &revision_sha256, diff_offset);
        let Some(reply) = self
            .bridge
            .as_ref()
            .and_then(|b| b.request::<serde_json::Value>("skills.proposals.get", params))
        else {
            apply_proposal_outcome(
                &mut self.state.proposals,
                req_seq,
                ProposalRpcOutcome::Get {
                    req_seq,
                    append_diff,
                    expected_revision_sha256: Some(revision_sha256),
                    result: Err("Gateway is not connected.".into()),
                },
            );
            return;
        };
        self.state.proposals.busy = true;
        let tx = self.proposal_tx.clone();
        let wake = self.wake.clone();
        let timeout = self.verify_timeout;
        std::thread::spawn(move || {
            let result = wait_rpc_reply(reply, timeout).and_then(parse_proposal_detail_response);
            let _ = tx.send(ProposalRpcOutcome::Get {
                req_seq,
                append_diff,
                expected_revision_sha256: Some(revision_sha256),
                result,
            });
            if let Some(wake) = wake {
                wake();
            }
        });
    }

    fn dispatch_proposal_mutate(
        &mut self,
        method: &'static str,
        proposal_id: String,
        revision_sha256: String,
    ) {
        self.proposal_req_seq = self.proposal_req_seq.saturating_add(1);
        let req_seq = self.proposal_req_seq;
        let params = proposal_mutation_rpc_params(&proposal_id, &revision_sha256);
        let Some(reply) = self
            .bridge
            .as_ref()
            .and_then(|b| b.request::<serde_json::Value>(method, params))
        else {
            apply_proposal_outcome(
                &mut self.state.proposals,
                req_seq,
                ProposalRpcOutcome::Mutated {
                    req_seq,
                    proposal_id,
                    result: Err("Gateway is not connected.".into()),
                },
            );
            return;
        };
        self.state.proposals.busy = true;
        let tx = self.proposal_tx.clone();
        let wake = self.wake.clone();
        let timeout = self.verify_timeout;
        std::thread::spawn(move || {
            let result = wait_rpc_reply(reply, timeout).map(|_| ());
            let _ = tx.send(ProposalRpcOutcome::Mutated {
                req_seq,
                proposal_id,
                result,
            });
            if let Some(wake) = wake {
                wake();
            }
        });
    }
}

/// Builds `skills.proposals.get` JSON-RPC params mapping `revision_sha256` to
/// `expected_revision_sha256` and including `diff_offset`.
pub fn proposal_get_rpc_params(
    proposal_id: &str,
    revision_sha256: &str,
    diff_offset: usize,
) -> serde_json::Value {
    serde_json::json!({
        "proposal_id": proposal_id,
        "expected_revision_sha256": revision_sha256,
        "diff_offset": diff_offset,
    })
}

/// Builds `skills.proposals.approve` / `skills.proposals.reject` JSON-RPC params mapping
/// `revision_sha256` to `expected_revision_sha256`.
pub fn proposal_mutation_rpc_params(proposal_id: &str, revision_sha256: &str) -> serde_json::Value {
    serde_json::json!({
        "proposal_id": proposal_id,
        "expected_revision_sha256": revision_sha256,
    })
}

fn wait_rpc_reply(
    mut reply: crate::client::Reply<serde_json::Value>,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = reply.poll() {
            return result.map_err(|e| e.to_string());
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for gateway response.".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn parse_summary_item(v: &serde_json::Value) -> Result<ProposalSummaryItem, String> {
    let str_field = |k: &str| {
        v.get(k)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("missing string field '{k}'"))
    };
    Ok(ProposalSummaryItem {
        proposal_id: str_field("proposal_id")?,
        target_skill_id: str_field("target_skill_id")?,
        revision_sha256: str_field("revision_sha256")?,
        original_sha256: v
            .get("original_sha256")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        proposed_sha256: str_field("proposed_sha256")?,
    })
}

fn parse_proposal_list_response(
    val: serde_json::Value,
) -> Result<(Vec<ProposalSummaryItem>, Option<String>), String> {
    let items_arr = val
        .get("items")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "missing 'items' array in skills.proposals.list response".to_owned())?;
    let mut items = Vec::with_capacity(items_arr.len());
    for entry in items_arr {
        items.push(parse_summary_item(entry)?);
    }
    let next_cursor = val
        .get("next_cursor")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok((items, next_cursor))
}

fn parse_proposal_detail_response(val: serde_json::Value) -> Result<ProposalDetailView, String> {
    let summary = val
        .get("summary")
        .ok_or_else(|| "missing 'summary' in skills.proposals.get response".to_owned())
        .and_then(parse_summary_item)?;
    let unified_diff = val
        .get("unified_diff")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing 'unified_diff' in skills.proposals.get response".to_owned())?
        .to_owned();
    let truncated = val
        .get("truncated")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let next_offset = val
        .get("next_offset")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());
    Ok(ProposalDetailView {
        summary,
        unified_diff,
        truncated,
        next_offset,
    })
}

impl eframe::App for DesktopApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let closing = ui.input(|input| input.viewport().close_requested());
        self.sync_from_bridge(closing);
        ui::show(ui, &mut self.state);
        self.dispatch_actions();
        if closing {
            self.close_blocked = self
                .bridge
                .as_ref()
                .is_some_and(|b| b.prepare_close().is_err());
            if self.close_blocked {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        }
        if self.close_blocked {
            egui::Modal::new(ui.scope_id().with("interrupted_turn")).show(ui.ctx(), |ui| {
                ui.heading("Could not save this session for reopening");
                ui.label("A tool may already have run. Keep this window open to check the result or try closing again.");
                if ui.button("Keep open").clicked() {
                    self.close_blocked = false;
                }
                if ui.button("Close without saving").clicked() {
                    self.close_blocked = false;
                    if let Some(bridge) = &self.bridge {
                        bridge.close_without_saving();
                    }
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        }
        if self.exit_after_first_frame {
            // The window may draw again, or the pass be repeated, before the
            // close takes effect: ask every time, report once.
            if !std::mem::replace(&mut self.reported, true) {
                report_back_end(frame);
            }
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Builds `provider.verify_key` JSON-RPC parameters without `base_url`.
///
/// Zeroisation boundary: API keys are zeroised in the onboarding widget and
/// [`ProviderVerificationInput`]; the local loopback JSON-RPC payload holds a
/// short-lived plaintext string for the duration of dispatch.
fn verify_key_rpc_params(req: &ProviderVerificationInput) -> serde_json::Value {
    let mut params = serde_json::Map::new();
    params.insert(
        "provider".into(),
        serde_json::Value::String(req.provider().into()),
    );
    if let Some(api_key) = req.api_key() {
        params.insert("api_key".into(), serde_json::Value::String(api_key.into()));
    }
    if let Some(model) = req.model() {
        params.insert("model".into(), serde_json::Value::String(model.into()));
    }
    serde_json::Value::Object(params)
}

fn parse_verify_key_response(
    result: Result<serde_json::Value, crate::client::Error>,
) -> Result<(), String> {
    match result {
        Ok(val) if val.get("valid").and_then(serde_json::Value::as_bool) == Some(true) => Ok(()),
        Ok(val) => {
            let reason = val
                .get("error")
                .or_else(|| val.get("reason"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Credential verification failed.");
            Err(reason.to_owned())
        }
        Err(err) => Err(err.to_string()),
    }
}

fn wait_verify_reply(
    mut reply: crate::client::Reply<serde_json::Value>,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = reply.poll() {
            return parse_verify_key_response(result);
        }
        if Instant::now() >= deadline {
            return Err("Provider verification timed out waiting for gateway response.".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn report_back_end(frame: &eframe::Frame) {
    if let Some(render) = frame.wgpu_render_state() {
        let adapter = render.adapter.get_info();
        eprintln!("wgpu back end: {:?} ({})", adapter.backend, adapter.name);
    }
}
