//! Profile-local ticket exchange on the platform's control transport.

use super::*;

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_during_a_stalled_ticket_reply_leaves_the_windows_owner_running() {
    use hermes_config::owner_only::local_pipe;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::time::timeout;

    let dir = tempfile::tempdir().unwrap();
    let home = local_pipe::canonical_home(dir.path()).unwrap();
    let mut owner = local_pipe::bind(&home).unwrap();
    let provider = LocalSocketProvider::new(home.clone());
    let desktop = AttachLoop::start(Arc::new(provider), Arc::new(|_, _| {}));
    timeout(Duration::from_secs(10), async {
        for verb in ["identify", "session-ticket"] {
            let mut pipe = BufReader::new(owner.accept().await.unwrap());
            let mut line = String::new();
            pipe.read_line(&mut line).await.unwrap();
            let request = serde_json::from_str::<serde_json::Value>(&line).unwrap();
            assert_eq!(request["verb"], verb);
            if verb == "session-ticket" {
                // Withhold the reply until the attach worker hits its own deadline.
                timeout(
                    Duration::from_secs(6),
                    tokio::task::spawn_blocking(move || drop(desktop)),
                )
                .await
                .unwrap()
                .unwrap();
                return;
            }
            let reply = json!({
                "protocol": 1, "ok": true, "id": 1,
                "result": {
                    "runtime_protocol": 1, "pid": std::process::id(), "state": "ready",
                    "api_origin": "http://127.0.0.1:9123", "instance_id": "owner",
                    "hermes_home": home,
                }
            });
            pipe.write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            line.clear();
            assert_eq!(pipe.read_line(&mut line).await.unwrap(), 0);
        }
    })
    .await
    .unwrap();
    assert!(local_pipe::bind(&home).is_err());
    drop(owner);
    local_pipe::bind(&home).unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mismatched_process_cannot_issue_a_ticket_for_the_desktop() {
    use hermes_config::owner_only::local_pipe;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let home = local_pipe::canonical_home(dir.path()).unwrap();
    let mut owner = local_pipe::bind(&home).unwrap();
    let provider = LocalSocketProvider::new(home);
    let client = tokio::task::spawn_blocking(move || provider.resolve());
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut pipe = BufReader::new(owner.accept().await.unwrap());
        let mut line = String::new();
        pipe.read_line(&mut line).await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["verb"], "identify");
        pipe.write_all(b"{\"result\":{\"pid\":0}}\n").await.unwrap();
        let error = client
            .await
            .unwrap()
            .err()
            .expect("accepted a mismatched PID");
        assert_eq!(error, "permanent: gateway process identity mismatch");
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[test]
fn local_socket_provider_validates_home_and_exchanges_status_and_ticket() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let not_dir = tmp.path().join("file-home");
    std::fs::write(&not_dir, b"x").unwrap();
    assert!(LocalSocketProvider::new(not_dir)
        .resolve()
        .err()
        .expect("expected error")
        .contains("not a directory"));

    let world = tmp.path().join("world");
    std::fs::create_dir(&world).unwrap();
    std::fs::set_permissions(&world, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(LocalSocketProvider::new(world)
        .resolve()
        .err()
        .expect("expected error")
        .contains("writable by other users"));

    let home = tmp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = home.join("gateway.sock");
    std::fs::write(&sock_path, b"not-a-socket").unwrap();
    assert!(LocalSocketProvider::new(home.clone())
        .resolve()
        .err()
        .expect("expected error")
        .contains("not a local Unix socket"));
    std::fs::remove_file(&sock_path).unwrap();

    let listener = UnixListener::bind(&sock_path).unwrap();
    // Overly permissive socket mode (0o666) must be refused before connecting.
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(LocalSocketProvider::new(home.clone())
        .resolve()
        .err()
        .expect("expected error")
        .contains("not owned exclusively by current user"));
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let home_link = tmp.path().join("home-link");
    std::os::unix::fs::symlink(&home, &home_link).unwrap();

    let canonical = std::fs::canonicalize(&home).unwrap();
    let srv = std::thread::spawn(move || serve_attachments(listener, canonical));
    let target = LocalSocketProvider::new(home).resolve().unwrap();
    assert_eq!(target.addr.port(), 9123);
    assert_eq!(target.instance_id.as_deref(), Some("inst-unix"));
    let via_link = LocalSocketProvider::new(home_link).resolve().unwrap();
    assert_eq!(via_link.addr.port(), 9123);
    srv.join().unwrap();
}

#[cfg(unix)]
fn serve_attachments(listener: std::os::unix::net::UnixListener, canonical: std::path::PathBuf) {
    use std::io::{BufRead, BufReader, Write};
    for _ in 0..4 {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
        let reply = match req["verb"].as_str() {
            Some("identify") => json!({
                "ok": true,
                "protocol": 1,
                "id": 1,
                "result": {
                    "state": "ready",
                    "api_origin": "http://127.0.0.1:9123",
                    "instance_id": "inst-unix",
                    "runtime_protocol": 1,
                    "hermes_home": canonical
                }
            }),
            Some("session-ticket") => json!({
                "ok": true,
                "protocol": 1,
                "id": 2,
                "result": {
                    "runtime_protocol": 1,
                    "profile_id": canonical,
                    "instance_id": "inst-unix",
                    "ticket": "u".repeat(40)
                }
            }),
            _ => json!({"ok": false, "error": "unexpected"}),
        };
        writeln!(stream, "{reply}").unwrap();
    }
}
