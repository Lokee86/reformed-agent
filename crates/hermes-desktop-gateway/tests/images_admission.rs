//! Who may name a host path for `image.attach`: a token connection only to a gateway its client
//! launched privately (as the terminal UI launches its own), a child's client only when the
//! parent says it may, and no connection from a non-loopback origin or host.

#[path = "support/images.rs"]
mod support;

use std::net::SocketAddr;

use serde_json::{json, Value};
use support::*;
use tokio::io::AsyncBufReadExt as _;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

/// Attaches a fresh PNG by path on a new session and returns the reply.
async fn attach_by_path(client: &mut Client) -> Value {
    let session = client.create().await;
    let folder = tempfile::tempdir().unwrap();
    let image = folder.path().join("shot.png");
    std::fs::write(&image, png("admission")).unwrap();
    let path = image.display().to_string();
    client
        .call(
            2,
            "image.attach",
            json!({"session_id": session, "path": path}),
        )
        .await
}

fn assert_refused(reply: &Value) {
    assert_eq!(reply["error"]["code"], 4030, "{reply}");
    assert_eq!(reply["error"]["message"], "not available to this client");
}

/// Dials with the test token and `headers`.
async fn dial(
    addr: SocketAddr,
    headers: &[(&'static str, &str)],
) -> Result<Client, tokio_tungstenite::tungstenite::Error> {
    let mut request = format!("ws://{addr}/api/ws?token={TOKEN}")
        .into_client_request()
        .unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    let (socket, _) = tokio_tungstenite::connect_async(request).await?;
    let mut client = Client { socket };
    assert_eq!(client.next_json().await["params"]["type"], "gateway.ready");
    Ok(client)
}

/// A token connection to a gateway its client did not launch privately is refused, and
/// nothing is staged.
#[tokio::test]
async fn a_token_connection_to_a_gateway_not_launched_privately_is_refused() {
    let started = start_with(false).await;
    let mut client = connect(started.addr).await;
    assert_refused(&attach_by_path(&mut client).await);
    assert!(staged_images(started.home.path()).is_empty());
}

/// A browser page from another origin, and a request naming a host that is not loopback, are
/// refused before any socket opens, even on a privately launched gateway.
#[tokio::test]
async fn non_loopback_origins_and_hosts_are_refused() {
    let started = start().await;
    for headers in [
        [("origin", "https://example.com")],
        [("origin", "http://192.0.2.1")],
        [("host", "example.com")],
    ] {
        let refused = dial(started.addr, &headers).await.err();
        assert!(
            matches!(
                &refused,
                Some(tokio_tungstenite::tungstenite::Error::Http(response))
                    if response.status() == 403
            ),
            "{headers:?}: {refused:?}"
        );
    }
}

/// A child gateway admits a forwarded connection only when its parent names a local client
/// that holds host read, and only when the child itself was launched privately.
#[tokio::test]
async fn a_child_admits_only_what_its_parent_forwards() {
    for (private_launch, origin, host_read, admitted) in [
        (true, "local", "1", true),
        (true, "local", "0", false),
        (true, "webapp", "1", false),
        (false, "local", "1", false),
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.yaml"),
            "model:\n  default: mock-model\n",
        )
        .unwrap();
        let config = hermes_config::load_config(home.path().to_str()).unwrap();
        let mut chat = hermes_desktop_gateway::Chat::new(config);
        if private_launch {
            chat = chat.with_private_launch();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(hermes_desktop_gateway::serve_child(
            listener,
            TOKEN.to_string(),
            chat,
        ));
        let headers = [
            ("x-hermes-child-origin", origin),
            ("x-hermes-child-host-read", host_read),
        ];
        let mut client = dial(addr, &headers).await.unwrap();
        let reply = attach_by_path(&mut client).await;
        let case = format!("{private_launch} {origin} {host_read}: {reply}");
        if admitted {
            assert_eq!(reply["result"]["attached"], true, "{case}");
        } else {
            assert_eq!(reply["error"]["code"], 4030, "{case}");
        }
    }
}

/// The gateway binary, launched with `args` and the test token in its environment as a
/// launcher does: standard input a pipe that stays open. Returns the child and its address.
async fn launch(home: &std::path::Path, args: &[&str]) -> (tokio::process::Child, SocketAddr) {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_hermes-desktop-gateway"))
        .args(args)
        .env("HERMES_HOME", home)
        .env("HERMES_DASHBOARD_SESSION_TOKEN", TOKEN)
        .env_remove("HERMES_AGENT_ULTRA_HOME")
        .env_remove("HERMES_MANAGED_DIR")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).await.unwrap();
    // Held open, so the gateway's second readiness line meets an open pipe.
    tokio::spawn(async move {
        let mut rest = String::new();
        while stdout.read_line(&mut rest).await.is_ok_and(|n| n > 0) {
            rest.clear();
        }
    });
    let port: u16 = first
        .trim()
        .strip_prefix("HERMES_BACKEND_READY port=")
        .unwrap_or_else(|| panic!("first line: {first}"))
        .parse()
        .unwrap();
    (child, SocketAddr::from(([127, 0, 0, 1], port)))
}

/// End to end through the binary: launched as the terminal UI launches its gateway (its own
/// token, loopback, stopping when its standard input closes), a token connection attaches by
/// path; launched any other way, the same connection is refused.
#[tokio::test]
async fn only_the_terminal_uis_private_launch_admits_a_token_connection() {
    for (args, admitted) in [
        (
            &[
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--exit-when-stdin-closes",
            ][..],
            true,
        ),
        (&["--host", "127.0.0.1", "--port", "0"][..], false),
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.yaml"),
            "model:\n  default: mock-model\n",
        )
        .unwrap();
        let (_child, addr) = launch(home.path(), args).await;
        let mut client = connect(addr).await;
        let reply = attach_by_path(&mut client).await;
        if admitted {
            assert_eq!(reply["result"]["attached"], true, "{args:?}: {reply}");
        } else {
            assert_refused(&reply);
        }
    }
}
