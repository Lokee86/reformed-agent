//! Production wiring tests for Desktop D3c onboarding detection, effective cloud policy,
//! bounded off-paint `provider.verify_key` gateway RPC dispatch and composer layout.

#[allow(dead_code)]
#[path = "support/chat_helpers.rs"]
mod chat_helpers;
#[allow(dead_code)]
#[path = "support/fake.rs"]
mod fake;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chat_helpers::{ready_with_epoch, rpc_error, rpc_reply, token, wait_until};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use fake::{Behaviour, Fake, Log, Ws};
use futures::{SinkExt, StreamExt};
use reformed_desktop::app::DesktopApp;
use reformed_desktop::bridge::{Bridge, Status, MAX_NOTIFICATIONS};
use reformed_desktop::chat::{
    ChatMessage, ChatSnapshot, MessageStatus, Role, SessionLifecycle, SubmitState,
};
use reformed_desktop::client::{Client, Options};
use reformed_desktop::onboarding::{
    detect_initial_onboarding, OnboardingFlow, OnboardingState, ProviderChoice,
};
use reformed_desktop::ui::{self, UiAction};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

fn verify_key_script(
    mut ws: Ws,
    log: Log,
    _conn_num: usize,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        ws.send(ready_with_epoch("ep-verify")).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let req: Value = serde_json::from_str(text.as_str()).unwrap();
            let id = &req["id"];
            let method = req["method"].as_str().unwrap();
            match method {
                "session.create" => {
                    ws.send(rpc_reply(id, json!({ "session_id": "sess-v1" })))
                        .await
                        .unwrap();
                }
                "provider.verify_key" => {
                    let params = &req["params"];
                    assert!(
                        params.get("base_url").is_none(),
                        "provider.verify_key must never send client base_url: {params}"
                    );
                    let provider = params["provider"].as_str().unwrap_or("");
                    let api_key = params.get("api_key").and_then(Value::as_str);
                    log.push(format!("verify:{provider}:{}", api_key.is_some()));
                    match api_key {
                        Some("sk-invalid") => {
                            ws.send(rpc_reply(
                                id,
                                json!({ "valid": false, "reason": "unauthorized" }),
                            ))
                            .await
                            .unwrap();
                        }
                        Some("sk-malformed") => {
                            ws.send(rpc_reply(id, json!({ "status": "ok" })))
                                .await
                                .unwrap();
                        }
                        Some("sk-rpc-err") => {
                            ws.send(rpc_error(id, 5003, "provider error"))
                                .await
                                .unwrap();
                        }
                        Some("sk-stall") => {
                            // Never reply so bounded timeout triggers.
                        }
                        _ => {
                            ws.send(rpc_reply(id, json!({ "valid": true })))
                                .await
                                .unwrap();
                        }
                    }
                }
                _ => {}
            }
        }
    })
}

#[test]
fn build_runs_onboarding_detection_and_respects_config_cloud_escalation_policy() {
    let home = tempfile::tempdir().unwrap();
    let home_smoke = home.path().to_owned();
    let mut smoke = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| DesktopApp::build(&cc.egui_ctx, None, &home_smoke, true));
    assert_eq!(
        smoke.state_mut().state_mut().onboarding.state(),
        &OnboardingState::Complete
    );

    let home_live = home.path().to_owned();
    let mut live = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| DesktopApp::build(&cc.egui_ctx, None, &home_live, false));
    assert_eq!(
        live.state_mut().state_mut().onboarding.state(),
        &OnboardingState::SelectProvider
    );

    // 1. Config-only safety.cloud_escalation: never blocks remote-only config and keeps onboarding open.
    let remote_only_home = tempfile::tempdir().unwrap();
    std::fs::write(
        remote_only_home.path().join("config.yaml"),
        "safety:\n  cloud_escalation: never\nllm_providers:\n  openai:\n    api_key: sk-remote\n",
    )
    .unwrap();
    let mut remote_flow = detect_initial_onboarding(remote_only_home.path());
    assert!(remote_flow.is_active());
    assert!(remote_flow.cloud_escalation_blocked());
    remote_flow.select_provider(ProviderChoice::OpenAi);
    remote_flow.set_api_key("sk-remote");
    assert!(remote_flow.is_destination_blocked());
    assert!(!remote_flow.can_verify());

    // 2. Configured remote Ollama URL is preserved across provider selection and blocked under policy.
    let remote_ollama_home = tempfile::tempdir().unwrap();
    std::fs::write(
        remote_ollama_home.path().join("config.yaml"),
        "safety:\n  cloud_escalation: never\nllm_providers:\n  ollama:\n    base_url: https://remote-ollama.example.com/v1\n",
    )
    .unwrap();
    let mut ollama_flow = detect_initial_onboarding(remote_ollama_home.path());
    assert!(ollama_flow.is_active());
    assert!(ollama_flow.cloud_escalation_blocked());
    ollama_flow.select_provider(ProviderChoice::Ollama);
    assert_eq!(
        ollama_flow.base_url(),
        "https://remote-ollama.example.com/v1"
    );
    assert!(ollama_flow.is_destination_blocked());
    assert!(!ollama_flow.can_verify());

    // 3. Unparseable, non-mapping, or non-UTF-8 existing config.yaml fails closed.
    for bad_bytes in [
        b"safety: [unclosed".as_slice(),
        b"plain-scalar".as_slice(),
        b"safety: true\n".as_slice(),
        b"safety:\n  cloud_escalation: 1\n".as_slice(),
        b"\xff\xfe".as_slice(),
    ] {
        let broken_home = tempfile::tempdir().unwrap();
        std::fs::write(broken_home.path().join("config.yaml"), bad_bytes).unwrap();
        let broken_flow = detect_initial_onboarding(broken_home.path());
        assert!(broken_flow.is_active());
        assert!(broken_flow.cloud_escalation_blocked());
    }

    // 4. Unreadable/inaccessible config.yaml path (e.g., directory at config.yaml) fails closed.
    let dir_cfg_home = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir_cfg_home.path().join("config.yaml")).unwrap();
    let dir_cfg_flow = detect_initial_onboarding(dir_cfg_home.path());
    assert!(dir_cfg_flow.is_active());
    assert!(dir_cfg_flow.cloud_escalation_blocked());
}

#[test]
fn desktop_app_validates_verify_key_payloads_and_enforces_bounded_timeout() {
    let fake = Fake::start(Behaviour::default(), verify_key_script);
    let (client, events) = Client::with_options(Options::default(), || {});
    let bridge = Bridge::from_client(
        client,
        events,
        MAX_NOTIFICATIONS,
        Arc::new(|_| {}),
        Arc::new(|| {}),
    );
    bridge.select_run(1);
    bridge.connect(fake.addr, token(), 1);
    wait_until("connected", || {
        matches!(bridge.status(), Status::Connected { .. })
    });

    let bridge_slot = Arc::new(Mutex::new(Some(bridge)));
    let bridge_for_app = Arc::clone(&bridge_slot);
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            let mut flow = OnboardingFlow::open_if_needed(false, false);
            flow.select_provider(ProviderChoice::OpenAi);
            flow.set_api_key("sk-invalid");
            flow.set_model("gpt-4o-mini");
            let req = flow.begin_verify().unwrap();
            let mut app = DesktopApp::build_from(&cc.egui_ctx, None, None, false)
                .with_bridge(bridge_for_app.lock().unwrap().take().unwrap())
                .with_verify_timeout(Duration::from_millis(120))
                .with_onboarding(flow);
            app.state_mut().actions.push(UiAction::VerifyProvider(req));
            app
        });

    let wait_failed = |harness: &mut Harness<'_, DesktopApp>, needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            harness.step();
            if let OnboardingState::VerificationFailed { message } =
                harness.state_mut().state_mut().onboarding.state()
            {
                assert!(
                    message.contains(needle),
                    "expected {needle:?} in {message:?}"
                );
                break;
            }
            assert!(Instant::now() < deadline, "never failed with {needle:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    // 1. {"valid": false, "reason": "unauthorized"} fails closed (never treated as Complete).
    wait_failed(&mut harness, "unauthorized");

    // 2. Malformed payload missing boolean `valid: true` fails closed.
    for (key, needle) in [
        ("sk-malformed", "Credential verification failed"),
        ("sk-rpc-err", "provider error"),
        ("sk-stall", "timed out"),
    ] {
        let onboarding = &mut harness.state_mut().state_mut().onboarding;
        onboarding.set_api_key(key);
        let req = onboarding.begin_verify().unwrap();
        harness
            .state_mut()
            .state_mut()
            .actions
            .push(UiAction::VerifyProvider(req));
        wait_failed(&mut harness, needle);
    }

    // 3. Valid local Ollama (`{"valid": true}`, no api_key) transitions to Complete.
    {
        let onboarding = &mut harness.state_mut().state_mut().onboarding;
        onboarding.select_provider(ProviderChoice::Ollama);
        let req = onboarding.begin_verify().unwrap();
        harness
            .state_mut()
            .state_mut()
            .actions
            .push(UiAction::VerifyProvider(req));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        harness.step();
        if matches!(
            harness.state_mut().state_mut().onboarding.state(),
            OnboardingState::Complete
        ) {
            break;
        }
        assert!(Instant::now() < deadline, "RPC success never settled");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn expanded_composer_stays_visible_in_constrained_window_with_populated_transcript() {
    for draft in ["l1\nl2\nl3\nl4\nl5\nl6".to_string(), "wrapped ".repeat(100)] {
        let mut state = ui::AppState::default();
        state.composer = draft;
        state.chat = Some(ChatSnapshot {
            lifecycle: SessionLifecycle::Ready {
                run: 1,
                session_id: "s1".into(),
                epoch: "e1".into(),
            },
            submit: SubmitState::Idle,
            transcript: (0..20)
                .map(|i| ChatMessage {
                    id: format!("m-{i}"),
                    role: Role::Assistant,
                    content: format!("Long assistant response line {i}"),
                    status: MessageStatus::Complete,
                })
                .collect(),
            last_seq: 0,
            last_error: None,
            confirmed_seq: 0,
            confirmed_prompt: None,
            defaults: Default::default(),
        });
        let mut harness = Harness::builder()
            .with_size(eframe::egui::vec2(400.0, 300.0))
            .allow_missing_glyphs()
            .build_ui_state(ui::show, state);
        harness.run();
        let send = harness.get_by_label("Send");
        let rect = send.rect();
        assert!(
            rect.min.y >= 0.0 && rect.max.y <= 300.0,
            "Send button rect {rect:?} fell outside 300px viewport"
        );
    }
}
