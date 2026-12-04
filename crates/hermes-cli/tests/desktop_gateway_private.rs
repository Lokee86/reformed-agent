//! `hermes desktop-gateway --private`, as a desktop app launches it: the token on the first line
//! of a standard input pipe that stays open, the port read from the ready line on standard
//! output, one WebSocket, and the process gone soon after the pipe closes or the socket ends.
//! The token must never appear in the process's output, arguments or environment.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdout};

#[path = "support/isolated_hermes.rs"]
mod isolated;
use isolated::isolated_hermes;

const TOKEN: &str = "0123456789abcdef0123456789abcdef-desktop-launch";

/// The gateway launched in `sandbox` with piped standard streams and `env` added.
fn launch(sandbox: &std::path::Path, env: &[(&str, &str)]) -> Child {
    let mut command = isolated_hermes(sandbox);
    command
        .args(["desktop-gateway", "--private"])
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.spawn().expect("start hermes")
}

/// Writes the token line and reads the port from the ready line; the pipe stays open.
async fn ready(child: &mut Child, token: &str) -> (u16, BufReader<ChildStdout>) {
    let stdin = child.stdin.as_mut().unwrap();
    stdin
        .write_all(format!("{token}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(60), stdout.read_line(&mut line))
        .await
        .expect("the ready line within 60 s")
        .unwrap();
    let port = line
        .trim_end()
        .strip_prefix("HERMES_BACKEND_READY port=")
        .unwrap_or_else(|| panic!("unexpected first line {line:?}"))
        .parse()
        .unwrap();
    (port, stdout)
}

/// The exit status, standard output and standard error of a child expected to stop within
/// `within`. Standard input must already be taken: waiting would close it. Standard output, if
/// `ready` took it, is read from `stdout`.
async fn finished(
    mut child: Child,
    stdout: Option<BufReader<ChildStdout>>,
    within: Duration,
) -> (Option<i32>, String, String) {
    assert!(child.stdin.is_none(), "take standard input before waiting");
    let mut stdout = stdout.unwrap_or_else(|| BufReader::new(child.stdout.take().unwrap()));
    let mut stderr = child.stderr.take();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (status, ..) = tokio::time::timeout(within, async {
        tokio::join!(child.wait(), stdout.read_to_end(&mut out), async {
            match stderr.as_mut() {
                Some(stderr) => stderr.read_to_end(&mut err).await,
                None => Ok(0),
            }
        })
    })
    .await
    .unwrap_or_else(|_| panic!("hermes still running after {within:?}"));
    (
        status.unwrap().code(),
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

/// A WebSocket upgrade by hand (this crate has no WebSocket client): the response's status code,
/// and the stream, positioned after the response head.
async fn upgrade(port: u16, token: &str) -> (u16, TcpStream) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "GET /api/ws?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let byte = tokio::time::timeout(Duration::from_secs(10), stream.read_u8())
            .await
            .expect("a response within 10 s")
            .unwrap();
        head.push(byte);
    }
    let status = std::str::from_utf8(&head[9..12]).unwrap().parse().unwrap();
    (status, stream)
}

/// The next frame from the server, which must be a text frame (servers do not mask).
async fn text_frame(stream: &mut TcpStream) -> String {
    let read = async {
        let first = stream.read_u8().await.unwrap();
        assert_eq!(first, 0x81, "a final text frame");
        let len = match stream.read_u8().await.unwrap() {
            126 => usize::from(stream.read_u16().await.unwrap()),
            127 => usize::try_from(stream.read_u64().await.unwrap()).unwrap(),
            short => usize::from(short),
        };
        let mut payload = vec![0; len];
        stream.read_exact(&mut payload).await.unwrap();
        String::from_utf8(payload).unwrap()
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("a frame within 10 s")
}

#[cfg(target_os = "linux")]
fn assert_token_absent_from_process(pid: u32, token: &str) {
    for file in ["environ", "cmdline"] {
        let bytes = std::fs::read(format!("/proc/{pid}/{file}")).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(token),
            "the token is in /proc/{pid}/{file}"
        );
    }
}

/// Elsewhere the launch passes no token in arguments or environment by construction
/// (`launch`), and the gateway reads no token from its environment (checked below).
#[cfg(not(target_os = "linux"))]
fn assert_token_absent_from_process(_pid: u32, _token: &str) {}

#[tokio::test]
async fn the_token_on_stdin_opens_one_socket_whose_end_stops_the_gateway() {
    let sandbox = tempfile::tempdir().unwrap();
    // A token in the environment is not this mode's: it must not open the socket.
    let env_token = "fedcba9876543210fedcba9876543210-environment";
    let mut child = launch(
        sandbox.path(),
        &[("HERMES_DASHBOARD_SESSION_TOKEN", env_token)],
    );
    let (port, stdout) = ready(&mut child, TOKEN).await;
    let stdin = child.stdin.take();
    assert_token_absent_from_process(child.id().unwrap(), TOKEN);
    assert_eq!(upgrade(port, env_token).await.0, 401);
    assert_eq!(upgrade(port, &format!("{}x", &TOKEN[1..])).await.0, 401);
    let (status, mut socket) = upgrade(port, TOKEN).await;
    assert_eq!(status, 101);
    let ready_event: serde_json::Value =
        serde_json::from_str(&text_frame(&mut socket).await).expect("a JSON frame");
    assert_eq!(ready_event["params"]["type"], "gateway.ready");
    assert_eq!(upgrade(port, TOKEN).await.0, 409);
    let started = std::time::Instant::now();
    drop(socket);
    let (code, stdout, stderr) = finished(child, Some(stdout), Duration::from_secs(2)).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(stdin);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("the desktop connection ended"), "{stderr}");
    assert!(
        stdout.contains("HERMES_DASHBOARD_READY port="),
        "{stdout:?}"
    );
    for text in [&stdout, &stderr] {
        assert!(!text.contains(TOKEN), "the token was printed: {text}");
    }
}

#[tokio::test]
async fn closing_stdin_stops_the_gateway_within_2_seconds() {
    let sandbox = tempfile::tempdir().unwrap();
    let mut child = launch(sandbox.path(), &[]);
    let (_port, stdout) = ready(&mut child, TOKEN).await;
    let started = std::time::Instant::now();
    drop(child.stdin.take());
    let (code, stdout, stderr) = finished(child, Some(stdout), Duration::from_secs(2)).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("standard input closed"), "{stderr}");
    assert!(
        stdout.contains("HERMES_DASHBOARD_READY port="),
        "{stdout:?}"
    );
    assert!(!stdout.contains(TOKEN) && !stderr.contains(TOKEN));
}

#[tokio::test]
async fn a_short_or_missing_token_exits_2_without_a_listener() {
    let short = &TOKEN[..31];
    let accented = "\u{e9}".repeat(32);
    let spaced = format!("{} {}", &TOKEN[..16], &TOKEN[16..]);
    let controlled = format!("{}\t{}", &TOKEN[..16], &TOKEN[16..]);
    for input in [
        format!("{short}\n"),
        String::new(),
        TOKEN.to_string(),
        format!("{accented}\n"),
        format!("{spaced}\n"),
        format!("{controlled}\n"),
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let mut child = launch(sandbox.path(), &[]);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).await.unwrap();
        drop(stdin);
        let (code, stdout, stderr) = finished(child, None, Duration::from_secs(60)).await;
        assert_eq!(code, Some(2), "{input:?}: {stderr}");
        assert_eq!(stdout, "", "{input:?}: no ready line, so no listener");
        assert!(
            stderr.contains("needs its session token, at least 32 characters"),
            "{input:?}: {stderr}"
        );
        for echoed in [
            short,
            accented.as_str(),
            spaced.as_str(),
            controlled.as_str(),
        ] {
            assert!(!stderr.contains(echoed), "{input:?}: the token was printed");
        }
    }
}

#[tokio::test]
async fn an_unreadable_config_exits_1_before_listening() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("hermes");
    std::fs::create_dir_all(&home).unwrap();
    // A source naming a remote terminal backend that cannot load is an error, not skipped.
    std::fs::write(
        home.join("config.yaml"),
        "terminal:\n  backend: docker\n  timeout: soon\n",
    )
    .unwrap();
    let mut child = launch(sandbox.path(), &[]);
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("{TOKEN}\n").as_bytes())
        .await
        .unwrap();
    let (code, stdout, stderr) = finished(child, None, Duration::from_secs(60)).await;
    drop(stdin);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("cannot load the Hermes config"), "{stderr}");
    assert!(!stderr.contains(TOKEN));
}

/// A launcher that has closed its end of standard error (killed, or done reading) must not turn
/// a normal stop into a panic: the exit status stays the intended one.
#[tokio::test]
async fn a_closed_standard_error_does_not_change_the_exit_status() {
    let sandbox = tempfile::tempdir().unwrap();
    let mut child = launch(sandbox.path(), &[]);
    let (_port, stdout) = ready(&mut child, TOKEN).await;
    drop(child.stderr.take());
    drop(child.stdin.take());
    let (code, _, _) = finished(child, Some(stdout), Duration::from_secs(5)).await;
    assert_eq!(code, Some(0), "stop with standard error closed");

    let mut child = launch(sandbox.path(), &[]);
    drop(child.stderr.take());
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"short\n").await.unwrap();
    drop(stdin);
    let (code, _, _) = finished(child, None, Duration::from_secs(60)).await;
    assert_eq!(code, Some(2), "token refusal with standard error closed");
}
