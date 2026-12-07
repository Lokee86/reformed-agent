//! `local::query`, the client `reformed webapp` uses: one control request to the runtime serving a
//! home, with the checks `gateway ensure` makes before it trusts the socket. Every refusal here is
//! an access boundary: the Webapp's verbs mint browser sign-in links.
//! A serving runtime runs on its test's multi-thread Tokio runtime whilst `query` blocks one worker.
#![cfg(unix)]

mod webapp_support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

use hermes_desktop_gateway::local;
use serde_json::json;
use webapp_support::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_serving_runtime_answers_the_webapp_verbs() {
    let (_dir, home) = private_home();
    let (_runtime, origin) = serving(&home);

    let status = local::query(&home, "webapp-status", json!({})).expect("the runtime answers");
    assert_eq!(status["ok"], true, "{status}");
    assert_eq!(status["result"]["state"], "serving", "{status}");
    assert_eq!(status["result"]["url"], origin.as_str(), "{status}");

    let launch = local::query(&home, "webapp-launch", json!({})).expect("the runtime answers");
    let url = launch["result"]["url"].as_str().expect("a launch link");
    assert!(
        url.starts_with(&format!("{origin}/webapp/launch#ticket=")),
        "{url}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_comes_back_as_the_runtimes_answer() {
    let (_dir, home) = private_home();
    let (_runtime, _origin) = serving(&home);

    let reply = local::query(&home, "no-such-verb", json!({})).expect("the runtime answers");
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"], "unknown verb: no-such-verb", "{reply}");
}

#[test]
fn no_runtime_is_an_error_and_starts_none() {
    let (_dir, home) = private_home();

    let err = local::query(&home, "webapp-status", json!({})).expect_err("nothing listens");
    assert!(err.contains("gateway.sock"), "{err}");
    assert!(!home.join("gateway.sock").exists());
    assert!(!local::lock_held(&home));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_home_other_users_can_write_is_refused() {
    let (_dir, home) = private_home();
    let (_runtime, _origin) = serving(&home);
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o777)).unwrap();

    let err = local::query(&home, "webapp-launch", json!({})).expect_err("an unsafe home");
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(err.contains("writable by other users"), "{err}");
}

#[test]
fn a_file_in_place_of_the_socket_is_refused() {
    let (_dir, home) = private_home();
    std::fs::write(home.join("gateway.sock"), b"").unwrap();
    std::fs::set_permissions(
        home.join("gateway.sock"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    let err = local::query(&home, "webapp-launch", json!({})).expect_err("not a socket");
    assert!(err.contains("must be a socket"), "{err}");
}

#[test]
fn a_socket_left_by_a_runtime_that_ended_is_an_error() {
    let (_dir, home) = private_home();
    let socket = home.join("gateway.sock");
    drop(UnixListener::bind(&socket).unwrap());
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();

    let err = local::query(&home, "webapp-status", json!({})).expect_err("nothing listens");
    assert!(err.starts_with("no gateway is listening on"), "{err}");
}

#[test]
fn a_missing_home_is_an_error() {
    let (_dir, home) = private_home();

    let err = local::query(&home.join("absent"), "webapp-status", json!({})).expect_err("no home");
    assert!(err.starts_with("cannot read the Hermes home"), "{err}");
}

/// Root ignores the permission bits the next 2 tests rely on.
fn owned_by_root(home: &Path) -> bool {
    std::fs::metadata(home).unwrap().uid() == 0
}

#[test]
fn a_home_this_user_cannot_search_is_an_error() {
    let (_dir, home) = private_home();
    if owned_by_root(&home) {
        return;
    }
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o600)).unwrap();

    let err = local::query(&home, "webapp-status", json!({})).expect_err("no search permission");
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(err.starts_with("cannot read "), "{err}");
    assert!(err.contains("gateway.sock"), "{err}");
}

#[test]
fn a_socket_this_user_cannot_write_is_an_error() {
    let (_dir, home) = private_home();
    if owned_by_root(&home) {
        return;
    }
    let socket = home.join("gateway.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o400)).unwrap();

    let err = local::query(&home, "webapp-status", json!({})).expect_err("no write permission");
    assert!(
        err.starts_with(&format!("cannot connect to {}: ", socket.display())),
        "{err}"
    );
    assert!(err.to_lowercase().contains("permission denied"), "{err}");
}

/// A listener on the home's socket, mode 600, whose one connection `peer` handles.
fn fake_runtime<T: Send + 'static>(
    home: &Path,
    peer: impl FnOnce(UnixStream) -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    let socket = home.join("gateway.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::thread::spawn(move || peer(listener.accept().unwrap().0))
}

fn read_request(stream: &UnixStream) {
    BufReader::new(stream)
        .read_line(&mut String::new())
        .unwrap();
}

#[test]
fn a_peer_that_closes_without_answering_is_an_error() {
    let (_dir, home) = private_home();
    let peer = fake_runtime(&home, |stream| {
        let mut request = String::new();
        BufReader::new(stream).read_line(&mut request).unwrap();
        serde_json::from_str::<serde_json::Value>(&request).expect("valid control request")
    });

    let err = local::query(&home, "webapp-status", json!({})).expect_err("an empty answer");
    assert_eq!(peer.join().unwrap()["verb"], "webapp-status");
    // A close before the read can surface as an I/O error on macOS.
    assert!(
        err.contains("gave no readable answer") || err.contains("did not answer"),
        "{err}"
    );
}

#[test]
fn a_peer_that_never_answers_is_an_error_within_the_timeout() {
    let (_dir, home) = private_home();
    // The thread hands back the open stream, so the peer stays connected until the join.
    let peer = fake_runtime(&home, |stream| stream);

    let started = Instant::now();
    let err = local::query(&home, "webapp-status", json!({})).expect_err("a silent peer");
    let waited = started.elapsed();
    drop(peer.join().unwrap());
    assert!(
        err.starts_with(&format!(
            "the gateway on {} did not answer: ",
            home.join("gateway.sock").display()
        )),
        "{err}"
    );
    assert!(
        waited >= Duration::from_millis(1500) && waited < Duration::from_secs(10),
        "{waited:?}"
    );
}

#[test]
fn a_peer_dripping_bytes_cannot_hold_the_reply_past_the_timeout() {
    let (_dir, home) = private_home();
    // A byte every 100 ms keeps each read short of a 2 s timeout; only a deadline on the whole
    // reply ends this before the peer gives up after 8 s.
    let peer = fake_runtime(&home, |mut stream| {
        read_request(&stream);
        for _ in 0..80 {
            std::thread::sleep(Duration::from_millis(100));
            if stream.write_all(b" ").is_err() {
                return;
            }
        }
    });

    let started = Instant::now();
    let err = local::query(&home, "webapp-status", json!({})).expect_err("a dripping peer");
    let waited = started.elapsed();
    peer.join().unwrap();
    assert!(err.contains("did not answer"), "{err}");
    assert!(waited < Duration::from_secs(4), "{waited:?}");
}

#[test]
fn an_answer_over_64_kib_without_a_newline_is_an_error() {
    let (_dir, home) = private_home();
    let peer = fake_runtime(&home, |mut stream| {
        read_request(&stream);
        // The client stops reading at the cap and hangs up, so this write may fail.
        let _ = stream.write_all(&vec![b' '; (64 << 10) + 1024]);
    });

    let err = local::query(&home, "webapp-status", json!({})).expect_err("an oversized answer");
    peer.join().unwrap();
    assert!(err.contains("gave no readable answer"), "{err}");
}

#[test]
fn an_answer_that_is_not_a_json_object_is_an_error() {
    let (_dir, home) = private_home();
    let socket = home.join("gateway.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(&stream).read_line(&mut request).unwrap();
        (&stream).write_all(b"[\"not an object\"]\n").unwrap();
        request
    });

    let err = local::query(&home, "webapp-status", json!({"a": 1})).expect_err("a garbled answer");
    assert!(err.contains("gave no readable answer"), "{err}");
    let request: serde_json::Value = serde_json::from_str(&peer.join().unwrap()).unwrap();
    assert_eq!(
        request,
        json!({"protocol": 1, "id": 1, "verb": "webapp-status", "params": {"a": 1}})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_socket_others_can_reach_is_refused() {
    let (_dir, home) = private_home();
    let (_runtime, _origin) = serving(&home);
    let socket = home.join("gateway.sock");
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();

    let err = local::query(&home, "webapp-launch", json!({})).expect_err("an open socket");
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(err.contains("mode 600"), "{err}");
}
