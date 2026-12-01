#[path = "support/isolated_hermes.rs"]
mod support;

use std::process::Stdio;
use std::time::Duration;

use support::isolated_hermes;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn computer_use_status_reports_the_unavailable_configured_driver() {
    let sandbox = tempfile::tempdir().unwrap();
    let driver = "fixture-unavailable-cua-driver";
    let mut command = isolated_hermes(sandbox.path());
    command
        .env("HERMES_CUA_DRIVER_CMD", driver)
        .args(["computer-use", "status", "--json"]);

    let output = tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .expect("computer-use status timed out")
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(status["driver_command"], driver);
    assert_eq!(status["available"], false);
}

#[tokio::test]
async fn chat_exits_with_a_diagnostic_for_invalid_stdin_queries() {
    let sandbox = tempfile::tempdir().unwrap();
    for (input, diagnostic) in [
        (
            b" \r\n".as_slice(),
            "read an empty query from standard input",
        ),
        (&[0xff], "Failed to read the query from standard input"),
    ] {
        let mut command = isolated_hermes(sandbox.path());
        command
            .args(["chat", "--query", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input).await.unwrap();
        drop(stdin);

        let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .expect("chat stdin diagnostic timed out")
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
}
