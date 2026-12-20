// Linux only: `/proc` shows which port and address the server listens on.
#![cfg(all(target_os = "linux", feature = "gateway-api-server"))]
//! `serve` and `gateway run` in a home where no variable selects a profile.

#[path = "support/isolated_hermes.rs"]
mod support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout, Instant};

/// The CLI with `HOME` and `USERPROFILE` on `sandbox` and no home variable set.
fn unselected(sandbox: &Path, args: &[&str]) -> Command {
    let mut command = support::isolated_hermes(sandbox);
    command
        .env_remove("HERMES_HOME")
        .env("RUST_LOG", "error")
        .args(args)
        .stdin(Stdio::null());
    command
}

/// Every path under `root`, sorted, without following links.
fn tree(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            }
            found.push(entry.path());
        }
    }
    found.sort();
    found
}

/// Starts `command` with its output in `log` and waits until the gateway says it is ready.
async fn start(mut command: Command, log: &Path) -> Child {
    let output = fs::File::create(log).unwrap();
    command.stdout(output.try_clone().unwrap()).stderr(output);
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let transcript = fs::read_to_string(log).unwrap_or_default();
        if transcript.contains("Gateway is ready") {
            return child;
        }
        if child.try_wait().unwrap().is_some() || Instant::now() > deadline {
            let _ = child.kill().await;
            panic!("the gateway did not start:\n{transcript}");
        }
        sleep(Duration::from_millis(50)).await;
    }
}

/// The local addresses `pid` listens on over TCP, read from `/proc`.
fn listening(pid: u32) -> Vec<String> {
    let sockets: Vec<String> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
        .filter_map(|fd| fs::read_link(fd.path()).ok())
        .filter_map(|link| {
            let link = link.to_str()?;
            Some(link.strip_prefix("socket:[")?.strip_suffix(']')?.to_owned())
        })
        .collect();
    ["tcp", "tcp6"]
        .iter()
        .flat_map(|table| {
            let rows = fs::read_to_string(format!("/proc/{pid}/net/{table}")).unwrap_or_default();
            rows.lines().skip(1).map(str::to_owned).collect::<Vec<_>>()
        })
        .filter_map(|row| {
            let fields: Vec<&str> = row.split_whitespace().collect();
            let listens = fields.get(3) == Some(&"0A");
            let owned = fields
                .get(9)
                .is_some_and(|inode| sockets.iter().any(|s| s == inode));
            (listens && owned).then(|| fields[1].to_owned())
        })
        .collect()
}

/// Whether a port `child` listens on answers `/health` with 200 within 10 s. Started with
/// `--port 0`, the server chooses its port, so no other process can hold it first.
async fn answers_health(child: &Child) -> bool {
    for _ in 0..100 {
        for address in listening(child.id().unwrap()) {
            let port = u16::from_str_radix(address.rsplit(':').next().unwrap(), 16).unwrap();
            let url = format!("http://127.0.0.1:{port}/health");
            if reqwest::get(&url)
                .await
                .is_ok_and(|answer| answer.status() == 200)
            {
                return true;
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

/// Every listening address of `child` is on loopback.
fn assert_loopback_only(child: &Child) {
    for address in listening(child.id().unwrap()) {
        let host = address.split(':').next().unwrap();
        assert!(
            host == "0100007F" || host == "00000000000000000000000001000000",
            "listens beyond loopback: {address}"
        );
    }
}

#[tokio::test]
async fn a_fresh_home_serves_on_the_default_home_over_loopback_only() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = dir.path();
    let serve = unselected(sandbox, &["serve", "--no-open", "--port", "0"]);
    let mut child = start(serve, &sandbox.join("serve.log")).await;
    assert!(answers_health(&child).await);
    assert_loopback_only(&child);
    child.kill().await.unwrap();
    let config: serde_yaml::Value = serde_yaml::from_str(
        &fs::read_to_string(sandbox.join(".reformed-agent/config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        config["platforms"]["api_server"]["host"].as_str(),
        Some("127.0.0.1")
    );
    assert!(!sandbox.join(".hermes").exists());

    let dir = tempfile::tempdir().unwrap();
    let sandbox = dir.path();
    let mut run = unselected(sandbox, &["gateway", "run"]);
    // What launchd gives a process that a terminal, not the gateway service, started.
    run.env("XPC_SERVICE_NAME", "application.com.apple.Terminal");
    let mut child = start(run, &sandbox.join("run.log")).await;
    assert_loopback_only(&child);
    child.kill().await.unwrap();
    assert!(sandbox.join(".reformed-agent/cron").is_dir());
    assert!(!sandbox.join(".hermes").exists());
}

#[tokio::test]
async fn empty_config_dir_never_selects_the_default_home() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = unselected(
        dir.path(),
        &["--config-dir", "", "serve", "--no-open", "--port", "0"],
    );
    let output = timeout(Duration::from_secs(30), command.output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Choose a profile"));
    assert!(!dir.path().join(".reformed-agent").exists());
}

#[tokio::test]
async fn a_home_beside_the_default_still_needs_a_profile_choice() {
    type Setup = fn(&Path, &mut Command);
    let states: [(&str, Setup, &str); 12] = [
        (
            "upstream's home",
            |h, _| {
                fs::create_dir(h.join(".hermes")).unwrap();
                fs::write(h.join(".hermes/config.yaml"), "model: kept\n").unwrap();
            },
            "Folders that may hold a profile in",
        ),
        (
            "upstream's home as HERMES_DATA_DIR_SUFFIX names it, a file",
            |h, command| {
                command.env("HERMES_DATA_DIR_SUFFIX", "-work");
                fs::write(h.join(".hermes-work"), "").unwrap();
            },
            "Choose a profile",
        ),
        (
            "an empty earlier home",
            |h, _| fs::create_dir(h.join(".hermes-agent-ultra")).unwrap(),
            "Your earlier home",
        ),
        (
            "2 named profiles in the default",
            |h, _| {
                fs::create_dir_all(h.join(".reformed-agent/profiles/work")).unwrap();
                fs::create_dir_all(h.join(".reformed-agent/profiles/home")).unwrap();
            },
            "Choose a profile",
        ),
        (
            "another installation beside an empty default",
            |h, _| {
                fs::create_dir(h.join(".reformed-agent")).unwrap();
                fs::create_dir(h.join(".reformed-agent-work")).unwrap();
            },
            ".reformed-agent-work.",
        ),
        (
            "the default spelt in other letter cases",
            |h, _| fs::create_dir(h.join(".Reformed-Agent")).unwrap(),
            ".Reformed-Agent.",
        ),
        (
            "a dangling link in the default's place",
            |h, _| symlink(h.join("gone"), h.join(".reformed-agent")).unwrap(),
            "Choose a profile",
        ),
        (
            "a dangling configuration link in the default",
            |h, _| {
                fs::create_dir(h.join(".reformed-agent")).unwrap();
                symlink(h.join("gone"), h.join(".reformed-agent/config.yaml")).unwrap();
            },
            "Choose a profile",
        ),
        (
            "a systemd unit",
            |_, command| {
                command.env("INVOCATION_ID", "1");
            },
            "Choose a profile",
        ),
        (
            "the gateway's launchd service",
            |_, command| {
                command.env("XPC_SERVICE_NAME", "com.reformed_agent.gateway");
            },
            "Choose a profile",
        ),
        (
            "the earlier release's launchd service",
            |_, command| {
                command.env("XPC_SERVICE_NAME", "com.hermes_agent_ultra.gateway");
            },
            "Choose a profile",
        ),
        (
            "no user home variable, from the home folder",
            |_, command| {
                command.env_remove("HOME").env_remove("USERPROFILE");
            },
            "Choose a profile",
        ),
    ];
    for (state, setup, names) in states {
        for args in [
            &["serve", "--no-open", "--port", "0"][..],
            &["gateway", "run"],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let sandbox = dir.path();
            // After the harness has made its empty policy folder.
            let mut command = unselected(sandbox, args);
            setup(sandbox, &mut command);
            let before = tree(sandbox);
            let output = timeout(Duration::from_secs(15), command.output())
                .await
                .unwrap_or_else(|_| panic!("{state}, {args:?} started"))
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{state}, {args:?}: {stderr}");
            assert!(
                stderr.contains("Choose a profile before starting"),
                "{state}: {stderr}"
            );
            assert!(stderr.contains(names), "{state}: {stderr}");
            assert_eq!(tree(sandbox), before, "{state}, {args:?} changed the home");
            if let Ok(kept) = fs::read_to_string(sandbox.join(".hermes/config.yaml")) {
                assert_eq!(kept, "model: kept\n", "{state}");
            }
        }
    }
}

#[tokio::test]
async fn an_explicit_home_serves_as_before_beside_upstreams() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = dir.path();
    let upstream = sandbox.join(".hermes");
    fs::create_dir(&upstream).unwrap();
    fs::write(upstream.join("config.yaml"), "model: kept\n").unwrap();
    let selected = sandbox.join("selected");
    fs::create_dir(&selected).unwrap();
    let mut serve = unselected(sandbox, &["serve", "--no-open", "--port", "0"]);
    serve.env("HERMES_HOME", &selected);
    let mut child = start(serve, &sandbox.join("serve.log")).await;
    assert!(answers_health(&child).await);
    child.kill().await.unwrap();
    assert!(selected.join("config.yaml").is_file());
    assert!(!sandbox.join(".reformed-agent").exists());
    assert_eq!(tree(&upstream), [upstream.join("config.yaml")]);
}
