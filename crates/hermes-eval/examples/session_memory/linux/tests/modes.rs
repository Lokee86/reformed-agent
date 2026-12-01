//! Session modes whose chat requests overlap in part, or whose sessions stand in a fixture
//! `/proc`.

use super::*;
use std::io::Write;

/// Above the kernel's largest pid (`PID_MAX_LIMIT`), so no real process has `PID_LIMIT + n`.
const PID_LIMIT: u32 = 4_194_304;

/// The fixture `/proc` of a `reuse` run, beside the session homes.
fn fixture_root(home: &Path) -> PathBuf {
    home.parent().unwrap().parent().unwrap().join("proc")
}

/// Writes running process `pid` into the fixture `/proc`, with parent `ppid`, group `pgrp`,
/// start time 1 and `rss_kib` of RSS and PSS.
fn fake_process(home: &Path, pid: u32, ppid: u32, pgrp: u32, rss_kib: u64) {
    let dir = fixture_root(home).join(pid.to_string());
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("smaps_rollup"),
        format!("Rss: {rss_kib} kB\nPss: {rss_kib} kB\n"),
    )
    .unwrap();
    // Written last, so a read never finds the process without its sizes.
    write_stat(&dir, ppid, pgrp, 1);
}

/// Puts a `stat` with parent `ppid`, group `pgrp` and start time `start` in fixture process
/// folder `dir` at once, so a read never finds it half-written.
fn write_stat(dir: &Path, ppid: u32, pgrp: u32, start: u64) {
    let pid = dir.file_name().unwrap().to_str().unwrap();
    let zeros = " 0".repeat(16);
    let part = dir.join("stat.part");
    fs::write(
        &part,
        format!("{pid} (fake) S {ppid} {pgrp}{zeros} {start} 0"),
    )
    .unwrap();
    fs::rename(&part, dir.join("stat")).unwrap();
}

/// The `reuse` session: stands in the fixture `/proc` as a process of its own group, and
/// leaves a helper that swaps it for an unrelated process once the session is reaped.
pub(super) fn reuse(home: &Path, base_url: &str) {
    let group = std::process::id();
    fake_process(home, PID_LIMIT + group, group, group, 100);
    spawn_role("ghost", true);
    chat(base_url);
}

/// The `ghost` helper: once its session is reaped, that pid, and so the group id, is free, so
/// an unrelated process in that group joins the fixture, then the session's own process leaves.
pub(super) fn ghost(home: &Path) {
    let group = std::os::unix::process::parent_id();
    wait_reaped(group);
    fake_process(home, 2 * PID_LIMIT + group, 1, group, 1_000_000);
    fs::remove_dir_all(fixture_root(home).join((PID_LIMIT + group).to_string())).unwrap();
}

/// The `early` sessions: s0 sends its chat request and exits without the reply; s1 sends its
/// own only once s0 has exited, so both requests are in flight whilst only s1 runs.
pub(super) fn early(home: &Path, base_url: &str) {
    let pid_file = home.parent().unwrap().parent().unwrap().join("s0.pid");
    if !home.ends_with("s0/.hermes") {
        wait_for(&pid_file);
        assert_ends(&pid_file);
        return chat(base_url);
    }
    let (address, path) = address_and_path(base_url);
    let request =
        format!("POST /{path}/chat/completions HTTP/1.1\r\ncontent-length: 2\r\n\r\n{{}}");
    std::net::TcpStream::connect(address)
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    // Renamed into place, so s1 never reads it half-written.
    let part = pid_file.with_extension("part");
    fs::write(&part, std::process::id().to_string()).unwrap();
    fs::rename(&part, &pid_file).unwrap();
}

/// Waits up to 10 s for process `pid` to be reaped.
fn wait_reaped(pid: u32) {
    let reaped = (0..1000).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        !Path::new(&format!("/proc/{pid}")).exists()
    });
    assert!(reaped, "session {pid} was not reaped");
}

/// The `orphan` session: leaves a helper in its group in the fixture `/proc` and exits at once,
/// so a sample can see the helper only after the session has exited. A `sweeper` takes the
/// helper out of the fixture once the session is reaped.
pub(super) fn orphan(home: &Path) {
    let own = std::process::id();
    fs::write(home.join("leader.pid"), own.to_string()).unwrap();
    spawn_role("sweeper", true);
    fake_process(home, PID_LIMIT + own, 1, own, 100);
}

/// The `sweeper` helper: 500 ms after its session is reaped, takes the session's helper out of
/// the fixture `/proc`.
pub(super) fn sweep(home: &Path) {
    let leader: u32 = fs::read_to_string(home.join("leader.pid"))
        .unwrap()
        .parse()
        .unwrap();
    wait_reaped(leader);
    std::thread::sleep(Duration::from_millis(500));
    // The run may have ended, and its folder gone, without counting the helper.
    let _ = fs::remove_dir_all(fixture_root(home).join((PID_LIMIT + leader).to_string()));
}

/// The `steal` sessions: s0 sends its chat request and exits without the reply. s1 stands in the
/// fixture `/proc` as a process of its own group; once s0 is reaped, that process gains a child
/// in a group whose id is s0's old pid, as a process given that pid could lead. s1 then sends
/// its own request and, once answered, takes both out of the fixture.
pub(super) fn steal(home: &Path, base_url: &str) {
    if home.ends_with("s0/.hermes") {
        return early(home, base_url);
    }
    let pid_file = home.parent().unwrap().parent().unwrap().join("s0.pid");
    let own = std::process::id();
    let (parent, child) = (PID_LIMIT + own, 2 * PID_LIMIT + own);
    fake_process(home, parent, own, own, 100);
    wait_for(&pid_file);
    let old: u32 = fs::read_to_string(&pid_file).unwrap().parse().unwrap();
    wait_reaped(old);
    fake_process(home, child, parent, old, 100);
    chat(base_url);
    for pid in [child, parent] {
        fs::remove_dir_all(fixture_root(home).join(pid.to_string())).unwrap();
    }
}

/// The `swap` session: stands in the fixture `/proc` as 2 processes of its own group, one of 100
/// KiB and one whose `smaps_rollup` is a fifo. Once the runner opens the fifo, its pid passes to
/// an unrelated process (another start time and group) before the sizes are written, so the
/// sizes read are not the session's. The 100 KiB process leaves 300 ms later.
pub(super) fn swap(home: &Path) {
    let own = std::process::id();
    let pid = PID_LIMIT + own;
    fake_process(home, 2 * PID_LIMIT + own, own, own, 100);
    let dir = fixture_root(home).join(pid.to_string());
    fs::create_dir(&dir).unwrap();
    let rollup = dir.join("smaps_rollup");
    let made = std::process::Command::new("mkfifo")
        .arg(&rollup)
        .status()
        .unwrap();
    assert!(made.success());
    write_stat(&dir, own, own, 1);
    let sizes = "Rss: 1000000 kB\nPss: 1000000 kB\n";
    let mut fifo = fs::OpenOptions::new().write(true).open(&rollup).unwrap();
    write_stat(&dir, 1, pid, 2);
    fifo.write_all(sizes.as_bytes()).unwrap();
    drop(fifo);
    // Later reads find a plain file, so none waits for a writer.
    let part = dir.join("rollup.part");
    fs::write(&part, sizes).unwrap();
    fs::rename(&part, &rollup).unwrap();
    // Long enough for samples to find the 100 KiB process, then out of the fixture so the run ends.
    std::thread::sleep(Duration::from_millis(300));
    fs::remove_dir_all(fixture_root(home).join((2 * PID_LIMIT + own).to_string())).unwrap();
}

/// The `burst` sessions: s0 sends 2 chat requests at once; s1 sends its own only after both
/// are answered.
pub(super) fn burst(home: &Path, base_url: &str) {
    let done = home.parent().unwrap().parent().unwrap().join("s0.done");
    if home.ends_with("s0/.hermes") {
        std::thread::scope(|scope| {
            scope.spawn(|| chat(base_url));
            chat(base_url);
        });
        fs::write(&done, "").unwrap();
    } else {
        wait_for(&done);
        chat(base_url);
    }
}

#[test]
fn marks_a_run_whose_sessions_never_overlapped_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_mode(dir.path(), "burst", &[]).unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(
        report["chat_requests"],
        json!([2, 1]),
        "{}",
        explain(dir.path(), &report)
    );
    // Two requests were in flight at once, but from one session only.
    assert_eq!(report["peak_concurrent_requests"], 2, "{report}");
    assert_eq!(report["valid"], false, "{report}");
    assert_eq!(report["peak_concurrent_sessions"], 1, "{report}");
    assert!(
        report["invalid"].to_string().contains(
            "at most 1 sessions were measured with a chat request in flight at one sample"
        ),
        "{report}"
    );
}

#[test]
fn marks_a_run_invalid_when_a_session_exits_before_a_sample_counts_it() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_mode(dir.path(), "early", &[]).unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(
        report["chat_requests"],
        json!([1, 1]),
        "{}",
        explain(dir.path(), &report)
    );
    // Both requests were in flight at once, but s0 had exited and was never measured with s1.
    assert_eq!(report["peak_concurrent_requests"], 2, "{report}");
    assert_eq!(report["peak_concurrent_sessions"], 1, "{report}");
    assert_eq!(report["valid"], false, "{report}");
}

/// A `run_mode_at` run of `mode` with its fixture `/proc` beside the session homes.
fn run_fixture(dir: &Path, mode: &str, extra: &[&str]) -> Value {
    let proc_root = dir.join("work/proc");
    fs::create_dir_all(&proc_root).unwrap();
    let report =
        run_mode_at(dir, mode, extra, &proc_root).unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(report["timed_out"], false, "{}", explain(dir, &report));
    report
}

#[test]
fn counts_a_helper_its_session_left_just_before_exiting() {
    let dir = tempfile::tempdir().unwrap();
    // A long interval, so no sample falls between a helper's start and its session's exit.
    let report = run_fixture(
        dir.path(),
        "orphan",
        &["--interval-ms", "300", "--timeout-ms", "10000"],
    );
    // Each helper has 100 KiB, and the first read after its session exits finds it.
    assert!(
        report["samples"]
            .as_u64()
            .is_some_and(|samples| samples > 0),
        "{report}"
    );
    assert!(
        report["peak_rss_kib"]
            .as_u64()
            .is_some_and(|kib| kib >= 100),
        "{report}"
    );
}

#[test]
fn does_not_count_a_reaped_session_through_a_group_id_its_pid_gave_another() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_fixture(dir.path(), "steal", &["--timeout-ms", "10000"]);
    assert_eq!(report["chat_requests"], json!([1, 1]), "{report}");
    // Both requests were in flight at once, but only s1's own process was measured: the group
    // led by s0's old pid is s1's.
    assert_eq!(report["peak_concurrent_requests"], 2, "{report}");
    assert_eq!(report["peak_concurrent_sessions"], 1, "{report}");
}

#[test]
fn drops_sizes_read_after_a_process_pid_passed_to_another() {
    let dir = tempfile::tempdir().unwrap();
    let report = run_fixture(dir.path(), "swap", &["--timeout-ms", "10000"]);
    // The session's own 100 KiB is kept; the 1,000,000 KiB read for the pid's new process is not.
    assert!(
        report["peak_rss_kib"]
            .as_u64()
            .is_some_and(|kib| (100..=200).contains(&kib)),
        "{report}"
    );
}
