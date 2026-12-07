//! The supervisor's pieces that need no engine process: the token, finding the engine, the
//! child's environment, reading its words, the backoff and the clock.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use reformed_desktop::engine::{
    child_env, judge_version, locate, parse_ready, redact, resolve, span, Clock, Config, Decision,
    EngineState, Event, Policy, SystemClock, Token,
};

#[test]
fn a_token_is_64_hex_characters_that_differ_each_time() {
    let (a, b) = (Token::generate().unwrap(), Token::generate().unwrap());
    assert_eq!(a.expose().len(), 64);
    assert!(a.expose().bytes().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a.expose(), b.expose());
}

#[test]
fn a_token_shows_no_value_and_is_zeroised_on_drop() {
    fn zeroises<T: zeroize::ZeroizeOnDrop>() {}
    zeroises::<Token>();
    let token = Token::generate().unwrap();
    assert_eq!(format!("{token:?}"), "Token(..)");
    let state = EngineState::Running(reformed_desktop::engine::Endpoint {
        addr: "127.0.0.1:9".parse().unwrap(),
        token: token.clone(),
        run: 1,
    });
    assert!(!format!("{state:?}").contains(token.expose()));
    assert!(!state.message().contains(token.expose()));
}

#[test]
fn token_shaped_text_is_removed_from_log_lines() {
    let token = Token::generate().unwrap();
    let line = format!("auth {} failed", token.expose());
    assert_eq!(redact(&line, &token), "auth [removed] failed");
    let other = format!("key {} end", "ab".repeat(30));
    assert_eq!(redact(&other, &token), "key [removed] end");
    assert_eq!(
        redact("path C:/short/name 12345", &token),
        "path C:/short/name 12345"
    );
}

#[test]
fn the_engine_is_the_sibling_of_the_app_or_a_named_fallback_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("reformed-desktop");
    let name = format!("hermes{}", std::env::consts::EXE_SUFFIX);
    let none: &[PathBuf] = &[];

    let missing = locate(&exe, none).unwrap_err();
    assert!(missing.contains(&name), "{missing}");
    assert!(missing.contains("reformed"), "{missing}");
    assert!(missing.contains("next to this app"), "{missing}");
    assert!(!missing.contains("PATH"), "{missing}");

    let installed = dir
        .path()
        .join(format!("reformed{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&installed, b"").unwrap();
    assert_eq!(locate(&exe, none).unwrap(), installed);

    std::fs::write(dir.path().join(&name), b"").unwrap();
    assert_eq!(locate(&exe, none).unwrap(), installed);
    std::fs::remove_file(&installed).unwrap();
    assert_eq!(locate(&exe, none).unwrap(), dir.path().join(&name));

    // A directory with that name is not a program.
    let other = tempfile::tempdir().unwrap();
    std::fs::create_dir(other.path().join(&name)).unwrap();
    let exe = other.path().join("reformed-desktop");
    assert!(locate(&exe, none).is_err());
    let fallback = dir.path().join(&name);
    assert_eq!(
        locate(&exe, std::slice::from_ref(&fallback)).unwrap(),
        fallback
    );
}

#[test]
fn a_relative_app_path_is_refused_not_turned_into_a_search_for_a_bare_name() {
    let none: &[PathBuf] = &[];
    let error = locate(Path::new("reformed-desktop"), none).unwrap_err();
    assert!(error.contains("not an absolute path"), "{error}");
    // Where links are followed, a name that is not there cannot be resolved at all.
    if !cfg!(windows) {
        let error = resolve(Path::new("reformed-desktop-not-here")).unwrap_err();
        assert!(
            error.contains("cannot find where it is installed"),
            "{error}"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_app_started_through_a_link_looks_beside_the_real_program() {
    let dir = tempfile::tempdir().unwrap();
    let (real, links) = (dir.path().join("real"), dir.path().join("links"));
    std::fs::create_dir(&real).unwrap();
    std::fs::create_dir(&links).unwrap();
    let name = "reformed";
    std::fs::write(real.join("reformed-desktop"), b"").unwrap();
    std::fs::write(real.join(name), b"").unwrap();
    // Whatever stands beside the link is not the engine.
    std::fs::write(links.join(name), b"").unwrap();
    std::os::unix::fs::symlink(
        real.join("reformed-desktop"),
        links.join("reformed-desktop"),
    )
    .unwrap();
    let exe = resolve(&links.join("reformed-desktop")).unwrap();
    let engine = locate(&exe, &[]).unwrap();
    assert_eq!(engine, std::fs::canonicalize(real.join(name)).unwrap());
}

#[test]
fn spans_read_as_plain_seconds() {
    assert_eq!(span(Duration::from_secs(10)), "10 seconds");
    assert_eq!(span(Duration::from_secs(1)), "1 second");
    assert_eq!(span(Duration::from_millis(300)), "0.3 seconds");
}

#[test]
fn discovery_looks_beside_the_running_program() {
    // No `reformed` stands beside a test binary, so this is the plain refusal (or, where the
    // package path exists, a real file).
    match Config::discover(Path::new("/home")) {
        Ok(config) => assert!(config.engine.is_file()),
        Err(message) => assert!(message.contains("reformed"), "{message}"),
    }
    let err = Config::discover_from(
        Err(std::io::Error::other("missing exe")),
        Path::new("/home"),
    )
    .err()
    .expect("missing exe should fail");
    assert!(err.contains("cannot find where it is installed"), "{err}");
    let default_cfg = Config::new(PathBuf::from("reformed"), PathBuf::from("/home"));
    (default_cfg.log)("engine default log check");
}

#[test]
fn only_named_variables_reach_the_child_and_the_home_is_set() {
    let vars = [
        ("PATH", "/bin"),
        ("Path", "C:/bin"),
        ("LC_ALL", "C"),
        ("XDG_RUNTIME_DIR", "/run/user/1"),
        ("HTTPS_PROXY", "http://proxy"),
        ("https_proxy", "http://proxy"),
        ("OPENAI_API_KEY", "secret"),
        ("AWS_SECRET_ACCESS_KEY", "secret"),
        ("HERMES_DASHBOARD_SESSION_TOKEN", "secret"),
        ("REFORMED_AGENT_BIN", "/tmp/other"),
        ("HERMES_HOME", "/elsewhere"),
        ("RUST_LOG", "trace"),
    ]
    .map(|(n, v)| (OsString::from(n), OsString::from(v)));
    let env = child_env(vars, Path::new("/served/home"));
    let names: HashSet<String> = env
        .iter()
        .map(|(n, _)| n.to_string_lossy().into_owned())
        .collect();
    let want: HashSet<String> = [
        "PATH",
        "Path",
        "LC_ALL",
        "XDG_RUNTIME_DIR",
        "HTTPS_PROXY",
        "https_proxy",
        "HERMES_HOME",
    ]
    .map(String::from)
    .into();
    assert_eq!(names, want);
    let home = env.iter().find(|(n, _)| n == "HERMES_HOME").unwrap();
    assert_eq!(home.1, OsString::from("/served/home"));
}

#[test]
fn the_ready_line_names_a_usable_port() {
    assert_eq!(parse_ready("HERMES_BACKEND_READY port=4321"), Some(4321));
    assert_eq!(parse_ready("HERMES_BACKEND_READY port=65535"), Some(65535));
    for bad in [
        "",
        "HERMES_DASHBOARD_READY port=4321",
        "HERMES_BACKEND_READY port=0",
        "HERMES_BACKEND_READY port=65536",
        "HERMES_BACKEND_READY port=-1",
        "HERMES_BACKEND_READY port=",
        "HERMES_BACKEND_READY port=12 x",
        " HERMES_BACKEND_READY port=12",
        "port=12",
    ] {
        assert_eq!(parse_ready(bad), None, "{bad:?}");
    }
}

#[test]
fn the_engine_must_report_the_apps_version() {
    assert_eq!(judge_version("reformed 0.22.0\n", "0.22.0"), Ok(()));
    assert_eq!(
        judge_version("Reformed Agent 0.22.0\r\nmore", "0.22.0"),
        Ok(())
    );
    let older = judge_version("reformed 0.21.9", "0.22.0").unwrap_err();
    assert!(
        older.contains("0.21.9") && older.contains("0.22.0"),
        "{older}"
    );
    assert!(older.contains("Update the engine"), "{older}");
    let newer = judge_version("reformed 0.23.0", "0.22.0").unwrap_err();
    assert!(newer.contains("Update Reformed Agent Desktop"), "{newer}");
    let other = judge_version("reformed 0.22.0-rc1", "0.22.0").unwrap_err();
    assert!(other.contains("0.22.0-rc1"), "{other}");
    for unreadable in ["", "\n", "no number here", "x 1.2"] {
        let message = judge_version(unreadable, "0.22.0").unwrap_err();
        assert!(message.contains("version"), "{unreadable:?}: {message}");
    }
}

#[test]
fn quick_failures_back_off_to_a_cap_then_stop_and_a_long_run_resets() {
    let mut policy = Policy::default();
    let quick = Duration::from_secs(2);
    let delays: Vec<u64> = (0..6)
        .map(|_| match policy.after_exit(quick) {
            Decision::Retry(delay) => delay.as_secs(),
            Decision::GiveUp { .. } => panic!("stopped early"),
        })
        .collect();
    assert_eq!(delays, [1, 2, 4, 8, 16, 30]);
    assert_eq!(policy.after_exit(quick), Decision::GiveUp { failures: 7 });

    let mut policy = Policy::default();
    assert_eq!(
        policy.after_exit(quick),
        Decision::Retry(Duration::from_secs(1))
    );
    assert_eq!(
        policy.after_exit(quick),
        Decision::Retry(Duration::from_secs(2))
    );
    let stable = Duration::from_secs(30);
    assert_eq!(
        policy.after_exit(stable),
        Decision::Retry(Duration::from_secs(1))
    );
    assert_eq!(
        policy.after_exit(stable - Duration::from_millis(1)),
        Decision::Retry(Duration::from_secs(2))
    );
}

#[test]
fn the_system_clock_waits_for_a_stop_and_ignores_other_events() {
    let clock = SystemClock(Instant::now());
    let (tx, rx) = channel();
    tx.send(Event::Lost(1)).unwrap();
    tx.send(Event::Closed(2)).unwrap();
    assert!(clock.wait(&rx, Duration::from_millis(30)).is_none());
    let before = clock.now();
    tx.send(Event::Stop).unwrap();
    assert!(matches!(
        clock.wait(&rx, Duration::from_secs(5)),
        Some(Event::Stop)
    ));
    assert!(clock.now() >= before);
}
