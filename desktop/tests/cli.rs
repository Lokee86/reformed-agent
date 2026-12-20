//! Integration tests for the compiled `reformed-desktop-tauri` CLI binary.

use std::process::Command;

#[test]
fn binary_version_prints_reformed_desktop_and_exits_zero() {
    let bin = env!("CARGO_BIN_EXE_reformed-desktop-tauri");
    let output = Command::new(bin)
        .arg("--version")
        .output()
        .expect("binary should run with --version");
    assert!(
        output.status.success(),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout,
        format!("reformed-desktop {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn binary_help_prints_usage_and_exits_zero() {
    let bin = env!("CARGO_BIN_EXE_reformed-desktop-tauri");
    let output = Command::new(bin)
        .arg("--help")
        .output()
        .expect("binary should run with --help");
    assert!(output.status.success(), "expected exit 0 for --help");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Reformed Agent Desktop"));
    assert!(stdout.contains("--attach-gateway"));
}

#[test]
fn binary_rejects_non_loopback_gateway_url_before_gui_start() {
    let bin = env!("CARGO_BIN_EXE_reformed-desktop-tauri");
    let output = Command::new(bin)
        .args(["--gateway-url", "https://example.com"])
        .output()
        .expect("binary should run and reject remote url");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("loopback"));
}

#[test]
fn binary_expands_tilde_profile_override_before_acquiring_lock() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let expected_profile = temp.path().join("work-profile");
    let _held = reformed_desktop_tauri::instance::acquire(&expected_profile)
        .expect("hold profile lock in parent");

    let bin = env!("CARGO_BIN_EXE_reformed-desktop-tauri");
    let output = Command::new(bin)
        .env("HOME", temp.path())
        .env("USERPROFILE", temp.path())
        .env_remove("HERMES_HOME")
        .env("REFORMED_AGENT_HOME", "~/work-profile")
        .env_remove("HERMES_AGENT_ULTRA_HOME")
        .output()
        .expect("binary should run and hit expanded profile lock");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already open"));
}
