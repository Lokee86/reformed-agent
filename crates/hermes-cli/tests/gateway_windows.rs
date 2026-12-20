//! Exercise the same named pipe as the installed CLI, with no configured adapters.
#![cfg(windows)]

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use hermes_desktop_gateway::local;
use serde_json::Value;

fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("reformed"));
    command
        .env_clear()
        .current_dir(home)
        .arg("gateway")
        .args(args);
    for key in [
        "SystemRoot",
        "WINDIR",
        "PATH",
        "COMSPEC",
        "LLVM_PROFILE_FILE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for key in [
        "HERMES_HOME",
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TMP",
        "TEMP",
    ] {
        command.env(key, home);
    }
    command.env("HERMES_MANAGED_DIR", home.join("managed"));
    command
}

fn gateway(home: &Path, args: &[&str]) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::from_std(command(home, args));
    command.timeout(Duration::from_secs(60));
    command
}

struct Owner<'a>(&'a Path);

impl Drop for Owner<'_> {
    fn drop(&mut self) {
        let _ = gateway(self.0, &["stop"]).output();
    }
}

fn ensure(home: &Path) -> Value {
    let result = gateway(home, &["ensure", "--json", "--timeout", "30"])
        .assert()
        .success();
    let reply: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(reply["state"], "ready");
    let endpoint = &reply["endpoint"];
    assert_eq!(
        Path::new(endpoint["profile_id"].as_str().unwrap()),
        home.canonicalize().unwrap()
    );
    assert!(endpoint["instance_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    endpoint.clone()
}

#[test]
fn invalid_timeouts_return_one_json_verdict_without_starting_a_gateway() {
    let home = tempfile::tempdir().unwrap();
    for timeout in ["soon", "-1", "nan", "1e20"] {
        let mut command = gateway(home.path(), &["ensure", "--json", "--timeout", timeout]);
        // A bad timeout cannot start a daemon that writes the profile for us.
        let check_flush =
            timeout == "soon" && std::env::var_os("REFORMED_TEST_REQUIRE_ENSURE_PROFILE").is_some();
        let profile = home.path().join("invalid.profraw");
        if check_flush {
            command.env("LLVM_PROFILE_FILE", &profile);
        }
        let result = command.assert().code(2);
        if check_flush {
            assert!(
                profile
                    .metadata()
                    .expect("CLI did not flush coverage")
                    .len()
                    > 0
            );
        }
        let reply: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
        assert_eq!(
            reply,
            serde_json::json!({
                "endpoint": null,
                "reason_code": "invalid_invocation",
                "state": "inaccessible"
            })
        );
    }
    assert_eq!(local::running_pid(home.path()).unwrap(), None);
    assert!(!home.path().join("gateway.pid").exists());
}

#[test]
fn ensure_requires_an_existing_profile_directory() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let file = dir.path().join("not-a-profile");
    std::fs::write(&file, b"untouched").unwrap();
    for home in [&missing, &file] {
        let result = gateway(home, &["ensure", "--json", "--timeout", "3"])
            .current_dir(dir.path())
            .assert()
            .code(7);
        let reply: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
        assert_eq!(reply["state"], "inaccessible");
        assert_eq!(reply["reason_code"], "invalid_home");
        assert!(reply["endpoint"].is_null());
    }
    assert!(!missing.exists());
    assert_eq!(std::fs::read(file).unwrap(), b"untouched");
}

#[test]
fn ensure_reuses_each_profiles_gateway_and_stop_ignores_another_profiles_pid() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("first folder").join("same display name");
    let b = temp.path().join("second folder").join("same display name");
    for home in [&a, &b] {
        std::fs::create_dir_all(home.join("managed")).unwrap();
    }
    let _owners = [Owner(&a), Owner(&b)];
    let first = ensure(&a);
    let second = ensure(&b);
    assert_ne!(first["instance_id"], second["instance_id"]);
    assert_ne!(first["api_origin"], second["api_origin"]);
    assert_eq!(ensure(&a), first);
    let pid_a = local::running_pid(&a).unwrap().unwrap();
    let pid_b = local::running_pid(&b).unwrap().unwrap();
    assert_ne!(pid_a, pid_b);
    std::fs::write(a.join("gateway.pid"), format!("{pid_b}\n")).unwrap();
    let status = gateway(&a, &["status"]).assert().success();
    assert!(String::from_utf8_lossy(&status.get_output().stdout).contains(&format!("PID {pid_a}")));
    gateway(&a, &["stop"]).assert().success();
    assert_eq!(local::running_pid(&a).unwrap(), None);
    let stopped = gateway(&a, &["status"]).assert().success();
    assert!(String::from_utf8_lossy(&stopped.get_output().stdout)
        .contains("Gateway status: not running"));
    assert_eq!(local::running_pid(&b).unwrap(), Some(pid_b));
    assert_eq!(ensure(&b), second);
    gateway(&b, &["stop"]).assert().success();
    assert_eq!(local::running_pid(&b).unwrap(), None);
}

#[test]
fn restart_stops_the_profiles_gateway_and_serves_it_from_the_new_process() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("managed")).unwrap();
    let _owner = Owner(home.path());
    let first = ensure(home.path());
    let old = local::running_pid(home.path()).unwrap().unwrap();
    // The profile's own gateway holds its pipe, so a second run is refused.
    let duplicate = gateway(home.path(), &["run"]).assert().failure();
    assert!(String::from_utf8_lossy(&duplicate.get_output().stderr)
        .contains("Desktop local runtime: cannot claim the local gateway pipe"));
    assert_eq!(local::running_pid(home.path()).unwrap(), Some(old));
    let restarted = command(home.path(), &["restart"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let new = restarted.id();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !matches!(local::running_pid(home.path()), Ok(Some(pid)) if pid == new) {
        assert!(
            std::time::Instant::now() < deadline,
            "the restarted gateway never answered"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_ne!(ensure(home.path())["instance_id"], first["instance_id"]);
    gateway(home.path(), &["stop"]).assert().success();
    let output = restarted.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("Stopped gateway PID {old}."))
    );
    assert_eq!(local::running_pid(home.path()).unwrap(), None);
}
