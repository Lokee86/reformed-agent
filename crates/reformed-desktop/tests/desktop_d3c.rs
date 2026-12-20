//! Desktop D3c onboarding state machine, endpoint policy, masked secret input,
//! modal containment, config detection, and off-paint verification lifecycle tests.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::accesskit::Role as A11yRole;
use eframe::egui::{Event as EguiEvent, Key, Modifiers};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use reformed_desktop::app::DesktopApp;
use reformed_desktop::chat::{ChatSnapshot, SessionLifecycle, SubmitState};
use reformed_desktop::onboarding::{
    detect_initial_onboarding, is_strict_loopback_http_url, OnboardingFlow, OnboardingState,
    ProviderChoice, DEFAULT_OLLAMA_BASE_URL,
};
use reformed_desktop::ui::{self, AppState, UiAction};

fn ready_chat() -> ChatSnapshot {
    ChatSnapshot {
        lifecycle: SessionLifecycle::Ready {
            run: 1,
            session_id: "s-d3c".into(),
            epoch: "ep-1".into(),
        },
        submit: SubmitState::Idle,
        transcript: Vec::new(),
        last_seq: 0,
        last_error: None,
        confirmed_seq: 0,
        confirmed_prompt: None,
        defaults: Default::default(),
    }
}

#[test]
fn loopback_validation_and_full_url_restrictions_block_remote_and_malformed_urls() {
    assert!(is_strict_loopback_http_url("http://127.0.0.1:11434/v1"));
    assert!(is_strict_loopback_http_url("https://localhost:8443/v1"));
    assert!(is_strict_loopback_http_url("http://[::1]:11434/v1"));
    assert!(is_strict_loopback_http_url("http://[::1]/v1"));
    assert!(!is_strict_loopback_http_url("ftp://127.0.0.1/v1"));
    assert!(!is_strict_loopback_http_url("http://127.1:11434/v1"));
    assert!(!is_strict_loopback_http_url("http://192.168.1.10:11434/v1"));
    assert!(!is_strict_loopback_http_url("https://evil.example/v1"));
    assert!(!is_strict_loopback_http_url(
        "http://u:p@127.0.0.1:11434/v1"
    ));
    assert!(!is_strict_loopback_http_url("http://127.0.0.1\\@evil/v1"));
    assert!(!is_strict_loopback_http_url(
        "http://127.0.0.1:11434/v1\\models"
    ));
    assert!(!is_strict_loopback_http_url(
        "http://127.0.0.1:11434/v1\tmodels"
    ));
    assert!(!is_strict_loopback_http_url(
        "http://127.0.0.1:11434/v1\nmodels"
    ));
    assert!(!is_strict_loopback_http_url("http://%31%32%37.0.0.1/v1"));
    assert!(!is_strict_loopback_http_url("http://[::1/v1"));
    assert!(!is_strict_loopback_http_url("http://[::1]extra/v1"));
    assert!(!is_strict_loopback_http_url("http://127.0.0.1:99999/v1"));
    assert!(!is_strict_loopback_http_url("http://127.0.0.1:/v1"));
    assert!(!is_strict_loopback_http_url("éééé"));

    let mut flow = OnboardingFlow::open_if_needed(false, true);
    flow.select_provider(ProviderChoice::Ollama);
    assert!(!flow.is_destination_blocked());
    assert!(flow.can_verify());

    for remote in [
        "https://evil.example/v1",
        "http://192.168.1.10:11434/v1",
        "http://127.1:11434/v1",
        "http://127.0.0.1:11434/v1\\models",
    ] {
        flow.set_base_url(remote);
        assert!(flow.is_destination_blocked(), "must block {remote}");
        assert!(!flow.can_verify(), "can_verify must be false for {remote}");
        assert!(flow.begin_verify().is_none());
    }

    flow.set_base_url("éééé");
    assert!(!flow.can_verify());
    flow.set_cloud_escalation_blocked(false);
    assert!(!flow.cloud_escalation_blocked());
    for bad in [
        "éééé",
        "not-a-url",
        "http://bad[host/v1",
        "http://u:p@host/v1",
        "http://[::1/v1",
        "http://:11434/v1",
        "http://example.com/v1\\bad",
    ] {
        flow.set_base_url(bad);
        assert!(!flow.can_verify(), "malformed URL must fail: {bad}");
    }
    flow.set_base_url("https://[2001:db8::1]:443/v1");
    assert!(flow.can_verify());
    let req = flow.begin_verify().unwrap();
    // Canonicalized URL strips default HTTPS port 443.
    assert_eq!(req.base_url(), Some("https://[2001:db8::1]/v1"));
}

#[test]
fn detect_initial_onboarding_requires_valid_explicit_provider_configuration() {
    let cases = [
        ("empty_dir", None, true),
        ("comments_only", Some("# just a comment\n"), true),
        ("empty_mapping", Some("{}\n"), true),
        ("unrelated_keys", Some("max_turns: 12\n"), true),
        ("malformed_yaml", Some(":::invalid[[[\n"), true),
        (
            "unsupported_provider",
            Some("llm_providers:\n  bogus_provider:\n    api_key: sk-1\n"),
            true,
        ),
        (
            "ollama_valid",
            Some("llm_providers:\n  ollama:\n    base_url: http://127.0.0.1:11434/v1\n"),
            false,
        ),
        (
            "openai_valid",
            Some("llm_providers:\n  openai:\n    api_key_env: OPENAI_API_KEY\n"),
            false,
        ),
    ];

    for (label, content, expect_active) in cases {
        let dir = tempfile::tempdir().unwrap();
        if let Some(yaml) = content {
            std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
        }
        let flow = detect_initial_onboarding(dir.path());
        assert_eq!(
            flow.is_active(),
            expect_active,
            "case '{label}' expected active={expect_active}"
        );
    }
}

#[test]
fn onboarding_state_machine_invariants_zeroization_and_policy_invalidation() {
    assert_eq!(ProviderChoice::ALL[0], ProviderChoice::Ollama);
    for choice in ProviderChoice::ALL {
        assert!(!choice.id().is_empty());
        assert!(!choice.label().is_empty());
        assert_eq!(
            choice.default_base_url(),
            if choice.is_local() {
                DEFAULT_OLLAMA_BASE_URL
            } else {
                ""
            }
        );
    }

    let mut closed = OnboardingFlow::open_if_needed(true, false);
    assert!(!closed.is_active());
    assert_eq!(closed.state(), &OnboardingState::Complete);
    assert!(!closed.can_verify());
    assert!(closed.begin_verify().is_none());

    let mut flow = OnboardingFlow::open_if_needed(false, false);
    assert!(flow.is_active());
    assert_eq!(flow.state(), &OnboardingState::SelectProvider);
    assert_eq!(flow.provider(), ProviderChoice::Ollama);
    assert_eq!(flow.base_url(), DEFAULT_OLLAMA_BASE_URL);
    assert_eq!(flow.model(), "");
    assert_eq!(flow.generation(), 1);
    assert!(!flow.can_verify());
    assert!(flow.begin_verify().is_none());

    flow.select_provider(ProviderChoice::OpenAi);
    flow.set_api_key("sk-test-secret");
    flow.set_api_key("sk-test-secret");
    assert_eq!(flow.api_key(), "sk-test-secret");
    let flow_dbg = format!("{flow:?}");
    assert!(!flow_dbg.contains("sk-test-secret"));
    assert!(flow_dbg.contains("[REDACTED]"));

    let req_remote = flow.begin_verify().expect("remote verify starts");
    assert!(flow.can_dispatch_request(&req_remote));
    flow.set_cloud_escalation_blocked(true);
    assert!(!flow.can_dispatch_request(&req_remote));
    assert_eq!(flow.state(), &OnboardingState::EnterCredentials);
    assert!(!flow.apply_verification_result(req_remote.request_id(), Ok(())));
    assert!(flow.is_active());

    flow.go_back();
    assert_eq!(flow.state(), &OnboardingState::SelectProvider);
    assert!(flow.api_key().is_empty());
    assert!(flow.begin_verify().is_none());

    flow.select_provider(ProviderChoice::Ollama);
    flow.set_base_url(DEFAULT_OLLAMA_BASE_URL);
    flow.set_model("");
    let req1 = flow.begin_verify().expect("ollama verify starts");
    assert_eq!(req1.provider(), "ollama");
    assert!(req1.api_key().is_none());
    assert!(flow.can_dispatch_request(&req1));
    flow.set_model("llama3.2");
    assert!(!flow.can_dispatch_request(&req1));
    assert_eq!(flow.state(), &OnboardingState::EnterCredentials);
    assert!(!flow.apply_verification_result(req1.request_id(), Ok(())));

    let req2 = flow.begin_verify().expect("second verify starts");
    assert_eq!(req2.model(), Some("llama3.2"));
    assert!(flow.apply_verification_result(req2.request_id(), Err("connection refused".into())));
    assert_eq!(
        flow.state(),
        &OnboardingState::VerificationFailed {
            message: "connection refused".into()
        }
    );

    flow.set_cloud_escalation_blocked(false);
    flow.select_provider(ProviderChoice::OpenAi);
    flow.set_api_key("sk-cleared-on-complete");
    let req3 = flow.begin_verify().expect("third verify starts");
    assert!(flow.apply_verification_result(req3.request_id(), Ok(())));
    assert_eq!(flow.state(), &OnboardingState::Complete);
    assert!(!flow.is_active());
    assert!(flow.api_key().is_empty());
}

#[test]
fn onboarding_modal_blocks_background_submission_and_uses_masked_secret_input() {
    let mut state = AppState::default();
    state.chat = Some(ready_chat());
    state.composer = "Background draft".into();
    state.onboarding = OnboardingFlow::open_if_needed(false, false);
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(ui::show, state);
    harness.run();

    harness.input_mut().events.push(EguiEvent::Key {
        key: Key::Enter,
        physical_key: Some(Key::Enter),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.run();
    assert!(harness.state_mut().take_actions().is_empty());

    harness.get_by_label("Configure your provider");
    harness.get_by_label("Local Ollama (recommended)").click();
    harness.run();
    harness.get_by_label("Selected provider: Local Ollama (recommended)");

    harness.get_by_label("Local endpoint URL (gateway-configured)");
    assert!(harness
        .query_by_role_and_label(A11yRole::TextInput, "Local endpoint URL")
        .is_none());
    harness
        .get_by_role_and_label(A11yRole::TextInput, "Model (optional)")
        .click();
    harness.run();
    harness
        .input_mut()
        .events
        .push(EguiEvent::Text("qwen3".into()));
    harness.run();

    harness.get_by_label("Verify & continue").click();
    harness.run();
    harness.get_by_label("Verifying provider connection...");
    let actions = harness.state_mut().take_actions();
    let req_id = match &actions[0] {
        UiAction::VerifyProvider(req) => {
            assert_eq!(req.provider(), "ollama");
            assert!(req.api_key().is_none());
            req.request_id()
        }
        other => panic!("expected VerifyProvider, got {other:?}"),
    };

    assert!(harness
        .state_mut()
        .onboarding
        .apply_verification_result(req_id, Err("unreachable".into())));
    harness.run();
    harness.get_by_label("Verification failed: unreachable");
    harness.get_by_label("Back").click();
    harness.run();

    harness
        .state_mut()
        .onboarding
        .set_cloud_escalation_blocked(true);
    harness.get_by_label("OpenAI").click();
    harness.run();
    harness.get_by_label(
        "Remote endpoint verification is disabled by the active cloud escalation policy. Use a local loopback Ollama endpoint to continue.",
    );

    harness
        .state_mut()
        .onboarding
        .set_cloud_escalation_blocked(false);
    harness.run();
    harness
        .get_by_role_and_label(A11yRole::PasswordInput, "API key")
        .click();
    harness.run();
    harness
        .input_mut()
        .events
        .push(EguiEvent::Text("sk-live-testX".into()));
    harness.run();
    // Unchanged focused frames must not leak or corrupt the secret buffer.
    harness.run();
    harness.input_mut().events.push(EguiEvent::Key {
        key: Key::Backspace,
        physical_key: Some(Key::Backspace),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    harness.run();
    harness.get_by_label("Verify & continue").click();
    harness.run();
    let actions = harness.state_mut().take_actions();
    let cloud_id = match &actions[0] {
        UiAction::VerifyProvider(req) => {
            assert_eq!(req.provider(), "openai");
            assert_eq!(req.api_key(), Some("sk-live-test"));
            assert!(!format!("{req:?}").contains("sk-live-test"));
            req.request_id()
        }
        other => panic!("expected VerifyProvider, got {other:?}"),
    };
    assert!(harness
        .state_mut()
        .onboarding
        .apply_verification_result(cloud_id, Ok(())));
    harness.run();
    assert!(harness.query_by_label("Configure your provider").is_none());
}

#[test]
fn desktop_app_validates_dispatch_policy_and_connects_off_paint_verifier() {
    // 1. Disconnected verifier fails cleanly to VerificationFailed.
    let mut disconnected = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            let mut flow = OnboardingFlow::open_if_needed(false, false);
            flow.select_provider(ProviderChoice::Ollama);
            let req = flow.begin_verify().unwrap();
            let mut app =
                DesktopApp::new(ui::setup(&cc.egui_ctx, None), false).with_onboarding(flow);
            app.state_mut().actions.push(UiAction::VerifyProvider(req));
            app
        });
    disconnected.step();
    assert_eq!(
        disconnected.state_mut().state_mut().onboarding.state(),
        &OnboardingState::VerificationFailed {
            message: "Provider verification service is not connected.".into()
        }
    );

    // 2. Policy-invalidated queued VerifyProvider must NEVER invoke the verifier.
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let mut blocked_dispatch = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            let mut flow = OnboardingFlow::open_if_needed(false, false);
            flow.select_provider(ProviderChoice::OpenAi);
            flow.set_api_key("sk-blocked-before-dispatch");
            let req = flow.begin_verify().unwrap();
            flow.set_cloud_escalation_blocked(true);
            assert!(!flow.can_dispatch_request(&req));
            let mut app = DesktopApp::build_from(&cc.egui_ctx, None, None, false)
                .with_onboarding(flow)
                .with_provider_verifier(Arc::new(move |_| {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }));
            app.state_mut().actions.push(UiAction::VerifyProvider(req));
            app
        });
    blocked_dispatch.step();
    std::thread::yield_now();
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 3. Connected off-paint verifier without bridge still wakes UI and completes onboarding.
    let mut connected = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            let mut flow = OnboardingFlow::open_if_needed(false, false);
            flow.select_provider(ProviderChoice::Ollama);
            let req = flow.begin_verify().unwrap();
            let mut app = DesktopApp::build_from(&cc.egui_ctx, None, None, false)
                .with_onboarding(flow)
                .with_provider_verifier(Arc::new(|input| {
                    assert_eq!(input.provider(), "ollama");
                    assert_eq!(input.base_url(), Some(DEFAULT_OLLAMA_BASE_URL));
                    Ok(())
                }));
            app.state_mut().actions.push(UiAction::VerifyProvider(req));
            app
        });
    connected.step();
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(10));
        connected.step();
        if !connected.state_mut().state_mut().onboarding.is_active() {
            break;
        }
    }
    assert_eq!(
        connected.state_mut().state_mut().onboarding.state(),
        &OnboardingState::Complete
    );

    // Exercise no-op cloud policy update, active-block invalidation, and Complete-state show path.
    let mut active = OnboardingFlow::open_if_needed(false, false);
    active.select_provider(ProviderChoice::OpenAi);
    active.set_cloud_escalation_blocked(true);
    let mut flow = OnboardingFlow::open_if_needed(true, false);
    flow.set_cloud_escalation_blocked(false);
    flow.set_cloud_escalation_blocked(true);
    let ctx = eframe::egui::Context::default();
    let mut output = ctx.run_ui(eframe::egui::RawInput::default(), |ui| {
        assert!(flow.show(ui).is_none());
    });
    output.textures_delta.clear();

    // UpdateSessionDefaults action routes cleanly through the attached bridge.
    let mut defaults_app = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(|cc| {
            let mut app = DesktopApp::new(ui::setup(&cc.egui_ctx, None), false)
                .with_bridge(reformed_desktop::bridge::Bridge::stopped("offline".into()));
            app.state_mut()
                .actions
                .push(UiAction::UpdateSessionDefaults(
                    reformed_desktop::session_controls::SessionDefaultsPatch::set_effort(Some(
                        "high".into(),
                    )),
                ));
            app
        });
    defaults_app.step();
}
