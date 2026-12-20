//! The supervisor against the real engine, when the workspace build has made it: the version
//! match, the ready line and the address are the real ones, and the engine stops with the app.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui_kittest::{kittest::Queryable, Harness};
use reformed_desktop::app::DesktopApp;
use reformed_desktop::bridge::Bridge;
use reformed_desktop::chat::{ChatSnapshot, Role, SessionLifecycle, SubmitState};
use reformed_desktop::engine::{Config, EngineState, Supervisor};
use serde_json::{json, Value};

#[path = "support/streaming_model.rs"]
mod model;
use model::{Model, ANSWER, PREFIX, PROMPT};

/// `reformed`, beside the test's own target folder; None when only this crate was built.
fn built_engine() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let debug = exe.parent()?.parent()?;
    let suffix = std::env::consts::EXE_SUFFIX;
    let engine = debug.join(format!("reformed{suffix}"));
    engine.is_file().then_some(engine)
}

#[test]
fn the_real_engine_runs_under_the_supervisor_and_ends_with_it() {
    let Some(engine) = built_engine() else {
        // CI that builds the workspace sets this, so a missing engine fails rather than skips.
        assert!(
            std::env::var_os("REFORMED_TEST_REQUIRE_ENGINE").is_none(),
            "the reformed binary is not built"
        );
        eprintln!("skipped: the reformed binary is not built (build the workspace)");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let config = config(&engine, home.path());
    let (tx, states) = channel();
    let supervisor = Supervisor::start(
        config,
        Arc::new(move |state: &EngineState| {
            let _ = tx.send(state.clone());
        }),
    );
    let end = Instant::now() + Duration::from_secs(180);
    let endpoint = loop {
        let left = end.saturating_duration_since(Instant::now());
        match states.recv_timeout(left).expect("the engine did not start") {
            EngineState::Running(endpoint) => break endpoint,
            EngineState::Starting => {}
            other => panic!("unexpected state: {}", other.message()),
        }
    };
    assert!(endpoint.addr.ip().is_loopback());
    TcpStream::connect_timeout(&endpoint.addr, Duration::from_secs(5)).expect("it listens");
    drop(supervisor);
    let closed = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        TcpStream::connect_timeout(&endpoint.addr, Duration::from_millis(200)).is_err()
    });
    assert!(
        closed,
        "the engine still listens after the supervisor was dropped"
    );
}

/// A window owns its bridge. Stop it after the fake tool has made its one visible
/// change and the model has received that result, but before the final answer.
#[test]
fn closing_during_a_tool_turn_recovers_the_same_session_without_resending() {
    run_turn(Close::Interrupt);
}

#[cfg(any(unix, windows))]
#[test]
fn the_shared_gateway_finishes_a_turn_whilst_the_window_is_closed() {
    run_turn(Close::FinishClosed);
}

#[cfg(any(unix, windows))]
#[test]
fn the_shared_gateway_streams_the_same_turn_to_a_reopened_window() {
    run_turn(Close::Reattach);
}

#[cfg(any(unix, windows))]
#[test]
fn the_shared_gateway_reopens_a_stream_with_only_one_model_request() {
    run_turn(Close::OneRequest);
}

#[cfg(any(unix, windows))]
#[test]
fn the_shared_gateway_keeps_a_completion_until_the_window_displays_it() {
    run_turn(Close::OnCompletion);
}

#[cfg(any(unix, windows))]
#[test]
fn the_shared_gateway_keeps_a_reply_that_finished_on_another_screen() {
    run_turn(Close::About);
}

#[cfg(any(unix, windows))]
#[test]
fn the_shared_gateway_recovers_an_unsaved_reply_from_its_final_event() {
    run_turn(Close::UnsavedClosed);
}

#[cfg(any(unix, windows))]
#[test]
fn the_shared_gateway_warns_when_a_live_reply_cannot_be_saved() {
    run_turn(Close::UnsavedLive);
}

#[derive(Clone, Copy, PartialEq)]
enum Close {
    Interrupt,
    FinishClosed,
    UnsavedClosed,
    UnsavedLive,
    Reattach,
    OneRequest,
    OnCompletion,
    About,
}

struct SharedGateway(std::process::Child);

impl Drop for SharedGateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.0.wait().unwrap();
    }
}

struct Turn {
    session: String,
    epoch: String,
    input: String,
    admission: String,
    stream_label: String,
}

fn config(engine: &Path, home: &Path) -> Config {
    let mut config = Config::new(engine.to_owned(), home.to_owned());
    config.ready_deadline = Duration::from_secs(120);
    config.probe_deadline = Duration::from_secs(120);
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
    ] {
        config.extra_env.push((key.into(), home.into()));
    }
    config
        .extra_env
        .push(("NO_PROXY".into(), "127.0.0.1,localhost".into()));
    if let Some(file) = std::env::var_os("LLVM_PROFILE_FILE") {
        config.extra_env.push(("LLVM_PROFILE_FILE".into(), file));
    }
    config
}

fn start_gateway(config: Config) -> SharedGateway {
    use std::process::{Command, Stdio};
    let mut command = Command::new(&config.engine);
    command
        .args(["gateway", "run", "--quiet"])
        .env_clear()
        .envs(reformed_desktop::engine::child_env(
            std::env::vars_os(),
            &config.home,
        ))
        .envs(config.extra_env)
        .current_dir(&config.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    SharedGateway(command.spawn().unwrap())
}

fn open(config: Config, shared: bool) -> (Bridge, String, String) {
    let b = if shared {
        let provider = reformed_desktop::engine::LocalSocketProvider::new(config.home);
        Bridge::attach_shared(Arc::new(provider), Arc::new(|| {}))
    } else {
        Bridge::start(config, Arc::new(|| {}))
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let chat = b.chat_snapshot();
        if let SessionLifecycle::Ready {
            session_id, epoch, ..
        } = chat.lifecycle
        {
            return (b, session_id, epoch);
        }
        assert!(
            Instant::now() < deadline && chat.last_error.is_none(),
            "gateway: {:?}, chat: {:?}",
            b.status(),
            chat.last_error
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn occurrences(chat: &ChatSnapshot, role: Role, text: &str) -> usize {
    chat.transcript
        .iter()
        .filter(|m| m.role == role)
        .map(|m| m.content.matches(text).count())
        .sum()
}

fn send_once(window: &mut Harness<'_, DesktopApp>, session: String, epoch: String) -> Turn {
    window.state_mut().state_mut().composer = PROMPT.into();
    window.step();
    window.get_by_label("Send").click();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        window.step();
        let chat = window.state_mut().state_mut().chat.as_ref().unwrap();
        if let SubmitState::Streaming {
            op_id,
            admission_id: Some(id),
            ..
        } = &chat.submit
        {
            if occurrences(chat, Role::Assistant, PREFIX) == 1 {
                let prefix = chat
                    .transcript
                    .iter()
                    .find(|row| row.role == Role::Assistant && row.content.contains(PREFIX))
                    .unwrap();
                return Turn {
                    session,
                    epoch,
                    input: op_id.clone(),
                    admission: id.clone(),
                    stream_label: format!("Assistant: {} ...", prefix.content),
                };
            }
        }
        assert!(
            Instant::now() < deadline
                && chat.last_error.is_none()
                && !matches!(chat.submit, SubmitState::Failed { .. }),
            "no streamed prefix: {chat:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn verify_close(window: &mut Harness<'_, DesktopApp>, marker: &Path, turn: &Turn, shared: bool) {
    let mut expected = json!({"session_id":turn.session,"input_id":turn.input});
    if shared {
        assert!(
            marker.is_file(),
            "persist before sending to the shared gateway"
        );
        expected["gateway_epoch"] = json!(turn.epoch);
    } else {
        std::fs::create_dir(marker).unwrap();
        assert!(
            request_close(window),
            "must veto a close that cannot record the turn"
        );
        window.run();
        window.get_by_label("Keep open").click();
        window.run();
        std::fs::remove_dir(marker).unwrap();
    }
    assert!(!request_close(window));
    let recorded: Value = serde_json::from_slice(&std::fs::read(marker).unwrap()).unwrap();
    assert_eq!(recorded, expected);
}

fn status(db: &rusqlite::Connection, turn: &Turn) -> String {
    db.query_row(
        "SELECT status FROM desktop_admissions WHERE session_id = ?1 AND input_id = ?2 AND admission_id = ?3",
        [&turn.session, &turn.input, &turn.admission],
        |row| row.get(0),
    ).unwrap()
}

fn finish(model: &Model, db: &rusqlite::Connection, turn: &Turn) {
    model.release.notify_one();
    let deadline = Instant::now() + Duration::from_secs(60);
    while status(db, turn) != "completed" {
        assert!(Instant::now() < deadline, "original turn did not complete");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn verify_completion(bridge: Bridge, model: &Model, stream_label: Option<&str>, close: Close) {
    let mut window = desktop_window(bridge);
    if let Some(label) = stream_label {
        let chat = window.state_mut().state_mut().chat.as_ref().unwrap();
        assert!(!chat.can_submit());
        assert_eq!(occurrences(chat, Role::Assistant, PREFIX), 1, "{chat:?}");
        window.get_by_label(label);
        model.release.notify_one();
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        window.step();
        let chat = window.state_mut().state_mut().chat.as_ref().unwrap();
        if chat.can_submit() && matches!(chat.submit, SubmitState::Idle) {
            for (role, text) in [
                (Role::User, PROMPT),
                (Role::Assistant, PREFIX),
                (Role::Assistant, ANSWER),
            ] {
                let expected = usize::from(close != Close::UnsavedClosed || role != Role::User);
                assert_eq!(occurrences(chat, role, text), expected, "{chat:?}");
            }
            if matches!(close, Close::UnsavedClosed | Close::UnsavedLive) {
                assert!(
                    chat.last_error
                        .as_ref()
                        .is_some_and(|s| s.contains("reply was not saved")),
                    "{chat:?}"
                );
                window.get_by_label_contains("Copy it before closing");
            }
            break;
        }
        assert!(Instant::now() < deadline, "did not settle: {chat:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!request_close(&mut window));
}

fn verify_interruption(
    open: &impl Fn() -> (Bridge, String, String),
    turn: &Turn,
    model: &Model,
    home: &Path,
) {
    for i in 1..=2 {
        let (bridge, restored, new_epoch) = open();
        if i == 1 {
            model.release.notify_one();
        }
        let chat = bridge.chat_snapshot();
        assert_ne!(turn.epoch, new_epoch);
        assert_eq!(restored, turn.session);
        assert_eq!(occurrences(&chat, Role::User, PROMPT), 1);
        let SubmitState::Uncertain {
            op_id,
            admission_id,
            ..
        } = &chat.submit
        else {
            panic!("expected uncertainty after interruption");
        };
        assert_eq!(op_id, &turn.input);
        assert_eq!(admission_id.as_ref(), Some(&turn.admission));
        assert!(!chat.can_submit());
        let mut window = desktop_window(bridge);
        window.get_by_label("You: Cedar lantern 8129");
        assert!(window
            .query_by_label_contains("tool may already have run")
            .is_some());
        assert!(window.state_mut().state_mut().composer.is_empty());
        if i == 2 {
            window.get_by_label("Dismiss").click();
            window.run();
            assert!(window
                .state_mut()
                .state_mut()
                .chat
                .as_ref()
                .unwrap()
                .can_submit());
        }
        assert!(!request_close(&mut window));
        assert_eq!(model.counts(home), (1, 1, 1));
    }
    let (_fresh, new_session, _) = open();
    assert_ne!(new_session, turn.session);
    assert_eq!(model.counts(home), (1, 1, 1));
}

fn finish_before_close(
    close: Close,
    window: &mut Harness<'_, DesktopApp>,
    model: &Model,
    db: &rusqlite::Connection,
    turn: &Turn,
    marker: &Path,
) {
    if close == Close::About {
        window.get_by_label("About").click();
        window.run();
        finish(model, db, turn);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            window.step();
            let chat = window.state_mut().state_mut().chat.as_ref().unwrap();
            if chat.can_submit() {
                assert_eq!(occurrences(chat, Role::Assistant, ANSWER), 1);
                break;
            }
            assert!(Instant::now() < deadline, "reply did not arrive: {chat:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(window.query_by_label_contains(ANSWER).is_none());
        assert!(marker.is_file(), "the unseen reply must survive a close");
    } else if close == Close::OnCompletion {
        finish(model, db, turn);
    }
}

fn while_closed(close: Close, model: &Model, db: &rusqlite::Connection, turn: &Turn, home: &Path) {
    if matches!(close, Close::UnsavedClosed | Close::UnsavedLive) {
        // Only the synthetic transcript refuses writes. The admission journal
        // must still record completion without retaining the reply.
        rusqlite::Connection::open(home.join("sessions.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_reply BEFORE INSERT ON messages
             BEGIN SELECT RAISE(ABORT, 'synthetic storage failure'); END;",
            )
            .unwrap();
    }
    if matches!(close, Close::FinishClosed | Close::UnsavedClosed) {
        assert_eq!(status(db, turn), "started");
        finish(model, db, turn);
    }
}

fn verify_reopened(
    reopened: (Bridge, String, String),
    close: Close,
    model: &Model,
    db: &rusqlite::Connection,
    turn: &Turn,
) {
    let (bridge, restored, attached_epoch) = reopened;
    assert_eq!(restored, turn.session);
    assert_eq!(attached_epoch, turn.epoch);
    let live = matches!(
        close,
        Close::Reattach | Close::OneRequest | Close::UnsavedLive
    );
    assert_eq!(status(db, turn), if live { "started" } else { "completed" });
    verify_completion(bridge, model, live.then_some(&turn.stream_label), close);
    assert_eq!(status(db, turn), "completed");
}

fn run_turn(close: Close) {
    use rusqlite::{Connection, OpenFlags};

    let Some(engine) = built_engine() else {
        assert!(std::env::var_os("REFORMED_TEST_REQUIRE_ENGINE").is_none());
        eprintln!("skipped: build the workspace to run the child engine");
        return;
    };
    let dir = tempfile::Builder::new()
        .prefix("Fictional green session ")
        .tempdir()
        .unwrap();
    let home = dir.path();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let tool = close != Close::OneRequest;
    let expected = if tool { (1, 1, 1) } else { (1, 0, 0) };
    let model = runtime.block_on(Model::serve(home, tool));
    let shared = close != Close::Interrupt;
    let gateway = shared.then(|| start_gateway(config(&engine, home)));
    let open = || open(config(&engine, home), shared);
    let (bridge, session, epoch) = open();
    let mut window = desktop_window(bridge);
    let turn = send_once(&mut window, session, epoch);
    window.get_by_label(&turn.stream_label);
    let marker = home.join(if shared {
        "desktop-detached.json"
    } else {
        "desktop-interrupted.json"
    });
    assert_eq!(model.counts(home), expected);
    let db = Connection::open_with_flags(
        home.join("desktop_admissions.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(status(&db, &turn), "started");
    finish_before_close(close, &mut window, &model, &db, &turn, &marker);
    verify_close(&mut window, &marker, &turn, shared);
    drop(window);
    let Some(mut gateway) = gateway else {
        return verify_interruption(&open, &turn, &model, home);
    };
    assert!(gateway.0.try_wait().unwrap().is_none());
    while_closed(close, &model, &db, &turn, home);
    verify_reopened(open(), close, &model, &db, &turn);
    assert!(!marker.exists());
    assert!(gateway.0.try_wait().unwrap().is_none());
    assert_eq!(model.counts(home), expected);
}

fn desktop_window(bridge: Bridge) -> Harness<'static, DesktopApp> {
    let bridge = std::cell::RefCell::new(Some(bridge));
    let mut window = Harness::builder()
        .allow_missing_glyphs()
        .build_eframe(move |cc| {
            DesktopApp::new(reformed_desktop::ui::setup(&cc.egui_ctx, None), false)
                .with_bridge(bridge.borrow_mut().take().unwrap())
        });
    window.step();
    window
}

fn request_close(window: &mut Harness<'_, DesktopApp>) -> bool {
    use eframe::egui::{ViewportCommand, ViewportEvent, ViewportId};
    window
        .input_mut()
        .viewports
        .entry(ViewportId::ROOT)
        .or_default()
        .events
        .push(ViewportEvent::Close);
    window.step();
    window.output().viewport_output[&ViewportId::ROOT]
        .commands
        .iter()
        .any(|c| matches!(c, ViewportCommand::CancelClose))
}
