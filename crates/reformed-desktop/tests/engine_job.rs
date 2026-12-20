//! The kill-on-close job object around the child (Windows); a no-op elsewhere, where the
//! standard input pipe's closing does the same work.

use std::process::{Command, Stdio};
#[cfg(windows)]
use std::time::{Duration, Instant};

use reformed_desktop::engine::Job;

fn fixture() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_engine-fixture"));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // engine-fixture is intentionally terminated mid-run by a Windows Job Object; suppress
        // raw LLVM profile emission so killed children cannot leave truncated .profraw files.
        .env(
            "LLVM_PROFILE_FILE",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        );
    command
}

#[cfg(windows)]
#[test]
fn closing_the_job_ends_the_child_and_a_finished_child_cannot_join_one() {
    let mut child = fixture().arg("hang").spawn().unwrap();
    let job = Job::attach(&child).unwrap();
    assert!(child.try_wait().unwrap().is_none());
    drop(job);
    let end = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the child outlived its job");
        std::thread::sleep(Duration::from_millis(20));
    }

    // A process that has ended cannot be assigned: the error is the operating system's.
    assert!(Job::attach(&child).is_err());
    assert!(Job::resume(&child).is_err());
}

#[cfg(windows)]
#[test]
fn a_suspended_child_joins_the_job_before_running_and_dies_with_it() {
    use std::os::windows::process::CommandExt;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;

    let mut cmd = fixture();
    cmd.arg("hang").creation_flags(CREATE_SUSPENDED);
    let mut child = cmd.spawn().unwrap();
    let job = Job::attach(&child).unwrap();
    Job::resume(&child).unwrap();
    assert!(child.try_wait().unwrap().is_none());
    drop(job);
    let end = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the resumed child outlived its job");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(not(windows))]
#[test]
fn off_windows_the_job_is_nothing() {
    let mut child = fixture().arg("hang").spawn().unwrap();
    let _job = Job::attach(&child).unwrap();
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
}
