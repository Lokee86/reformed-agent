//! The supervisor against the real engine, when the workspace build has made it: the version
//! match, the ready line and the address are the real ones, and the engine stops with the app.

use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reformed_desktop::engine::{Config, EngineState, Supervisor};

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
    let mut config = Config::new(engine, home.path().to_owned());
    config.ready_deadline = Duration::from_secs(120);
    config.probe_deadline = Duration::from_secs(120);
    config.extra_env = std::env::vars_os()
        .filter(|(name, _)| name == "LLVM_PROFILE_FILE")
        .collect();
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
