//! Runs an isolated CLI command under a deadline, for the CLI auth tests, which include this
//! file with `#[path]`.
#![allow(dead_code)]

use std::process::Output;
use std::time::Duration;

/// Runs `command`, failing the test if it outlasts `seconds` or cannot start.
pub(crate) async fn output_within(
    command: &mut tokio::process::Command,
    seconds: u64,
    what: &str,
) -> Output {
    tokio::time::timeout(Duration::from_secs(seconds), command.output())
        .await
        .unwrap_or_else(|_| panic!("{what} timed out"))
        .unwrap_or_else(|err| panic!("run {what}: {err}"))
}

/// Whether the command succeeded, with its stdout and stderr, which must be UTF-8.
pub(crate) fn utf8_output(output: Output) -> (bool, String, String) {
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");
    (output.status.success(), stdout, stderr)
}
