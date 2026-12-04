use super::*;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;

mod modes;
mod outsider;
mod version;

/// The test that acts as a session when this test binary is the session command.
const CLIENT: &str = "linux::tests::session_client";
/// How a config written by `run_mode` starts.
const MARKER: &str = "session-memory-test ";
const PROC: &str = "/proc";

/// This test binary.
fn test_binary() -> PathBuf {
    fs::read_link("/proc/self/exe").unwrap()
}

fn cli(dir: &Path, template: &str, rest: &[&str]) -> Result<Value, Failure> {
    cli_at(dir, template, rest, Path::new(PROC))
}

/// `cli` with `/proc` read from `proc_root`.
fn cli_at(dir: &Path, template: &str, rest: &[&str], proc_root: &Path) -> Result<Value, Failure> {
    let config = dir.join("config.yaml");
    fs::write(&config, template).unwrap();
    let work = dir.join("work");
    let mut argv = vec![
        "session_memory",
        "--config",
        config.to_str().unwrap(),
        "--work",
        work.to_str().unwrap(),
    ];
    argv.extend(rest);
    run_cli(Args::try_parse_from(argv), proc_root)
}

/// Two sessions of this test binary, each acting as `session_client` in `mode`.
fn run_mode(dir: &Path, mode: &str, extra: &[&str]) -> Result<Value, Failure> {
    run_mode_at(dir, mode, extra, Path::new(PROC))
}

/// `run_mode` with `/proc` read from `proc_root`.
fn run_mode_at(dir: &Path, mode: &str, extra: &[&str], proc_root: &Path) -> Result<Value, Failure> {
    let exe = test_binary();
    let mut rest = vec!["--sessions", "2"];
    for (flag, value) in [("--delay-ms", "1000"), ("--interval-ms", "10")] {
        if !extra.contains(&flag) {
            rest.extend([flag, value]);
        }
    }
    rest.extend(extra);
    rest.extend([
        "--",
        exe.to_str().unwrap(),
        CLIENT,
        "--exact",
        "--nocapture",
    ]);
    cli_at(
        dir,
        &format!("{MARKER}{mode} {{base_url}}"),
        &rest,
        proc_root,
    )
}

/// A session in the end-to-end tests, not a test on its own: it acts only when
/// `HERMES_HOME/config.yaml` was written by `run_mode`. Its helpers are left running
/// on purpose, as an agent's would be.
#[test]
fn session_client() {
    let home = PathBuf::from(std::env::var_os("HERMES_HOME").unwrap_or_default());
    let config = fs::read_to_string(home.join("config.yaml")).unwrap_or_default();
    let Some((mode, base_url)) = config
        .strip_prefix(MARKER)
        .and_then(|rest| rest.split_once(' '))
    else {
        return;
    };
    if let Ok(role) = std::env::var("SESSION_MEMORY_ROLE") {
        if role != "stay" {
            fs::write(
                home.join(format!("{role}.pid")),
                std::process::id().to_string(),
            )
            .unwrap();
        }
        if role == "forker" {
            // Forks after the runner's sample at 1 s and before its next one.
            std::thread::sleep(Duration::from_millis(1500));
            let child = spawn_role("linger", false);
            fs::write(home.join("child.pid"), child.to_string()).unwrap();
        }
        if role == "ghost" {
            return modes::ghost(&home);
        }
        if role == "sweeper" {
            return modes::sweep(&home);
        }
        if role == "swarm" {
            // Forks a child every millisecond until it is stopped or killed, at most 2,000
            // times, so a cleanup that misses it cannot fill the process table.
            wait_for(&home.join("swarm.go"));
            for _ in 0..2000 {
                spawn_role("linger", false);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let millis = if role == "stay" { 2500 } else { 60_000 };
        std::thread::sleep(Duration::from_millis(millis));
        return;
    }
    // A coverage build's profiling runtime sets its own marker in this process at start-up.
    let names: Vec<OsString> = std::env::vars_os().map(|(name, _)| name).collect();
    assert!(
        names.iter().all(|name| matches!(
            name.to_str(),
            Some("HERMES_HOME" | "HOME" | "PATH" | "__LLVM_PROFILE_RT_INIT_ONCE")
        )),
        "{names:?}"
    );
    match mode {
        "fail" => panic!("this session fails"),
        "hang" => {
            spawn_role("linger", false);
            std::thread::sleep(Duration::from_secs(60));
        }
        "escape" => {
            // Kept in the group after this process exits.
            spawn_role("stay", false);
            // Leaves the group, then loses its parent when this process exits.
            spawn_role("linger", true);
            chat(base_url);
            std::thread::sleep(Duration::from_millis(300));
        }
        "fork" => {
            // Leaves the group and forks a child after the last sample.
            spawn_role("forker", true);
            chat(base_url);
            // Exits only once the child exists, however long start-ups take.
            wait_for(&home.join("child.pid"));
        }
        "swarm" => {
            // Leaves the group and forks without pause from just before this process exits,
            // so it is still forking when cleanup starts.
            spawn_role("swarm", true);
            chat(base_url);
            wait_for(&home.join("swarm.pid"));
            fs::write(home.join("swarm.go"), "").unwrap();
        }
        "reuse" => modes::reuse(&home, base_url),
        "early" => modes::early(&home, base_url),
        "burst" => modes::burst(&home, base_url),
        "orphan" => modes::orphan(&home),
        "steal" => modes::steal(&home, base_url),
        "swap" => modes::swap(&home),
        _ => chat(base_url),
    }
}

/// Starts this test binary as a helper acting as `role`, in its own process group if
/// `own_group`, and leaves it running; returns its pid.
#[allow(clippy::zombie_processes)]
fn spawn_role(role: &str, own_group: bool) -> u32 {
    let mut command = std::process::Command::new(test_binary());
    command
        .args([CLIENT, "--exact", "--nocapture"])
        .env("SESSION_MEMORY_ROLE", role)
        .stdout(Stdio::null());
    if own_group {
        command.process_group(0);
    }
    command.spawn().unwrap().id()
}

/// The mock provider's address and a session's path from its `base_url`.
fn address_and_path(base_url: &str) -> (&str, &str) {
    base_url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .unwrap()
}

/// A model-list probe, answered 404, and a chunked, streamed chat request.
fn chat(base_url: &str) {
    let (address, path) = address_and_path(base_url);
    let send = |request: String| {
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    };
    let models = send(format!("GET /{path}/models HTTP/1.1\r\n\r\n"));
    assert!(models.starts_with("HTTP/1.1 404"), "{models}");
    let chat = send(format!(
        "POST /{path}/chat/completions HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n\
         6\r\n{{\"stre\r\n9;x=1\r\nam\":true}}\r\n0\r\nx-trailer: 1\r\n\r\n"
    ));
    assert!(chat.ends_with("data: [DONE]\n\n"), "{chat}");
}

/// The report with the first session's stderr, for assertion messages.
fn explain(dir: &Path, report: &Value) -> String {
    let log = fs::read_to_string(dir.join("work/s0/stderr.log")).unwrap_or_default();
    format!("{report}\ns0 stderr:\n{log}")
}

/// Waits up to 5 s for the process named in `pid_file` to be gone or a zombie.
fn assert_ends(pid_file: &Path) {
    let pid = fs::read_to_string(pid_file).unwrap();
    for _ in 0..50 {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        if parse_stat(&stat).is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("process {pid} is still running");
}

/// Waits up to 5 s for process group `group` to have no live process.
fn assert_group_ends(group: u32) {
    for _ in 0..50 {
        let procs = read_procs(Path::new(PROC)).unwrap();
        if procs.values().all(|process| process.pgrp != group) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("process group {group} still has a live process");
}

/// Waits up to 10 s for `path` to exist.
fn wait_for(path: &Path) {
    for _ in 0..1000 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{} did not appear", path.display());
}

#[test]
fn measures_sessions_that_reach_the_mock_provider() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_mode(dir.path(), "chat", &[]).unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(report["valid"], true, "{}", explain(dir.path(), &report));
    assert_eq!(report["invalid"], json!([]));
    assert_eq!(report["command"][1], CLIENT);
    assert_eq!(report["chat_requests"], json!([1, 1]));
    assert_eq!(report["other_requests"], 2);
    assert_eq!(report["peak_concurrent_requests"], 2);
    assert_eq!(report["peak_concurrent_sessions"], 2);
    assert_eq!(report["reused_ids_skipped"], 0);
    assert_eq!(report["failed_sessions"], 0);
    assert_eq!(report["pss_unreadable"], 0);
    assert_eq!(report["timed_out"], false);
    for size in ["rss", "pss"] {
        let peak = report[format!("peak_{size}_kib")].as_u64().unwrap();
        let median = report[format!("median_{size}_kib")].as_u64().unwrap();
        assert!(peak > 0 && median <= peak, "{report}");
    }
    assert!(report["samples"].as_u64().unwrap() > 0, "{report}");
    assert!(report["elapsed_ms"].as_u64().unwrap() >= 1000, "{report}");
}

#[test]
fn keeps_counting_a_process_that_left_its_group_and_lost_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_mode(dir.path(), "escape", &[]).unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(report["valid"], true, "{}", explain(dir.path(), &report));
    // Each session's escaped process was still counted when its group emptied.
    assert_eq!(report["left_running"], 2, "{report}");
    assert!(report["peak_processes"].as_u64().unwrap() >= 6, "{report}");
    for session in ["s0", "s1"] {
        assert_ends(
            &dir.path()
                .join(format!("work/{session}/.hermes/linger.pid")),
        );
    }
}

#[test]
fn kills_a_child_forked_after_the_last_sample() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_mode(dir.path(), "fork", &["--interval-ms", "1000"])
        .unwrap_or_else(|error| panic!("{error:?}"));
    // Each session's forker and the child it forked after the sample at 1 s.
    assert_eq!(
        report["left_running"],
        4,
        "{}",
        explain(dir.path(), &report)
    );
    for session in ["s0", "s1"] {
        for role in ["forker", "child"] {
            assert_ends(
                &dir.path()
                    .join(format!("work/{session}/.hermes/{role}.pid")),
            );
        }
    }
}

#[test]
fn kills_children_forked_whilst_cleanup_runs() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_mode(dir.path(), "swarm", &[]).unwrap_or_else(|error| panic!("{error:?}"));
    // Each helper forks every millisecond until it is stopped, so a child forked between a
    // cleanup read and the SIGSTOP is found only by reading `/proc` again.
    for session in ["s0", "s1"] {
        let pid = fs::read_to_string(dir.path().join(format!("work/{session}/.hermes/swarm.pid")))
            .unwrap_or_else(|error| panic!("{error}: {}", explain(dir.path(), &report)));
        assert_group_ends(pid.parse().unwrap());
    }
}

#[test]
fn a_proc_scan_that_cannot_list_or_read_a_process_fails() {
    let dir = tempfile::tempdir().unwrap();
    let error = read_procs(&dir.path().join("absent")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    // A process that exited between listing and reading is skipped.
    fs::create_dir(dir.path().join("6")).unwrap();
    assert!(read_procs(dir.path()).unwrap().is_empty());
    fs::create_dir_all(dir.path().join("5/stat")).unwrap();
    let error = read_procs(dir.path()).unwrap_err();
    assert!(error.to_string().contains("5/stat"), "{error}");
}

#[test]
fn marks_a_run_invalid_when_proc_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("absent");
    let report =
        run_mode_at(dir.path(), "chat", &[], &absent).unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(report["valid"], false, "{report}");
    assert_eq!(report["samples"], 0, "{report}");
    let invalid = report["invalid"].to_string();
    assert!(
        invalid.contains("no sample was taken")
            && invalid.contains(&format!("could not read {}", absent.display()))
            && invalid.contains("at cleanup")
            && invalid.contains(
                "killed only the sessions not yet reaped and what earlier reads had stopped"
            ),
        "{report}"
    );
    // Sampling stopped at its first read, whilst both sessions ran, so both were killed.
    assert_eq!(report["left_running"], 2, "{report}");
}

#[test]
fn takes_no_zero_sample_when_sessions_are_missing_from_proc() {
    let dir = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    let report = run_mode_at(dir.path(), "chat", &[], empty.path())
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(report["valid"], false, "{report}");
    assert_eq!(report["samples"], 0, "{report}");
    assert_eq!(report["peak_rss_kib"], Value::Null, "{report}");
    let invalid = report["invalid"].to_string();
    assert!(
        invalid.contains("no sample was taken")
            && invalid.contains("a running session was missing from"),
        "{report}"
    );
}

#[test]
fn times_out_and_kills_every_session_process() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_mode(dir.path(), "hang", &["--timeout-ms", "1500"])
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(
        report["timed_out"],
        true,
        "{}",
        explain(dir.path(), &report)
    );
    assert_eq!(report["valid"], false, "{report}");
    assert_eq!(report["invalid"][0], "timed out after 1500 ms", "{report}");
    assert!(report["elapsed_ms"].as_u64().unwrap() < 10_000, "{report}");
    for session in ["s0", "s1"] {
        assert_ends(
            &dir.path()
                .join(format!("work/{session}/.hermes/linger.pid")),
        );
    }
}

#[test]
fn marks_a_run_with_failed_or_silent_sessions_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_mode(dir.path(), "fail", &[]).unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(report["valid"], false, "{report}");
    assert_eq!(report["failed_sessions"], 2, "{report}");
    assert_eq!(report["chat_requests"], json!([0, 0]));
    let invalid = report["invalid"].to_string();
    assert!(
        invalid.contains("2 sessions exited with failure")
            && invalid.contains("2 sessions made no chat request")
            && invalid.contains("at most 0 sessions were measured with a chat request"),
        "{report}"
    );
}

#[test]
fn refuses_arguments_and_set_ups_that_would_mislead() {
    let parse = |extra: &[&str]| {
        let mut argv = vec!["session_memory", "--config", "c", "--work", "w"];
        argv.extend(extra);
        argv.extend(["--", "agent"]);
        Args::try_parse_from(argv).map(|_| ())
    };
    assert!(parse(&[]).is_ok());
    for flag in ["--sessions", "--interval-ms", "--timeout-ms"] {
        assert!(parse(&[flag, "0"]).is_err(), "{flag} 0");
    }
    let literal = tempfile::tempdir().unwrap();
    let error = cli(
        literal.path(),
        "base_url: https://example.invalid/v1",
        &["--", "agent"],
    )
    .unwrap_err();
    assert!(
        format!("{error:?}").contains("has no {base_url}"),
        "{error:?}"
    );
    let reused = tempfile::tempdir().unwrap();
    fs::create_dir_all(reused.path().join("work/version")).unwrap();
    let error = run_mode(reused.path(), "chat", &[]).unwrap_err();
    assert!(format!("{error:?}").contains("File exists"), "{error:?}");
    let missing = tempfile::tempdir().unwrap();
    let error = cli(
        missing.path(),
        "{base_url}",
        &["--", "nonexistent/session-memory-command"],
    )
    .unwrap_err();
    assert!(format!("{error:?}").contains("No such file"), "{error:?}");
    // The template check failed before `literal` gained a work folder.
    let error = cli(
        literal.path(),
        "{base_url}",
        &["--", "session-memory-no-such-command"],
    );
    assert!(format!("{:?}", error.unwrap_err()).contains("not on PATH"));
    assert!(format!(
        "{:?}",
        run_cli(Args::try_parse_from(["session_memory"]), Path::new(PROC)).unwrap_err()
    )
    .contains("--config"));
    // The test harness's own arguments never form a valid command line.
    assert!(super::super::main().is_err());
}

#[test]
fn counts_groups_descendants_and_carried_processes_from_proc_fixtures() {
    let dir = tempfile::tempdir().unwrap();
    let write = |pid: u32, state: &str, ppid: u32, pgrp: u32, files: &[(&str, String)]| {
        let path = dir.path().join(pid.to_string());
        fs::create_dir(&path).unwrap();
        let zeros = " 0".repeat(16);
        // The kernel prints a command name's bytes raw, so it need not be UTF-8.
        let mut stat = format!("{pid} (tool (a) b").into_bytes();
        stat.push(0xff);
        stat.extend(format!(") {state} {ppid} {pgrp}{zeros} {} 0", pid + 100).bytes());
        fs::write(path.join("stat"), stat).unwrap();
        for (name, text) in files {
            // `status` prints the command name raw too: here a lone 0xff byte.
            let head: &[u8] = if *name == "status" { b"\xff\n" } else { b"" };
            fs::write(path.join(name), [head, text.as_bytes()].concat()).unwrap();
        }
    };
    let rollup = |rss: u64, pss: u64| {
        let text =
            format!("00400000-ff r [rollup]\nRss: {rss} kB\nPss: {pss} kB\nPss_Anon: 1 kB\n");
        ("smaps_rollup", text)
    };
    let status = |rss: u64| ("status", format!("VmRSS:\t {rss} kB\n"));
    // Session group 10: the rollup is read, not `status`.
    write(10, "S", 1, 10, &[rollup(4000, 3000), status(9)]);
    write(11, "S", 10, 10, &[rollup(500, 400)]);
    write(12, "Z", 11, 10, &[]);
    write(14, "S", 1, 10, &[rollup(7, 5)]);
    // A child of 11 in its own group whose rollup is unreadable.
    write(15, "S", 11, 15, &[status(100)]);
    // Left its group and lost its parent, with a child: found only when carried.
    write(16, "S", 1, 16, &[rollup(60, 50)]);
    write(17, "S", 16, 16, &[rollup(3, 2)]);
    // Gone before its sizes were read.
    write(18, "S", 10, 10, &[]);
    write(20, "S", 1, 20, &[rollup(9999, 9999)]);
    fs::create_dir(dir.path().join("self")).unwrap();
    fs::write(dir.path().join("self/stat"), "1 (x) S 0").unwrap();
    fs::create_dir(dir.path().join("21")).unwrap();
    fs::write(dir.path().join("21/stat"), "garbage").unwrap();
    let procs = read_procs(dir.path()).unwrap();
    assert_eq!(procs.len(), 8);
    assert_eq!(
        procs[&11],
        Process {
            ppid: 10,
            pgrp: 10,
            start: 111
        }
    );
    let sizes = |groups: &[u32], carried: &[(u32, u64)]| {
        let carried = carried
            .iter()
            .map(|&(pid, start)| (pid, (start, 0)))
            .collect();
        sample_kib(dir.path(), &procs, &members(&procs, groups, &carried)).0
    };
    let session = Sample {
        rss: 4607,
        pss: 3405,
        pss_unreadable: 1,
    };
    assert_eq!(sizes(&[10], &[]), session);
    assert_eq!(
        sizes(&[10], &[(16, 116)]),
        Sample {
            rss: 4670,
            pss: 3457,
            pss_unreadable: 1
        }
    );
    // A carried pid with another start time is a different process.
    assert_eq!(sizes(&[10], &[(16, 999)]), session);
    assert_eq!(
        sizes(&[10, 20, 99], &[]),
        Sample {
            rss: 14606,
            pss: 13404,
            pss_unreadable: 1
        }
    );
    // Only a pid that is still the same process is signalled.
    assert_eq!(same(dir.path(), 10, 110), Some(true));
    assert_eq!(same(dir.path(), 11, 999), Some(false));
    assert_eq!(same(dir.path(), 30, 130), None);
}

#[test]
fn median_is_the_upper_middle_value() {
    assert_eq!(median(vec![7]), Some(7));
    assert_eq!(median(vec![9, 1, 5, 3]), Some(5));
    assert_eq!(median(Vec::new()), None);
}
