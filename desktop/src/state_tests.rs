//! Unit tests for `AppState`, profile directory resolution, and atomic client installation.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use tempfile::TempDir;

use crate::gateway::GatewayMode;
use crate::rpc::RpcClient;
use crate::rpc::RpcConfig;
use crate::rpc::mock_server::BlockingMockGateway;
use crate::rpc::mock_server::MockFaults;
use crate::rpc::mock_server::SetupMode;
use crate::rpc::resolve_loopback_target;

use super::AppState;
use super::MOTTO;
use super::TITLE;
use super::ThemePreference;
use super::profile::detect_fallback_home_with;
use super::profile::expand_home_spelling_with;
use super::profile::select_default_profile_dir_with;
use super::profile::select_home_override_with;
use super::profile::user_home_dir_with;
use super::resolve_home_dir;
use super::select_home_override;
use super::user_home_dir;

#[test]
fn theme_round_trips_across_all_variants() {
    let state = AppState::new(false, false, None);
    assert_eq!(state.theme(), ThemePreference::System);
    assert_eq!(
        state.set_theme(ThemePreference::Light),
        ThemePreference::Light
    );
    assert_eq!(state.theme(), ThemePreference::Light);
    assert_eq!(
        state.set_theme(ThemePreference::Dark),
        ThemePreference::Dark
    );
    assert_eq!(state.theme(), ThemePreference::Dark);
    assert_eq!(
        state.set_theme(ThemePreference::System),
        ThemePreference::System
    );
    assert_eq!(state.theme(), ThemePreference::System);
}

#[test]
fn app_info_gateway_status_and_onboarding_reflect_configuration() {
    let owned = AppState::new(false, false, None);
    let owned_info = owned.app_info();
    assert_eq!(owned_info.name, TITLE);
    assert_eq!(owned_info.motto, MOTTO);
    assert!(!owned_info.attach_gateway);
    assert_eq!(owned.gateway_status().mode, GatewayMode::Owned);
    assert!(format!("{owned:?}").contains("AppState"));

    let attached = AppState::with_home(
        true,
        true,
        Some("ws://127.0.0.1:9120/ws".to_owned()),
        Some(PathBuf::from("nonexistent-test-home")),
    );
    assert_eq!(
        attached.home_dir(),
        Some(PathBuf::from("nonexistent-test-home"))
    );
    let status = attached.gateway_status();
    assert_eq!(status.mode, GatewayMode::Attached);
    assert!(status.loopback_only);
    assert_eq!(status.endpoint.as_deref(), Some("ws://127.0.0.1:9120/ws"));
    assert!(attached.is_current_connection(0));
    assert!(!attached.is_current_connection(1));
    let op1 = attached.next_op_id("req");
    let op2 = owned.next_op_id("req");
    assert!(op1.len() >= 16 && op1.len() <= 128);
    assert_ne!(op1, op2);

    let initial_ob = attached.onboarding_status();
    assert!(initial_ob.visible);
    assert!(!initial_ob.blocking);
    let dismissed = attached.dismiss_onboarding();
    assert!(!dismissed.visible);
    let ready = attached.apply_gateway_setup(true, "ready", true);
    assert!(!ready.needs_setup);
}

#[test]
fn first_frame_exit_triggers_at_most_once() {
    let armed = AppState::new(false, true, None);
    assert!(armed.mark_first_frame_ready(), "first call should trigger");
    assert!(!armed.mark_first_frame_ready());

    let unarmed = AppState::new(false, false, None);
    assert!(!unarmed.mark_first_frame_ready());
}

#[test]
fn resolve_home_dir_matches_engine_profile_selection_and_overrides() {
    let explicit = resolve_home_dir(
        Some(OsString::from("  custom-home  ")),
        Some(PathBuf::from("ignored")),
    )
    .expect("explicit override should win");
    assert_eq!(explicit, PathBuf::from("custom-home"));

    let empty_home = TempDir::new().expect("tempdir");
    fs::create_dir_all(empty_home.path().join(".hermes")).expect("upstream dir");
    fs::write(empty_home.path().join(".hermes").join("config.yaml"), "x").expect("upstream cfg");
    let default_profile = resolve_home_dir(
        Some(OsString::from("   ")),
        Some(empty_home.path().to_path_buf()),
    )
    .expect("blank override should fall back to reformed profile");
    assert_eq!(default_profile, empty_home.path().join(".reformed-agent"));

    fs::create_dir_all(empty_home.path().join(".hermes-agent-ultra")).expect("earlier dir");
    let empty_earlier =
        resolve_home_dir(None, Some(empty_home.path().to_path_buf())).expect("empty earlier");
    assert_eq!(empty_earlier, empty_home.path().join(".reformed-agent"));

    fs::write(
        empty_home
            .path()
            .join(".hermes-agent-ultra")
            .join("config.yaml"),
        "model: demo\n",
    )
    .expect("earlier marker");
    let adopted =
        resolve_home_dir(None, Some(empty_home.path().to_path_buf())).expect("adopt earlier");
    assert_eq!(adopted, empty_home.path().join(".hermes-agent-ultra"));

    fs::create_dir_all(empty_home.path().join(".reformed-agent")).expect("own dir");
    fs::write(
        empty_home.path().join(".reformed-agent").join("state.db"),
        b"x",
    )
    .expect("own marker");
    let own_wins =
        resolve_home_dir(None, Some(empty_home.path().to_path_buf())).expect("own profile wins");
    assert_eq!(own_wins, empty_home.path().join(".reformed-agent"));

    let missing = resolve_home_dir(None, None).expect_err("missing both must fail");
    assert!(missing.contains("HERMES_HOME"));
}

#[test]
fn select_home_override_respects_engine_env_precedence_and_tilde_override() {
    let temp = TempDir::new().expect("tempdir");
    let tilde_explicit = resolve_home_dir(
        Some(OsString::from(" ~/work ")),
        Some(temp.path().to_path_buf()),
    )
    .expect("tilde override should expand against home");
    assert_eq!(tilde_explicit, temp.path().join("work"));

    assert_eq!(
        select_home_override(
            Some(OsString::from("a")),
            Some(OsString::from("b")),
            Some(OsString::from("c")),
        ),
        Some(OsString::from("a"))
    );
    assert_eq!(
        select_home_override(
            Some(OsString::from("   ")),
            Some(OsString::from("b")),
            Some(OsString::from("c")),
        ),
        Some(OsString::from("b"))
    );
    assert_eq!(
        select_home_override(None, Some(OsString::from("")), Some(OsString::from("c"))),
        Some(OsString::from("c"))
    );
    assert_eq!(
        select_home_override(Some(OsString::from("$CARGO_PKG_NAME/p")), None, None),
        Some(OsString::from("reformed-desktop-tauri/p"))
    );
    assert_eq!(select_home_override(None, None, None), None);
}

#[test]
fn expand_home_spelling_and_fallback_home_match_hermes_config() {
    let user_home = PathBuf::from("/users/demo");
    let root = PathBuf::from("/opt/profiles");
    let lookup = |name: &str| match name {
        "RA_ROOT" => Some("/opt/profiles".to_owned()),
        "RA_EMPTY" => Some(String::new()),
        _ => None,
    };
    for (raw, expected) in [
        ("~", user_home.clone()),
        ("~/profiles/work", user_home.join("profiles/work")),
        ("$RA_ROOT/home", root.join("home")),
        ("${RA_ROOT}/home", root.join("home")),
        ("$UNSET/home", PathBuf::from("$UNSET/home")),
        ("${UNSET}/home", PathBuf::from("${UNSET}/home")),
        ("~other/home", PathBuf::from("~other/home")),
        ("/tmp/cost$/${open", PathBuf::from("/tmp/cost$/${open")),
        ("/abs/profile", PathBuf::from("/abs/profile")),
        ("relative/home", PathBuf::from("relative/home")),
    ] {
        assert_eq!(
            expand_home_spelling_with(raw, &lookup, &user_home),
            expected
        );
    }

    let fallthrough = select_home_override_with(
        [
            Some(OsString::from("$RA_EMPTY")),
            Some(OsString::from("~/selected")),
            Some(OsString::from("/ignored")),
        ],
        &lookup,
        &user_home,
    );
    assert_eq!(
        fallthrough,
        Some(user_home.join("selected").into_os_string())
    );
}

#[test]
fn fallback_and_user_home_dir_resolve_in_order() {
    assert_eq!(
        user_home_dir_with(&|k| (k == "HOME").then(|| OsString::from("/h"))),
        PathBuf::from("/h")
    );
    assert_eq!(
        detect_fallback_home_with(&|k| match k {
            "HOME" => Some(OsString::new()),
            "USERPROFILE" => Some(OsString::from("/u")),
            _ => None,
        }),
        Some(PathBuf::from("/u"))
    );
    assert_eq!(user_home_dir_with(&|_| None), PathBuf::from("."));
    let actual_home = user_home_dir();
    assert!(!actual_home.as_os_str().is_empty());
    assert_eq!(
        actual_home,
        user_home_dir_with(&|key| std::env::var_os(key))
    );
}

#[test]
fn implicit_profile_selection_refuses_own_and_adopted_links_into_upstream_hermes() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path();
    let upstream = home.join(".hermes");
    let own = home.join(".reformed-agent");
    let earlier = home.join(".hermes-agent-ultra");
    fs::create_dir_all(upstream.join("profiles")).expect("upstream dir");
    fs::write(upstream.join("config.yaml"), "model: upstream\n").expect("upstream data");

    let own_link = |p: &std::path::Path| {
        if p == own {
            upstream.join("profiles")
        } else {
            p.to_path_buf()
        }
    };
    let err_no_hint = select_default_profile_dir_with(home, &own_link)
        .expect_err("own linked into upstream must be refused");
    assert!(err_no_hint.contains(&own.display().to_string()));
    assert!(err_no_hint.contains(&format!("HERMES_HOME={}", upstream.display())));
    assert!(!err_no_hint.contains(".hermes-agent-ultra"));

    fs::create_dir_all(&earlier).expect("earlier dir");
    let err_with_hint = select_default_profile_dir_with(home, &own_link)
        .expect_err("own linked beside earlier dir must include earlier hint");
    assert!(err_with_hint.contains(&format!("HERMES_HOME={}", earlier.display())));

    fs::write(earlier.join("config.yaml"), "model: earlier\n").expect("earlier data");
    let earlier_link = |p: &std::path::Path| {
        if p == earlier {
            upstream.clone()
        } else {
            p.to_path_buf()
        }
    };
    let err_adopted = select_default_profile_dir_with(home, &earlier_link)
        .expect_err("adopted earlier linked into upstream must be refused");
    assert!(err_adopted.contains(&earlier.display().to_string()));
    assert!(err_adopted.contains(&format!("HERMES_HOME={}", upstream.display())));

    let explicit_upstream = resolve_home_dir(
        Some(upstream.clone().into_os_string()),
        Some(home.to_path_buf()),
    )
    .expect("explicit override to upstream home remains allowed");
    assert_eq!(explicit_upstream, upstream);
}

#[test]
fn install_client_if_rejects_without_disturbing_live_client() {
    let server = BlockingMockGateway::start(None, SetupMode::Ready, MockFaults::default(), true);
    let state = AppState::new(false, false, None);

    tauri::async_runtime::block_on(async {
        let target = resolve_loopback_target(&server.url).expect("target");
        let (live, _ev1, _) = RpcClient::connect(&target, None, RpcConfig::default())
            .await
            .expect("live connect");
        let (gen1, st1) = state
            .install_client(live, "ws://127.0.0.1:10001/api/ws".to_owned())
            .await;
        assert_eq!(gen1, 1);
        assert_eq!(st1.endpoint.as_deref(), Some("ws://127.0.0.1:10001/api/ws"));

        let (stale, mut ev2, _) = RpcClient::connect(&target, None, RpcConfig::default())
            .await
            .expect("stale connect");
        let rejected = state
            .install_client_if(stale, "ws://127.0.0.1:10002/api/ws".to_owned(), |_| false)
            .await;
        assert!(rejected.is_none());
        assert!(state.is_current_connection(gen1));
        assert!(state.live_status_for(gen1).await.is_some());
        assert_eq!(
            state.gateway_status().endpoint.as_deref(),
            Some("ws://127.0.0.1:10001/api/ws")
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), ev2.recv())
                .await
                .is_ok()
        );
        assert!(state.close_client_for_generation(gen1).await);
    });
}
